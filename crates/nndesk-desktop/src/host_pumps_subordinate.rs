//! 单连接多屏从属编码器注册表（`SubordinateDisplayMap`）与免视频轻量会话空输入注入器（`host_pumps` 子模块）：
//! - 按 `SubscribeDisplay` / `UnsubscribeDisplay` 在单条会话内维护从属 `HostMediaRunner`；
//! - 支持主会话 `UpdateProfile` / `SetHardwareCodec` 时同步热更新或重建所有活跃从属副屏运行器；
//! - 严格保证同一 `display_id` 绝不重复创建第二个 `DuplicateOutput`！
//!
//! @author kongweiguang

#[path = "host_pumps_aux.rs"]
mod aux;

pub(super) use aux::{
    AbrLoopArgs, ClipboardTxArgs, DatagramRxArgs, spawn_abr_loop_task, spawn_audio_tx_task,
    spawn_clipboard_tx_task, spawn_cursor_publisher, spawn_datagram_rx_task,
    spawn_primary_video_bridge,
};

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, CursorCaptureMode, CursorMode, ReliableInputEvent,
    ShutdownDeadline,
    ports::media::{DisplayInfo, EncoderConfig, InputInjector},
    resolve_h264_profile_hint,
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, EffectiveVideoFormat, EncoderSelectionRequest, FrameBufferPool,
    HostCursorCommandHandle, HostEncoderRecoveryReceiver, HostMediaConfig, HostMediaRunner,
    plan_encoder_candidates,
};
use nndesk_transport::IrohPeerTransport;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::host_cursor::{
    CursorPublisher, CursorRunnerSnapshot, HostCursorRegistry, PrimaryCursorConfig,
    ProvisionalCursorGuard, peer_supports_cursor_presentation,
};
use crate::host_service::{
    HostRuntimeDeps, start_host_media_runner_with_meta, start_host_media_runner_with_request,
};

/// 读取运行器真实邮箱、边界 watch 和稳定身份，供所有主副屏挂载路径复用。
fn runner_cursor_snapshot(runner: &HostMediaRunner) -> CursorRunnerSnapshot {
    CursorRunnerSnapshot::from_runner(runner)
}

/// 免视频流轻量 Plane 0+3 会话专用零副作用输入注入器。
pub(crate) struct NoopInputInjector;

impl InputInjector for NoopInputInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }

    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}
}

/// 在 entry 提交前阻塞桥接任务；25ms 超时只用于及时观察取消，等待期间不持有拓扑锁。
/// 只有 `Ok(true)` 放行，`Ok(false)`、发送端断连或会话取消都安全终止，避免未注册任务抢跑转发。
fn wait_for_entry_registration(
    registered_rx: &std::sync::mpsc::Receiver<bool>,
    cancel: &CancellationToken,
) -> bool {
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        match registered_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(true) => return true,
            Ok(false) => return false,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// 原地重配或重建尚未提交的完整目标配置；编码配置同时保留码率、帧率、色彩和分辨率。
#[derive(Clone)]
struct PendingSubordinateSync {
    codec: VideoCodecKind,
    prefer_hw: bool,
    enc_cfg: EncoderConfig,
    peer_caps: CodecCapabilities,
    displays: Vec<nndesk_protocol::DisplayDescriptor>,
    /// 是否必须构造新编码器；运行期编码故障不得降级成原地 Reconfigure。
    requires_rebuild: bool,
}

impl PendingSubordinateSync {
    /// 封装一次待补偿请求；默认允许同格式原地重试，重建需求必须显式标记，避免运行期故障被降级。
    fn new(
        codec: VideoCodecKind,
        prefer_hw: bool,
        enc_cfg: EncoderConfig,
        peer_caps: CodecCapabilities,
        displays: Vec<nndesk_protocol::DisplayDescriptor>,
    ) -> Self {
        Self {
            codec,
            prefer_hw,
            enc_cfg,
            peer_caps,
            displays,
            requires_rebuild: false,
        }
    }

    /// 显式标记重建需求，防止后台 rebalance 把 Codec/HW 或编码恢复请求误当成格式补偿。
    fn with_requires_rebuild(mut self, requires_rebuild: bool) -> Self {
        self.requires_rebuild = requires_rebuild;
        self
    }
}

struct SubordinateEntry {
    runner: HostMediaRunner,
    requested_codec: VideoCodecKind,
    requested_chroma: nndesk_domain::ChromaSubsampling,
    requested_color_depth: nndesk_domain::ColorDepth,
    codec: VideoCodecKind,
    effective: EffectiveVideoFormat,
    prefer_hw: bool,
    enc_cfg: EncoderConfig,
    pending_sync: Option<PendingSubordinateSync>,
    generation: u64,
    /// 用户配置请求代次，与 runner 替换代次正交；每次显式 sync 递增且旧任务不得回写。
    config_generation: u64,
    /// 当前拥有副屏替换权的重建任务；与 runner/configuration 代次共同组成提交三元组。
    active_rebuild_owner: Option<u64>,
    /// Codec/HW 重建是否已在执行；同时用于显式重建期间禁止预算临时恢复旧流。
    rebuild_retry_in_flight: bool,
    next_rebuild_retry_at: Option<Instant>,
    rebuild_retry_attempts: u32,
    peer_caps: CodecCapabilities,
    displays: Vec<nndesk_protocol::DisplayDescriptor>,
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

/// 供异步恢复任务读取的从属副屏不可变快照。
struct SubordinateRecoverySnapshot {
    pending_sync: Option<PendingSubordinateSync>,
    config_generation: u64,
    requested_codec: VideoCodecKind,
    requested_chroma: nndesk_domain::ChromaSubsampling,
    requested_color_depth: nndesk_domain::ColorDepth,
    effective: EffectiveVideoFormat,
    prefer_hw: bool,
    enc_cfg: EncoderConfig,
    peer_caps: CodecCapabilities,
    displays: Vec<nndesk_protocol::DisplayDescriptor>,
}

/// 副屏独立恢复所需组合根依赖集合，避免恢复任务参数列表膨胀。
#[derive(Clone)]
struct SubordinateRecoveryRuntime {
    deps: HostRuntimeDeps,
    peer: Arc<IrohPeerTransport>,
    session_cancel: CancellationToken,
}

/// 后台重建所需的弱传输绑定；任务启动时才升级 peer，避免 map 与传输形成强引用环。
#[derive(Clone)]
struct SubordinateRebuildRuntime {
    deps: HostRuntimeDeps,
    peer: Weak<IrohPeerTransport>,
    session_cancel: CancellationToken,
}

/// 已经在拓扑锁内捕获的重建任务，释放锁后才异步执行，双代次用于提交时二次验真。
struct SubordinateRebuildJob {
    display_id: u16,
    task_id: u64,
    previous_generation: u64,
    expected_config_generation: u64,
    pending: PendingSubordinateSync,
    runtime: SubordinateRebuildRuntime,
    peer: Arc<IrohPeerTransport>,
    entry_cancel: CancellationToken,
}

/// 统一候选提交结果：配置过期但当前 runner 存活、以及替换/删除必须由调用方区别对待。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CandidateCommitOutcome {
    Committed,
    StaleConfigOnly,
    SupersededOrRemoved,
}

/// 提交所需的候选、注册屏障和恢复监听上下文，避免三路重建各自实现提交流程。
struct CandidateSubmission {
    display_id: u16,
    expected_runner_generation: u64,
    expected_config_generation: u64,
    task_id: u64,
    replacement: Option<SubordinateEntry>,
    new_cancel: CancellationToken,
    reg_tx: std::sync::mpsc::SyncSender<bool>,
    runtime: SubordinateRecoveryRuntime,
    recovery_rx: HostEncoderRecoveryReceiver,
}

/// 编码恢复事件在锁内的所有权裁决结果。
enum RecoveryClaim {
    Acquired(Box<SubordinateRecoverySnapshot>, u64),
    Busy,
    StaleConfig,
    Stale,
}

/// 恢复构造耗尽后的处置；只有仍监听同一故障配置时才允许退避重试。
enum RecoveryExhaustionAction {
    Retry(Duration),
    WaitForChange,
    Exit,
}

/// 重建失败按 250ms、500ms、1s、2s 指数退避，避免紧周期 rebalance 形成重建风暴。
fn rebuild_retry_backoff(attempts: u32) -> Duration {
    let exponent = attempts.saturating_sub(1).min(3);
    Duration::from_millis(250u64.saturating_mul(1u64 << exponent))
}

/// 基础候选链尚未应用 `resume_after`；此处镜像 select_encoder 的裁剪，准确判断恢复后是否仍有候选。
fn recovery_has_candidates(request: &EncoderSelectionRequest) -> bool {
    let candidates = plan_encoder_candidates(request);
    let Some(current) = request.resume_after else {
        return !candidates.is_empty();
    };
    let Some(current_index) = candidates.iter().position(|candidate| {
        candidate.codec == current.codec
            && candidate.config.chroma == current.chroma
            && candidate.config.color_depth == current.color_depth
            && (candidate.backend == nndesk_media::EncoderBackendChoice::Hardware)
                == current.hw_accelerated
    }) else {
        return !candidates.is_empty();
    };
    current_index + 1 < candidates.len()
}

/// 末位候选或退避重启时从完整候选链恢复，避免 for_recovery 在 OpenH264 末位产生空链。
/// 重启仍从当前生效编码标准开始，避免跳回已经失败的旧请求编码。
fn recovery_selection_request(
    snapshot: &SubordinateRecoverySnapshot,
    target: &PendingSubordinateSync,
    restart_full_chain: bool,
) -> EncoderSelectionRequest {
    let new_request = || {
        EncoderSelectionRequest::new(
            snapshot.effective.codec,
            target.enc_cfg.clone(),
            target.prefer_hw,
            target.peer_caps.supported_codecs.clone(),
            resolve_h264_profile_hint(&target.peer_caps),
        )
    };
    if restart_full_chain {
        return new_request();
    }
    let request = EncoderSelectionRequest::for_recovery(
        snapshot.effective,
        target.enc_cfg.clone(),
        target.prefer_hw,
        target.peer_caps.supported_codecs.clone(),
        resolve_h264_profile_hint(&target.peer_caps),
    );
    if !recovery_has_candidates(&request) {
        new_request()
    } else {
        request
    }
}

/// 清除后台重试标记；新用户请求和成功提交都从干净状态开始，过期任务无法清理新代次。
fn reset_rebuild_retry(entry: &mut SubordinateEntry) {
    entry.rebuild_retry_in_flight = false;
    entry.next_rebuild_retry_at = None;
    entry.rebuild_retry_attempts = 0;
}

/// 选择副屏同步码率：活跃流使用 plan 份额，暂停流固定使用编码器最低待命码率。
fn secondary_sync_bitrate(
    active_secondary: bool,
    plan: &nndesk_domain::stream::DisplayBudgetPlan,
) -> u32 {
    if active_secondary {
        plan.secondary_bitrate_kbps
    } else {
        nndesk_domain::stream::MIN_ENCODER_BITRATE_KBPS
    }
}

/// 仅补偿未标记 `requires_rebuild` 且 Codec/HW 相同的 pending；运行期故障不得降级成 Reconfigure。
/// 存在 `active_rebuild_owner` 时直接跳过，避免与在途重建竞态并提前解除故障暂停。
/// 成功后才提交请求与生效配置，失败则保留 pending，由下方统一暂停并修正权威 assignment。
fn retry_pending_inplace(
    entries: &mut HashMap<u16, SubordinateEntry>,
    active_secondary_ids: &HashSet<u16>,
    plan: &nndesk_domain::stream::DisplayBudgetPlan,
) {
    for (display_id, entry) in entries.iter_mut() {
        // 重建 owner 已持有替换权时禁止原地补偿，避免清空 in-flight 并提前恢复故障 runner。
        if entry.active_rebuild_owner.is_some() {
            continue;
        }
        let Some(pending) = entry.pending_sync.clone() else {
            continue;
        };
        if pending.requires_rebuild
            || pending.codec != entry.requested_codec
            || pending.prefer_hw != entry.prefer_hw
        {
            continue;
        }
        let active = active_secondary_ids.contains(display_id);
        let mut cfg = pending.enc_cfg.clone();
        cfg.bitrate_kbps = secondary_sync_bitrate(active, plan);
        cfg.target_fps = plan.secondary_fps;
        match entry.runner.reconfigure(cfg.clone()) {
            Ok(()) => {
                entry.requested_chroma = cfg.chroma;
                entry.requested_color_depth = cfg.color_depth;
                entry.effective.chroma = cfg.chroma;
                entry.effective.color_depth = cfg.color_depth;
                entry.enc_cfg = cfg;
                entry.peer_caps = pending.peer_caps;
                entry.displays = pending.displays;
                entry.pending_sync = None;
                reset_rebuild_retry(entry);
            }
            Err(err) => {
                tracing::warn!(%err, display_id, "Pending secondary display format compensation failed; staying paused for the next round retry");
            }
        }
    }
}

/// 副屏运行期观察钩子：生产默认不安装，测试无需在源码中保留 `cfg(test)` 分支即可观察行为。
/// 调用方必须先克隆钩子并释放 `runtime_hook` 锁，再执行回调或等待，避免锁序倒置及跨 await 持锁。
trait SubordinateRuntimeHook: Send + Sync {
    /// 观察实际构造的副屏媒体配置。
    fn on_media_config(&self, config: &HostMediaConfig);

    /// 记录一次恢复所有权裁决。
    fn on_recovery_claim(&self);

    /// 返回可选的自定义退避等待；返回 `None` 时继续使用生产真实定时器。
    fn manual_backoff_wait(
        &self,
        backoff: Duration,
    ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>;
}

/// 单会话内按 `display_id` 去重托管的从属副屏 `HostMediaRunner` 映射表与按屏隔离的视频序号分配器。
#[derive(Clone)]
pub(crate) struct SubordinateDisplayMap {
    inner: Arc<Mutex<HashMap<u16, SubordinateEntry>>>,
    primary: Arc<Mutex<Option<HostMediaRunner>>>,
    cursor: HostCursorRegistry,
    primary_cursor_cancel: Arc<Mutex<Option<CancellationToken>>>,
    primary_cursor_session_cancel: Arc<Mutex<Option<CancellationToken>>>,
    primary_runner_generation: Arc<AtomicU64>,
    budget: Arc<nndesk_media::pipeline::stream_budget::StreamBudget>,
    total: Arc<Mutex<EncoderConfig>>,
    wire_seqs: Arc<Mutex<HashMap<u16, u64>>>,
    webrtc_bridge: Arc<Mutex<Option<nndesk_transport::WebRtcHostBridge>>>,
    /// 最近一次 ABR 观测到的真实主屏；默认 0 仅用于尚未取得会话拓扑的启动过渡。
    primary_display_id: Arc<Mutex<u16>>,
    /// 会话传输弱绑定，供没有 peer 参数的退订、拔屏及恢复路径同步同一权威快照。
    peer: Arc<Mutex<Option<Weak<IrohPeerTransport>>>>,
    rebuild_runtime: Arc<Mutex<Option<SubordinateRebuildRuntime>>>,
    next_generation: Arc<AtomicU64>,
    next_rebuild_task_id: Arc<AtomicU64>,
    /// 串行化“快照读取→权威预算发布”；锁序固定为 rebalance_lock → inner → budget。
    rebalance_lock: Arc<Mutex<()>>,
    /// 运行期观察与退避钩子；默认 `None`，调用前必须克隆并释放锁。
    runtime_hook: Arc<Mutex<Option<Arc<dyn SubordinateRuntimeHook>>>>,
}

impl SubordinateDisplayMap {
    /// 跨控制泵和 ABR 共享连接总量，避免按已分摊的主屏码率再次折半。
    /// 真实主屏初始为 0 仅覆盖拓扑尚未就绪的过渡；peer 使用弱绑定，避免与 IDR 回调形成引用环。
    pub(crate) fn new(
        primary: Arc<Mutex<Option<HostMediaRunner>>>,
        total: Arc<Mutex<EncoderConfig>>,
    ) -> Self {
        Self {
            budget: Arc::new(nndesk_media::pipeline::stream_budget::StreamBudget::new(
                Arc::clone(&primary),
                Arc::clone(&total),
            )),
            primary,
            cursor: HostCursorRegistry::default(),
            primary_cursor_cancel: Arc::new(Mutex::new(None)),
            primary_cursor_session_cancel: Arc::new(Mutex::new(None)),
            primary_runner_generation: Arc::new(AtomicU64::new(0)),
            total,
            inner: Arc::new(Mutex::new(HashMap::new())),
            wire_seqs: Arc::new(Mutex::new(HashMap::new())),
            webrtc_bridge: Arc::new(Mutex::new(None)),
            primary_display_id: Arc::new(Mutex::new(0)),
            peer: Arc::new(Mutex::new(None)),
            rebuild_runtime: Arc::new(Mutex::new(None)),
            next_generation: Arc::new(AtomicU64::new(1)),
            next_rebuild_task_id: Arc::new(AtomicU64::new(1)),
            rebalance_lock: Arc::new(Mutex::new(())),
            runtime_hook: Arc::new(Mutex::new(None)),
        }
    }

    /// 配置主屏光标首帧策略，返回应写入 HostMediaConfig 的计划采集形态。
    pub(crate) fn configure_primary_cursor(
        &self,
        config: PrimaryCursorConfig<'_>,
    ) -> CursorCaptureMode {
        self.cursor.configure_primary(config)
    }

    /// 登记副屏请求_profile，返回首帧采集形态以及请求是否相对旧流发生变化。
    pub(crate) fn prepare_subordinate_cursor(
        &self,
        display_id: u16,
        requested_mode: CursorMode,
        backend_label: &str,
    ) -> (CursorCaptureMode, bool) {
        self.cursor
            .prepare_display(display_id, requested_mode, backend_label)
    }

    /// 查询副屏是否已活跃，重复订阅时需要原地应用新的光标Profile。
    pub(crate) fn contains_subordinate(&self, display_id: u16) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&display_id)
    }

    /// 返回主屏最近确认的真实采集形态，供编码器重建保持光标配置。
    pub(crate) fn primary_cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor
            .primary_display_id()
            .map_or(CursorCaptureMode::Excluded, |display_id| {
                self.cursor.actual_capture_mode(display_id)
            })
    }

    /// 只读判断光标 Profile 是否变化，热重配失败时不修改注册表。
    pub(crate) fn cursor_requested_mode_changed(&self, mode: CursorMode) -> bool {
        self.cursor.requested_mode_changed(mode)
    }

    /// 检查目标主屏当前是否允许安装替换运行器；供 Profile 提交前失败快返。
    pub(crate) fn can_attach_primary_runner(&self, target_display_id: u16) -> bool {
        self.cursor.can_attach_primary_runner(target_display_id)
    }

    /// 暴露同源注册表句柄给共享隐私/捕获策略重试工作线程。
    pub(crate) fn cursor_registry(&self) -> HostCursorRegistry {
        self.cursor.clone()
    }

    /// 为副屏订阅事务创建临时登记守卫，失败或取消时只回收未挂载项。
    pub(crate) fn provisional_cursor_guard(&self, display_id: u16) -> ProvisionalCursorGuard {
        ProvisionalCursorGuard::new(self.cursor.clone(), display_id)
    }

    /// 为成功的组合重建计算首帧光标形态，不提前提交请求状态。
    pub(crate) fn plan_primary_cursor_mode_for(&self, mode: CursorMode) -> CursorCaptureMode {
        self.cursor
            .primary_display_id()
            .map_or(CursorCaptureMode::Excluded, |display_id| {
                self.cursor.plan_capture_mode_for(display_id, mode)
            })
    }

    /// 将主会话Profile的光标模式传播到主屏和全部副屏。
    pub(crate) fn set_cursor_requested_mode(&self, mode: CursorMode) -> bool {
        self.cursor.set_requested_mode(mode)
    }

    /// 更新物理隐私状态，返回是否需要重新规划主副屏采集形态。
    pub(crate) fn set_cursor_privacy_active(&self, active: bool) -> bool {
        self.cursor.set_privacy_active(active)
    }

    /// 绑定会话唯一有界发布器，主屏、副屏和迟到能力补发共享同一条 FIFO。
    pub(crate) fn attach_cursor_publisher(&self, publisher: CursorPublisher) {
        self.cursor.attach_publisher(publisher);
    }

    /// 处理首次或迟到的对端能力声明，并立即补发所有流的当前呈现与快照。
    pub(crate) fn handle_peer_capabilities(&self, feature_bits: u64) {
        let _ = self
            .cursor
            .set_peer_supports_cursor_presentation(peer_supports_cursor_presentation(feature_bits));
    }

    /// 按替换运行器的显式目标显示器接入真实边界订阅，并返回视频桥必须携带的代次；
    /// 待确认切屏必须转移给新代次而不能回落读取旧主屏绑定。
    pub(crate) fn attach_primary_runner(
        &self,
        runner: &HostMediaRunner,
        target_display_id: u16,
    ) -> Option<u64> {
        let generation = self
            .primary_runner_generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let attached = self.cursor.attach_primary_runner_with_generation(
            target_display_id,
            generation,
            runner_cursor_snapshot(runner),
        );
        if attached {
            Some(generation)
        } else {
            let _ = self.primary_runner_generation.compare_exchange(
                generation,
                generation.saturating_sub(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            None
        }
    }

    /// 与控制上下文共享当前主屏 generation，恢复、视频和光标回调使用同一 fenced ID。
    pub(crate) fn primary_runner_generation_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.primary_runner_generation)
    }

    /// 重启主屏边界泵并取消旧泵，编码器重建和确认切屏不会留下旧消费者。
    pub(crate) fn spawn_primary_cursor_pump(
        &self,
        cancel: &CancellationToken,
    ) -> Option<JoinHandle<()>> {
        *self
            .primary_cursor_session_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(cancel.clone());
        self.restart_primary_cursor_pump()
    }

    /// 使用会话取消令牌重建主屏泵；确认切屏的首个真实帧可在此处直接调用。
    fn restart_primary_cursor_pump(&self) -> Option<JoinHandle<()>> {
        let display_id = self.cursor.primary_display_id()?;
        let session_cancel = self
            .primary_cursor_session_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        let pump_cancel = session_cancel.child_token();
        let previous = self
            .primary_cursor_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(pump_cancel.clone());
        if let Some(previous) = previous {
            previous.cancel();
        }
        self.cursor.spawn_pump(display_id, pump_cancel)
    }

    /// 在视频注册屏障放行前迁移副屏邮箱，并绑定条目自身的 runner generation。
    pub(crate) fn attach_subordinate_runner(
        &self,
        display_id: u16,
        generation: u64,
        snapshot: CursorRunnerSnapshot,
    ) -> bool {
        self.cursor
            .attach_runner_with_generation(display_id, generation, snapshot)
    }

    /// 为已提交副屏启动按显示器隔离的边界感知邮箱泵。
    pub(crate) fn spawn_subordinate_cursor_pump(
        &self,
        display_id: u16,
        cancel: CancellationToken,
    ) -> Option<JoinHandle<()>> {
        self.cursor.spawn_pump(display_id, cancel)
    }

    /// 在阻塞线程内串行执行有界运行器指令，成功等待边界 watch，失败诚实重发布旧形态。
    pub(crate) async fn apply_cursor_capture_modes(&self) {
        let map = self.clone();
        let _ = tokio::task::spawn_blocking(move || map.apply_cursor_capture_modes_blocking())
            .await
            .unwrap_or_default();
    }

    /// 周期恢复同时核对真实采集屏与光标路由；待切目标或已安装路由偏离时触发重新确认。
    pub(crate) fn primary_cursor_route_needs_recovery(&self, target_display_id: u16) -> bool {
        self.cursor
            .primary_cursor_route_needs_recovery(target_display_id)
    }

    /// 微秒级主屏锁内复制独立命令句柄，释放轴槽锁后再执行最长 2000ms 的阻塞确认。
    pub(crate) fn reconcile_primary_cursor_capture(&self) {
        if !self.cursor.has_pending_capture_reconcile() {
            return;
        }
        let handle = {
            let guard = self.primary.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().map(HostMediaRunner::cursor_command_handle)
        };
        let Some(handle) = handle else {
            return;
        };
        let Some(display_id) = self.cursor.primary_display_id() else {
            return;
        };
        let Some(generation) = self.cursor.runner_generation(display_id) else {
            return;
        };
        let _ = self.cursor.reconcile_primary_capture_with(
            display_id,
            generation,
            handle.runner_id(),
            &handle,
        );
    }

    /// 短锁快照主屏与全部副屏命令句柄，立即释放运行器/映射锁后再逐流校验并阻塞应用。
    pub(crate) fn reconcile_all_cursor_captures(&self) {
        if !self.cursor.has_pending_capture_reconcile() {
            return;
        }
        self.reconcile_primary_cursor_capture();
        let handles: Vec<(u16, u64, HostCursorCommandHandle)> = {
            let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .iter()
                .map(|(display_id, entry)| {
                    (
                        *display_id,
                        entry.generation,
                        entry.runner.cursor_command_handle(),
                    )
                })
                .collect()
        };
        for (display_id, generation, handle) in handles {
            if !self.cursor.has_pending_capture_reconcile() {
                break;
            }
            let _ = self.cursor.reconcile_primary_capture_with(
                display_id,
                generation,
                handle.runner_id(),
                &handle,
            );
        }
    }

    /// 将全量栅栏重放整体移出 Tokio 工作线程，供初始化和媒体重建路径等待。
    pub(crate) async fn reconcile_cursor_capture_modes(&self) {
        let map = self.clone();
        let _ = tokio::task::spawn_blocking(move || map.reconcile_all_cursor_captures()).await;
    }

    /// 主副屏命令均携带当前 generation，过期 runner 的迟到回复不得推进协商状态。
    fn apply_cursor_capture_modes_blocking(&self) -> Vec<ControlMessage> {
        self.reconcile_all_cursor_captures();
        Vec::new()
    }

    /// 组合重建失败后只恢复请求 Profile；线缆重发布由已恢复协商之后的统一入口执行。
    pub(crate) fn rollback_cursor_requested_mode(&self, mode: CursorMode) {
        self.cursor.set_requested_mode(mode);
    }

    /// 返回未被会话发布器直接入队的重发布消息，生产路径通常已通过有界 FIFO 完成发送。
    pub(crate) fn reannounce_cursor_presentations(&self) -> Vec<ControlMessage> {
        self.cursor.reannounce_all()
    }

    /// 在阻塞线程确认真实显示身份，随后暂存新绑定并取消旧泵；首个目标帧负责原子安装。
    fn confirm_primary_display_switch_blocking(
        &self,
        display_id: u16,
        backend_label: &str,
    ) -> Result<u16, AppError> {
        let guard = self.primary.lock().unwrap_or_else(|p| p.into_inner());
        let runner = guard
            .as_ref()
            .ok_or_else(|| AppError::InvalidState("The primary display runner is not ready yet, so the display switch cannot be confirmed".to_owned()))?;
        let previous_display = self.cursor.primary_display_id().ok_or_else(|| {
            AppError::InvalidState("The primary display cursor binding is not ready yet".to_owned())
        })?;
        let generation = self
            .cursor
            .runner_generation(previous_display)
            .ok_or_else(|| {
                AppError::InvalidState(
                    "The primary display runner generation is not ready yet".to_owned(),
                )
            })?;
        let actual = runner.switch_display_confirmed(display_id)?;
        if !self.cursor.prepare_primary_display_switch(
            actual,
            backend_label,
            generation,
            runner_cursor_snapshot(runner),
        ) {
            return Err(AppError::Conflict(
                "The primary display runner was replaced during the display switch".to_owned(),
            ));
        }
        if let Some(previous) = self
            .primary_cursor_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            previous.cancel();
        }
        runner.request_idr();
        Ok(actual)
    }

    /// 显式与拓扑驱动切屏共用同一确认、取消旧泵和绑定暂存事务。
    pub(crate) async fn confirm_primary_display_switch(
        &self,
        display_id: u16,
        backend_label: &str,
    ) -> Result<u16, AppError> {
        let map = self.clone();
        let backend_label = backend_label.to_owned();
        tokio::task::spawn_blocking(move || {
            map.confirm_primary_display_switch_blocking(display_id, &backend_label)
        })
        .await
        .map_err(|err| {
            AppError::Internal(format!(
                "The task confirming the display switch failed: {err}"
            ))
        })?
    }

    /// 四类副屏启动/重建的唯一配置构造点，强制绑定当前屏幕的发送背压 token。
    /// 运行钩子可观察实际配置；回调前已释放钩子锁，避免回调反向访问映射时死锁。
    fn subordinate_media_config(
        &self,
        display_id: u16,
        target_fps: u16,
        peer: &IrohPeerTransport,
    ) -> HostMediaConfig {
        self.cursor.ensure_subordinate_display(display_id);
        let config = HostMediaConfig {
            initial_display_id: display_id,
            target_fps,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 4,
            ..HostMediaConfig::default()
        }
        .with_cursor_capture_mode(self.cursor.actual_capture_mode(display_id))
        .with_backpressure_token(peer.video_send_backpressure_token(display_id));
        let hook = {
            let guard = self.runtime_hook.lock().unwrap_or_else(|p| p.into_inner());
            guard.clone()
        };
        if let Some(hook) = hook {
            hook.on_media_config(&config);
        }
        config
    }

    /// 为新建或恢复后的副屏运行器挂载独立编码队列桥接任务。
    /// 注册结果屏障必须先于 `owns_generation`；等待期间不持有拓扑锁。
    /// 发送出口按预算代次、最低活跃序号和恢复 IDR 隔离快速暂停/恢复残留帧。
    fn spawn_entry_bridge(
        &self,
        display_id: u16,
        generation: u64,
        runner: &HostMediaRunner,
        peer: Arc<IrohPeerTransport>,
        cancel: CancellationToken,
        registered_rx: std::sync::mpsc::Receiver<bool>,
    ) -> JoinHandle<()> {
        let rx = runner.encoded_receiver().clone();
        let budget_gate = runner.budget_gate();
        let seq_sender = self.clone();
        let c_bridge = cancel;
        tokio::task::spawn_blocking(move || {
            if !wait_for_entry_registration(&registered_rx, &c_bridge) {
                return;
            }
            let mut budget_cursor =
                nndesk_media::pipeline::host_runner::HostBudgetGateCursor::new(&budget_gate);
            while !c_bridge.is_cancelled() {
                if !seq_sender.owns_generation(display_id, generation) {
                    break;
                }
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(mut frame) => {
                        if !seq_sender.owns_generation(display_id, generation) {
                            break;
                        }
                        let is_keyframe =
                            (frame.header.flags & nndesk_protocol::FrameFlags::KEY_FRAME) != 0;
                        if !budget_cursor.should_forward(
                            &budget_gate,
                            frame.header.frame_seq,
                            is_keyframe,
                        ) {
                            continue;
                        }
                        frame.header.display_id = display_id;
                        if seq_sender
                            .send_sequenced_video_frame_owned(
                                &peer,
                                frame.header,
                                frame.payload,
                                generation,
                            )
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
    }

    /// 确认当前映射仍拥有该显示器指定代次，旧候选或已退订实例不得发布。
    fn owns_generation(&self, display_id: u16, generation: u64) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.get(&display_id) else {
            return false;
        };
        if entry.generation != generation {
            return false;
        }
        let identity = entry.runner.runner_id();
        if self
            .cursor
            .runner_binding_matches(display_id, generation, identity)
        {
            return true;
        }
        // 直接 Map 挂载也必须补齐真实光标绑定；身份或代次冲突时宁可停桥也不转发无边界帧。
        self.cursor.ensure_subordinate_display(display_id);
        self.cursor.attach_runner_with_generation(
            display_id,
            generation,
            runner_cursor_snapshot(&entry.runner),
        )
    }

    /// 在锁内为编码恢复事件裁决替换权；退避重试必须匹配配置代次，新事件则读取最新配置。
    /// 无 owner 但仍 in-flight 的耗尽重试可接管自己的 pending，避免被误判为其他任务而永久 Busy。
    fn claim_recovery(
        &self,
        display_id: u16,
        watched_generation: u64,
        expected_config_generation: Option<u64>,
    ) -> RecoveryClaim {
        let hook = {
            let guard = self.runtime_hook.lock().unwrap_or_else(|p| p.into_inner());
            guard.clone()
        };
        if let Some(hook) = hook {
            hook.on_recovery_claim();
        }
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.get_mut(&display_id) else {
            return RecoveryClaim::Stale;
        };
        if entry.generation != watched_generation {
            return RecoveryClaim::Stale;
        }
        if expected_config_generation.is_some_and(|expected| entry.config_generation != expected) {
            return RecoveryClaim::StaleConfig;
        }
        let pending_needs_rebuild = entry.pending_sync.as_ref().is_some_and(|pending| {
            pending.requires_rebuild
                || pending.codec != entry.requested_codec
                || pending.prefer_hw != entry.prefer_hw
        });
        let retrying_exhausted_recovery =
            entry.active_rebuild_owner.is_none() && entry.rebuild_retry_in_flight;
        if entry.active_rebuild_owner.is_some()
            || (pending_needs_rebuild && !retrying_exhausted_recovery)
        {
            return RecoveryClaim::Busy;
        }
        // 接管 inplace pending 前在同一锁内升级为重建需求，后续原地重试不得清除在途状态。
        if let Some(pending) = entry.pending_sync.as_mut() {
            pending.requires_rebuild = true;
        }
        let task_id = self.next_rebuild_task_id.fetch_add(1, Ordering::AcqRel);
        entry.active_rebuild_owner = Some(task_id);
        entry.rebuild_retry_in_flight = true;
        let snapshot = SubordinateRecoverySnapshot {
            requested_codec: entry.requested_codec,
            requested_chroma: entry.requested_chroma,
            requested_color_depth: entry.requested_color_depth,
            effective: entry.effective,
            prefer_hw: entry.prefer_hw,
            enc_cfg: entry.enc_cfg.clone(),
            pending_sync: entry.pending_sync.clone(),
            config_generation: entry.config_generation,
            peer_caps: entry.peer_caps.clone(),
            displays: entry.displays.clone(),
        };
        RecoveryClaim::Acquired(Box::new(snapshot), task_id)
    }

    /// 释放耗尽任务的所有权，但不写 pending 或覆盖配置；同配置故障保持 paused 并退避重试。
    fn complete_recovery_exhaustion(
        &self,
        display_id: u16,
        watched_generation: u64,
        expected_config_generation: u64,
        task_id: u64,
        attempt: u32,
    ) -> RecoveryExhaustionAction {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.get_mut(&display_id) else {
            return RecoveryExhaustionAction::Exit;
        };
        let owns_task = entry.active_rebuild_owner == Some(task_id);
        if owns_task {
            entry.active_rebuild_owner = None;
        }
        if entry.generation != watched_generation || entry.cancel.is_cancelled() {
            if owns_task {
                entry.rebuild_retry_in_flight = false;
            }
            return RecoveryExhaustionAction::Exit;
        }
        if entry.config_generation != expected_config_generation {
            if owns_task {
                entry.rebuild_retry_in_flight = false;
            }
            return RecoveryExhaustionAction::WaitForChange;
        }
        if entry.active_rebuild_owner.is_some() {
            return RecoveryExhaustionAction::WaitForChange;
        }
        // 故障 runner 仍是当前实例：保留 in-flight 资格以拒绝预算误恢复，且不写任何新配置。
        entry.rebuild_retry_in_flight = true;
        entry.runner.set_budget_paused(true);
        RecoveryExhaustionAction::Retry(rebuild_retry_backoff(attempt))
    }

    /// 优先使用钩子提供的精确等待，否则执行生产真实有界退避；等待前已释放钩子锁。
    async fn wait_recovery_backoff(&self, backoff: Duration) {
        let hook = {
            let guard = self.runtime_hook.lock().unwrap_or_else(|p| p.into_inner());
            guard.clone()
        };
        if let Some(wait) = hook.and_then(|hook| hook.manual_backoff_wait(backoff)) {
            wait.await;
            return;
        }
        tokio::time::sleep(backoff).await;
    }

    /// 每个 watch 版本只在 loop 顶部消费一次；Busy 或过期提交后只等待 `changed()`，不重放旧故障。
    /// 退避重试携带配置代次，由 claim_recovery 在 inner 锁内校验；构造耗尽只释放旧 owner。
    /// 同配置有界退避，配置变化则等待新版本；成功后递增代次挂载新监听者。
    /// 新 bridge 必须等 generation 匹配的替换及预算提交完成后才转发，失败候选则收到 false 并回收。
    fn spawn_subordinate_recovery_watcher(
        &self,
        display_id: u16,
        generation: u64,
        entry_cancel: CancellationToken,
        runtime: SubordinateRecoveryRuntime,
        mut rx: HostEncoderRecoveryReceiver,
    ) {
        let map = self.clone();
        tokio::spawn(async move {
            let session_cancel = runtime.session_cancel.clone();
            let mut pending_failure = rx.borrow_and_update().clone();
            let mut pending_claim_config_generation = None;
            let mut recovery_retry_attempts = 0u32;
            loop {
                if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                    break;
                }
                let claim_config_generation = pending_claim_config_generation.take();
                let failure = match pending_failure.take() {
                    Some(failure) => failure,
                    None => tokio::select! {
                        biased;
                        _ = entry_cancel.cancelled() => break,
                        _ = session_cancel.cancelled() => break,
                        changed = rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            recovery_retry_attempts = 0;
                            match rx.borrow_and_update().clone() {
                                Some(failure) => failure,
                                None => continue,
                            }
                        }
                    },
                };
                let (snapshot, task_id) =
                    match map.claim_recovery(display_id, generation, claim_config_generation) {
                        RecoveryClaim::Acquired(snapshot, task_id) => (snapshot, task_id),
                        RecoveryClaim::Busy => {
                            recovery_retry_attempts = 0;
                            continue;
                        }
                        RecoveryClaim::StaleConfig => {
                            recovery_retry_attempts = 0;
                            continue;
                        }
                        RecoveryClaim::Stale => break,
                    };
                let expected_config_generation = snapshot.config_generation;
                let requested_chroma = snapshot
                    .pending_sync
                    .as_ref()
                    .map_or(snapshot.requested_chroma, |pending| pending.enc_cfg.chroma);
                let requested_color_depth = snapshot
                    .pending_sync
                    .as_ref()
                    .map_or(snapshot.requested_color_depth, |pending| {
                        pending.enc_cfg.color_depth
                    });
                let target = snapshot
                    .pending_sync
                    .clone()
                    .unwrap_or_else(|| {
                        PendingSubordinateSync::new(
                            snapshot.requested_codec,
                            snapshot.prefer_hw,
                            snapshot.enc_cfg.clone(),
                            snapshot.peer_caps.clone(),
                            snapshot.displays.clone(),
                        )
                    })
                    .with_requires_rebuild(true);
                tracing::warn!(
                    display_id,
                    codec = ?failure.codec,
                    kind = failure.kind.as_str(),
                    "The secondary display encoder keeps failing; trying the next encoder in the candidate chain to recover that display"
                );
                let request = recovery_selection_request(
                    snapshot.as_ref(),
                    &target,
                    recovery_retry_attempts > 0,
                );
                let media_config = map.subordinate_media_config(
                    display_id,
                    target.enc_cfg.target_fps,
                    &runtime.peer,
                );
                let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
                let mut effective_deps = runtime.deps.clone();
                effective_deps.prefer_hardware_encoder = target.prefer_hw;
                effective_deps.prefer_vram_zero_copy =
                    effective_deps.prefer_vram_zero_copy && target.prefer_hw;
                let new_generation = map.next_generation.fetch_add(1, Ordering::AcqRel);
                let mut started = None;
                let mut last_err = None;
                for _attempt in 0..3u8 {
                    if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                        break;
                    }
                    match start_host_media_runner_with_request(
                        &effective_deps,
                        request.clone(),
                        media_config.clone(),
                        pool.clone(),
                        false,
                    )
                    .await
                    {
                        Ok(value) => {
                            started = Some(value);
                            break;
                        }
                        Err(err) => {
                            tracing::warn!(display_id, %err, "Secondary display runtime recovery failed; retrying candidates");
                            last_err = Some(err);
                        }
                    }
                }
                let Some(mut started) = started else {
                    recovery_retry_attempts = recovery_retry_attempts.saturating_add(1);
                    let action = map.complete_recovery_exhaustion(
                        display_id,
                        generation,
                        expected_config_generation,
                        task_id,
                        recovery_retry_attempts,
                    );
                    tracing::warn!(display_id, err = ?last_err, "Secondary display recovery candidate construction exhausted; scheduling later recovery by two generations");
                    match action {
                        RecoveryExhaustionAction::Exit => break,
                        RecoveryExhaustionAction::WaitForChange => {
                            recovery_retry_attempts = 0;
                            map.rebalance();
                            continue;
                        }
                        RecoveryExhaustionAction::Retry(backoff) => {
                            tokio::select! {
                                biased;
                                _ = entry_cancel.cancelled() => break,
                                _ = session_cancel.cancelled() => break,
                                changed = rx.changed() => {
                                    if changed.is_err() {
                                        break;
                                    }
                                    recovery_retry_attempts = 0;
                                    pending_failure = rx.borrow_and_update().clone();
                                    pending_claim_config_generation = None;
                                },
                                _ = map.wait_recovery_backoff(backoff) => {
                                    pending_failure = Some(failure);
                                    pending_claim_config_generation = Some(expected_config_generation);
                                }
                            }
                            continue;
                        }
                    }
                };
                if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = started.runner.shutdown(deadline);
                    })
                    .await;
                    map.clear_rebuild_owner(display_id, task_id);
                    break;
                }
                let new_cancel = session_cancel.child_token();
                started.runner.set_budget_paused(true);
                let new_recovery_rx = started.runner.encoder_recovery_receiver();
                let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
                let bridge_task = map.spawn_entry_bridge(
                    display_id,
                    new_generation,
                    &started.runner,
                    Arc::clone(&runtime.peer),
                    new_cancel.clone(),
                    reg_rx,
                );
                let new_effective = started.effective;
                let replacement = Some(SubordinateEntry {
                    runner: started.runner,
                    requested_codec: target.codec,
                    requested_chroma,
                    requested_color_depth,
                    codec: new_effective.codec,
                    effective: new_effective,
                    prefer_hw: target.prefer_hw,
                    enc_cfg: started.encoder_config,
                    pending_sync: None,
                    generation: new_generation,
                    config_generation: expected_config_generation,
                    active_rebuild_owner: None,
                    rebuild_retry_in_flight: false,
                    next_rebuild_retry_at: None,
                    rebuild_retry_attempts: 0,
                    peer_caps: target.peer_caps,
                    displays: target.displays,
                    cancel: new_cancel.clone(),
                    tasks: vec![bridge_task],
                });
                let outcome = map
                    .submit_candidate(CandidateSubmission {
                        display_id,
                        expected_runner_generation: generation,
                        expected_config_generation,
                        task_id,
                        replacement,
                        new_cancel,
                        reg_tx,
                        runtime: runtime.clone(),
                        recovery_rx: new_recovery_rx,
                    })
                    .await;
                match outcome {
                    CandidateCommitOutcome::StaleConfigOnly => {
                        recovery_retry_attempts = 0;
                        continue;
                    }
                    CandidateCommitOutcome::Committed => {
                        tracing::info!(
                            display_id,
                            codec = ?new_effective.codec,
                            hw = new_effective.hw_accelerated,
                            "Secondary display runtime encoder recovered"
                        );
                        break;
                    }
                    CandidateCommitOutcome::SupersededOrRemoved => break,
                }
            }
        });
    }
}

/// 单连接从属副屏订阅请求参数包。
pub(crate) struct SubscribeDisplayRequest<'a> {
    pub display_id: u16,
    pub codec: VideoCodecKind,
    pub base_cfg: &'a EncoderConfig,
    pub peer_caps: &'a CodecCapabilities,
    pub displays: &'a [nndesk_application::DisplayDescriptor],
    pub prefer_hw: bool,
}

/// 主会话画质或软硬编解码偏好变更时同步全量从属副屏运行器的参数包。
pub(crate) struct SyncSubordinatesRequest<'a> {
    pub codec: VideoCodecKind,
    pub base_cfg: &'a EncoderConfig,
    pub peer_caps: &'a CodecCapabilities,
    pub displays: &'a [nndesk_application::DisplayDescriptor],
    pub prefer_hw: bool,
}

impl SubordinateDisplayMap {
    /// 仅清理由指定 task_id 拥有的重建标记，旧任务不得清理新所有者。
    fn clear_rebuild_owner(&self, display_id: u16, task_id: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = guard.get_mut(&display_id)
            && entry.active_rebuild_owner == Some(task_id)
        {
            entry.active_rebuild_owner = None;
            entry.rebuild_retry_in_flight = false;
            entry.next_rebuild_retry_at = None;
        }
    }

    /// 构建失败只在所有权仍属于该任务时清理；配置过期不得覆写或暂停较新的健康 runner。
    fn fail_rebuild_owner(
        &self,
        display_id: u16,
        task_id: u64,
        expected_config_generation: u64,
        pending: PendingSubordinateSync,
    ) {
        let cleaned = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = guard.get_mut(&display_id)
                && entry.active_rebuild_owner == Some(task_id)
            {
                if entry.config_generation == expected_config_generation {
                    entry.pending_sync = Some(pending);
                    entry.rebuild_retry_attempts = entry.rebuild_retry_attempts.saturating_add(1);
                    entry.next_rebuild_retry_at =
                        Some(Instant::now() + rebuild_retry_backoff(entry.rebuild_retry_attempts));
                    entry.runner.set_budget_paused(true);
                }
                entry.active_rebuild_owner = None;
                entry.rebuild_retry_in_flight = false;
                true
            } else {
                false
            }
        };
        if cleaned {
            // 锁外按最新配置重新发布预算；过期失败只释放所有权，不反向静音新 runner。
            self.rebalance();
        }
    }

    /// 三路重建唯一的候选提交入口，按 runner、配置和任务所有权三元组返回明确结果。
    /// 提交成功先串行 rebalance 再放行注册屏障；过期候选统一取消并销毁。
    async fn submit_candidate(&self, submission: CandidateSubmission) -> CandidateCommitOutcome {
        let CandidateSubmission {
            display_id,
            expected_runner_generation,
            expected_config_generation,
            task_id,
            mut replacement,
            new_cancel,
            reg_tx,
            runtime,
            recovery_rx,
        } = submission;
        let new_generation = replacement.as_ref().map_or(0, |entry| entry.generation);
        let cursor_snapshot = replacement
            .as_ref()
            .map(|entry| runner_cursor_snapshot(&entry.runner));
        let (outcome, old, rebuild_jobs) = {
            let rebalance_guard = self
                .rebalance_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut old = None;
            let outcome = {
                let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                match guard.get_mut(&display_id) {
                    None => CandidateCommitOutcome::SupersededOrRemoved,
                    Some(existing) if existing.generation != expected_runner_generation => {
                        CandidateCommitOutcome::SupersededOrRemoved
                    }
                    Some(existing)
                        if existing.config_generation != expected_config_generation
                            || existing.active_rebuild_owner != Some(task_id) =>
                    {
                        if existing.active_rebuild_owner == Some(task_id) {
                            existing.active_rebuild_owner = None;
                            existing.rebuild_retry_in_flight = false;
                        }
                        CandidateCommitOutcome::StaleConfigOnly
                    }
                    Some(_) => {
                        if let Some(snapshot) = cursor_snapshot.clone()
                            && !self.attach_subordinate_runner(display_id, new_generation, snapshot)
                        {
                            CandidateCommitOutcome::SupersededOrRemoved
                        } else {
                            old = guard.insert(
                                display_id,
                                replacement.take().expect("candidate replacement"),
                            );
                            CandidateCommitOutcome::Committed
                        }
                    }
                }
            };
            let mut rebuild_jobs: Vec<SubordinateRebuildJob> = Vec::new();
            if outcome == CandidateCommitOutcome::Committed {
                rebuild_jobs = self.rebalance_inner_locked(
                    Some(runtime.peer.as_ref()),
                    None,
                    &rebalance_guard,
                );
                // 预算发布与 bridge 放行处于同一写锁临界区，避免中间插进另一份旧快照。
                let _ = reg_tx.send(true);
            }
            (outcome, old, rebuild_jobs)
        };
        for job in rebuild_jobs {
            self.spawn_rebuild_retry(job);
        }
        if outcome == CandidateCommitOutcome::Committed {
            if cursor_snapshot.is_some() {
                let pump = self.spawn_subordinate_cursor_pump(display_id, new_cancel.clone());
                if let Some(pump) = pump
                    && let Some(entry) = self
                        .inner
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_mut(&display_id)
                {
                    entry.tasks.push(pump);
                }
            }
            self.spawn_subordinate_recovery_watcher(
                display_id,
                new_generation,
                new_cancel,
                runtime,
                recovery_rx,
            );
            if let Some(old) = old {
                stop_entry(old, ShutdownDeadline::from_timeout(Duration::from_secs(2))).await;
            }
        } else {
            new_cancel.cancel();
            let _ = reg_tx.send(false);
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            if let Some(mut new_entry) = replacement {
                let _ =
                    tokio::task::spawn_blocking(move || new_entry.runner.shutdown(deadline)).await;
            }
        }
        outcome
    }

    /// 执行一次 Codec/HW 重建，并在提交锁内同时核对 runner 与用户配置代次。
    /// 成功复用标准注册屏障并先 rebalance 后放行 bridge；过期候选只销毁，不写任何新状态。
    async fn rebuild_and_replace(
        &self,
        job: SubordinateRebuildJob,
    ) -> Result<CandidateCommitOutcome, AppError> {
        let SubordinateRebuildJob {
            display_id,
            previous_generation,
            expected_config_generation,
            task_id,
            pending: target,
            runtime: rebuild_runtime,
            peer,
            entry_cancel,
        } = job;
        let SubordinateRebuildRuntime {
            deps,
            session_cancel,
            ..
        } = rebuild_runtime;
        let runtime = SubordinateRecoveryRuntime {
            deps,
            peer,
            session_cancel,
        };
        if entry_cancel.is_cancelled() || runtime.session_cancel.is_cancelled() {
            self.clear_rebuild_owner(display_id, task_id);
            return Ok(CandidateCommitOutcome::SupersededOrRemoved);
        }
        let mut effective_deps = runtime.deps.clone();
        effective_deps.prefer_hardware_encoder = target.prefer_hw;
        effective_deps.prefer_vram_zero_copy =
            effective_deps.prefer_vram_zero_copy && target.prefer_hw;
        let request = EncoderSelectionRequest::new(
            target.codec,
            target.enc_cfg.clone(),
            target.prefer_hw,
            target.peer_caps.supported_codecs.clone(),
            resolve_h264_profile_hint(&target.peer_caps),
        );
        let media_config =
            self.subordinate_media_config(display_id, target.enc_cfg.target_fps, &runtime.peer);
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let started = match start_host_media_runner_with_request(
            &effective_deps,
            request,
            media_config,
            pool,
            false,
        )
        .await
        {
            Ok(started) => started,
            Err(err) => {
                self.fail_rebuild_owner(
                    display_id,
                    task_id,
                    expected_config_generation,
                    target.clone(),
                );
                return Err(err);
            }
        };
        if entry_cancel.is_cancelled() || runtime.session_cancel.is_cancelled() {
            let mut runner = started.runner;
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let _ = tokio::task::spawn_blocking(move || runner.shutdown(deadline)).await;
            self.clear_rebuild_owner(display_id, task_id);
            return Ok(CandidateCommitOutcome::SupersededOrRemoved);
        }

        started.runner.set_budget_paused(true);
        let new_generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
        let new_cancel = runtime.session_cancel.child_token();
        let new_recovery_rx = started.runner.encoder_recovery_receiver();
        let new_effective = started.effective;
        let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let bridge_task = self.spawn_entry_bridge(
            display_id,
            new_generation,
            &started.runner,
            Arc::clone(&runtime.peer),
            new_cancel.clone(),
            reg_rx,
        );
        let replacement = Some(SubordinateEntry {
            runner: started.runner,
            requested_codec: target.codec,
            requested_chroma: target.enc_cfg.chroma,
            requested_color_depth: target.enc_cfg.color_depth,
            codec: new_effective.codec,
            effective: new_effective,
            prefer_hw: target.prefer_hw,
            enc_cfg: started.encoder_config,
            pending_sync: None,
            generation: new_generation,
            config_generation: expected_config_generation,
            active_rebuild_owner: None,
            rebuild_retry_in_flight: false,
            next_rebuild_retry_at: None,
            rebuild_retry_attempts: 0,
            peer_caps: target.peer_caps,
            displays: target.displays,
            cancel: new_cancel.clone(),
            tasks: vec![bridge_task],
        });
        Ok(self
            .submit_candidate(CandidateSubmission {
                display_id,
                expected_runner_generation: previous_generation,
                expected_config_generation,
                task_id,
                replacement,
                new_cancel,
                reg_tx,
                runtime,
                recovery_rx: new_recovery_rx,
            })
            .await)
    }

    /// 主屏重建使用领域权威 plan 的主屏码率与帧率，协商和 ABR 仍保留完整连接总量。
    /// 设计约束：不能退回 legacy 平均分母；例如 300 kbps / 5 屏须得到 75 kbps，而非按 64 kbps 地板反推的 60 kbps。
    pub(crate) fn primary_config(&self, mut cfg: EncoderConfig) -> EncoderConfig {
        let count = self.inner.lock().unwrap_or_else(|p| p.into_inner()).len() + 1;
        let plan =
            nndesk_domain::stream::plan_display_budgets(cfg.bitrate_kbps, count, cfg.target_fps);
        cfg.bitrate_kbps = plan.primary_bitrate_kbps;
        cfg.target_fps = plan.primary_fps;
        cfg
    }

    /// 主屏运行器替换或配置回写后清除旧实例的已应用缓存，强制下一轮向新实例下发权威份额。
    pub(crate) fn invalidate_primary_applied(&self) {
        self.budget.invalidate_applied();
    }

    /// 以同一轮拓扑快照判断是否可以冻结 ABR。
    pub(crate) fn all_idle(&self) -> bool {
        let entries = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.budget
            .all_idle(entries.values().map(|entry| &entry.runner))
    }

    /// 绑定当前会话传输，后续没有 peer 参数的拓扑变更也能同步发送端。
    ///
    /// 设计取舍：使用 `Weak` 打破 `peer → IDR 回调 → SubordinateDisplayMap → peer`
    /// 的强引用环；传输已销毁时升级失败，编码重配仍继续，不阻塞会话回收。
    pub(crate) fn bind_peer(&self, peer: &Arc<IrohPeerTransport>) {
        let weak = Arc::downgrade(peer);
        *self.peer.lock().unwrap_or_else(|p| p.into_inner()) = Some(weak.clone());
        if let Some(runtime) = self
            .rebuild_runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            runtime.peer = weak;
        }
    }

    /// 更新后台重建组合根；无订阅或纯测试 map 没有 runtime 时只跳过自动任务，不影响手动 rebalance。
    fn bind_rebuild_runtime(
        &self,
        deps: &HostRuntimeDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
    ) {
        self.bind_peer(peer);
        *self
            .rebuild_runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(SubordinateRebuildRuntime {
            deps: deps.clone(),
            peer: Arc::downgrade(peer),
            session_cancel: session_cancel.clone(),
        });
    }

    /// 以 ABR 观测到的真实主屏重配编码端，并把同一结果同步给本次显式传入的传输端。
    ///
    /// 设计约束：主屏 ID 只由会话拓扑权威更新，`rebalance_with_primary` 的返回快照原样下发，
    /// 不在宿主或传输层按槽位到达顺序二次计算。
    pub(crate) fn rebalance_with_peer(&self, primary_display_id: u16, peer: &IrohPeerTransport) {
        self.rebalance_inner(Some(peer), Some(primary_display_id));
    }

    /// 先补偿可原地生效的 pending，再按 pending/in-flight 资格完成预算分配；需要重建的流直接保持 paused。
    /// 锁序固定为 `rebalance_lock → inner → budget`；发布完成并释放锁后才启动异步重试。
    fn rebalance_inner(&self, peer: Option<&IrohPeerTransport>, primary_override: Option<u16>) {
        let rebalance_guard = self
            .rebalance_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let rebuild_jobs = self.rebalance_inner_locked(peer, primary_override, &rebalance_guard);
        drop(rebalance_guard);
        for job in rebuild_jobs {
            self.spawn_rebuild_retry(job);
        }
    }

    /// 在调用方持有 `rebalance_lock` 时同步发布预算，并返回必须在解锁后启动的重建任务。
    fn rebalance_inner_locked(
        &self,
        peer: Option<&IrohPeerTransport>,
        primary_override: Option<u16>,
        _rebalance_guard: &std::sync::MutexGuard<'_, ()>,
    ) -> Vec<SubordinateRebuildJob> {
        let total = self.total.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let rebuild_runtime = self
            .rebuild_runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let retry_peer = rebuild_runtime
            .as_ref()
            .and_then(|runtime| runtime.peer.upgrade());
        let can_spawn = tokio::runtime::Handle::try_current().is_ok();
        let mut rebuild_jobs = Vec::new();
        let assignment = {
            let mut entries = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(primary_display_id) = primary_override {
                *self
                    .primary_display_id
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = primary_display_id;
            }
            let primary_display_id = *self
                .primary_display_id
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let plan = nndesk_domain::stream::plan_display_budgets(
                total.bitrate_kbps,
                entries.len() + 1,
                total.target_fps,
            );
            let mut display_ids: Vec<u16> = entries.keys().copied().collect();
            display_ids.sort_unstable();
            let mut seen = HashSet::new();
            seen.insert(primary_display_id);
            let active_secondary_ids: HashSet<u16> = display_ids
                .into_iter()
                .filter(|display_id| seen.insert(*display_id))
                .take(plan.active_secondary_count)
                .collect();
            retry_pending_inplace(&mut entries, &active_secondary_ids, &plan);
            let assignment = self.budget.rebalance_with_primary_and_eligibility(
                primary_display_id,
                entries.iter_mut().map(|(&id, entry)| {
                    let eligible = entry.pending_sync.is_none() && !entry.rebuild_retry_in_flight;
                    (id, &entry.runner, &mut entry.enc_cfg, eligible)
                }),
            );

            if can_spawn {
                let now = Instant::now();
                for (display_id, entry) in entries.iter_mut() {
                    let Some(pending) = entry.pending_sync.clone() else {
                        continue;
                    };
                    if (pending.codec == entry.requested_codec
                        && pending.prefer_hw == entry.prefer_hw
                        && !pending.requires_rebuild)
                        || entry.rebuild_retry_in_flight
                        || entry.next_rebuild_retry_at.is_some_and(|at| at > now)
                        || entry.cancel.is_cancelled()
                    {
                        continue;
                    }
                    let Some(runtime) = rebuild_runtime.clone() else {
                        continue;
                    };
                    let Some(peer) = retry_peer.clone() else {
                        continue;
                    };
                    if runtime.session_cancel.is_cancelled() {
                        continue;
                    }
                    let task_id = self.next_rebuild_task_id.fetch_add(1, Ordering::AcqRel);
                    entry.pending_sync = Some(pending.clone());
                    entry.active_rebuild_owner = Some(task_id);
                    entry.rebuild_retry_in_flight = true;
                    entry.next_rebuild_retry_at = None;
                    rebuild_jobs.push(SubordinateRebuildJob {
                        display_id: *display_id,
                        task_id,
                        previous_generation: entry.generation,
                        expected_config_generation: entry.config_generation,
                        pending,
                        runtime,
                        peer,
                        entry_cancel: entry.cancel.clone(),
                    });
                }
            }
            assignment
        };
        if let Some(peer) = peer {
            peer.apply_video_display_budget(&assignment);
        }
        rebuild_jobs
    }

    /// 启动单个有界后台重建；失败只在双代次仍匹配时记录退避，成功由公共提交函数重新激活副屏。
    fn spawn_rebuild_retry(&self, job: SubordinateRebuildJob) {
        let map = self.clone();
        tokio::spawn(async move {
            let display_id = job.display_id;
            let task_id = job.task_id;
            let entry_cancel = job.entry_cancel.clone();
            let session_cancel = job.runtime.session_cancel.clone();
            let result = map.rebuild_and_replace(job).await;
            if let Err(err) = result {
                if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                    map.clear_rebuild_owner(display_id, task_id);
                } else {
                    tracing::warn!(%err, display_id, "Secondary display background rebuild failed; waiting with backoff for the next rebalance");
                }
            }
        });
    }

    /// 兼容恢复、退订等无显式 peer 参数的入口，复用已绑定传输和最新真实主屏。
    pub(crate) fn rebalance(&self) {
        let peer = self
            .peer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(Weak::upgrade);
        self.rebalance_inner(peer.as_deref(), None);
    }

    /// 绑定同一会话的直连桥，保证多屏共享传输路径。
    pub(crate) fn attach_webrtc_bridge_slot(
        &mut self,
        slot: Arc<Mutex<Option<nndesk_transport::WebRtcHostBridge>>>,
    ) {
        self.webrtc_bridge = slot;
    }

    /// 为主屏与各拆出副屏分别按 `display_id` 分配严格连续递增的 `frame_seq` 并零拷贝同步入队：
    /// 每块屏幕维护独立单调序列，与主控端 `DisplayWireSeqTracker` 严格对齐，彻底根除多屏交错帧触发的虚假丢包与 IDR 风暴；
    /// 若浏览器会话正处于 WebRTC `1.8s` 首帧憋帧期则暂缓中继写入；若 `nndesk-media` 已就绪则 0 中继流量直发 P2P。
    pub(crate) fn send_sequenced_video_frame_owned(
        &self,
        peer: &IrohPeerTransport,
        mut header: nndesk_protocol::VideoFrameHeader,
        payload: Vec<u8>,
        runner_generation: u64,
    ) -> Result<(), AppError> {
        let runner_frame_seq = header.frame_seq;
        let display_id = header.display_id;
        if !self
            .cursor
            .accepts_video_frame(display_id, runner_generation)
        {
            return Ok(());
        }
        let maybe_bridge = self
            .webrtc_bridge
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut seqs = self
            .wire_seqs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self
            .cursor
            .accepts_video_frame(display_id, runner_generation)
        {
            return Ok(());
        }
        if !self
            .cursor
            .prepare_wire_frame(display_id, runner_generation, runner_frame_seq)
        {
            return Ok(());
        }
        if let Some(ref bridge) = maybe_bridge
            && bridge.should_hold_relay_video()
        {
            self.cursor
                .cancel_wire_frame(display_id, runner_generation, runner_frame_seq);
            return Ok(());
        }
        let entry = seqs.entry(display_id).or_insert(1);
        header.frame_seq = *entry;
        *entry = entry.saturating_add(1);
        let wire_frame_seq = header.frame_seq;
        let send_result = match maybe_bridge.as_ref() {
            Some(bridge) => match bridge.try_send_video_frame(&header, &payload) {
                Ok(true) => Ok(()),
                Ok(false) => {
                    let is_keepalive =
                        (header.flags & nndesk_protocol::FrameFlags::STILL_KEEPALIVE) != 0;
                    peer.try_enqueue_video_frame_owned(header, payload, is_keepalive)
                }
                Err(err) => Err(err),
            },
            None => {
                let is_keepalive =
                    (header.flags & nndesk_protocol::FrameFlags::STILL_KEEPALIVE) != 0;
                peer.try_enqueue_video_frame_owned(header, payload, is_keepalive)
            }
        };
        if let Err(err) = send_result {
            *entry = wire_frame_seq;
            self.cursor
                .cancel_wire_frame(display_id, runner_generation, runner_frame_seq);
            return Err(err);
        }
        let outcome = self.cursor.on_wire_frame(
            display_id,
            runner_generation,
            runner_frame_seq,
            wire_frame_seq,
        );
        drop(seqs);
        if outcome.display_switched {
            drop(self.restart_primary_cursor_pump());
        }
        if outcome.needs_capture_reconcile {
            self.cursor.lock().pending_capture_reconcile = true;
            self.cursor.reconcile_notify.notify_one();
        }
        Ok(())
    }

    /// 对指定 `display_id` 的从属运行器请求立即输出 IDR 关键帧，返回是否命中。
    pub(crate) fn request_idr_for(&self, display_id: u16) -> bool {
        if let Some(entry) = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
        {
            entry.runner.request_idr();
            true
        } else {
            false
        }
    }

    /// 对全部已订阅的从属副屏编码器广播 IDR 请求（供 `peer.set_on_idr_needed` 调用）。
    pub(crate) fn request_idr_all(&self) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for entry in guard.values() {
            entry.runner.request_idr();
        }
    }

    /// 订阅指定副屏 `display_id`：若已存在则仅补发 IDR，否则启动独立 `HostMediaRunner` 与 Plane 2 发送泵。
    /// 启动成功才提交拓扑；bridge 必须等锁内去重/取消检查、锁外权威 rebalance 完成后的 true 才转发。
    pub(crate) async fn subscribe_display(
        &self,
        deps: &HostRuntimeDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SubscribeDisplayRequest<'_>,
    ) -> Result<(), AppError> {
        let SubscribeDisplayRequest {
            display_id,
            codec,
            base_cfg,
            peer_caps,
            displays,
            prefer_hw,
        } = req;
        self.bind_rebuild_runtime(deps, peer, session_cancel);
        if self.request_idr_for(display_id) {
            return Ok(());
        }
        // 直接调用订阅入口同样受事务保护，媒体启动失败或取消时回滚未挂载临时绑定。
        let mut cursor_registration = self.provisional_cursor_guard(display_id);

        let (disp_w, disp_h) = displays
            .iter()
            .find(|d| d.id == display_id)
            .map_or((base_cfg.width, base_cfg.height), |d| (d.width, d.height));
        let mut enc_cfg = base_cfg.clone();
        enc_cfg.width = disp_w.min(peer_caps.max_width).max(64);
        enc_cfg.height = disp_h.min(peer_caps.max_height).max(64);
        let streams = self.inner.lock().unwrap_or_else(|p| p.into_inner()).len() + 2;
        self.budget.apply_share(&mut enc_cfg, streams);

        let mut effective_deps = deps.clone();
        effective_deps.prefer_hardware_encoder = prefer_hw;
        effective_deps.prefer_vram_zero_copy = effective_deps.prefer_vram_zero_copy && prefer_hw;

        let media_config = self.subordinate_media_config(display_id, enc_cfg.target_fps, peer);
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        // 异步构建前先保留唯一代次，退订后完成的订阅不得发布或复活。
        let generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
        let started = start_host_media_runner_with_meta(
            &effective_deps,
            codec,
            enc_cfg.clone(),
            peer_caps,
            media_config,
            pool,
            false,
        )
        .await?;
        if session_cancel.is_cancelled() {
            let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
            let mut runner = started.runner;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(deadline);
            })
            .await;
            return Err(AppError::Cancelled(
                "The session disconnected; cancelling the secondary display subscription"
                    .to_owned(),
            ));
        }
        let effective_codec = started.effective.codec;
        let effective = started.effective;
        let effective_cfg = started.encoder_config;
        let runner = started.runner;
        let cursor_snapshot = runner_cursor_snapshot(&runner);
        runner.request_idr();
        let recovery_rx = runner.encoder_recovery_receiver();
        let sub_cancel = session_cancel.child_token();
        let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let bridge_task = self.spawn_entry_bridge(
            display_id,
            generation,
            &runner,
            Arc::clone(peer),
            sub_cancel.clone(),
            reg_rx,
        );

        let entry = SubordinateEntry {
            runner,
            requested_codec: codec,
            requested_chroma: base_cfg.chroma,
            requested_color_depth: base_cfg.color_depth,
            codec: effective_codec,
            effective,
            prefer_hw,
            enc_cfg: effective_cfg,
            pending_sync: None,
            generation,
            config_generation: 1,
            active_rebuild_owner: None,
            rebuild_retry_in_flight: false,
            next_rebuild_retry_at: None,
            rebuild_retry_attempts: 0,
            peer_caps: peer_caps.clone(),
            displays: displays.to_vec(),
            cancel: sub_cancel.clone(),
            tasks: vec![bridge_task],
        };
        let duplicate = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if sub_cancel.is_cancelled() {
                Some(entry)
            } else if let Some(existing) = guard.get(&display_id) {
                existing.runner.request_idr();
                Some(entry)
            } else if self.attach_subordinate_runner(display_id, generation, cursor_snapshot) {
                guard.insert(display_id, entry);
                None
            } else {
                Some(entry)
            }
        };
        let committed = duplicate.is_none();
        self.rebalance();
        let _ = reg_tx.send(committed);
        if committed {
            let pump = self.spawn_subordinate_cursor_pump(display_id, sub_cancel.clone());
            if let Some(pump) = pump
                && let Some(entry) = self
                    .inner
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get_mut(&display_id)
            {
                entry.tasks.push(pump);
            }
        }
        if let Some(dup) = duplicate {
            stop_entry(dup, ShutdownDeadline::from_timeout(Duration::from_secs(2))).await;
        } else {
            self.spawn_subordinate_recovery_watcher(
                display_id,
                generation,
                sub_cancel,
                SubordinateRecoveryRuntime {
                    deps: deps.clone(),
                    peer: Arc::clone(peer),
                    session_cancel: session_cancel.clone(),
                },
                recovery_rx,
            );
        }
        cursor_registration.commit();
        Ok(())
    }

    /// 当主会话执行 `UpdateProfile` 或 `SetHardwareCodec` 时，同步热重配或平滑重建全部活跃从属副屏运行器。
    /// 原地重配与重建统一使用权威 plan 的 secondary 码率/帧率；暂停流使用 64 kbps 仅作为静默待命配置。
    /// 所有副屏都同步 Codec/HW/色彩/分辨率，暂停重建先置 paused，最终仍由权威 rebalance 决定活跃集合。
    pub(crate) async fn sync_all_runners(
        &self,
        deps: &HostRuntimeDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SyncSubordinatesRequest<'_>,
    ) {
        self.bind_rebuild_runtime(deps, peer, session_cancel);
        let mut display_ids: Vec<u16> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect();
        display_ids.sort_unstable();
        let plan = nndesk_domain::stream::plan_display_budgets(
            req.base_cfg.bitrate_kbps,
            display_ids.len() + 1,
            req.base_cfg.target_fps,
        );
        for (index, display_id) in display_ids.into_iter().enumerate() {
            let active_secondary = index < plan.active_secondary_count;
            // 显式用户请求是唯一目标来源；旧 pending 只允许后台重试，不得覆写本次 req。
            let sync_codec = req.codec;
            let sync_prefer_hw = req.prefer_hw;
            let sync_peer_caps = req.peer_caps.clone();
            let sync_displays = req.displays.to_vec();
            let mut next_cfg = req.base_cfg.clone();
            let (disp_w, disp_h) = sync_displays
                .iter()
                .find(|display| display.id == display_id)
                .map_or((next_cfg.width, next_cfg.height), |display| {
                    (display.width, display.height)
                });
            next_cfg.bitrate_kbps = secondary_sync_bitrate(active_secondary, &plan);
            next_cfg.target_fps = plan.secondary_fps;
            next_cfg.width = disp_w.min(sync_peer_caps.max_width).max(64);
            next_cfg.height = disp_h.min(sync_peer_caps.max_height).max(64);

            let (reconfigured_in_place, previous_generation, expected_config_generation, task_id) = {
                let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(entry) = guard.get_mut(&display_id) {
                    let generation = entry.generation;
                    entry.config_generation += 1;
                    let expected_config_generation = entry.config_generation;
                    entry.pending_sync = None;
                    reset_rebuild_retry(entry);
                    if entry.requested_codec == sync_codec && entry.prefer_hw == sync_prefer_hw {
                        tracing::trace!(
                            display_id,
                            effective_codec = ?entry.codec,
                            "The secondary display budget sync keeps the encoding currently in effect"
                        );
                        let mut inplace = next_cfg.clone();
                        let explicit_color_change = entry.requested_chroma != next_cfg.chroma
                            || entry.requested_color_depth != next_cfg.color_depth;
                        if !explicit_color_change {
                            // 例行预算同步保留本屏实际已降级的色彩。
                            inplace.chroma = entry.enc_cfg.chroma;
                            inplace.color_depth = entry.enc_cfg.color_depth;
                        }
                        let format_changed = entry.enc_cfg.chroma != inplace.chroma
                            || entry.enc_cfg.color_depth != inplace.color_depth;
                        let already_satisfied = entry.enc_cfg == inplace
                            && entry.requested_chroma == inplace.chroma
                            && entry.requested_color_depth == inplace.color_depth;
                        if already_satisfied {
                            entry.peer_caps = sync_peer_caps.clone();
                            entry.displays = sync_displays.clone();
                        } else {
                            if !active_secondary {
                                entry.runner.set_budget_paused(true);
                            }
                            match entry.runner.reconfigure(inplace.clone()) {
                                Ok(()) => {
                                    if explicit_color_change {
                                        entry.requested_chroma = inplace.chroma;
                                        entry.requested_color_depth = inplace.color_depth;
                                        entry.effective.chroma = inplace.chroma;
                                        entry.effective.color_depth = inplace.color_depth;
                                    }
                                    entry.peer_caps = sync_peer_caps.clone();
                                    entry.displays = sync_displays.clone();
                                    entry.enc_cfg = inplace;
                                    entry.pending_sync = None;
                                    reset_rebuild_retry(entry);
                                    if format_changed && active_secondary {
                                        entry.runner.request_idr();
                                    }
                                }
                                Err(err) => {
                                    entry.pending_sync = Some(PendingSubordinateSync::new(
                                        sync_codec,
                                        sync_prefer_hw,
                                        inplace.clone(),
                                        sync_peer_caps.clone(),
                                        sync_displays.clone(),
                                    ));
                                    entry.rebuild_retry_attempts = 1;
                                    entry.next_rebuild_retry_at =
                                        Some(Instant::now() + rebuild_retry_backoff(1));
                                    tracing::warn!(%err, display_id, "Secondary display reconfiguration failed; the full target was saved for a recovery retry");
                                }
                            }
                        }
                        (
                            true,
                            Some(generation),
                            Some(expected_config_generation),
                            None,
                        )
                    } else {
                        let desired = PendingSubordinateSync::new(
                            sync_codec,
                            sync_prefer_hw,
                            next_cfg.clone(),
                            sync_peer_caps.clone(),
                            sync_displays.clone(),
                        )
                        .with_requires_rebuild(true);
                        entry.pending_sync = Some(desired);
                        let task_id = self.next_rebuild_task_id.fetch_add(1, Ordering::AcqRel);
                        entry.active_rebuild_owner = Some(task_id);
                        entry.rebuild_retry_in_flight = true;
                        entry.runner.set_budget_paused(true);
                        (
                            false,
                            Some(generation),
                            Some(expected_config_generation),
                            Some(task_id),
                        )
                    }
                } else {
                    (true, None, None, None)
                }
            };
            if reconfigured_in_place {
                continue;
            }
            let Some(previous_generation) = previous_generation else {
                continue;
            };
            let Some(expected_config_generation) = expected_config_generation else {
                continue;
            };
            let Some(task_id) = task_id else {
                continue;
            };
            // 显式编码/软硬偏好变更时先构建替代运行器，失败则完整保留原健康副屏，
            // 不再先退订破坏既有画面；成功后再原子切换并回收旧实例。
            let mut effective_deps = deps.clone();
            effective_deps.prefer_hardware_encoder = sync_prefer_hw;
            effective_deps.prefer_vram_zero_copy =
                effective_deps.prefer_vram_zero_copy && sync_prefer_hw;
            let request = EncoderSelectionRequest::new(
                sync_codec,
                next_cfg.clone(),
                sync_prefer_hw,
                sync_peer_caps.supported_codecs.clone(),
                resolve_h264_profile_hint(&sync_peer_caps),
            );
            let media_config = self.subordinate_media_config(display_id, next_cfg.target_fps, peer);
            let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
            match start_host_media_runner_with_request(
                &effective_deps,
                request,
                media_config,
                pool,
                false,
            )
            .await
            {
                Ok(started) => {
                    started.runner.set_budget_paused(true);
                    let new_generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
                    let new_cancel = session_cancel.child_token();
                    let new_rx = started.runner.encoder_recovery_receiver();
                    let new_effective = started.effective;
                    let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
                    let bridge_task = self.spawn_entry_bridge(
                        display_id,
                        new_generation,
                        &started.runner,
                        Arc::clone(peer),
                        new_cancel.clone(),
                        reg_rx,
                    );
                    let replacement = Some(SubordinateEntry {
                        runner: started.runner,
                        requested_codec: sync_codec,
                        requested_chroma: next_cfg.chroma,
                        requested_color_depth: next_cfg.color_depth,
                        codec: new_effective.codec,
                        effective: new_effective,
                        prefer_hw: sync_prefer_hw,
                        enc_cfg: started.encoder_config,
                        pending_sync: None,
                        generation: new_generation,
                        config_generation: expected_config_generation,
                        active_rebuild_owner: None,
                        rebuild_retry_in_flight: false,
                        next_rebuild_retry_at: None,
                        rebuild_retry_attempts: 0,
                        peer_caps: sync_peer_caps.clone(),
                        displays: sync_displays.clone(),
                        cancel: new_cancel.clone(),
                        tasks: vec![bridge_task],
                    });
                    self.submit_candidate(CandidateSubmission {
                        display_id,
                        expected_runner_generation: previous_generation,
                        expected_config_generation,
                        task_id,
                        replacement,
                        new_cancel,
                        reg_tx,
                        runtime: SubordinateRecoveryRuntime {
                            deps: deps.clone(),
                            peer: Arc::clone(peer),
                            session_cancel: session_cancel.clone(),
                        },
                        recovery_rx: new_rx,
                    })
                    .await;
                }
                Err(err) => {
                    self.fail_rebuild_owner(
                        display_id,
                        task_id,
                        expected_config_generation,
                        PendingSubordinateSync::new(
                            sync_codec,
                            sync_prefer_hw,
                            next_cfg.clone(),
                            sync_peer_caps.clone(),
                            sync_displays.clone(),
                        )
                        .with_requires_rebuild(true),
                    );
                    tracing::warn!(%err, display_id, "Secondary display rebuild failed; the full target was saved and the original running encoder kept");
                }
            }
        }
        self.rebalance();
    }

    /// 当虚拟屏拔除或物理拓扑恢复后，自动清理不再存在于拓扑中的从属副屏采集运行器。
    /// 拔屏后立即归还连接带宽，无需等待线程退出。
    pub(crate) async fn prune_removed_displays(&self, active_ids: &HashSet<u16>) {
        self.cursor.prune_displays_not_in(active_ids);
        let stale: Vec<(u16, SubordinateEntry)> = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let keys: Vec<u16> = guard
                .keys()
                .copied()
                .filter(|id| !active_ids.contains(id))
                .collect();
            keys.into_iter()
                .filter_map(|id| guard.remove(&id).map(|entry| (id, entry)))
                .collect()
        };
        self.rebalance();
        for (display_id, entry) in stale {
            self.cursor.remove_display(display_id);
            stop_entry(
                entry,
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        }
    }

    /// 退订并回收指定 `display_id` 的从属副屏编码器与发送泵（幂等）。
    /// 覆盖主动退订、切屏以及虚拟屏移除三条归还路径。
    pub(crate) async fn unsubscribe_display(&self, display_id: u16) {
        let removed = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&display_id);
        // 即使媒体运行器从未安装，也必须无条件回收预登记副屏，避免幽灵项永久阻塞收敛。
        self.cursor.remove_display(display_id);
        if let Some(entry) = removed {
            self.rebalance();
            stop_entry(
                entry,
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        }
    }

    /// 会话关闭时并行回收全部从属副屏运行器。
    pub(crate) async fn shutdown_all(&self, deadline: ShutdownDeadline) {
        let entries: Vec<(u16, SubordinateEntry)> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .collect();
        for (display_id, entry) in entries {
            self.cursor.remove_display(display_id);
            stop_entry(entry, deadline).await;
        }
    }
}

async fn stop_entry(mut entry: SubordinateEntry, deadline: ShutdownDeadline) {
    entry.cancel.cancel();
    let remaining = deadline.remaining();
    let stop_runner = tokio::task::spawn_blocking(move || {
        let _ = entry.runner.shutdown(deadline);
    });
    if !remaining.is_zero() {
        let _ = tokio::time::timeout(remaining, stop_runner).await;
    }
    for mut handle in entry.tasks {
        let grace = deadline.remaining().min(Duration::from_millis(200));
        if !grace.is_zero() && tokio::time::timeout(grace, &mut handle).await.is_ok() {
            continue;
        }
        handle.abort();
    }
}

#[cfg(test)]
#[path = "../tests/units/subordinate_wave5.rs"]
mod subordinate_wave5_tests;
