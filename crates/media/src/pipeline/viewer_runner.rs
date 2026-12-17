//! 主控端专用高优先级解码管线线程（`ViewerMediaRunner`）：
//! 通过有界 `crossbeam-channel` 零阻塞接收编码帧，驱动 `VideoDecoder` 写入深度=1 的 `AtomicLatestFrameSlot`；
//! 解码报错、入站满队丢包、冲刷后孤立 P 帧返回 `Ok(None)` 或跨编解码器切换失败时立即触发 `on_idr_needed` 请求恢复，
//! 在未真正解出 IDR 关键帧前每 `500ms` 自动周期催促自愈，连续报错 ≥3 次自动原地热重建解码器。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{DecodedFrame, EncodedFrame, VideoDecoder},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_protocol::{FrameFlags, compute_frame_delay_ms};
use tracing::warn;

use crate::{
    codec::{DecoderFactory, annex_b::ParameterSetCache},
    frame_pool::{AtomicLatestFrameSlot, FrameBufferPool},
    pipeline::{
        HighResTimerGuard, elevate_current_thread_priority, join_with_deadline,
        viewer_codec_switch::{
            CodecSwitchOutcome, CodecSwitchTracker, SharedCodecSwitchState, ViewerCommand,
            ViewerDecodeRuntime, coalesce_pending_viewer_commands,
        },
        viewer_recovery::ViewerIdrRecoveryState,
    },
};

/// 连续解码报错触发解码器原地热重建的阈值（≥3 次）。
pub const DECODER_REBUILD_ERROR_THRESHOLD: u32 = 3;

/// 解码线程进入 `awaiting_idr` 等待态后，自动周期催促 `on_idr_needed` 的间隔（500ms）。
pub const VIEWER_IDR_STALL_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// 解码器需要远端立即补发 IDR 关键帧（或重协商）时的无耦合通知回调。
pub type ViewerIdrNeededCallback = Arc<dyn Fn() + Send + Sync>;

/// 解码器原地重建闭包签名：输入 `(codec, prefer_hardware)` 返回全新解码器实例。
pub type DecoderRebuilder =
    Box<dyn FnMut(VideoCodecKind, bool) -> Result<Box<dyn VideoDecoder>, AppError> + Send>;

/// 主控端解码管线运行统计快照（含单帧编码+解码微秒耗时，供 HUD 计算 `ms frm.`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ViewerMediaStats {
    pub decoded_frames: u64,
    pub decode_errors: u64,
    pub decoder_rebuilds: u64,
    pub dropped_input_packets: u64,
    pub overwritten_decoded_frames: u64,
    pub last_encode_time_us: u32,
    pub last_decode_time_us: u32,
    /// 最近一次成功解码时实际解码器的编码标准。
    pub active_codec: Option<VideoCodecKind>,
    /// 当前实际解码器是否运行在硬件加速路径。
    pub decoder_hardware: bool,
    /// 最近一帧成功解码确认的色度抽样。
    pub active_chroma: Option<ChromaSubsampling>,
    /// 最近一帧成功解码确认的色深（HDR10 为 Bit10）。
    pub active_color_depth: Option<ColorDepth>,
    /// 当前已安装解码线程的实际编码标准（可能早于首帧成功解码更新）。
    pub decoder_codec: Option<VideoCodecKind>,
    /// 当前运行器启动/重建时安装的硬件解码偏好，供控制面校验偏好切换是否已真正落到该解码器。
    pub prefer_hardware: bool,
}

impl ViewerMediaStats {
    /// 计算最近一帧端到端编码+解码处理耗时 `ms frm.`（毫秒）。
    pub fn frame_delay_ms(&self) -> f32 {
        compute_frame_delay_ms(self.last_encode_time_us, self.last_decode_time_us)
    }
}

pub(crate) struct SharedViewerCounters {
    pub(crate) decoded_frames: AtomicU64,
    pub(crate) decode_errors: AtomicU64,
    pub(crate) decoder_rebuilds: AtomicU64,
    pub(crate) dropped_input_packets: AtomicU64,
    pub(crate) overwritten_decoded_frames: AtomicU64,
    pub(crate) last_encode_time_us: AtomicU32,
    pub(crate) last_decode_time_us: AtomicU32,
    /// 0 = 未解码，1 = H.264，2 = HEVC，3 = AV1。
    pub(crate) active_codec: AtomicU32,
    /// 当前已安装解码器类型（用于控制面重建决策，避免与最近解码帧混淆）。
    pub(crate) installed_codec: AtomicU32,
    pub(crate) decoder_hardware: AtomicBool,
    /// 0 = 未知，1 = 4:2:0，2 = 4:4:4。
    pub(crate) active_chroma: AtomicU32,
    pub(crate) active_hdr10: AtomicBool,
    pub(crate) prefer_hardware: AtomicBool,
}

impl SharedViewerCounters {
    /// 创建零初值的无锁主控端解码统计计数器集合。
    fn new(prefer_hardware: bool) -> Self {
        Self {
            decoded_frames: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            decoder_rebuilds: AtomicU64::new(0),
            dropped_input_packets: AtomicU64::new(0),
            overwritten_decoded_frames: AtomicU64::new(0),
            last_encode_time_us: AtomicU32::new(0),
            last_decode_time_us: AtomicU32::new(0),
            active_codec: AtomicU32::new(0),
            installed_codec: AtomicU32::new(0),
            decoder_hardware: AtomicBool::new(false),
            active_chroma: AtomicU32::new(0),
            active_hdr10: AtomicBool::new(false),
            prefer_hardware: AtomicBool::new(prefer_hardware),
        }
    }

    /// 编码标准映射为单字原子编码，供无锁跨线程读取。
    fn codec_to_u32(codec: VideoCodecKind) -> u32 {
        match codec {
            VideoCodecKind::H264 => 1,
            VideoCodecKind::Hevc => 2,
            VideoCodecKind::Av1 => 3,
        }
    }

    fn u32_to_codec(value: u32) -> Option<VideoCodecKind> {
        match value {
            1 => Some(VideoCodecKind::H264),
            2 => Some(VideoCodecKind::Hevc),
            3 => Some(VideoCodecKind::Av1),
            _ => None,
        }
    }

    /// 记录一帧实际解码成功后的编码器与帧头色彩真值。
    pub(crate) fn record_decoded_format(
        &self,
        codec: VideoCodecKind,
        decoder_hardware: bool,
        is_chroma_444: bool,
        is_hdr10: bool,
    ) {
        self.active_codec
            .store(Self::codec_to_u32(codec), Ordering::Release);
        self.decoder_hardware
            .store(decoder_hardware, Ordering::Release);
        self.active_chroma
            .store(if is_chroma_444 { 2 } else { 1 }, Ordering::Release);
        self.active_hdr10.store(is_hdr10, Ordering::Release);
    }

    /// 记录当前已安装到解码线程的编码器类型，供控制面判断是否需要重建解码器，
    /// 避免仅凭最近成功解码帧的编码误拆已经完成切换的数据面。
    pub(crate) fn record_installed_codec(&self, codec: Option<VideoCodecKind>) {
        self.installed_codec
            .store(codec.map_or(0, Self::codec_to_u32), Ordering::Release);
    }

    /// 采样一份当前时刻的无锁主控端统计快照。
    fn snapshot(&self) -> ViewerMediaStats {
        ViewerMediaStats {
            decoded_frames: self.decoded_frames.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            decoder_rebuilds: self.decoder_rebuilds.load(Ordering::Relaxed),
            dropped_input_packets: self.dropped_input_packets.load(Ordering::Relaxed),
            overwritten_decoded_frames: self.overwritten_decoded_frames.load(Ordering::Relaxed),
            last_encode_time_us: self.last_encode_time_us.load(Ordering::Relaxed),
            last_decode_time_us: self.last_decode_time_us.load(Ordering::Relaxed),
            active_codec: Self::u32_to_codec(self.active_codec.load(Ordering::Acquire)),
            decoder_codec: Self::u32_to_codec(self.installed_codec.load(Ordering::Acquire)),
            decoder_hardware: self.decoder_hardware.load(Ordering::Acquire),
            prefer_hardware: self.prefer_hardware.load(Ordering::Acquire),
            active_chroma: match self.active_chroma.load(Ordering::Acquire) {
                1 => Some(ChromaSubsampling::Yuv420),
                2 => Some(ChromaSubsampling::Yuv444),
                _ => None,
            },
            active_color_depth: Self::u32_to_codec(self.active_codec.load(Ordering::Acquire)).map(
                |_| {
                    if self.active_hdr10.load(Ordering::Acquire) {
                        ColorDepth::Bit10
                    } else {
                        ColorDepth::Bit8
                    }
                },
            ),
        }
    }
}

/// 主控端独立解码 OS 线程运行器。
pub struct ViewerMediaRunner {
    input_tx: Sender<ViewerCommand>,
    latest_slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    needs_idr: Arc<AtomicBool>,
    input_drop_flag: Arc<AtomicBool>,
    on_idr_needed: Arc<Mutex<Option<ViewerIdrNeededCallback>>>,
    stop_flag: Arc<AtomicBool>,
    counters: Arc<SharedViewerCounters>,
    codec_switch_state: Arc<SharedCodecSwitchState>,
    join_handle: Option<JoinHandle<()>>,
}

impl ViewerMediaRunner {
    /// 启动高优先级解码 OS 线程；连续解码失败 ≥3 次时默认通过 `DecoderFactory::create` 原地热重建解码器。
    pub fn spawn(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_with_rebuilder(
            decoder,
            input_queue_depth,
            recycle_pool,
            Box::new(|codec, prefer_hw| DecoderFactory::create(codec, prefer_hw).map(|(_, d)| d)),
        )
    }

    /// 启动带自定义原地重建工厂的高优先级解码线程。
    pub fn spawn_with_rebuilder(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: DecoderRebuilder,
    ) -> Result<Self, AppError> {
        let initial_prefer_hardware = decoder.is_hardware();
        Self::spawn_internal(
            Some(decoder),
            initial_prefer_hardware,
            input_queue_depth,
            recycle_pool,
            rebuilder,
        )
    }

    /// 启动无初始解码器的懒启动解码线程：首个合法视频包到达后再按实际编码标准创建解码器。
    /// 设计原因：初始协商为 HEVC 但本机 HEVC 解码器不可用时，仍能等待宿主降级后的 H.264 帧而非断开连接。
    pub fn spawn_lazy(
        prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_lazy_with_rebuilder(
            prefer_hardware,
            input_queue_depth,
            recycle_pool,
            Box::new(|codec, prefer_hw| DecoderFactory::create(codec, prefer_hw).map(|(_, d)| d)),
        )
    }

    /// 启动带自定义重建工厂的无初始解码器懒启动解码线程。
    pub fn spawn_lazy_with_rebuilder(
        prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: DecoderRebuilder,
    ) -> Result<Self, AppError> {
        Self::spawn_internal(
            None,
            prefer_hardware,
            input_queue_depth,
            recycle_pool,
            rebuilder,
        )
    }

    /// 统一启动解码线程：允许解码器延迟到首个匹配视频包到达时再创建。
    fn spawn_internal(
        decoder: Option<Box<dyn VideoDecoder>>,
        initial_prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: DecoderRebuilder,
    ) -> Result<Self, AppError> {
        let (input_tx, input_rx) = bounded::<ViewerCommand>(input_queue_depth.max(2));
        let latest_slot = Arc::new(AtomicLatestFrameSlot::<DecodedFrame>::new());
        let needs_idr = Arc::new(AtomicBool::new(false));
        let input_drop_flag = Arc::new(AtomicBool::new(false));
        let on_idr_needed = Arc::new(Mutex::new(None));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(SharedViewerCounters::new(initial_prefer_hardware));
        counters.record_installed_codec(decoder.as_ref().map(|decoder| decoder.kind()));
        let codec_switch_state = Arc::new(SharedCodecSwitchState::new());

        let ctx = ViewerLoopContext {
            input_rx,
            input_drop_flag: Arc::clone(&input_drop_flag),
            stop_flag: Arc::clone(&stop_flag),
            runtime: ViewerDecodeRuntime {
                decoder,
                initial_prefer_hardware,
                rebuilder,
                latest_slot: Arc::clone(&latest_slot),
                needs_idr: Arc::clone(&needs_idr),
                on_idr_needed: Arc::clone(&on_idr_needed),
                recycle_pool,
                counters: Arc::clone(&counters),
                codec_switch_state: Arc::clone(&codec_switch_state),
                param_cache: ParameterSetCache::new(),
                idr_guard: ViewerIdrRecoveryState::default(),
                switch_tracker: CodecSwitchTracker::default(),
                consecutive_errors: 0,
                consecutive_none_packets: 0,
                consecutive_none_idrs: 0,
                consecutive_hw_rebuilds: 0,
            },
        };
        let join_handle = thread::Builder::new()
            .name("nndesk-viewer-media".to_owned())
            .spawn(move || {
                #[cfg(windows)]
                let _com_scope = crate::codec::win_mf_common::MediaThreadComScope;
                let _timer_guard = HighResTimerGuard::acquire();
                elevate_current_thread_priority();
                run_viewer_loop(ctx);
            })
            .map_err(|err| AppError::Media(format!("启动主控端解码线程失败：{err}")))?;

        Ok(Self {
            input_tx,
            latest_slot,
            needs_idr,
            input_drop_flag,
            on_idr_needed,
            stop_flag,
            counters,
            codec_switch_state,
            join_handle: Some(join_handle),
        })
    }

    /// 注册或更新解码需要 IDR 时的通知回调；若绑定前已处于等待 IDR 态则立即触发一次。
    pub fn set_on_idr_needed(&self, callback: ViewerIdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        if let Ok(mut guard) = self.on_idr_needed.lock() {
            *guard = Some(callback);
        }
        if self.needs_idr.load(Ordering::Acquire) {
            immediate();
        }
    }

    /// 原子消费一次解码线程上报的“急需 IDR / 重协商自愈”信号。
    pub fn take_decoder_idr_request(&self) -> bool {
        self.needs_idr.swap(false, Ordering::AcqRel)
    }

    /// 查询当前是否因跨编解码器热切换失败而处于显式阻断恢复态（返回被阻断的目标编码类型）。
    pub fn failed_codec_switch(&self) -> Option<VideoCodecKind> {
        self.codec_switch_state.blocked_codec()
    }

    /// 返回累计发生的跨编解码器切换失败次数。
    pub fn codec_switch_failures(&self) -> u64 {
        self.codec_switch_state.failure_count()
    }

    /// 零阻塞向解码线程投递一帧压缩包；队列满时计入丢弃并置位 IDR 恢复标志。
    pub fn try_submit_encoded(&self, packet: EncodedFrame) -> bool {
        match self.input_tx.try_send(ViewerCommand::Packet(packet)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.counters
                    .dropped_input_packets
                    .fetch_add(1, Ordering::Relaxed);
                self.input_drop_flag.store(true, Ordering::Release);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// 通知解码器清空内部参考帧缓存与最新帧槽。
    pub fn request_flush(&self) {
        let _ = self.latest_slot.clear();
        let _ = self.input_tx.try_send(ViewerCommand::Flush);
    }

    /// 返回共享的深度=1 最新解码帧槽引用。
    pub fn latest_frame_slot(&self) -> Arc<AtomicLatestFrameSlot<DecodedFrame>> {
        Arc::clone(&self.latest_slot)
    }

    /// 返回当前解码统计快照。
    pub fn stats(&self) -> ViewerMediaStats {
        self.counters.snapshot()
    }

    /// 返回最新一帧真实端到端编码+解码处理耗时 `ms frm.`（毫秒）。
    pub fn last_frame_delay_ms(&self) -> f32 {
        self.stats().frame_delay_ms()
    }

    /// 在给定 `ShutdownDeadline` 内优雅停止解码线程并回收硬件解码器。
    pub fn shutdown(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_runner(deadline)
    }

    /// 向解码工作线程发送停机信号并在截止时间预算内等待其汇合退出。
    fn stop_runner(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_flag.store(true, Ordering::Release);
        self.latest_slot.close();
        let _ = self.input_tx.try_send(ViewerCommand::Stop);
        join_with_deadline(&mut self.join_handle, deadline, "nndesk-viewer-media")
    }
}

impl Drop for ViewerMediaRunner {
    /// 析构兜底：确保未显式调用 `shutdown` 时也在有界超时内关闭主控端解码线程。
    fn drop(&mut self) {
        let _ = self.stop_runner(ShutdownDeadline::from_timeout(Duration::from_secs(2)));
    }
}

struct ViewerLoopContext {
    input_rx: Receiver<ViewerCommand>,
    input_drop_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    runtime: ViewerDecodeRuntime,
}

/// 主控端独立解码工作线程主事件循环：合并队列追平、阻断异构编码包、驱动解码与 IDR 自愈闭环。
fn run_viewer_loop(ctx: ViewerLoopContext) {
    let ViewerLoopContext {
        input_rx,
        input_drop_flag,
        stop_flag,
        mut runtime,
    } = ctx;

    let mut pending_cmds: VecDeque<ViewerCommand> = VecDeque::with_capacity(16);

    while !stop_flag.load(Ordering::Acquire) {
        if input_drop_flag.swap(false, Ordering::AcqRel) {
            runtime.idr_guard.mark_idr_needed(
                &runtime.needs_idr,
                &runtime.on_idr_needed,
                Instant::now(),
            );
        }
        while let Ok(cmd) = input_rx.try_recv() {
            pending_cmds.push_back(cmd);
        }
        if pending_cmds.is_empty() {
            match input_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(cmd) => {
                    pending_cmds.push_back(cmd);
                    while let Ok(more) = input_rx.try_recv() {
                        pending_cmds.push_back(more);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    runtime.idr_guard.poll_periodic_retry(
                        &runtime.needs_idr,
                        &runtime.on_idr_needed,
                        Instant::now(),
                    );
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        coalesce_pending_viewer_commands(&mut pending_cmds);
        let Some(next_cmd) = pending_cmds.pop_front() else {
            continue;
        };
        match next_cmd {
            ViewerCommand::Stop => break,
            ViewerCommand::Flush => runtime.handle_flush(),
            ViewerCommand::Packet(packet) => {
                let pkt_codec = match packet.header.codec_kind() {
                    Ok(kind) => kind,
                    Err(err) => {
                        runtime
                            .counters
                            .decode_errors
                            .fetch_add(1, Ordering::Relaxed);
                        warn!(
                            frame_seq = packet.header.frame_seq,
                            "丢弃未知编码类型帧：{err}"
                        );
                        runtime.idr_guard.mark_idr_needed(
                            &runtime.needs_idr,
                            &runtime.on_idr_needed,
                            Instant::now(),
                        );
                        continue;
                    }
                };
                let header_is_key = packet
                    .header
                    .frame_flags()
                    .is_ok_and(FrameFlags::is_key_frame);

                if matches!(
                    runtime.ensure_matching_decoder(pkt_codec, header_is_key),
                    CodecSwitchOutcome::BlockedForeignPacket
                ) {
                    continue;
                }

                let au_summary = runtime
                    .param_cache
                    .inspect_and_update(pkt_codec, &packet.payload);
                let pkt_is_idr = au_summary.has_idr || header_is_key;
                if pkt_is_idr {
                    runtime.idr_guard.saw_idr_since_reset = true;
                    runtime.idr_guard.orphan_none_streak = 0;
                }

                let decode_result = if let Some(pool) = &runtime.recycle_pool {
                    let mut pooled = pool.acquire_reusable_len(0);
                    runtime
                        .decoder
                        .as_mut()
                        .expect("解码器已确保匹配")
                        .decode_into(&packet, pooled.as_vec_mut())
                } else {
                    runtime
                        .decoder
                        .as_mut()
                        .expect("解码器已确保匹配")
                        .decode(&packet)
                };
                if let Some(reason) =
                    runtime.evaluate_decode_result(decode_result, &packet, pkt_is_idr)
                {
                    runtime.clear_streaks();
                    runtime.rebuild_same_codec_on_fault(reason, pkt_codec, &packet, pkt_is_idr);
                }
                if runtime
                    .decoder
                    .as_mut()
                    .is_some_and(|decoder| decoder.take_idr_request())
                {
                    runtime.idr_guard.mark_idr_needed(
                        &runtime.needs_idr,
                        &runtime.on_idr_needed,
                        Instant::now(),
                    );
                }
                runtime.idr_guard.poll_periodic_retry(
                    &runtime.needs_idr,
                    &runtime.on_idr_needed,
                    Instant::now(),
                );
            }
        }
    }
    runtime.latest_slot.close();
}
