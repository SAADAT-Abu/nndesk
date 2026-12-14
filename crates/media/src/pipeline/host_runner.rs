//! 被控端专用高优先级媒体管线线程（`HostMediaRunner`）：
//! 驱动 `ScreenCapturer` → `VideoEncoder` → 有界 `crossbeam-channel` 零阻塞桥接异步发送层，
//! 支持动转静 30fps 画质收敛、1~2fps 超低体积静态保活 P 帧、首帧静止快照保底 IDR、即时强制 IDR 与优雅退出。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, bounded};
use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, EncodedFrame, EncoderConfig, ScreenCapturer,
        VideoEncoder,
    },
};
use tracing::{debug, warn};

pub(crate) use crate::pipeline::still_keepalive::{
    EncoderPipelineShape, pin_reconfigure_to_captured_dimensions, sleep_for_frame_pacing,
    target_frame_interval, track_captured_dimensions,
};
pub use crate::pipeline::{HostMediaConfig, HostPipelineCommand, still_keepalive::HostMediaStats};
use crate::{
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        HighResTimerGuard, elevate_current_thread_priority, join_with_deadline,
        still_keepalive::{
            PacketDispatchInput, PacketDispatchOutcome, SharedHostCounters, StillPacingTracker,
            UnchangedEncodeAction, dispatch_encoded_packet, synthesize_initial_bgra_snapshot,
        },
    },
};

/// 被控端独立 OS 线程媒体管线运行器。
pub struct HostMediaRunner {
    cmd_tx: Sender<HostPipelineCommand>,
    encoded_rx: Receiver<EncodedFrame>,
    cursor_rx: Receiver<CursorInfo>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedHostCounters>,
    capture_backend_label: Option<&'static str>,
    join_handle: Option<JoinHandle<()>>,
}

impl HostMediaRunner {
    /// 启动专用高优先级采集+编码 OS 线程，可选传入共享 `FrameBufferPool` 回收采集帧缓冲。
    pub fn spawn(
        capturer: Box<dyn ScreenCapturer>,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_with_capturer_builder(move || Ok(capturer), encoder, config, recycle_pool)
    }

    /// 启动专用高优先级采集+编码 OS 线程，并在该专用线程内亲自执行 `capturer_builder` 创建采集器：
    /// 确保 Windows 非 VRAM 回退路径的 DXGI 初始化与抓取同样落于同一零窗口干净 OS 线程，
    /// 使 `SetThreadDesktop` 桌面自跟随全路径一致生效。
    pub fn spawn_with_capturer_builder<F>(
        capturer_builder: F,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError>
    where
        F: FnOnce() -> Result<Box<dyn ScreenCapturer>, AppError> + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = bounded::<HostPipelineCommand>(32);
        let (encoded_tx, encoded_rx) = bounded::<EncodedFrame>(config.encoded_queue_depth.max(1));
        let (cursor_tx, cursor_rx) = bounded::<CursorInfo>(config.cursor_queue_depth.max(1));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(SharedHostCounters::new(config.initial_frame_seq));
        let (ready_tx, ready_rx) =
            std::sync::mpsc::sync_channel::<Result<Option<&'static str>, AppError>>(1);
        let stop_for_thread = Arc::clone(&stop_flag);
        let counters_for_thread = Arc::clone(&counters);

        let join_handle = thread::Builder::new()
            .name("nndesk-host-media".to_owned())
            .spawn(move || {
                #[cfg(windows)]
                let _com_scope = crate::codec::win_mf_common::MediaThreadComScope;
                let encoder = encoder;
                let _timer_guard = HighResTimerGuard::acquire();
                elevate_current_thread_priority();
                let capturer = match capturer_builder() {
                    Ok(cap) => {
                        let backend_label = cap.backend_label();
                        let _ = ready_tx.send(Ok(backend_label));
                        cap
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                let ctx = HostLoopContext {
                    capturer,
                    encoder,
                    config,
                    recycle_pool,
                    cmd_rx,
                    encoded_tx,
                    cursor_tx,
                    stop_flag: stop_for_thread,
                    counters: counters_for_thread,
                };
                run_host_loop(ctx);
            })
            .map_err(|err| AppError::Media(format!("启动被控端媒体线程失败：{err}")))?;

        match ready_rx.recv() {
            Ok(Ok(capture_backend_label)) => Ok(Self::from_parts(
                cmd_tx,
                encoded_rx,
                cursor_rx,
                stop_flag,
                counters,
                capture_backend_label,
                join_handle,
            )),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(AppError::Media(
                    "被控端媒体采集线程在初始化完成前意外退出".to_owned(),
                ))
            }
        }
    }

    pub(crate) fn from_parts(
        cmd_tx: Sender<HostPipelineCommand>,
        encoded_rx: Receiver<EncodedFrame>,
        cursor_rx: Receiver<CursorInfo>,
        stop_flag: Arc<AtomicBool>,
        counters: Arc<SharedHostCounters>,
        capture_backend_label: Option<&'static str>,
        join_handle: JoinHandle<()>,
    ) -> Self {
        Self {
            cmd_tx,
            encoded_rx,
            cursor_rx,
            stop_flag,
            counters,
            capture_backend_label,
            join_handle: Some(join_handle),
        }
    }

    /// 返回采集线程实际构造生效的屏幕采集后端短标签（如 `"DXGI"` / `"GDI"`），用于诚实上报遥测与诊断。
    pub fn capture_backend_label(&self) -> Option<&'static str> {
        self.capture_backend_label
    }

    /// 返回零阻塞读取编码帧的 `crossbeam-channel` 接收端。
    pub fn encoded_receiver(&self) -> &Receiver<EncodedFrame> {
        &self.encoded_rx
    }

    /// 返回去重后的光标增量事件接收端。
    pub fn cursor_receiver(&self) -> &Receiver<CursorInfo> {
        &self.cursor_rx
    }

    /// 非阻塞请求下一帧立即输出带内联参数集的 IDR 关键帧。
    pub fn request_idr(&self) {
        let _ = self.cmd_tx.try_send(HostPipelineCommand::RequestIdr);
    }

    /// 非阻塞热重配编码器码率、帧率或分辨率。
    pub fn reconfigure(&self, cfg: EncoderConfig) -> Result<(), AppError> {
        self.cmd_tx
            .try_send(HostPipelineCommand::Reconfigure(cfg))
            .map_err(|err| AppError::Media(format!("下发编码器重配指令失败：{err}")))
    }

    /// 非阻塞切换目标采集显示器，并自动触发下一帧 IDR 同步。
    pub fn switch_display(&self, display_id: u16) -> Result<(), AppError> {
        self.cmd_tx
            .try_send(HostPipelineCommand::SwitchDisplay(display_id))
            .map_err(|err| AppError::Media(format!("下发切屏指令失败：{err}")))
    }

    /// 返回当前管线最近真实采集帧的 `(display_id, width, height)`，供宿主机检测显示分辨率静默漂移。
    pub fn captured_display_dimensions(&self) -> Option<(u16, u32, u32)> {
        self.counters.captured_dimensions()
    }

    /// 返回当前管线统计快照。
    pub fn stats(&self) -> HostMediaStats {
        self.counters.snapshot()
    }

    /// 返回当前管线是否处于画面静止收敛后的 1~2fps 保活脉冲阶段。
    pub fn is_in_keepalive(&self) -> bool {
        self.counters.in_keepalive.load(Ordering::Acquire)
    }

    /// 返回下一次待分配的单调递增帧序号，供运行器热重建时无断层续接帧序号。
    pub fn next_frame_seq(&self) -> u64 {
        self.counters.next_frame_seq.load(Ordering::Acquire).max(1)
    }

    /// 在给定 `ShutdownDeadline` 内优雅停止采集与编码线程并回收全部硬件资源。
    pub fn shutdown(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_runner(deadline)
    }

    fn stop_runner(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(HostPipelineCommand::Stop);
        join_with_deadline(&mut self.join_handle, deadline, "nndesk-host-media")
    }
}

impl Drop for HostMediaRunner {
    fn drop(&mut self) {
        let _ = self.stop_runner(ShutdownDeadline::from_timeout(Duration::from_secs(2)));
    }
}

struct HostLoopContext {
    capturer: Box<dyn ScreenCapturer>,
    encoder: Box<dyn VideoEncoder>,
    config: HostMediaConfig,
    recycle_pool: Option<FrameBufferPool>,
    cmd_rx: Receiver<HostPipelineCommand>,
    encoded_tx: Sender<EncodedFrame>,
    cursor_tx: Sender<CursorInfo>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedHostCounters>,
}

struct HostLoopState {
    capturer: Box<dyn ScreenCapturer>,
    encoder: Box<dyn VideoEncoder>,
    recycle_pool: Option<FrameBufferPool>,
    encoded_tx: Sender<EncodedFrame>,
    counters: Arc<SharedHostCounters>,
    active_display_id: u16,
    frame_seq: u64,
    encoded_scratch: Vec<u8>,
    cursor_tracker: CursorStateTracker,
    frame_interval: Duration,
    captured_dimensions: Option<(u32, u32)>,
    last_pipeline_shape: Option<EncoderPipelineShape>,
    still_frame: Option<CapturedFrame>,
    still_pacing: StillPacingTracker,
    pending_idr_reencode: bool,
    idr_reencode_non_keyframe_attempts: u8,
}

impl HostLoopState {
    fn clear_still_frame(&mut self) {
        if let Some(prev) = self.still_frame.take()
            && let Some(pool) = &self.recycle_pool
        {
            pool.recycle(prev.data);
        }
        self.still_pacing.on_reset();
        self.counters.in_keepalive.store(false, Ordering::Release);
    }

    fn encode_and_dispatch(&mut self, frame: &CapturedFrame, is_keepalive: bool) -> bool {
        match self.encoder.encode(frame, &mut self.encoded_scratch) {
            Ok(meta) if !self.encoded_scratch.is_empty() => {
                let outcome = dispatch_encoded_packet(
                    &mut self.frame_seq,
                    &mut self.pending_idr_reencode,
                    &mut self.idr_reencode_non_keyframe_attempts,
                    PacketDispatchInput {
                        codec: self.encoder.kind(),
                        display_id: frame.display_id,
                        capture_timestamp_us: frame.capture_timestamp_us,
                        meta,
                        is_keepalive,
                        payload: self.encoded_scratch.clone(),
                        encoded_tx: &self.encoded_tx,
                        counters: &self.counters,
                    },
                );
                match outcome {
                    PacketDispatchOutcome::Sent => false,
                    PacketDispatchOutcome::ChannelFullNeedsIdr => {
                        self.encoder.request_keyframe();
                        false
                    }
                    PacketDispatchOutcome::Disconnected => {
                        debug!("被控端编码输出通道已关闭，主动结束媒体线程");
                        true
                    }
                }
            }
            Ok(_) => false,
            Err(err) => {
                warn!("被控端单帧编码失败：{err}");
                self.encoder.request_keyframe();
                self.pending_idr_reencode = true;
                self.idr_reencode_non_keyframe_attempts = 0;
                false
            }
        }
    }

    fn handle_unchanged_tick(&mut self) -> bool {
        let action = self.still_pacing.poll_unchanged_action(
            self.pending_idr_reencode,
            self.still_frame.is_some(),
            Instant::now(),
        );
        let disconnected = match action {
            UnchangedEncodeAction::IdleNoop => false,
            UnchangedEncodeAction::BootstrapInitialSnapshotIdr => {
                let (fw, fh) = self
                    .last_pipeline_shape
                    .map_or((1280, 720), |s| (s.width, s.height));
                let mut snapshot = synthesize_initial_bgra_snapshot(
                    self.capturer.as_ref(),
                    self.active_display_id,
                    fw,
                    fh,
                    self.recycle_pool.as_ref(),
                );
                snapshot.capture_timestamp_us = self
                    .still_pacing
                    .next_monotonic_timestamp_us(snapshot.capture_timestamp_us);
                let _ = track_captured_dimensions(
                    &mut self.captured_dimensions,
                    &mut self.last_pipeline_shape,
                    snapshot.width,
                    snapshot.height,
                );
                self.encoder.request_keyframe();
                let disc = self.encode_and_dispatch(&snapshot, false);
                self.still_pacing
                    .complete_idr_dispatch(true, Instant::now());
                if !disc {
                    self.still_frame = Some(snapshot);
                } else if let Some(pool) = &self.recycle_pool {
                    pool.recycle(snapshot.data);
                }
                disc
            }
            UnchangedEncodeAction::ImmediateIdrFromCache => self.reencode_cached_frame(true, false),
            UnchangedEncodeAction::RefinementPFrame => self.reencode_cached_frame(false, false),
            UnchangedEncodeAction::KeepalivePFrame => self.reencode_cached_frame(false, true),
        };
        self.counters
            .in_keepalive
            .store(self.still_pacing.is_in_keepalive(), Ordering::Release);
        disconnected
    }

    fn reencode_cached_frame(&mut self, force_idr: bool, is_keepalive: bool) -> bool {
        let Some(mut cached) = self.still_frame.take() else {
            return false;
        };
        cached.capture_timestamp_us = self.still_pacing.fresh_reencode_timestamp_us();
        if force_idr {
            self.encoder.request_keyframe();
        }
        let disc = self.encode_and_dispatch(&cached, is_keepalive);
        let bytes = self.encoded_scratch.len();
        let now = Instant::now();
        if force_idr {
            self.still_pacing.complete_idr_dispatch(false, now);
        } else if is_keepalive {
            self.still_pacing.complete_keepalive(now);
        } else {
            self.still_pacing.complete_refinement(bytes, now);
        }
        if !disc {
            self.still_frame = Some(cached);
        } else if let Some(pool) = &self.recycle_pool {
            pool.recycle(cached.data);
        }
        disc
    }

    fn drain_commands(&mut self, cmd_rx: &Receiver<HostPipelineCommand>) -> bool {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HostPipelineCommand::RequestIdr => {
                    self.encoder.request_keyframe();
                    self.pending_idr_reencode = true;
                    self.idr_reencode_non_keyframe_attempts = 0;
                }
                HostPipelineCommand::Reconfigure(mut cfg) => {
                    pin_reconfigure_to_captured_dimensions(&mut cfg, self.captured_dimensions);
                    self.frame_interval = target_frame_interval(cfg.target_fps);
                    let next_shape = EncoderPipelineShape::from_config(&cfg);
                    let shape_changed = self
                        .last_pipeline_shape
                        .is_some_and(|prev| prev != next_shape);
                    self.last_pipeline_shape = Some(next_shape);
                    if let Err(err) = self.encoder.reconfigure(&cfg) {
                        warn!("热重配编码器失败：{err}");
                    }
                    if shape_changed {
                        self.encoder.request_keyframe();
                        self.pending_idr_reencode = true;
                        self.idr_reencode_non_keyframe_attempts = 0;
                    }
                }
                HostPipelineCommand::SwitchDisplay(display_id) => {
                    if let Err(err) = self.capturer.select_display(display_id) {
                        warn!("切换采集显示器 #{display_id} 失败：{err}");
                    } else {
                        self.active_display_id = display_id;
                        self.captured_dimensions = None;
                        self.counters.clear_captured_dimensions();
                        self.clear_still_frame();
                        self.pending_idr_reencode = true;
                        self.idr_reencode_non_keyframe_attempts = 0;
                        self.cursor_tracker.reset();
                        self.encoder.request_keyframe();
                    }
                }
                HostPipelineCommand::Stop => return true,
            }
        }
        false
    }
}

fn run_host_loop(ctx: HostLoopContext) {
    let mut state = HostLoopState {
        capturer: ctx.capturer,
        encoder: ctx.encoder,
        recycle_pool: ctx.recycle_pool,
        encoded_tx: ctx.encoded_tx,
        counters: ctx.counters,
        active_display_id: ctx.config.initial_display_id,
        frame_seq: ctx.config.initial_frame_seq.max(1),
        encoded_scratch: Vec::with_capacity(256 * 1024),
        cursor_tracker: CursorStateTracker::new(),
        frame_interval: target_frame_interval(ctx.config.target_fps),
        captured_dimensions: None,
        last_pipeline_shape: None,
        still_frame: None,
        still_pacing: StillPacingTracker::new(ctx.config.keepalive_interval, Instant::now()),
        pending_idr_reencode: false,
        idr_reencode_non_keyframe_attempts: 0,
    };

    while !ctx.stop_flag.load(Ordering::Acquire) {
        if state.drain_commands(&ctx.cmd_rx) {
            break;
        }
        let tick_start = Instant::now();
        match state.capturer.capture_next(ctx.config.capture_timeout_ms) {
            Ok(CaptureOutcome::Unchanged) => {
                state
                    .counters
                    .unchanged_polls
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(cursor) = state.capturer.take_pending_cursor()
                    && let Some(delta) = state.cursor_tracker.filter_delta(cursor)
                {
                    let _ = ctx.cursor_tx.try_send(delta);
                }
                if state.handle_unchanged_tick() {
                    break;
                }
            }
            Ok(CaptureOutcome::AccessLost) => {
                state
                    .counters
                    .access_lost_events
                    .fetch_add(1, Ordering::Relaxed);
                state.captured_dimensions = None;
                state.counters.clear_captured_dimensions();
                state.clear_still_frame();
                state.pending_idr_reencode = true;
                state.encoder.request_keyframe();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(CaptureOutcome::Frame(mut frame)) => {
                state
                    .counters
                    .set_captured_dimensions(frame.display_id, frame.width, frame.height);
                if track_captured_dimensions(
                    &mut state.captured_dimensions,
                    &mut state.last_pipeline_shape,
                    frame.width,
                    frame.height,
                ) {
                    state.clear_still_frame();
                    state.pending_idr_reencode = true;
                    state.idr_reencode_non_keyframe_attempts = 0;
                    state.encoder.request_keyframe();
                }
                frame.capture_timestamp_us = state
                    .still_pacing
                    .next_monotonic_timestamp_us(frame.capture_timestamp_us);
                if let Some(cursor) = frame.cursor.clone()
                    && let Some(delta) = state.cursor_tracker.filter_delta(cursor)
                {
                    let _ = ctx.cursor_tx.try_send(delta);
                }
                // 先清除静态保活标志再派发运动帧，确保下游收到运动帧的瞬间即可观测到已退出 keepalive。
                state.counters.in_keepalive.store(false, Ordering::Release);
                let disconnected = state.encode_and_dispatch(&frame, false);
                state.clear_still_frame();
                if disconnected {
                    if let Some(pool) = &state.recycle_pool {
                        pool.recycle(frame.data);
                    }
                    break;
                }
                state.still_pacing.on_motion_frame(Instant::now());
                state.counters.in_keepalive.store(false, Ordering::Release);
                state.still_frame = Some(frame);
                sleep_for_frame_pacing(
                    tick_start,
                    state.frame_interval,
                    &ctx.stop_flag,
                    &ctx.cmd_rx,
                );
            }
            Err(err) => {
                warn!("被控端采集发生错误：{err}");
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
    state.clear_still_frame();
}
