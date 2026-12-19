//! 被控端专用高优先级媒体管线线程（`HostMediaRunner`）：
//! 驱动 `ScreenCapturer` → `VideoEncoder` → 有界 `crossbeam-channel` 零阻塞桥接异步发送层，
//! 支持动转静 30fps 画质收敛、1~2fps 超低体积静态保活 P 帧、首帧静止快照保底 IDR、即时强制 IDR 与优雅退出。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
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
use nndesk_domain::CursorCaptureMode;
use tokio::sync::watch;
use tracing::{debug, error, warn};

use crate::pipeline::{
    cursor_mailbox::{
        CursorBoundaryFeed, CursorCaptureBoundary, CursorMailbox, CursorModeControl,
        apply_cursor_capture_mode, dispatch_cursor_observation,
    },
    host_recovery::{EncoderFailureTracker, HostEncoderFailure},
};

pub(crate) use crate::pipeline::still_keepalive::{
    EncoderPipelineShape, pin_reconfigure_to_captured_dimensions, sleep_for_frame_pacing,
    target_frame_interval, track_captured_dimensions,
};

/// 进程内单调递增的 runner 实例 ID，热替换后可为切屏重试建立独立预算。
static NEXT_HOST_RUNNER_ID: AtomicU64 = AtomicU64::new(1);

/// 光标模式控制命令的确认等待上限；采集线程卡死时控制面有界返回而非永久阻塞。
pub(crate) const CURSOR_MODE_CONFIRM_TIMEOUT: Duration = Duration::from_millis(2000);
/// 确认切屏与光标命令使用相同的有界控制面预算，Obj-C 内层等待另行收敛到 1500ms。
pub(crate) const DISPLAY_SWITCH_CONFIRM_TIMEOUT: Duration = Duration::from_millis(2000);

/// 按 gate 标识分片的短锁，避免公开构造字面量增加字段，同时界定暂停与提交的原子临界区。
static BUDGET_TRANSITION_LOCKS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];

/// 跨媒体线程与发送 bridge 共享的预算代次门控；序号水位用于隔离快速暂停/恢复前的旧帧。
#[derive(Clone)]
pub struct HostBudgetGate {
    pub paused: Arc<AtomicBool>,
    pub generation: Arc<AtomicU64>,
    pub min_active_seq: Arc<AtomicU64>,
}

impl HostBudgetGate {
    /// 读取当前是否暂停，供编码提交前做最后一道失败关闭检查。
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// 读取当前预算代次，供编码前后比较是否跨越暂停/恢复边界。
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// 按 paused Arc 的稳定标识选择短锁；同一 runner 的控制面与编码面必然落到同一分片。
    fn transition_lock(&self) -> &'static Mutex<()> {
        let identity = Arc::as_ptr(&self.paused) as usize;
        &BUDGET_TRANSITION_LOCKS[(identity >> 4) % BUDGET_TRANSITION_LOCKS.len()]
    }

    /// 在短锁内验证代次并执行非阻塞提交，暂停转换无法穿插进序号预留和 try_send 之间。
    /// Payload 克隆与编码准备必须由调用方放在闭包外；此方法公开以便集成回归直接验证返回值。
    pub fn commit_if_generation<R>(
        &self,
        expected_generation: u64,
        dispatch: impl FnOnce() -> R,
    ) -> Option<R> {
        let _transition = self
            .transition_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.is_paused() || self.generation() != expected_generation {
            return None;
        }
        Some(dispatch())
    }

    /// 在转换短锁内更新暂停、代次和序号水位；序号读取及恢复 IDR 回调也处于同一临界区。
    pub fn set_paused(
        &self,
        paused: bool,
        next_frame_seq: impl FnOnce() -> u64,
        on_resume: impl FnOnce(),
    ) {
        let _transition = self
            .transition_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let was_paused = self.is_paused();
        if was_paused == paused {
            return;
        }
        self.min_active_seq
            .store(next_frame_seq(), Ordering::Release);
        if paused {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.paused.store(paused, Ordering::Release);
        if was_paused && !paused {
            on_resume();
        }
    }

    /// 双读代次与序号水位，避免 bridge 在暂停/恢复写入之间取得撕裂快照而漏放恢复 IDR。
    pub fn snapshot(&self) -> (bool, u64, u64) {
        loop {
            let generation_before = self.generation.load(Ordering::Acquire);
            let min_before = self.min_active_seq.load(Ordering::Acquire);
            let paused = self.paused.load(Ordering::Acquire);
            let min_after = self.min_active_seq.load(Ordering::Acquire);
            let generation_after = self.generation.load(Ordering::Acquire);
            if generation_before == generation_after && min_before == min_after {
                return (paused, generation_after, min_after);
            }
        }
    }
}

/// 单个发送 bridge 的预算代次游标；恢复后必须等序号达标的 IDR 才允许重新分流。
pub struct HostBudgetGateCursor {
    last_seen_gen: u64,
    awaiting_resume_idr: bool,
}

impl HostBudgetGateCursor {
    /// 新 bridge 从首帧 IDR 开始放行，避免启动队列中的旧 P 帧先进入 WebRTC/Iroh。
    pub fn new(gate: &HostBudgetGate) -> Self {
        Self {
            last_seen_gen: gate.generation.load(Ordering::Acquire),
            awaiting_resume_idr: true,
        }
    }

    /// 暂停帧、旧代次序号和恢复前非 IDR 全部消费丢弃；只有新代次 IDR 能打开分流。
    pub fn should_forward(
        &mut self,
        gate: &HostBudgetGate,
        frame_seq: u64,
        is_keyframe: bool,
    ) -> bool {
        let (paused, generation, min_active_seq) = gate.snapshot();
        if paused {
            return false;
        }
        if generation != self.last_seen_gen {
            self.last_seen_gen = generation;
            self.awaiting_resume_idr = true;
        }
        if frame_seq < min_active_seq {
            return false;
        }
        if self.awaiting_resume_idr {
            if !is_keyframe {
                return false;
            }
            self.awaiting_resume_idr = false;
        }
        true
    }
}

/// `HostMediaRunner` 构造部件包：避免多参数构造函数触发 clippy 参数上限，
/// 同时把通道、原子状态与线程句柄的归属一次性封口为可审计结构体。
pub(crate) struct HostRunnerParts {
    pub(crate) cmd_tx: Sender<HostPipelineCommand>,
    pub(crate) encoded_rx: Receiver<EncodedFrame>,
    pub(crate) cursor_rx: Receiver<CursorInfo>,
    pub(crate) cursor_mailbox: Arc<CursorMailbox>,
    pub(crate) cursor_mode: Arc<CursorModeControl>,
    pub(crate) stop_flag: Arc<AtomicBool>,
    pub(crate) pending_idr: Arc<AtomicBool>,
    /// 与运行器共享的极低预算暂停标志；采集线程无锁读取，控制线程可在队列拥塞时仍可靠切换。
    pub(crate) budget_paused: Arc<AtomicBool>,
    pub(crate) budget_generation: Arc<AtomicU64>,
    pub(crate) min_active_seq: Arc<AtomicU64>,
    /// 采集线程根据确认切屏和真实帧发布的实际显示器 ID，供主屏白名单确认使用。
    pub(crate) active_display_id: Arc<AtomicU16>,
    pub(crate) counters: Arc<SharedHostCounters>,
    pub(crate) capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    pub(crate) fatal_exit_rx: HostFatalExitReceiver,
    pub(crate) encoder_recovery_rx: HostEncoderRecoveryReceiver,
    pub(crate) join_handle: JoinHandle<()>,
}

/// 被控端媒体线程不可恢复退出时发送的可读原因接收端；正常关闭与热重建时线程直接退出而不写入原因。
pub type HostFatalExitReceiver = watch::Receiver<Option<String>>;
/// 运行期持续编码失败时的可恢复通知接收端；组合根据此更换编码候选而不是断开会话。
pub type HostEncoderRecoveryReceiver = watch::Receiver<Option<HostEncoderFailure>>;
pub use crate::pipeline::{HostMediaConfig, HostPipelineCommand, still_keepalive::HostMediaStats};
use crate::{
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        HighResTimerGuard, PendingDisplaySwitch, cancel_pending_display_switch,
        elevate_current_thread_priority, is_pending_display_switch_expired, join_with_deadline,
        register_pending_display_switch,
        still_keepalive::{
            PacketDispatchInput, PacketDispatchOutcome, SharedHostCounters, StillPacingTracker,
            UnchangedEncodeAction, dispatch_encoded_packet, synthesize_initial_bgra_snapshot,
        },
    },
};

/// 可复制的宿主光标命令句柄：只持有共享通道、命令序号与控制态，不借用运行器或宿主互斥锁。
/// 宿主对账可在短锁内复制句柄，释放锁后再执行最长 2000ms 的阻塞模式确认。
#[derive(Clone)]
pub struct HostCursorCommandHandle {
    runner_id: u64,
    cmd_tx: Sender<HostPipelineCommand>,
    next_command_id: Arc<AtomicU64>,
    cursor_mode: Arc<CursorModeControl>,
}

impl HostCursorCommandHandle {
    /// 返回创建句柄时所属运行器的全局唯一单调 ID。
    pub fn runner_id(&self) -> u64 {
        self.runner_id
    }

    /// 读取采集线程已经确认应用的光标配置 `(revision, mode)`，不等待新帧编码。
    pub fn applied_cursor_capture_state(&self) -> (u64, CursorCaptureMode) {
        self.cursor_mode.applied_state()
    }

    /// 在采集线程内热切换光标形态，复用与运行器相同的 2000ms 期限和独立命令 ID 回复。
    /// 即使枚举相同也进入采集线程，确保 SCK 不确定隔离态仍可执行显式恢复。
    pub fn set_cursor_capture_mode(
        &self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let command_id = self.next_command_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = bounded(1);
        let deadline = Instant::now() + CURSOR_MODE_CONFIRM_TIMEOUT;
        self.cmd_tx
            .send_timeout(
                HostPipelineCommand::SetCursorCaptureMode {
                    command_id,
                    mode,
                    reply: reply_tx,
                },
                deadline.saturating_duration_since(Instant::now()),
            )
            .map_err(|err| AppError::Media(format!("下发光标采集形态指令失败：{err}")))?;
        wait_for_command_reply(reply_rx, command_id, deadline, "光标采集形态")
    }
}

/// 被控端独立 OS 线程媒体管线运行器。
pub struct HostMediaRunner {
    runner_id: u64,
    cmd_tx: Sender<HostPipelineCommand>,
    encoded_rx: Receiver<EncodedFrame>,
    cursor_rx: Receiver<CursorInfo>,
    cursor_mailbox: Arc<CursorMailbox>,
    cursor_mode: Arc<CursorModeControl>,
    next_command_id: Arc<AtomicU64>,
    stop_flag: Arc<AtomicBool>,
    /// 无锁合并的待发 IDR 标志：命令通道满或被阻塞时仍保证 100% 送达下一轮采集/编码迭代。
    pending_idr: Arc<AtomicBool>,
    budget_paused: Arc<AtomicBool>,
    budget_generation: Arc<AtomicU64>,
    min_active_seq: Arc<AtomicU64>,
    /// 采集线程根据确认切屏和真实帧更新的实际显示器 ID。
    active_display_id: Arc<AtomicU16>,
    counters: Arc<SharedHostCounters>,
    /// 采集线程与 `HostMediaRunner` 共享的后端标签槽，运行期 DXGI 降级 GDI 后必须同步更新。
    capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    /// 不可恢复采集错误原因接收端，供宿主会话层立即向主控端发送 `SessionClosing`。
    fatal_exit_rx: HostFatalExitReceiver,
    encoder_recovery_rx: HostEncoderRecoveryReceiver,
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

    /// 启动并等待首个可独立解码随机访问 AU 后才返回，供热替换/恢复提交使用。
    pub fn spawn_validated(
        capturer: Box<dyn ScreenCapturer>,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_internal(move || Ok(capturer), encoder, config, recycle_pool, true)
    }

    /// 启动并等待首个可独立解码随机访问 AU 后才返回，供组合根发布新编码器世代。
    pub fn spawn_validated_with_capturer_builder<F>(
        capturer_builder: F,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError>
    where
        F: FnOnce() -> Result<Box<dyn ScreenCapturer>, AppError> + Send + 'static,
    {
        Self::spawn_internal(capturer_builder, encoder, config, recycle_pool, true)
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
        Self::spawn_internal(capturer_builder, encoder, config, recycle_pool, false)
    }

    /// 在专用 OS 线程内隔离采集、编码及 Windows 桌面状态，避免阻塞 UI 或异步运行时线程。
    /// 停止、IDR、预算暂停与实际采集显示器 ID 由调用方和线程共享，命令队列只负责唤醒。
    /// `wait_validated_output` 只决定是否等待首帧启动验证，不改变上述线程与原子状态的所有权边界。
    fn spawn_internal<F>(
        capturer_builder: F,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
        wait_validated_output: bool,
    ) -> Result<Self, AppError>
    where
        F: FnOnce() -> Result<Box<dyn ScreenCapturer>, AppError> + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = bounded::<HostPipelineCommand>(32);
        let (encoded_tx, encoded_rx) = bounded::<EncodedFrame>(config.encoded_queue_depth.max(1));
        let (cursor_tx, cursor_rx) = bounded::<CursorInfo>(config.cursor_queue_depth.max(1));
        let cursor_mailbox = Arc::new(CursorMailbox::new());
        let cursor_mailbox_for_thread = Arc::clone(&cursor_mailbox);
        let cursor_mode = Arc::new(CursorModeControl::new(config.cursor_capture_mode));
        let cursor_mode_for_thread = Arc::clone(&cursor_mode);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let pending_idr = Arc::new(AtomicBool::new(false));
        let budget_paused = Arc::new(AtomicBool::new(false));
        let budget_generation = Arc::new(AtomicU64::new(0));
        let min_active_seq = Arc::new(AtomicU64::new(0));
        let active_display_id = Arc::new(AtomicU16::new(config.initial_display_id));
        let active_display_id_for_thread = Arc::clone(&active_display_id);
        let counters = Arc::new(SharedHostCounters::new(config.initial_frame_seq));
        let capture_backend_label = Arc::new(Mutex::new(None));
        let capture_backend_label_for_thread = Arc::clone(&capture_backend_label);
        let (fatal_exit_tx, fatal_exit_rx) = watch::channel(None::<String>);
        let fatal_exit_for_thread = fatal_exit_tx.clone();
        let (encoder_recovery_tx, encoder_recovery_rx) = watch::channel(None::<HostEncoderFailure>);
        let encoder_recovery_for_thread = encoder_recovery_tx.clone();
        let (ready_tx, ready_rx) =
            std::sync::mpsc::sync_channel::<Result<Option<&'static str>, AppError>>(1);
        let stop_for_thread = Arc::clone(&stop_flag);
        let pending_idr_for_thread = Arc::clone(&pending_idr);
        let budget_paused_for_thread = Arc::clone(&budget_paused);
        let budget_generation_for_thread = Arc::clone(&budget_generation);
        let min_active_seq_for_thread = Arc::clone(&min_active_seq);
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
                        *capture_backend_label_for_thread
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = backend_label;
                        cap
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                let mut capturer = capturer;
                match capturer.set_cursor_capture_mode(config.cursor_capture_mode) {
                    Ok(actual) => {
                        cursor_mode_for_thread.initialize(actual, config.initial_frame_seq.max(1))
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                }
                let startup_gate = if wait_validated_output {
                    Some(StartupValidationGate {
                        ready_tx,
                        deadline: Instant::now() + Duration::from_millis(1500),
                        backend_label: capturer.backend_label(),
                    })
                } else {
                    let _ = ready_tx.send(Ok(capturer.backend_label()));
                    None
                };
                let ctx = HostLoopContext {
                    startup_gate,
                    capturer,
                    encoder,
                    config,
                    recycle_pool,
                    cmd_rx,
                    encoded_tx,
                    cursor_tx,
                    cursor_mailbox: cursor_mailbox_for_thread,
                    cursor_mode: cursor_mode_for_thread,
                    stop_flag: stop_for_thread,
                    pending_idr: pending_idr_for_thread,
                    budget_paused: budget_paused_for_thread,
                    budget_generation: budget_generation_for_thread,
                    min_active_seq: min_active_seq_for_thread,
                    active_display_id: active_display_id_for_thread,
                    counters: counters_for_thread,
                    // 仅 Windows 运行期 DXGI→GDI 降级需要回写共享标签；非 Windows 初始标签仍由启动分支写入。
                    #[cfg(windows)]
                    capture_backend_label: capture_backend_label_for_thread,
                    fatal_exit: fatal_exit_for_thread,
                    encoder_recovery: encoder_recovery_for_thread,
                    require_fresh_cursor_frame: false,
                    pending_display_switch: None,
                };
                run_host_loop(ctx);
            })
            .map_err(|err| AppError::Media(format!("启动被控端媒体线程失败：{err}")))?;

        match ready_rx.recv() {
            Ok(Ok(_)) => Ok(Self::from_parts(HostRunnerParts {
                cmd_tx,
                encoded_rx,
                cursor_rx,
                cursor_mailbox,
                cursor_mode,
                stop_flag,
                pending_idr,
                budget_paused,
                budget_generation,
                min_active_seq,
                active_display_id,
                counters,
                capture_backend_label,
                fatal_exit_rx,
                encoder_recovery_rx,
                join_handle,
            })),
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

    /// 将同一次启动产生的通道、原子标志和线程句柄组装为运行器，统一后续停止与 Drop 路径。
    /// 调用方必须保证各字段来自同一 `spawn_internal` 实例，避免控制标志或实际显示器 ID 跨实例错配。
    pub(crate) fn from_parts(parts: HostRunnerParts) -> Self {
        Self {
            runner_id: NEXT_HOST_RUNNER_ID.fetch_add(1, Ordering::Relaxed),
            cmd_tx: parts.cmd_tx,
            encoded_rx: parts.encoded_rx,
            cursor_rx: parts.cursor_rx,
            cursor_mailbox: parts.cursor_mailbox,
            cursor_mode: parts.cursor_mode,
            next_command_id: Arc::new(AtomicU64::new(1)),
            stop_flag: parts.stop_flag,
            pending_idr: parts.pending_idr,
            budget_paused: parts.budget_paused,
            budget_generation: parts.budget_generation,
            min_active_seq: parts.min_active_seq,
            active_display_id: parts.active_display_id,
            counters: parts.counters,
            capture_backend_label: parts.capture_backend_label,
            fatal_exit_rx: parts.fatal_exit_rx,
            encoder_recovery_rx: parts.encoder_recovery_rx,
            join_handle: Some(parts.join_handle),
        }
    }

    /// 返回采集线程当前实际生效的屏幕采集后端短标签（如 `"DXGI"` / `"GDI"`），
    /// 运行期透明降级重建 GDI 后仍能诚实反映新后端。
    pub fn capture_backend_label(&self) -> Option<&'static str> {
        *self
            .capture_backend_label
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 返回媒体线程因不可恢复采集错误退出时写入可读原因的通知接收端；
    /// 宿主会话层据此向主控端发送 `SessionClosing` 并回收传输，避免静默等待。
    pub fn fatal_exit_receiver(&self) -> HostFatalExitReceiver {
        self.fatal_exit_rx.clone()
    }

    /// 返回运行期持续编码失败时的可恢复通知接收端；组合根应据此更换候选并保留会话。
    pub fn encoder_recovery_receiver(&self) -> HostEncoderRecoveryReceiver {
        self.encoder_recovery_rx.clone()
    }

    /// 返回零阻塞读取编码帧的 `crossbeam-channel` 接收端。
    pub fn encoded_receiver(&self) -> &Receiver<EncodedFrame> {
        &self.encoded_rx
    }

    /// 返回去重后的光标增量事件接收端。
    pub fn cursor_receiver(&self) -> &Receiver<CursorInfo> {
        &self.cursor_rx
    }

    /// 克隆无损最新状态邮箱；新宿主泵应优先使用它替代有界兼容通道。
    pub fn cursor_mailbox(&self) -> Arc<CursorMailbox> {
        Arc::clone(&self.cursor_mailbox)
    }

    /// 返回采集线程最近确认的真实光标采集形态，而非仅记录控制面请求值。
    pub fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_mode.mode()
    }

    /// 返回同步无损边界 FIFO；视频桥收到帧后可立即按帧序号排空，不依赖异步 watcher。
    pub fn cursor_boundary_feed(&self) -> CursorBoundaryFeed {
        self.cursor_mode.boundary_feed()
    }

    /// 订阅真实编码投递确认的光标表示边界；初始值为 revision 0、帧序号 1。
    pub fn cursor_capture_boundary_rx(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.cursor_mode.boundary_receiver()
    }

    /// 兼容 Worker 3 过渡期的 watch 接收器别名；新代码应优先使用无损 `cursor_boundary_feed`。
    pub fn cursor_boundary_receiver(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.cursor_capture_boundary_rx()
    }

    /// 返回采集线程已经应用的平台配置 `(revision, mode)`，不等待首个迁移帧编码。
    /// 它与 `CursorBoundaryFeed::latest` 表示的“已呈现边界”故意保持分离。
    pub fn applied_cursor_capture_state(&self) -> (u64, CursorCaptureMode) {
        self.cursor_mode.applied_state()
    }

    /// 兼容旧宿主迁移的预编码暂存序号；新呈现逻辑必须使用 `cursor_boundary_feed` 的真实投递边界。
    pub fn cursor_capture_mode_effective_frame_seq(&self) -> u64 {
        self.cursor_mode.effective_frame_seq()
    }

    /// 返回模式确认修订号，重连或运行器替换时可据此丢弃旧确认。
    pub fn cursor_capture_mode_revision(&self) -> u64 {
        self.cursor_mode.revision()
    }

    /// 在采集线程内热切换光标形态，整个下发与确认过程最长等待 2000ms。
    /// 每个命令拥有独立 ID 和有界回复通道，慢命令的迟到完成不会污染后续调用。
    /// macOS SCK 原生确认超时会返回独立的不确定态 `InvalidState`；后台恢复确认前不得视为已应用。
    pub fn set_cursor_capture_mode(
        &self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        self.cursor_command_handle().set_cursor_capture_mode(mode)
    }

    /// 返回可克隆的光标命令句柄；宿主可在短锁内复制后释放所有运行器/映射锁再执行阻塞确认。
    pub fn cursor_command_handle(&self) -> HostCursorCommandHandle {
        HostCursorCommandHandle {
            runner_id: self.runner_id,
            cmd_tx: self.cmd_tx.clone(),
            next_command_id: Arc::clone(&self.next_command_id),
            cursor_mode: Arc::clone(&self.cursor_mode),
        }
    }

    /// 非阻塞请求下一帧立即输出带内联参数集的 IDR 关键帧。
    ///
    /// 根因约束：不依赖可能已满的 `cmd_tx` 送达指令，先以 `AtomicBool` 合并置位待发 IDR，
    /// 再由采集/编码循环每轮 `swap(false, AcqRel)` 消费并强制关键帧；命令通道仅作唤醒提示。
    pub fn request_idr(&self) {
        self.pending_idr.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(HostPipelineCommand::RequestIdr);
    }

    /// 以短锁串行化暂停或恢复预算内采集编码；每个暂停边界推进代次并抬高旧帧序号水位。
    ///
    /// 约束：转换与 commit_if_generation 共用同一分片锁，恢复 IDR 在边界内请求，队列满也不阻塞。
    pub fn set_budget_paused(&self, paused: bool) {
        let gate = self.budget_gate();
        gate.set_paused(paused, || self.next_frame_seq(), || self.request_idr());
    }

    /// 返回当前是否因连接预算不足而暂停采集编码，供空闲聚合忽略无保活输出的 paused 副屏。
    pub fn is_budget_paused(&self) -> bool {
        self.budget_paused.load(Ordering::Acquire)
    }

    /// 克隆共享暂停标志，供副屏 bridge 在 WebRTC/Iroh 分流前丢弃残留帧。
    /// 使用同一个原子避免桥接线程与采集线程对暂停状态出现两份真值。
    pub fn budget_paused_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.budget_paused)
    }

    /// 克隆完整预算门控，供副屏 bridge 按代次、序号水位和恢复 IDR 隔离残留帧。
    pub fn budget_gate(&self) -> HostBudgetGate {
        HostBudgetGate {
            paused: Arc::clone(&self.budget_paused),
            generation: Arc::clone(&self.budget_generation),
            min_active_seq: Arc::clone(&self.min_active_seq),
        }
    }

    /// 非阻塞热重配编码器码率、帧率或分辨率。
    pub fn reconfigure(&self, cfg: EncoderConfig) -> Result<(), AppError> {
        self.cmd_tx
            .try_send(HostPipelineCommand::Reconfigure(cfg))
            .map_err(|err| AppError::Media(format!("下发编码器重配指令失败：{err}")))
    }

    /// 返回从 1 开始分配的全局单调 runner ID；该值不依赖对象地址，移动后保持不变。
    pub fn runner_id(&self) -> u64 {
        self.runner_id
    }

    /// 兼容旧调用方的 ID别名，语义与 `runner_id` 完全一致。
    pub fn instance_id(&self) -> u64 {
        self.runner_id()
    }

    /// 返回采集线程最近真实帧确认的显示器 ID；切屏候选和 `select_display` 成功都不会提前发布。
    ///
    /// 使用 `Acquire` 与真实 `CaptureOutcome::Frame` 的 `Release` 配对，供 ABR 白名单读取实际拓扑。
    pub fn active_display_id(&self) -> u16 {
        self.active_display_id.load(Ordering::Acquire)
    }

    /// 非阻塞切换目标采集显示器，并自动触发下一帧 IDR 同步。
    pub fn switch_display(&self, display_id: u16) -> Result<(), AppError> {
        self.cmd_tx
            .try_send(HostPipelineCommand::SwitchDisplay(display_id))
            .map_err(|err| AppError::Media(format!("下发切屏指令失败：{err}")))
    }

    /// 等待首个真实采集帧确认切屏、复位旧光标状态，并返回该帧的实际显示器 ID（最长 2000ms）。
    /// 保留旧 `switch_display` 给迁移期调用方，新调用方不应再依赖共享确认原子。
    pub fn switch_display_confirmed(&self, display_id: u16) -> Result<u16, AppError> {
        self.switch_display_confirmed_with_timeout(display_id, DISPLAY_SWITCH_CONFIRM_TIMEOUT)
    }

    /// 在调用方指定期限内确认切屏；超时或提前返回会取消媒体侧等待并回滚到上次确认显示器。
    /// 该可配置入口也供确定性回归测试使用，成功回复前媒体侧已经提交真实帧 ID。
    pub fn switch_display_confirmed_with_timeout(
        &self,
        display_id: u16,
        timeout: Duration,
    ) -> Result<u16, AppError> {
        let command_id = self.next_command_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = bounded(1);
        let deadline = Instant::now() + timeout;
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut cancellation = DisplaySwitchCancellationGuard::new(Arc::clone(&cancelled));
        self.cmd_tx
            .send_timeout(
                HostPipelineCommand::SwitchDisplayConfirmed {
                    command_id,
                    display_id,
                    reply: reply_tx,
                    deadline,
                    cancelled,
                },
                deadline.saturating_duration_since(Instant::now()),
            )
            .map_err(|err| AppError::Media(format!("下发确认切屏指令失败：{err}")))?;
        let result = wait_for_command_reply(reply_rx, command_id, deadline, "切换采集显示器");
        if result.is_ok() {
            cancellation.disarm();
        }
        result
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

    /// 返回当前采集是否连续处于 `AccessLost` 延迟恢复等待（如锁屏/安全桌面/显示器休眠），
    /// 供被控端 ABR 循环在过渡态暂停码率采样。
    pub fn is_in_deferred_recovery(&self) -> bool {
        self.counters
            .consecutive_access_lost_polls
            .load(Ordering::Acquire)
            > 0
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

pub(crate) struct StartupValidationGate {
    pub(crate) ready_tx: std::sync::mpsc::SyncSender<Result<Option<&'static str>, AppError>>,
    pub(crate) deadline: Instant,
    pub(crate) backend_label: Option<&'static str>,
}

pub(crate) struct HostLoopContext {
    pub(crate) startup_gate: Option<StartupValidationGate>,
    pub(crate) capturer: Box<dyn ScreenCapturer>,
    pub(crate) encoder: Box<dyn VideoEncoder>,
    pub(crate) config: HostMediaConfig,
    pub(crate) recycle_pool: Option<FrameBufferPool>,
    pub(crate) cmd_rx: Receiver<HostPipelineCommand>,
    pub(crate) encoded_tx: Sender<EncodedFrame>,
    pub(crate) cursor_tx: Sender<CursorInfo>,
    pub(crate) cursor_mailbox: Arc<CursorMailbox>,
    pub(crate) cursor_mode: Arc<CursorModeControl>,
    pub(crate) stop_flag: Arc<AtomicBool>,
    pub(crate) pending_idr: Arc<AtomicBool>,
    pub(crate) budget_paused: Arc<AtomicBool>,
    pub(crate) budget_generation: Arc<AtomicU64>,
    pub(crate) min_active_seq: Arc<AtomicU64>,
    pub(crate) active_display_id: Arc<AtomicU16>,
    pub(crate) counters: Arc<SharedHostCounters>,
    /// 运行期 DXGI→GDI 降级时需同步更新共享后端标签，因此只在 Windows 主循环中持有。
    #[cfg(windows)]
    pub(crate) capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    pub(crate) fatal_exit: watch::Sender<Option<String>>,
    pub(crate) encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
    /// DXGI→GDI 回落等后端迁移必须等待新 epoch 的真实采集帧，禁止合成或旧静帧补位。
    pub(crate) require_fresh_cursor_frame: bool,
    pub(crate) pending_display_switch: Option<PendingDisplaySwitch>,
}

/// 在调用方放弃确认等待时置位共享取消标志，防止晚到帧把未确认显示器提交给路由层。
struct DisplaySwitchCancellationGuard {
    cancelled: Arc<AtomicBool>,
    armed: bool,
}

impl DisplaySwitchCancellationGuard {
    /// 创建默认武装的取消守卫；成功确认后必须显式解除。
    fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            cancelled,
            armed: true,
        }
    }

    /// 确认成功后解除守卫，避免回复接收器正常析构触发回滚。
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DisplaySwitchCancellationGuard {
    /// 超时、错误或 panic 离开时保留终态取消信号，供媒体线程回滚。
    fn drop(&mut self) {
        if self.armed {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

/// 在单个命令的绝对截止时间内接收并核对回复 ID，超时或通道关闭均转化为明确的应用错误。
fn wait_for_command_reply<T>(
    reply_rx: Receiver<(u64, Result<T, AppError>)>,
    command_id: u64,
    deadline: Instant,
    operation: &str,
) -> Result<T, AppError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(AppError::Timeout(format!(
            "等待{operation}确认超时（2000ms）"
        )));
    }
    match reply_rx.recv_timeout(remaining) {
        Ok((reply_id, result)) if reply_id == command_id => result,
        Ok((reply_id, _)) => Err(AppError::Internal(format!(
            "{operation}回复命令 ID 不匹配：期待 {command_id}，实际 {reply_id}"
        ))),
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => Err(AppError::Timeout(format!(
            "等待{operation}确认超时（2000ms）"
        ))),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(AppError::Cancelled(
            format!("媒体线程已停止，无法确认{operation}"),
        )),
    }
}

/// 判定 Windows 采集错误是否属于可透明降级为 GDI 的确定性 DXGI/D3D11 失败；
/// 瞬态锁屏/安全桌面访问错误与不存在显示器绝不放行降级，避免掩盖权限与配置根因。
#[cfg(windows)]
pub(crate) fn is_degradable_dxgi_capture_failure(err: &AppError) -> bool {
    let lower = err.to_string().to_ascii_lowercase();
    let is_dxgi_failure = crate::capture::is_dxgi_capture_unsupported_error(err)
        || lower.contains("dxgi")
        || lower.contains("d3d11")
        || lower.contains("duplicateoutput");
    is_dxgi_failure && crate::capture::should_fallback_windows_dxgi_to_gdi(err)
}

/// 检查 `select_display` 成功后的目标是否仍存在于采集器拓扑中。
/// 空列表无法反证目标，按既有语义放行；查询失败则返回错误，由调用方 fail-closed 保留旧 ID。
pub(crate) fn capturer_display_confirmed(
    capturer: &dyn ScreenCapturer,
    display_id: u16,
) -> Result<bool, AppError> {
    let displays = capturer.displays()?;
    Ok(displays.is_empty() || displays.iter().any(|display| display.id == display_id))
}

struct HostLoopState {
    startup_gate: Option<StartupValidationGate>,
    startup_failures: u32,
    capturer: Box<dyn ScreenCapturer>,
    encoder: Box<dyn VideoEncoder>,
    recycle_pool: Option<FrameBufferPool>,
    encoded_tx: Sender<EncodedFrame>,
    counters: Arc<SharedHostCounters>,
    /// 仅 Windows 运行期 GDI 降级需要写入共享后端标签，避免非 Windows 死字段。
    #[cfg(windows)]
    capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    active_display_id: u16,
    shared_active_display_id: Arc<AtomicU16>,
    pending_display_switch: Option<PendingDisplaySwitch>,
    budget_gate: HostBudgetGate,
    frame_seq: u64,
    encoded_scratch: Vec<u8>,
    cursor_tracker: CursorStateTracker,
    cursor_mailbox: Arc<CursorMailbox>,
    cursor_mode: Arc<CursorModeControl>,
    cursor_capture_epoch: u64,
    awaiting_cursor_epoch_frame: bool,
    frame_interval: Duration,
    captured_dimensions: Option<(u32, u32)>,
    last_pipeline_shape: Option<EncoderPipelineShape>,
    still_frame: Option<CapturedFrame>,
    still_frame_cursor_epoch: u64,
    still_pacing: StillPacingTracker,
    pending_idr_reencode: bool,
    idr_reencode_non_keyframe_attempts: u8,
    encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
    encoder_failure_tracker: EncoderFailureTracker,
    output_starved_since: Option<Instant>,
    accepted_without_output: u32,
}

impl HostLoopState {
    /// 统一武装下一帧关键帧编码：请求编码器输出 IDR 并置位静帧缓存回补标志，
    /// 供启动首帧、控制指令、尺寸变化与采集恢复复用，避免各分支遗漏重置重试计数。
    fn arm_idr_reencode(&mut self) {
        self.encoder.request_keyframe();
        self.pending_idr_reencode = true;
        self.idr_reencode_non_keyframe_attempts = 0;
    }

    /// 回收旧静帧并复位细化/保活节拍；epoch 游标随缓存一并失效，防止跨迁移重用。
    fn clear_still_frame(&mut self) {
        if let Some(prev) = self.still_frame.take()
            && let Some(pool) = &self.recycle_pool
        {
            pool.recycle(prev.data);
        }
        self.still_frame_cursor_epoch = 0;
        self.still_pacing.on_reset();
        self.counters.in_keepalive.store(false, Ordering::Release);
    }

    /// 切换到新 epoch 后清空旧采样并禁止一切静帧合成，直到捕获线程取得真实新帧。
    fn begin_cursor_epoch(&mut self, cursor_capture_epoch: u64) {
        self.cursor_capture_epoch = cursor_capture_epoch;
        self.awaiting_cursor_epoch_frame = true;
        self.clear_still_frame();
        self.arm_idr_reencode();
    }

    /// 复位切屏涉及的旧尺寸、静帧、光标与 IDR 状态，供确认、完成和回滚共同复用。
    fn reset_display_switch_state(&mut self) {
        self.captured_dimensions = None;
        self.counters.clear_captured_dimensions();
        self.clear_still_frame();
        self.cursor_tracker.reset();
        self.cursor_mailbox.reset();
        self.arm_idr_reencode();
    }

    /// 在采集器确认目标拓扑后复位旧显示器状态，并返回此次确认的实际 ID。
    /// 共享 ID 仍仅由真实捕获帧发布，保留旧 `active_display_id` 的强确认语义。
    fn confirm_display_switch(&mut self, display_id: u16) -> Result<u16, AppError> {
        self.capturer.select_display(display_id)?;
        if !capturer_display_confirmed(self.capturer.as_ref(), display_id)? {
            return Err(AppError::InvalidState(format!(
                "采集器未确认显示器 #{display_id}，保留原实际采集 ID"
            )));
        }
        self.active_display_id = display_id;
        self.reset_display_switch_state();
        Ok(self.active_display_id)
    }

    /// 受确认切屏只负责选择并复位旧状态；拓扑枚举可能滞后，实际 ID 必须由首个真实帧确认。
    /// 返回的请求 ID 仅表示 `select_display` 已接受，不会更新局部或共享的实际显示器 ID。
    fn prepare_confirmed_display_switch(&mut self, display_id: u16) -> Result<u16, AppError> {
        self.capturer.select_display(display_id)?;
        self.reset_display_switch_state();
        Ok(display_id)
    }

    /// 放弃未确认切换并恢复上次真实确认的显示器；回复失败本身也会触发同一回滚。
    fn rollback_display_switch(&mut self, pending: PendingDisplaySwitch, notify_caller: bool) {
        let previous_display_id = pending.previous_display_id;
        if let Err(err) = self.capturer.select_display(previous_display_id) {
            warn!(
                display_id = previous_display_id,
                error = %err,
                "确认切屏回滚时恢复旧采集显示器失败"
            );
        }
        self.active_display_id = previous_display_id;
        self.shared_active_display_id
            .store(previous_display_id, Ordering::Release);
        self.reset_display_switch_state();
        if notify_caller {
            let _ = pending.reply.try_send((
                pending.command_id,
                Err(AppError::Timeout(format!(
                    "确认切屏超时，已恢复显示器 #{previous_display_id}"
                ))),
            ));
        }
    }

    /// 每轮迭代检查终态取消或期限，过期时立即恢复旧显示器并跳过本轮采集。
    fn rollback_expired_display_switch(&mut self) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return false;
        };
        if !is_pending_display_switch_expired(&pending) {
            self.pending_display_switch = Some(pending);
            return false;
        }
        self.rollback_display_switch(pending, true);
        true
    }

    /// 在提交真实帧前再次检查期限；回复成功才允许编码，失败则回滚并跳过该晚到帧。
    fn complete_confirmed_display_switch(&mut self, actual_display_id: u16) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return true;
        };
        if is_pending_display_switch_expired(&pending) {
            self.rollback_display_switch(pending, true);
            return false;
        }
        self.active_display_id = actual_display_id;
        self.shared_active_display_id
            .store(actual_display_id, Ordering::Release);
        self.reset_display_switch_state();
        if pending
            .reply
            .try_send((pending.command_id, Ok(actual_display_id)))
            .is_err()
        {
            self.rollback_display_switch(pending, false);
            return false;
        }
        true
    }

    /// 编码前记录代次，再由 commit_if_generation 原子完成检查、序号预留和 try_send。
    /// 旧 epoch 采样在编码入口直接丢弃；payload 在短锁外准备，跨暂停边界重新武装 IDR。
    fn encode_and_dispatch(
        &mut self,
        frame: &CapturedFrame,
        is_keepalive: bool,
        cursor_capture_epoch: u64,
    ) -> bool {
        if cursor_capture_epoch != self.cursor_capture_epoch || self.budget_gate.is_paused() {
            return false;
        }
        let encode_budget_gen = self.budget_gate.generation();
        let encode_result = self.encoder.encode(frame, &mut self.encoded_scratch);
        if encode_result.is_ok()
            && (self.budget_gate.is_paused() || self.budget_gate.generation() != encode_budget_gen)
        {
            self.encoded_scratch.clear();
            self.arm_idr_reencode();
            return false;
        }
        match encode_result {
            Ok(meta) if !self.encoded_scratch.is_empty() => {
                if self.startup_gate.is_some() {
                    if !crate::codec::annex_b::is_complete_random_access_unit(
                        self.encoder.kind(),
                        &self.encoded_scratch,
                    ) {
                        self.startup_failures = self.startup_failures.saturating_add(1);
                        if self.startup_failures >= 3 {
                            if let Some(gate) = self.startup_gate.take() {
                                let _ = gate.ready_tx.send(Err(AppError::Media(
                                    "新编码器首个访问单元缺少完整参数集或 IDR，未通过独立解码验证"
                                        .to_owned(),
                                )));
                            }
                            return true;
                        }
                        self.arm_idr_reencode();
                        return false;
                    }
                    if let Some(gate) = self.startup_gate.take() {
                        let _ = gate.ready_tx.send(Ok(gate.backend_label));
                    }
                }
                self.encoder_failure_tracker.on_encode_success();
                self.output_starved_since = None;
                self.accepted_without_output = 0;
                let mut frame_seq = self.frame_seq;
                let mut pending_idr_reencode = self.pending_idr_reencode;
                let mut non_kf_attempts = self.idr_reencode_non_keyframe_attempts;
                let encoded_tx = self.encoded_tx.clone();
                let counters = Arc::clone(&self.counters);
                let input = PacketDispatchInput {
                    codec: self.encoder.kind(),
                    display_id: frame.display_id,
                    capture_timestamp_us: frame.capture_timestamp_us,
                    meta,
                    is_keepalive,
                    payload: self.encoded_scratch.clone(),
                    cursor_capture_epoch,
                    cursor_mode: Some(self.cursor_mode.as_ref()),
                    encoded_tx: &encoded_tx,
                    counters: &counters,
                };
                let budget_gate = self.budget_gate.clone();
                let outcome = budget_gate.commit_if_generation(encode_budget_gen, || {
                    dispatch_encoded_packet(
                        &mut frame_seq,
                        &mut pending_idr_reencode,
                        &mut non_kf_attempts,
                        input,
                    )
                });
                self.frame_seq = frame_seq;
                self.pending_idr_reencode = pending_idr_reencode;
                self.idr_reencode_non_keyframe_attempts = non_kf_attempts;
                let Some(outcome) = outcome else {
                    self.encoded_scratch.clear();
                    self.arm_idr_reencode();
                    return false;
                };
                match outcome {
                    PacketDispatchOutcome::Sent => false,
                    PacketDispatchOutcome::StaleEpochNeedsIdr
                    | PacketDispatchOutcome::ChannelFullNeedsIdr => {
                        self.encoder.request_keyframe();
                        false
                    }
                    PacketDispatchOutcome::Disconnected => {
                        debug!("被控端编码输出通道已关闭，主动结束媒体线程");
                        true
                    }
                }
            }
            Ok(_) => {
                // MF 异步输出超时可能持续返回 Ok 空包；以接受输入后的有界耗时识别静默饥饿。
                self.accepted_without_output = self.accepted_without_output.saturating_add(1);
                let started = *self.output_starved_since.get_or_insert_with(Instant::now);
                if self.accepted_without_output >= 3
                    && started.elapsed() >= Duration::from_millis(1500)
                {
                    let codec = self.encoder.kind();
                    if let Some(failure) = self
                        .encoder_failure_tracker
                        .on_encode_failure(codec, Instant::now())
                    {
                        warn!(
                            ?codec,
                            accepted = self.accepted_without_output,
                            "被控端编码器持续接受输入但无可用输出，上报恢复事件"
                        );
                        let _ = self.encoder_recovery.send_replace(Some(failure));
                    }
                    self.accepted_without_output = 0;
                    self.output_starved_since = Some(Instant::now());
                }
                false
            }
            Err(err) => {
                warn!("被控端单帧编码失败：{err}");
                if self.startup_gate.is_some() {
                    self.startup_failures = self.startup_failures.saturating_add(1);
                    if self.startup_failures >= 3 {
                        if let Some(gate) = self.startup_gate.take() {
                            let _ = gate.ready_tx.send(Err(AppError::Media(format!(
                                "新编码器在产生首个可解码访问单元前连续失败：{err}"
                            ))));
                        }
                        return true;
                    }
                }
                let codec = self.encoder.kind();
                if let Some(failure) = self
                    .encoder_failure_tracker
                    .on_encode_failure(codec, Instant::now())
                {
                    warn!(
                        ?codec,
                        failures = failure.consecutive_failures,
                        kind = failure.kind.as_str(),
                        "被控端编码器持续失败，上报可恢复事件交由组合根切换编码候选"
                    );
                    let _ = self.encoder_recovery.send_replace(Some(failure));
                }
                self.encoder.request_keyframe();
                self.pending_idr_reencode = true;
                self.idr_reencode_non_keyframe_attempts = 0;
                false
            }
        }
    }

    /// 静止轮询在等待新 epoch 真实帧时完全空转，禁止初始快照、缓存补编和保活旁路该门禁。
    fn handle_unchanged_tick(&mut self) -> bool {
        if self.awaiting_cursor_epoch_frame {
            return false;
        }
        if self.still_frame.is_some() && self.still_frame_cursor_epoch != self.cursor_capture_epoch
        {
            let epoch = self.cursor_capture_epoch;
            self.begin_cursor_epoch(epoch);
            return false;
        }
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
                let disc = self.encode_and_dispatch(&snapshot, false, self.cursor_capture_epoch);
                self.still_pacing
                    .complete_idr_dispatch(true, Instant::now());
                if !disc {
                    self.still_frame_cursor_epoch = self.cursor_capture_epoch;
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

    /// 只重编与当前 epoch 相同的真实静帧；发现旧缓存时回收并重新等待新采集帧。
    fn reencode_cached_frame(&mut self, force_idr: bool, is_keepalive: bool) -> bool {
        let Some(mut cached) = self.still_frame.take() else {
            return false;
        };
        let cached_epoch = self.still_frame_cursor_epoch;
        if cached_epoch != self.cursor_capture_epoch {
            if let Some(pool) = &self.recycle_pool {
                pool.recycle(cached.data);
            }
            self.still_frame_cursor_epoch = 0;
            self.awaiting_cursor_epoch_frame = true;
            self.arm_idr_reencode();
            return false;
        }
        cached.capture_timestamp_us = self.still_pacing.fresh_reencode_timestamp_us();
        if force_idr {
            self.encoder.request_keyframe();
        }
        let disc = self.encode_and_dispatch(&cached, is_keepalive, cached_epoch);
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
            self.still_frame_cursor_epoch = cached_epoch;
            self.still_frame = Some(cached);
        } else if let Some(pool) = &self.recycle_pool {
            pool.recycle(cached.data);
            self.still_frame_cursor_epoch = 0;
        }
        disc
    }

    /// 采集运行期遇到不可恢复的 DXGI/D3D11 失败时，在 Windows 上透明重建 GDI 采集器并保留当前编码线程；
    /// 非 DXGI 致命错误、已降级 GDI 后再次失败或 GDI 重建失败返回 `false` 交由循环终止并报清晰错误。
    #[cfg(windows)]
    fn recover_capture_failure_to_gdi(&mut self, err: &AppError) -> bool {
        if self.capturer.backend_label() == Some("GDI") {
            return false;
        }
        if !is_degradable_dxgi_capture_failure(err) {
            return false;
        }
        let pool = self.recycle_pool.clone().unwrap_or_else(|| {
            FrameBufferPool::new(4, crate::frame_pool::DEFAULT_FRAME_POOL_MAX_BYTES)
        });
        match crate::capture::win_gdi::WinGdiScreenCapturer::new(Some(self.active_display_id), pool)
        {
            Ok(capturer) => {
                self.capturer = Box::new(capturer);
                *self
                    .capture_backend_label
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some("GDI");
                self.captured_dimensions = None;
                self.counters.clear_captured_dimensions();
                self.cursor_tracker.reset();
                self.cursor_mailbox.reset();
                let epoch = self.cursor_mode.commit_forced_transition(
                    CursorCaptureMode::Excluded,
                    self.counters.next_frame_seq.load(Ordering::Acquire).max(1),
                );
                self.begin_cursor_epoch(epoch);
                warn!(
                    display_id = self.active_display_id,
                    error = %err,
                    "被控端 DXGI 采集发生不可恢复错误，运行期已透明重建为 Windows GDI 采集器"
                );
                true
            }
            Err(gdi_err) => {
                warn!(error = %gdi_err, "运行期重建 Windows GDI 采集器失败");
                false
            }
        }
    }

    #[cfg(not(windows))]
    fn recover_capture_failure_to_gdi(&mut self, _err: &AppError) -> bool {
        false
    }

    /// 排空控制命令；切屏成功只更新局部采集意图，共享实际 ID 留待真实采集帧确认。
    /// 色彩/位深变化保留兼容的真实 BGRA 静帧，只有捕获尺寸变化才回收原像素缓存。
    fn drain_commands(&mut self, cmd_rx: &Receiver<HostPipelineCommand>) -> bool {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HostPipelineCommand::RequestIdr => {
                    self.arm_idr_reencode();
                }
                HostPipelineCommand::Reconfigure(mut cfg) => {
                    pin_reconfigure_to_captured_dimensions(&mut cfg, self.captured_dimensions);
                    self.frame_interval = target_frame_interval(cfg.target_fps);
                    let previous_shape = self.last_pipeline_shape;
                    let next_shape = EncoderPipelineShape::from_config(&cfg);
                    let dimensions_changed = previous_shape.is_some_and(|prev| {
                        prev.width != next_shape.width || prev.height != next_shape.height
                    });
                    let color_format_changed = previous_shape.is_some_and(|prev| {
                        prev.chroma != next_shape.chroma
                            || prev.color_depth != next_shape.color_depth
                    });
                    self.last_pipeline_shape = Some(next_shape);
                    if let Err(err) = self.encoder.reconfigure(&cfg) {
                        warn!("热重配编码器失败：{err}");
                        let codec = self.encoder.kind();
                        if let Some(failure) = self
                            .encoder_failure_tracker
                            .on_reconfigure_failure(codec, Instant::now())
                        {
                            warn!(
                                ?codec,
                                kind = failure.kind.as_str(),
                                "编码器热重配失败，上报可恢复事件供组合根重建/降级候选"
                            );
                            let _ = self.encoder_recovery.send_replace(Some(failure));
                        }
                    }
                    if dimensions_changed {
                        self.clear_still_frame();
                        self.arm_idr_reencode();
                    } else if color_format_changed {
                        self.still_pacing.on_reset();
                        self.counters.in_keepalive.store(false, Ordering::Release);
                        self.arm_idr_reencode();
                    }
                }
                HostPipelineCommand::SetCursorCaptureMode {
                    command_id,
                    mode,
                    reply,
                } => {
                    let next_frame_seq =
                        self.counters.next_frame_seq.load(Ordering::Acquire).max(1);
                    let result = {
                        let Self {
                            capturer,
                            cursor_tracker,
                            cursor_mailbox,
                            cursor_mode,
                            ..
                        } = self;
                        apply_cursor_capture_mode(
                            capturer.as_mut(),
                            cursor_tracker,
                            cursor_mailbox,
                            cursor_mode,
                            mode,
                            next_frame_seq,
                        )
                    };
                    let response = match result {
                        Ok((previous, actual, epoch)) => {
                            if previous != actual || mode != actual {
                                self.begin_cursor_epoch(epoch);
                            }
                            Ok(actual)
                        }
                        Err(err) => {
                            warn!("热切换光标采集形态失败：{err}");
                            Err(err)
                        }
                    };
                    let _ = reply.try_send((command_id, response));
                }
                HostPipelineCommand::SwitchDisplay(display_id) => {
                    cancel_pending_display_switch(&mut self.pending_display_switch);
                    if let Err(err) = self.confirm_display_switch(display_id) {
                        warn!("切换采集显示器 #{display_id} 失败：{err}");
                    }
                }
                HostPipelineCommand::SwitchDisplayConfirmed {
                    command_id,
                    display_id,
                    reply,
                    deadline,
                    cancelled,
                } => {
                    let previous_display_id = self.active_display_id;
                    let result = self.prepare_confirmed_display_switch(display_id);
                    let pending = PendingDisplaySwitch {
                        command_id,
                        reply,
                        previous_display_id,
                        deadline,
                        cancelled,
                    };
                    register_pending_display_switch(
                        &mut self.pending_display_switch,
                        pending,
                        result,
                    );
                }
                HostPipelineCommand::Stop => return true,
            }
        }
        false
    }
}

/// 运行通用采集编码主循环；预算暂停时仍排空命令但跳过采集、静帧补编与保活，恢复后强制 IDR。
/// 暂停保留最后一张真实桌面静帧；只有实际切屏、访问丢失或捕获尺寸变化才清缓存，色彩变化仍重编原像素。
pub(crate) fn run_host_loop(ctx: HostLoopContext) {
    let mut state = HostLoopState {
        startup_gate: ctx.startup_gate,
        startup_failures: 0,
        capturer: ctx.capturer,
        encoder: ctx.encoder,
        recycle_pool: ctx.recycle_pool,
        encoded_tx: ctx.encoded_tx,
        counters: ctx.counters,
        #[cfg(windows)]
        capture_backend_label: ctx.capture_backend_label,
        active_display_id: ctx.config.initial_display_id,
        shared_active_display_id: ctx.active_display_id,
        pending_display_switch: ctx.pending_display_switch,
        budget_gate: HostBudgetGate {
            paused: Arc::clone(&ctx.budget_paused),
            generation: Arc::clone(&ctx.budget_generation),
            min_active_seq: Arc::clone(&ctx.min_active_seq),
        },
        frame_seq: ctx.config.initial_frame_seq.max(1),
        encoded_scratch: Vec::with_capacity(256 * 1024),
        cursor_tracker: CursorStateTracker::new(),
        cursor_mailbox: Arc::clone(&ctx.cursor_mailbox),
        cursor_mode: Arc::clone(&ctx.cursor_mode),
        cursor_capture_epoch: ctx.cursor_mode.revision(),
        awaiting_cursor_epoch_frame: ctx.require_fresh_cursor_frame,
        frame_interval: target_frame_interval(ctx.config.target_fps),
        captured_dimensions: None,
        last_pipeline_shape: None,
        still_frame: None,
        still_frame_cursor_epoch: 0,
        still_pacing: StillPacingTracker::new(ctx.config.keepalive_interval, Instant::now()),
        pending_idr_reencode: false,
        idr_reencode_non_keyframe_attempts: 0,
        encoder_recovery: ctx.encoder_recovery,
        encoder_failure_tracker: EncoderFailureTracker::new(),
        output_starved_since: None,
        accepted_without_output: 0,
    };
    // 新会话首帧必须为 IDR，即使外部启动补发请求在调度前丢失或首帧恰逢静止。
    state.arm_idr_reencode();
    let mut was_budget_paused = false;

    while !ctx.stop_flag.load(Ordering::Acquire) {
        if state.rollback_expired_display_switch() {
            continue;
        }
        if let Some(gate) = &state.startup_gate
            && Instant::now() >= gate.deadline
        {
            if let Some(gate) = state.startup_gate.take() {
                let _ = gate.ready_tx.send(Err(AppError::Media(
                    "新编码器在有限启动预算内未产生可独立解码的首个访问单元".to_owned(),
                )));
            }
            break;
        }
        if state.drain_commands(&ctx.cmd_rx) {
            break;
        }
        if ctx.pending_idr.swap(false, Ordering::AcqRel) {
            state.arm_idr_reencode();
        }
        if ctx.budget_paused.load(Ordering::Acquire) {
            if !was_budget_paused {
                state.arm_idr_reencode();
            }
            was_budget_paused = true;
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        if was_budget_paused {
            state.arm_idr_reencode();
        }
        was_budget_paused = false;
        let tick_start = Instant::now();
        let capture_result = state.capturer.capture_next(ctx.config.capture_timeout_ms);
        if state.rollback_expired_display_switch() {
            if let Ok(CaptureOutcome::Frame(frame)) = capture_result
                && let Some(pool) = &state.recycle_pool
            {
                pool.recycle(frame.data);
            }
            continue;
        }
        match capture_result {
            Ok(CaptureOutcome::Unchanged) => {
                state
                    .counters
                    .unchanged_polls
                    .fetch_add(1, Ordering::Relaxed);
                state.counters.record_capture_healthy();
                if let Some(cursor) = state.capturer.take_pending_cursor() {
                    let (width, height) = state.captured_dimensions.unwrap_or_else(|| {
                        state
                            .last_pipeline_shape
                            .map_or((1, 1), |shape| (shape.width, shape.height))
                    });
                    dispatch_cursor_observation(
                        &state.cursor_mailbox,
                        &mut state.cursor_tracker,
                        &ctx.cursor_tx,
                        cursor,
                        width,
                        height,
                        state.cursor_mode.mode(),
                    );
                }
                if state.handle_unchanged_tick() {
                    break;
                }
            }
            Ok(CaptureOutcome::AccessLost) => {
                state.counters.record_capture_access_lost();
                state.captured_dimensions = None;
                state.counters.clear_captured_dimensions();
                state.clear_still_frame();
                state.cursor_mailbox.reset();
                state.arm_idr_reencode();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(CaptureOutcome::Frame(mut frame)) => {
                if !state.complete_confirmed_display_switch(frame.display_id) {
                    if let Some(pool) = &state.recycle_pool {
                        pool.recycle(frame.data);
                    }
                    continue;
                }
                // 同一采集线程先处理完迁移命令再进入本次捕获，因此该帧必然属于当前 epoch。
                state.awaiting_cursor_epoch_frame = false;
                let frame_epoch = state.cursor_capture_epoch;
                let display_changed = state.active_display_id != frame.display_id;
                state.active_display_id = frame.display_id;
                state
                    .shared_active_display_id
                    .store(frame.display_id, Ordering::Release);
                if display_changed {
                    state.reset_display_switch_state();
                }
                state.counters.record_capture_healthy();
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
                    state.arm_idr_reencode();
                }
                frame.capture_timestamp_us = state
                    .still_pacing
                    .next_monotonic_timestamp_us(frame.capture_timestamp_us);
                if let Some(cursor) = frame.cursor.clone() {
                    dispatch_cursor_observation(
                        &state.cursor_mailbox,
                        &mut state.cursor_tracker,
                        &ctx.cursor_tx,
                        cursor,
                        frame.width,
                        frame.height,
                        state.cursor_mode.mode(),
                    );
                }
                // 先清除静态保活标志再派发运动帧，确保下游收到运动帧的瞬间即可观测到已退出 keepalive。
                state.counters.in_keepalive.store(false, Ordering::Release);
                let disconnected = state.encode_and_dispatch(&frame, false, frame_epoch);
                state.clear_still_frame();
                if disconnected {
                    if let Some(pool) = &state.recycle_pool {
                        pool.recycle(frame.data);
                    }
                    break;
                }
                state.still_pacing.on_motion_frame(Instant::now());
                state.counters.in_keepalive.store(false, Ordering::Release);
                state.still_frame_cursor_epoch = frame_epoch;
                state.still_frame = Some(frame);
                sleep_for_frame_pacing(
                    tick_start,
                    state.frame_interval,
                    &ctx.stop_flag,
                    &ctx.cmd_rx,
                );
            }
            Err(err) => {
                if state.recover_capture_failure_to_gdi(&err) {
                    continue;
                }
                if let Some(gate) = state.startup_gate.take() {
                    let _ = gate.ready_tx.send(Err(AppError::Media(err.to_string())));
                }
                error!(error = %err, "被控端屏幕采集发生不可恢复错误，终止媒体线程");
                let _ = ctx.fatal_exit.send(Some(
                    "被控端屏幕采集发生不可恢复错误，无法继续共享画面，请重新连接；若问题持续，请检查显卡驱动或系统显示状态"
                        .to_owned(),
                ));
                break;
            }
        }
    }
    if let Some(gate) = state.startup_gate.take() {
        let _ = gate.ready_tx.send(Err(AppError::Cancelled(
            "新编码器启动验证已取消".to_owned(),
        )));
    }
    state.clear_still_frame();
}
