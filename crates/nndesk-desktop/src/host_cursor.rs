//! 共用宿主光标状态、有界发布器与运行器身份；线缆发布和命令协调由 include 部分实现。
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use nndesk_application::{
    AppError, ControlMessage, CursorBackendCapabilities, CursorCaptureMode, CursorMode,
    CursorObservation, CursorStreamScope, FEAT_CURSOR_PRESENTATION, HostCursorCoordinator,
};
use nndesk_media::{
    CursorBoundaryFeed, CursorCaptureBoundary, CursorMailbox, HostCursorCommandHandle,
    HostMediaRunner,
};
use nndesk_protocol::CursorBitmap;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 光标模式控制端口同时暴露平台已应用状态，呈现边界不得与此混同。
pub(crate) trait CursorModeController {
    fn set_mode(&self, mode: CursorCaptureMode) -> Result<CursorCaptureMode, AppError>;
    fn applied_state(&self) -> (u64, CursorCaptureMode);
}

/// 判定对端扩展能力位，现代呈现与旧版形状不得同时发布。
pub(crate) fn peer_supports_cursor_presentation(feature_bits: u64) -> bool {
    feature_bits & FEAT_CURSOR_PRESENTATION != 0
}

/// 单个会话唯一的异步控制传输；返回值表示传输是否仍可继续服务后续消息。
pub type CursorTransport = Arc<
    dyn Fn(ControlMessage) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync + 'static,
>;

/// 会话级有界 FIFO 发布器句柄；生产者只在成功预留队列槽位后提交协调器回执。
#[derive(Clone)]
pub struct CursorPublisher {
    tx: mpsc::Sender<ControlMessage>,
    capacity_changed: Arc<Notify>,
    capacity_generation: Arc<(Mutex<u64>, Condvar)>,
    recovery_state: Arc<Mutex<Option<Weak<Mutex<CursorRegistryState>>>>>,
}

impl CursorPublisher {
    /// 构造队列两端，契约测试可直接控制接收侧以确定性模拟饱和和乱序。
    pub(crate) fn channel(capacity: usize) -> (Self, mpsc::Receiver<ControlMessage>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (
            Self {
                tx,
                capacity_changed: Arc::new(Notify::new()),
                capacity_generation: Arc::new((Mutex::new(0), Condvar::new())),
                recovery_state: Arc::new(Mutex::new(None)),
            },
            rx,
        )
    }

    /// 启动唯一串行消费者，取消会话或传输关闭时退出，不再派生独立补发任务。
    pub fn spawn(
        transport: CursorTransport,
        capacity: usize,
        cancel: CancellationToken,
    ) -> (Self, JoinHandle<()>) {
        let (publisher, mut rx) = Self::channel(capacity);
        let capacity_publisher = publisher.clone();
        let task = tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    _ = cancel.cancelled() => break,
                    message = rx.recv() => match message {
                        Some(message) => message,
                        None => break,
                    },
                };
                capacity_publisher.notify_capacity();
                if !transport(message).await {
                    break;
                }
            }
        });
        (publisher, task)
    }

    /// 等待唯一消费者释放槽位，避免饱和时忙等或丢弃尚未交付的形状与可见性。
    pub(crate) async fn wait_for_capacity(&self) {
        let notified = self.capacity_changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.tx.capacity() > 0 {
            return;
        }
        notified.await;
    }
}

include!("../../nndesk-host/src/session_cursor_capacity.rs");

/// 运行器替换时迁移的真实邮箱、同步边界 FIFO 和 Move不变身份。
#[derive(Clone)]
pub(crate) struct CursorRunnerSnapshot {
    pub(crate) mailbox: Arc<CursorMailbox>,
    pub(crate) boundary_feed: CursorBoundaryFeed,
    pub(crate) identity: u64,
    pub(crate) applied_revision: u64,
    pub(crate) applied_mode: CursorCaptureMode,
}

impl CursorRunnerSnapshot {
    /// 从真实运行器读取 Move 不变 ID、平台已应用状态和同步边界 Feed。
    pub(crate) fn from_runner(runner: &HostMediaRunner) -> Self {
        let (applied_revision, applied_mode) = runner.applied_cursor_capture_state();
        Self::from_parts(
            runner.cursor_mailbox(),
            runner.cursor_boundary_feed(),
            runner.runner_id(),
            applied_revision,
            applied_mode,
        )
    }

    /// 契约测试注入独立 Feed 和身份；初始已应用状态必须显式提供。
    pub(crate) fn from_parts(
        mailbox: Arc<CursorMailbox>,
        boundary_feed: CursorBoundaryFeed,
        identity: u64,
        applied_revision: u64,
        applied_mode: CursorCaptureMode,
    ) -> Self {
        Self {
            mailbox,
            boundary_feed,
            identity,
            applied_revision,
            applied_mode,
        }
    }
}

/// 在途捕获命令只跟踪平台命令目标；已编码帧边界由独立的呈现水位排序。
#[derive(Clone, Copy)]
pub(crate) struct InFlightCommand {
    pub(crate) target_mode: CursorCaptureMode,
}

/// 每流有界待呈现队列上限；视频发送前预留槽位，满时在转发前背压而非覆盖旧边界。
pub(crate) const MAX_PENDING_PRESENTATIONS: usize = 128;

/// 耐久待呈现事务；`wire_frame_seq == None` 表示仍在等待合格视频帧。
#[derive(Clone)]
pub(crate) struct PendingPresentation {
    pub(crate) requested_mode: CursorMode,
    pub(crate) actual_mode: CursorCaptureMode,
    pub(crate) revision: u64,
    pub(crate) first_runner_frame_seq: u64,
    pub(crate) wire_frame_seq: Option<u64>,
    /// 生产侧预编码帧序号；用于提交线缆序号或传输失败时精确回收本帧新增项。
    pub(crate) wire_runner_frame_seq: Option<u64>,
    pub(crate) runner_generation: u64,
    pub(crate) force_epoch: bool,
}

/// 每流耐久出版状态；呈现优先，强制快照失败后必须可独立重试。
#[derive(Default)]
pub(crate) struct PendingPublication {
    pub(crate) presentations: VecDeque<PendingPresentation>,
    pub(crate) needs_forced_snapshot: bool,
}

pub(crate) struct CursorStreamState {
    pub(crate) coordinator: HostCursorCoordinator,
    pub(crate) backend_label: String,
    pub(crate) requested_mode: CursorMode,
    pub(crate) applied_revision: u64,
    pub(crate) applied_mode: CursorCaptureMode,
    pub(crate) in_flight: Option<InFlightCommand>,
    pub(crate) presented: CursorCaptureBoundary,
    pub(crate) presented_requested_mode: CursorMode,
    pub(crate) presented_privacy_active: bool,
    pub(crate) presented_wire_frame_seq: u64,
    pub(crate) mailbox: Option<Arc<CursorMailbox>>,
    pub(crate) boundary_feed: Option<CursorBoundaryFeed>,
    pub(crate) runner_identity: u64,
    pub(crate) runner_generation: u64,
    pub(crate) publication: PendingPublication,
    /// 已完成 FIFO 预留但尚未提交线缆序号的 runner 帧；防止发送期间重复排空或扩容。
    pub(crate) prepared_wire_frame_seq: Option<u64>,
    pub(crate) prepared_wire_generation: u64,
    /// 本帧从 Feed 排空的边界；传输取消时按原顺序归还，提交成功后随队列保留。
    pub(crate) prepared_wire_boundaries: Vec<CursorCaptureBoundary>,
    /// 本条流当前运行器已确认收敛到的策略代次。
    pub(crate) reconciled_policy_revision: u64,
    /// 替换代次已通过传输的预留；保留到旧回调提交或取消，不阻塞新代次。
    pub(crate) superseded_preparations: Vec<PreparedWireReservation>,
    /// 128 项满载时替换运行器的初始所有权呈现，绝不因队列满而丢失。
    pub(crate) pending_initial_presentation: Option<PendingPresentation>,
    pub(crate) last_observation: Option<CursorObservation>,
    pub(crate) cached_shape: Option<(u64, Arc<CursorBitmap>)>,
}

impl CursorStreamState {
    /// 按后端能力创建流状态，分别保存请求、平台应用和最后呈现三类值。
    fn new(
        scope: CursorStreamScope,
        requested_mode: CursorMode,
        backend_label: &str,
        view_only: bool,
        peer_supported: bool,
        privacy_active: bool,
    ) -> Self {
        let mut coordinator = HostCursorCoordinator::new(
            scope,
            requested_mode,
            CursorBackendCapabilities::for_backend_label(backend_label),
            view_only,
        );
        coordinator.set_peer_supports_cursor_presentation(peer_supported);
        let planned = coordinator
            .plan_capture_mode(requested_mode, privacy_active)
            .capture_mode;
        Self {
            coordinator,
            backend_label: backend_label.to_owned(),
            requested_mode,
            applied_revision: 0,
            applied_mode: planned,
            in_flight: None,
            presented: CursorCaptureBoundary {
                revision: 0,
                capture_mode: planned,
                first_runner_frame_seq: 1,
            },
            presented_requested_mode: requested_mode,
            presented_privacy_active: privacy_active,
            presented_wire_frame_seq: 0,
            mailbox: None,
            boundary_feed: None,
            runner_identity: 0,
            runner_generation: 0,
            publication: PendingPublication::default(),
            prepared_wire_frame_seq: None,
            prepared_wire_generation: 0,
            prepared_wire_boundaries: Vec::new(),
            reconciled_policy_revision: 0,
            superseded_preparations: Vec::new(),
            pending_initial_presentation: None,
            last_observation: None,
            cached_shape: None,
        }
    }

    /// 非破坏性读取完整快照，耐久重试不得提前确认 mailbox 的脏标记。
    pub(crate) fn snapshot(&self) -> Option<CursorObservation> {
        let mut observation = self
            .mailbox
            .as_ref()
            .and_then(|mailbox| mailbox.snapshot())
            .or_else(|| self.last_observation.clone())?;
        if observation.shape.is_none()
            && let Some((shape_id, shape)) = &self.cached_shape
            && *shape_id == observation.shape_id
        {
            observation.shape = Some(Arc::clone(shape));
        }
        Some(observation)
    }

    /// 缓存当前代次观察，供能力补发和帧边界快照使用。
    pub(crate) fn cache_observation(&mut self, observation: &CursorObservation) {
        if let Some(shape) = &observation.shape {
            self.cached_shape = Some((observation.shape_id, Arc::clone(shape)));
        }
        self.last_observation = Some(observation.clone());
    }
}

pub(crate) struct PendingDisplaySwitch {
    pub(crate) display_id: u16,
    pub(crate) backend_label: String,
    pub(crate) binding_generation: u64,
    pub(crate) runner_generation: u64,
    pub(crate) snapshot: CursorRunnerSnapshot,
}

#[derive(Default)]
pub(crate) struct CursorRegistryState {
    pub(crate) primary_display_id: Option<u16>,
    pub(crate) primary: Option<CursorStreamState>,
    pub(crate) displays: HashMap<u16, CursorStreamState>,
    pub(crate) peer_supported: bool,
    pub(crate) privacy_active: bool,
    pub(crate) view_only: bool,
    pub(crate) next_binding_generation: u64,
    pub(crate) publisher: Option<CursorPublisher>,
    pub(crate) pending_display_switch: Option<PendingDisplaySwitch>,
    /// 待切屏期间被延迟的捕获命令必须在目标首帧安装后针对新绑定重放。
    pub(crate) pending_capture_reconcile: bool,
    /// 单调递增的期望捕获策略代次；策略变更与主屏运行器安装都会推进。
    pub(crate) desired_policy_revision: u64,
}

/// 主屏初始化参数包；保持配置项显式，避免组合根出现易错的长参数列表。
pub(crate) struct PrimaryCursorConfig<'a> {
    pub(crate) display_id: u16,
    pub(crate) binding_generation: u64,
    pub(crate) requested_mode: CursorMode,
    pub(crate) backend_label: &'a str,
    pub(crate) view_only: bool,
    pub(crate) peer_supported: bool,
    pub(crate) privacy_active: bool,
}

/// 主屏及所有副屏共享的光标协商、耐久发布和运行器代次注册表。
#[derive(Clone)]
pub(crate) struct HostCursorRegistry {
    pub(crate) state: Arc<Mutex<CursorRegistryState>>,
    pub(crate) changed: Arc<Notify>,
    pub(crate) reconcile_notify: Arc<Notify>,
}

impl Default for HostCursorRegistry {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(CursorRegistryState::default())),
            changed: Arc::new(Notify::new()),
            reconcile_notify: Arc::new(Notify::new()),
        }
    }
}

impl HostCursorRegistry {
    /// 恢复互斥锁中毒状态，媒体热路径不因调用方 panic 永久拒绝服务。
    pub(crate) fn lock(&self) -> MutexGuard<'_, CursorRegistryState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 在状态锁内定位主屏或指定副屏，避免重复的显示器分支逻辑。
    pub(crate) fn stream_mut(
        state: &mut CursorRegistryState,
        display_id: u16,
    ) -> Option<&mut CursorStreamState> {
        if state.primary_display_id == Some(display_id) {
            state.primary.as_mut()
        } else {
            state.displays.get_mut(&display_id)
        }
    }

    /// 只读定位当前流，供代次检查和快照读取复用。
    pub(crate) fn stream_ref(
        state: &CursorRegistryState,
        display_id: u16,
    ) -> Option<&CursorStreamState> {
        if state.primary_display_id == Some(display_id) {
            state.primary.as_ref()
        } else {
            state.displays.get(&display_id)
        }
    }

    /// 配置主屏协商状态并返回应写入首帧采集配置的计划形态。
    pub(crate) fn configure_primary(&self, config: PrimaryCursorConfig<'_>) -> CursorCaptureMode {
        let PrimaryCursorConfig {
            display_id,
            binding_generation,
            requested_mode,
            backend_label,
            view_only,
            peer_supported,
            privacy_active,
        } = config;
        let mut state = self.lock();
        state.peer_supported = peer_supported;
        state.privacy_active = privacy_active;
        state.view_only = view_only;
        state.primary_display_id = Some(display_id);
        state.next_binding_generation = state
            .next_binding_generation
            .max(binding_generation.saturating_add(1));
        let stream = CursorStreamState::new(
            CursorStreamScope::Display {
                display_id,
                binding_generation,
            },
            requested_mode,
            backend_label,
            view_only,
            peer_supported,
            privacy_active,
        );
        let planned = stream.applied_mode;
        state.primary = Some(stream);
        state.pending_display_switch = None;
        state.pending_capture_reconcile = false;
        planned
    }

    /// 为副屏分配稳定绑定代次；重建复用代次，退订后重新订阅才分配新代次。
    pub(crate) fn prepare_display(
        &self,
        display_id: u16,
        requested_mode: CursorMode,
        backend_label: &str,
    ) -> (CursorCaptureMode, bool) {
        let mut state = self.lock();
        let privacy_active = state.privacy_active;
        let view_only = state.view_only;
        let peer_supported = state.peer_supported;
        if let Some(stream) = Self::stream_mut(&mut state, display_id) {
            let changed = stream.requested_mode != requested_mode;
            stream.requested_mode = requested_mode;
            let planned = stream
                .coordinator
                .plan_capture_mode(requested_mode, privacy_active)
                .capture_mode;
            if changed && stream.mailbox.is_none() {
                stream.applied_mode = planned;
            }
            if changed {
                state.desired_policy_revision = state.desired_policy_revision.saturating_add(1);
                state.pending_capture_reconcile = true;
                self.reconcile_notify.notify_one();
            }
            return (planned, changed);
        }
        state.next_binding_generation = state.next_binding_generation.saturating_add(1).max(1);
        let binding_generation = state.next_binding_generation;
        let stream = CursorStreamState::new(
            CursorStreamScope::Display {
                display_id,
                binding_generation,
            },
            requested_mode,
            backend_label,
            view_only,
            peer_supported,
            privacy_active,
        );
        let planned = stream.applied_mode;
        state.displays.insert(display_id, stream);
        if state.desired_policy_revision > 0 {
            state.pending_capture_reconcile = true;
            self.reconcile_notify.notify_one();
        }
        (planned, true)
    }

    /// 返回主屏显示器 ID，供主屏邮箱泵和重建路径定位同一流。
    pub(crate) fn primary_display_id(&self) -> Option<u16> {
        self.lock().primary_display_id
    }

    /// 返回当前 runner 代次，视频桥和泵必须携带该值，过期回调一律拒绝。
    pub(crate) fn runner_generation(&self, display_id: u16) -> Option<u64> {
        let state = self.lock();
        Self::stream_ref(&state, display_id).map(|stream| stream.runner_generation)
    }

    /// 将全局 Profile 的光标模式传播到主屏和全部副屏，返回是否确有变化。
    pub(crate) fn set_requested_mode(&self, requested_mode: CursorMode) -> bool {
        let mut state = self.lock();
        let mut changed = false;
        if let Some(stream) = state.primary.as_mut() {
            changed |= stream.requested_mode != requested_mode;
            stream.requested_mode = requested_mode;
        }
        for stream in state.displays.values_mut() {
            changed |= stream.requested_mode != requested_mode;
            stream.requested_mode = requested_mode;
        }
        state.desired_policy_revision = state.desired_policy_revision.saturating_add(1);
        state.pending_capture_reconcile = true;
        drop(state);
        self.changed.notify_one();
        self.reconcile_notify.notify_one();
        changed
    }

    /// 更新物理隐私状态；只有实际变化才触发主副屏重新规划。
    pub(crate) fn set_privacy_active(&self, active: bool) -> bool {
        let mut state = self.lock();
        let changed = state.privacy_active != active;
        state.privacy_active = active;
        state.desired_policy_revision = state.desired_policy_revision.saturating_add(1);
        state.pending_capture_reconcile = true;
        drop(state);
        self.changed.notify_one();
        self.reconcile_notify.notify_one();
        changed
    }

    /// 绑定会话唯一发布器并唤醒耐久待发表的泵。
    pub(crate) fn attach_publisher(&self, publisher: CursorPublisher) {
        publisher.attach_recovery(Arc::downgrade(&self.state));
        self.lock().publisher = Some(publisher);
        self.changed.notify_one();
    }
}

include!("../../nndesk-host/src/session_cursor_reconciliation.rs");
include!("../../nndesk-host/src/session_cursor_publication.rs");
include!("../../nndesk-host/src/session_cursor_wire.rs");
include!("../../nndesk-host/src/session_cursor.rs");
include!("../../nndesk-host/src/session_cursor_primary_attach.rs");
