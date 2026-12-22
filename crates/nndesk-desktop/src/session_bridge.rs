//! 远程桌面会话窗口命令桥接结构体与生命周期管理（`DesktopSessionBridge`）：
//! - 精确绑定会话专属 `SessionWindowTarget`（彻底废除易误伤其他窗口的 `GetForegroundWindow()`）；
//! - 锁鼠态由 `PointerLockHandle` 硬件原始位移（Win32 `WM_INPUT` / macOS `CGAssociate` / X11 `XI_RawMotion`）直推
//!   `mouse_move_tx` 并屏蔽 GPUI 窗口坐标相减回跳，实现无限 360° 丝滑旋转。
//!
//! @author kongweiguang

#[path = "session_bridge_commands.rs"]
mod commands;
#[path = "session_bridge_ext.rs"]
mod ext;
#[path = "session_bridge_hook_policy.rs"]
mod hook_policy;
#[path = "mouse_coalescer.rs"]
pub mod mouse_coalescer;
#[path = "session_bridge_native_cursor.rs"]
mod native_cursor;
#[path = "session_bridge_os.rs"]
mod os_state;

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use crossbeam_channel::Sender;
use nndesk_application::{ControlMessage, ReliableInputEvent};
use nndesk_domain::AccessMode;
use nndesk_ui::{SystemControlAck, UiAppBridge};
use tokio::sync::mpsc;
use tracing::warn;

pub use mouse_coalescer::{CoalescedMouseEvent, MouseMoveCoalescer};
use os_state::control_message_to_system_kind;
pub use os_state::{
    hidden_cursor_owner_count, is_gui_thread, is_real_gui_thread,
    last_native_cursor_visibility_result, native_hide_failed, native_hide_supported,
    next_native_cursor_visibility_sequence, record_gui_thread,
    record_native_cursor_visibility_result, run_macos_cursor_depth_op,
    run_show_cursor_visibility_op, sync_system_cursor_visibility,
};

pub use hook_policy::HookModifierPolicySnapshot;
use hook_policy::session_modifier_policy;
pub use native_cursor::{
    DEFAULT_MAX_NATIVE_RESTORE_RETRY_TICKS, NativeCursorRestoreRuntime,
    NativeCursorVisibilityState, NativeRestoreRetrySlotGuard, RestoreRetryStep,
    SharedNativeCursorRestoreCoordinator,
};
use native_cursor::{DEFAULT_NATIVE_RESTORE_RETRY_INTERVAL, run_native_restore_retry_task};

use crate::{
    port_forward_runtime::PortForwardRuntime,
    runtime::WindowCommand,
    transfer_manager::TransferManager,
    viewer_session::LiveViewerSession,
    win_cursor_lock::{PointerLockHandle, new_pointer_lock_handle_with_callback},
    win_key_hook::{
        HookLocalAction, KeyboardCaptureMode, KeyboardHookHandle, prepare_hook_event_for_policy,
        register_keyboard_capture_hook,
    },
    win_taskbar_identity::{
        assign_session_window_taskbar_identity, clear_session_window_taskbar_identity,
    },
    win_window_ops::{SessionWindowTarget, clear_saved_mini_window_rect},
};

const RELIABLE_INPUT_QUEUE_CAPACITY: usize = 512;

/// 测试专用光标运行时及共享协调器；生产构造路径始终传入 `None`。
type CursorRuntimeOverride = (
    Arc<dyn NativeCursorRestoreRuntime>,
    Arc<SharedNativeCursorRestoreCoordinator>,
);

/// 最近一次由桌面桥接登记的生产窗口命令通道与 tokio 运行时句柄。
///
/// P2-02：进程级恢复协调器不持有具体桥接实例，通过本进程级绑定向 GPUI 主线程
/// 派发 `SyncSystemCursorVisibility` 并在仍存活的应用运行时上调度重试任务。
struct ProductionCursorBinding {
    window_cmd_tx: Option<Sender<WindowCommand>>,
    runtime: tokio::runtime::Handle,
}

/// 进程级生产光标运行环境绑定槽（由每个桥接构建时登记）。
static PRODUCTION_CURSOR_BINDING: Mutex<Option<ProductionCursorBinding>> = Mutex::new(None);

/// 登记当前桥接的生产光标运行环境：带窗口命令通道的桥接总是更新命令发送端
/// 与运行时句柄；仅无通道（无头）桥接在尚未登记时初始化。
fn register_production_cursor_binding(
    window_cmd_tx: &Option<Sender<WindowCommand>>,
    runtime: &tokio::runtime::Handle,
) {
    let mut slot = PRODUCTION_CURSOR_BINDING
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    match slot.as_mut() {
        Some(binding) if window_cmd_tx.is_some() => {
            binding.window_cmd_tx = window_cmd_tx.clone();
            binding.runtime = runtime.clone();
        }
        Some(_) => {}
        None => {
            *slot = Some(ProductionCursorBinding {
                window_cmd_tx: window_cmd_tx.clone(),
                runtime: runtime.clone(),
            });
        }
    }
}

/// 进程级共享原生光标恢复协调器单例（首次构建桥接时初始化）。
///
/// P2-02：生命周期独立于任何单个 `DesktopSessionBridge`，最后关闭的窗口遗留的
/// 挂起恢复与重试任务继续由本协调器推进直至 OS 确认光标恢复可见。
static SHARED_NATIVE_CURSOR_RESTORE_COORDINATOR: OnceLock<
    Arc<SharedNativeCursorRestoreCoordinator>,
> = OnceLock::new();

/// 获取/初始化进程级共享原生光标恢复协调器。
fn shared_native_cursor_restore_coordinator() -> Arc<SharedNativeCursorRestoreCoordinator> {
    Arc::clone(SHARED_NATIVE_CURSOR_RESTORE_COORDINATOR.get_or_init(|| {
        SharedNativeCursorRestoreCoordinator::new(Arc::new(ProductionNativeCursorRuntime))
    }))
}

/// 生产原生光标可见性运行环境适配器（P2-01/P2-02）：将真实 OS 同步、进程级持有者计数、
/// 结果槽与 `WindowCommand::SyncSystemCursorVisibility` 派发接入共享状态机与协调器。
struct ProductionNativeCursorRuntime;

impl NativeCursorRestoreRuntime for ProductionNativeCursorRuntime {
    /// 以已登记的 GPUI 主线程 ID 判断是否可直接同步执行。
    fn is_direct_thread(&self) -> bool {
        os_state::is_gui_thread()
    }

    /// 进程级隐藏持有者计数加一，返回递增前值（直接复用 OS 模块原子计数）。
    fn increment_owners(&self) -> usize {
        os_state::HIDDEN_CURSOR_OWNERS.fetch_add(1, Ordering::AcqRel)
    }

    /// 进程级隐藏持有者计数减一，返回递减前值（`1` 表示归零）。
    fn decrement_owners(&self) -> usize {
        os_state::decrement_hidden_cursor_owners()
    }

    /// 当前进程级隐藏持有者数量。
    fn owner_count(&self) -> usize {
        os_state::hidden_cursor_owner_count()
    }

    /// 最近一次原生隐藏是否已确认失败。
    fn hide_failed(&self) -> bool {
        os_state::native_hide_failed()
    }

    /// 在当前线程同步执行一次原生可见性同步（内部会分配序号并写入结果槽）。
    fn execute_sync_direct(&self) -> bool {
        os_state::sync_system_cursor_visibility()
    }

    /// 向 GUI 线程派发一次异步同步命令；读取进程级登记的窗口命令通道。
    fn dispatch_gui_sync(&self) -> bool {
        let tx = PRODUCTION_CURSOR_BINDING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|binding| binding.window_cmd_tx.clone());
        let Some(tx) = tx else {
            return false;
        };
        tx.send(WindowCommand::SyncSystemCursorVisibility).is_ok()
    }

    /// 读取最近一次原生可见性执行结果。
    fn last_result(&self) -> Option<(bool, bool, u64)> {
        os_state::last_native_cursor_visibility_result()
    }

    /// 分配下一个单调递增序号。
    fn next_sequence(&self) -> u64 {
        os_state::next_native_cursor_visibility_sequence()
    }

    /// 在进程级登记的 tokio 运行时上启动生产重试任务（定时循环 + RAII 槽位守卫），
    /// 任务持有共享协调器 `Arc`，不会因单个桥接销毁而中断。
    fn spawn_restore_retry(
        &self,
        coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
        generation: u64,
        cancel: tokio_util::sync::CancellationToken,
        min_result_seq: u64,
    ) {
        let runtime = PRODUCTION_CURSOR_BINDING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|binding| binding.runtime.clone());
        let Some(runtime) = runtime else {
            return;
        };
        runtime.spawn(async move {
            run_native_restore_retry_task(
                coordinator,
                generation,
                cancel,
                min_result_seq,
                DEFAULT_NATIVE_RESTORE_RETRY_INTERVAL,
            )
            .await;
        });
    }
}

/// 可靠输入序列屏障门控：钩子队列满溢时推进 epoch 并挂起屏障，泵端丢弃旧 epoch 事件后强制全释放。
#[derive(Debug, Default)]
pub struct ReliableInputSequenceGate {
    epoch: AtomicU64,
    barrier_pending: AtomicBool,
}

impl ReliableInputSequenceGate {
    /// 构造初始 epoch=0 且无待处理屏障的门控。
    pub fn new() -> Self {
        Self::default()
    }

    /// 读取当前入队事件应携带的 epoch 快照。
    pub fn snapshot_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// 队列满溢时推进 epoch 并登记强制键鼠释放屏障，使旧 epoch 队列事件全部失效。
    pub fn mark_overflow(&self) -> u64 {
        self.barrier_pending.store(true, Ordering::Release);
        self.epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// 若存在待执行屏障则原子消费并返回当前 epoch。
    pub fn take_barrier(&self) -> Option<u64> {
        self.barrier_pending
            .swap(false, Ordering::AcqRel)
            .then(|| self.epoch.load(Ordering::Acquire))
    }

    /// 判断指定 epoch 的入队事件是否已过期（必须丢弃以避免屏障后重建按住键）。
    pub fn is_stale(&self, item_epoch: u64) -> bool {
        item_epoch < self.snapshot_epoch()
    }

    /// 当前是否存在尚未被泵消费的屏障标记。
    pub fn barrier_pending(&self) -> bool {
        self.barrier_pending.load(Ordering::Acquire)
    }
}

pub(super) enum ReliableInputQueueItem {
    Input {
        event: ReliableInputEvent,
        epoch: u64,
        /// 该事件是粘贴触发键：泵端必须在同一 FIFO 位置先完成剪贴板抢同步再发送，
        /// 彻底消除“超时后的后台读取晚于 `V Pressed` 入队”与“队满把两者拆到两个 epoch”的竞态。
        pre_paste: bool,
    },
    ReleaseAllModifiers {
        epoch: u64,
    },
}

impl ReliableInputQueueItem {
    /// 返回入队时携带的序列 epoch，用于泵端识别满溢屏障前的陈旧事件。
    fn epoch(&self) -> u64 {
        match self {
            Self::Input { epoch, .. } | Self::ReleaseAllModifiers { epoch } => *epoch,
        }
    }
}

/// 实现 `SessionCommandBridge`，驱动单会话或单连接副屏窗口的输入、窗口控制、多屏拆窗与工具路由。
pub struct DesktopSessionBridge {
    pub(crate) session: Arc<LiveViewerSession>,
    pub(crate) secondary_display_id: Option<u16>,
    pub(crate) window_cmd_tx: Option<Sender<WindowCommand>>,
    pub(crate) transfer_manager: Option<Arc<TransferManager>>,
    pub(super) port_forward_runtime: Option<Arc<PortForwardRuntime>>,
    pub(super) ui_bridge: Option<Arc<dyn UiAppBridge>>,
    pub(super) window_target: Mutex<Option<SessionWindowTarget>>,
    pub(super) reliable_input_tx: mpsc::Sender<ReliableInputQueueItem>,
    pub(super) input_sequence: Arc<ReliableInputSequenceGate>,
    pub(super) mouse_coalescer: Arc<MouseMoveCoalescer>,
    pub(super) pending_release_all: Arc<AtomicBool>,
    /// GPUI 直发路径的待执行抢同步标记：由 `pre_paste_clipboard_sync` 置位，
    /// 下一条可靠输入入队时与之合并成同一个 FIFO 项，保证与钩子路径同构且严格保序。
    pub(super) pending_pre_paste: AtomicBool,
    pub(super) hook_generation: AtomicU64,
    /// 钩子线程无锁读取的修饰键映射策略快照：由 GPUI 侧 `set_hook_modifier_policy` 维护，
    /// 与 `InputBridge::modifier_policy` 同源，保证 Windows→macOS `Ctrl↔Command` 对钩子同样生效。
    pub(super) hook_modifier_policy: Arc<HookModifierPolicySnapshot>,
    pub(super) keyboard_hook: KeyboardHookHandle,
    pub(super) pointer_lock: PointerLockHandle,
    /// P2-01：原生系统光标可见性状态机（挂起恢复、引用计数与有界重试共用）。
    pub(super) native_cursor_visibility: Arc<NativeCursorVisibilityState>,
    pub(super) local_display_probed: AtomicBool,
    pub(super) last_seen_ack_seq: AtomicU64,
    /// 带序号系统控制回执独立游标，避免与旧版回执共用游标时跳号或重复提交。
    pub(super) last_seen_tracked_ack_seq: AtomicU64,
    /// 会话级安全反馈游标：每个窗口独立读取不可变结果，不会抢占其它窗口反馈。
    pub(super) last_seen_security_feedback_seq: AtomicU64,
    /// 手动重连异步任务早期失败的一次性错误槽，由 UI 通过 `take_reconnect_error` 消费。
    pub(super) reconnect_error: Arc<Mutex<Option<String>>>,
}

impl DesktopSessionBridge {
    /// 绑定指定 `LiveViewerSession` 创建独立命令桥接句柄（兼容无窗口单元测试）。
    pub fn new(session: Arc<LiveViewerSession>) -> Arc<Self> {
        Self::build(session, None, None, None, None, None)
    }

    /// 绑定桌面组合根窗口命令通道与文件传输追踪器（主会话窗默认构造入口）。
    pub fn with_desktop_hooks(
        session: Arc<LiveViewerSession>,
        window_cmd_tx: Sender<WindowCommand>,
        transfer_manager: Arc<TransferManager>,
    ) -> Arc<Self> {
        Self::build(
            session,
            None,
            Some(window_cmd_tx),
            Some(transfer_manager),
            None,
            None,
        )
    }

    /// 测试专用构造入口：注入成功/失败可控的光标运行时与共享协调器，避免无头 CI 触碰真实 OS。
    ///
    /// 该入口仅用于外部集成测试；生产组合并不使用它，真实 `DISPLAY`/Window System 检查保持不变。
    #[doc(hidden)]
    pub fn with_desktop_hooks_and_cursor_runtime_for_test(
        session: Arc<LiveViewerSession>,
        window_cmd_tx: Sender<WindowCommand>,
        transfer_manager: Arc<TransferManager>,
        runtime: Arc<dyn NativeCursorRestoreRuntime>,
        coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
    ) -> Arc<Self> {
        Self::build_with_cursor_runtime(
            session,
            None,
            Some(window_cmd_tx),
            Some(transfer_manager),
            None,
            None,
            Some((runtime, coordinator)),
        )
    }

    /// 绑定主会话窗或单连接拆出副屏窗口（`secondary_display_id`）及端口映射计数引用。
    pub fn with_desktop_hooks_for_display(
        session: Arc<LiveViewerSession>,
        secondary_display_id: Option<u16>,
        window_cmd_tx: Sender<WindowCommand>,
        transfer_manager: Arc<TransferManager>,
        port_forward_runtime: Arc<PortForwardRuntime>,
    ) -> Arc<Self> {
        Self::build(
            session,
            secondary_display_id,
            Some(window_cmd_tx),
            Some(transfer_manager),
            Some(port_forward_runtime),
            None,
        )
    }

    /// 完整绑定主/副屏窗口通道、文件传输、端口映射运行时与 `UiAppBridge`（供远控窗内聚管理端口映射规则与剪贴板）。
    pub fn with_desktop_hooks_and_ui_for_display(
        session: Arc<LiveViewerSession>,
        secondary_display_id: Option<u16>,
        window_cmd_tx: Sender<WindowCommand>,
        transfer_manager: Arc<TransferManager>,
        port_forward_runtime: Arc<PortForwardRuntime>,
        ui_bridge: Arc<dyn UiAppBridge>,
    ) -> Arc<Self> {
        Self::build(
            session,
            secondary_display_id,
            Some(window_cmd_tx),
            Some(transfer_manager),
            Some(port_forward_runtime),
            Some(ui_bridge),
        )
    }

    /// 在 GPUI 窗口创建线程绑定精确原生窗口句柄，供置顶/透明度/小窗模式、统一任务栏分组 ID 与 Win32 `WM_INPUT` 硬件锁鼠使用。
    pub fn attach_window_on_gui_thread(&self, target: SessionWindowTarget) {
        self.pointer_lock.attach_window_on_gui_thread(&target);
        if target.win32_hwnd.is_some()
            && let Err(err) = assign_session_window_taskbar_identity(&target)
        {
            warn!(
                "Failed to set the unified taskbar group AppUserModelID for the remote control session window: {err}"
            );
        }
        self.hook_generation.fetch_add(1, Ordering::AcqRel);
        *self.window_target.lock().unwrap_or_else(|p| p.into_inner()) = Some(target);
    }

    /// 所有生产构造器共用的默认装配路径，显式排除测试运行时覆盖。
    fn build(
        session: Arc<LiveViewerSession>,
        secondary_display_id: Option<u16>,
        window_cmd_tx: Option<Sender<WindowCommand>>,
        transfer_manager: Option<Arc<TransferManager>>,
        port_forward_runtime: Option<Arc<PortForwardRuntime>>,
        ui_bridge: Option<Arc<dyn UiAppBridge>>,
    ) -> Arc<Self> {
        Self::build_with_cursor_runtime(
            session,
            secondary_display_id,
            window_cmd_tx,
            transfer_manager,
            port_forward_runtime,
            ui_bridge,
            None,
        )
    }

    /// 装配命令桥接；仅测试覆盖可替换光标运行时，其余输入、窗口和会话逻辑完全共用。
    fn build_with_cursor_runtime(
        session: Arc<LiveViewerSession>,
        secondary_display_id: Option<u16>,
        window_cmd_tx: Option<Sender<WindowCommand>>,
        transfer_manager: Option<Arc<TransferManager>>,
        port_forward_runtime: Option<Arc<PortForwardRuntime>>,
        ui_bridge: Option<Arc<dyn UiAppBridge>>,
        cursor_runtime: Option<CursorRuntimeOverride>,
    ) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel::<ReliableInputQueueItem>(RELIABLE_INPUT_QUEUE_CAPACITY);
        let pending_release_all = Arc::new(AtomicBool::new(false));
        let input_sequence = Arc::new(ReliableInputSequenceGate::new());
        let bridge_slot: Arc<OnceLock<Weak<DesktopSessionBridge>>> = Arc::new(OnceLock::new());
        let orch = Arc::clone(&session.orchestrator);
        let release_flag = Arc::clone(&pending_release_all);
        let sequence_for_pump = Arc::clone(&input_sequence);
        let bridge_slot_for_pump = Arc::clone(&bridge_slot);
        session.runtime.spawn(async move {
            let mut deferred: VecDeque<ReliableInputQueueItem> = VecDeque::new();
            loop {
                let item = match deferred.pop_front() {
                    Some(item) => item,
                    None => match rx.recv().await {
                        Some(item) => item,
                        None => break,
                    },
                };
                let latest = sequence_for_pump.snapshot_epoch();
                let barrier = sequence_for_pump.take_barrier();
                if barrier.is_some() || item.epoch() < latest {
                    // 满溢屏障：丢弃所有旧 epoch 入队事件，保留新 epoch 事件待屏障后执行，
                    // 避免陈旧按住事件在释放屏障后重建卡键。
                    while let Ok(next) = rx.try_recv() {
                        if next.epoch() >= latest {
                            deferred.push_back(next);
                        }
                    }
                    let _ = orch.release_all_modifiers().await;
                    release_flag.store(false, Ordering::Release);
                    if item.epoch() < latest {
                        continue;
                    }
                }
                if item.epoch() < sequence_for_pump.snapshot_epoch() {
                    continue;
                }
                match item {
                    ReliableInputQueueItem::Input {
                        event, pre_paste, ..
                    } => {
                        if pre_paste
                            && let Some(bridge) = bridge_slot_for_pump.get().and_then(Weak::upgrade)
                        {
                            // 在 FIFO 泵内直接 `.await` 完成抢同步：同一绝对截止时间覆盖读取与入队，
                            // 超时后的后台读取不再有任何机会晚于 `V Pressed` 写入控制流。
                            bridge.paste_sync_now().await;
                        }
                        if let Err(err) = orch.send_reliable_input(event).await {
                            warn!(
                                "The serial FIFO pump failed to send a reliable input event: {err}"
                            );
                        }
                    }
                    ReliableInputQueueItem::ReleaseAllModifiers { .. } => {
                        release_flag.store(false, Ordering::Release);
                        let _ = orch.release_all_modifiers().await;
                    }
                }
                if release_flag.swap(false, Ordering::AcqRel) {
                    let _ = orch.release_all_modifiers().await;
                }
            }
            if sequence_for_pump.barrier_pending() || release_flag.swap(false, Ordering::AcqRel) {
                let _ = orch.release_all_modifiers().await;
            }
        });

        let mouse_coalescer = Arc::new(MouseMoveCoalescer::new());
        let coalescer_for_pump = Arc::clone(&mouse_coalescer);
        let mouse_orch = Arc::clone(&session.orchestrator);
        session.runtime.spawn(async move {
            while let Some(item) = coalescer_for_pump.recv().await {
                match item {
                    CoalescedMouseEvent::Absolute {
                        display_id,
                        x_norm,
                        y_norm,
                    } => {
                        let _ = mouse_orch.send_mouse_move(display_id, x_norm, y_norm).await;
                    }
                    CoalescedMouseEvent::Relative { dx, dy } => {
                        let _ = mouse_orch.send_mouse_relative(dx, dy).await;
                    }
                }
            }
        });

        let hook_input_tx = tx.clone();
        let sess_for_hook = Arc::clone(&session);
        let sequence_for_hook = Arc::clone(&input_sequence);
        // 建桥即写入一次策略：UI 首次快照同步前钩子捕获的按键也不能绕过 `Ctrl↔Command` 映射。
        let hook_modifier_policy = Arc::new(HookModifierPolicySnapshot::new(
            session_modifier_policy(&session),
        ));
        let policy_for_hook = Arc::clone(&hook_modifier_policy);
        let hook_sender: Arc<dyn Fn(ReliableInputEvent) + Send + Sync> = Arc::new(move |ev| {
            sess_for_hook.record_user_interaction();
            // 钩子线程零阻塞：策略来自 GPUI 侧维护的单字节快照，只做一次原子读，
            // 且改写与粘贴判定共用同一份策略，杜绝 `Ctrl↔Command` 切换瞬间的判定错位。
            let (event, pre_paste) = prepare_hook_event_for_policy(ev, policy_for_hook.load());
            // 粘贴触发键与事件本身合并成单个 FIFO 项：不再有两次 `try_send` 与跨 epoch 拆分风险。
            let mut item = ReliableInputQueueItem::Input {
                pre_paste,
                event,
                epoch: sequence_for_hook.snapshot_epoch(),
            };
            let mut attempts = 0;
            loop {
                match hook_input_tx.try_send(item) {
                    Ok(()) => break,
                    Err(mpsc::error::TrySendError::Full(returned)) => {
                        // 钩子回调绝不阻塞：推进 epoch 登记屏障，让泵丢弃旧序列并强制全释放后重试一次。
                        let epoch = sequence_for_hook.mark_overflow();
                        item = match returned {
                            ReliableInputQueueItem::Input {
                                event, pre_paste, ..
                            } => ReliableInputQueueItem::Input {
                                event,
                                pre_paste,
                                epoch,
                            },
                            other => other,
                        };
                        attempts += 1;
                        if attempts > 1 {
                            break;
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        });
        let hook_window_tx = window_cmd_tx.clone();
        let hook_session_id = session.session_id();
        let hook_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync> =
            Arc::new(move |action| {
                let Some(tx) = &hook_window_tx else {
                    return;
                };
                let action = match action {
                    HookLocalAction::LocalShortcut(action) => action,
                    HookLocalAction::ToggleAppMenu
                    | HookLocalAction::DetachWindow
                    | HookLocalAction::ToggleAppFullscreen => return,
                };
                let _ = tx.send(WindowCommand::SessionLocalShortcut {
                    session_id: hook_session_id,
                    secondary_display_id,
                    action,
                });
            });
        let keyboard_hook = register_keyboard_capture_hook(
            session.session_id(),
            KeyboardCaptureMode::Desktop,
            hook_sender,
            hook_local_action,
        );

        let raw_mouse_coalescer = Arc::clone(&mouse_coalescer);
        let sess_for_raw = Arc::clone(&session);
        let pointer_lock = new_pointer_lock_handle_with_callback(Arc::new(move |dx, dy| {
            if sess_for_raw.snapshot().access_mode != AccessMode::FullControl {
                return;
            }
            sess_for_raw.record_user_interaction();
            raw_mouse_coalescer.push_relative(dx, dy);
        }));

        let initial_ack_seq = session.latest_system_control_ack_seq();
        let initial_security_feedback_seq = session.latest_security_feedback_seq();
        // 生产路径登记真实 OS 运行环境；测试覆盖则共用调用方提供的独立协调器。
        let native_cursor_visibility = match cursor_runtime {
            Some((runtime, coordinator)) => {
                NativeCursorVisibilityState::with_coordinator(runtime, coordinator)
            }
            None => {
                register_production_cursor_binding(&window_cmd_tx, &session.runtime);
                NativeCursorVisibilityState::with_coordinator(
                    Arc::new(ProductionNativeCursorRuntime),
                    shared_native_cursor_restore_coordinator(),
                )
            }
        };
        let bridge = Arc::new(Self {
            session,
            secondary_display_id,
            window_cmd_tx,
            transfer_manager,
            port_forward_runtime,
            ui_bridge,
            window_target: Mutex::new(None),
            reliable_input_tx: tx,
            input_sequence,
            mouse_coalescer,
            pending_release_all,
            pending_pre_paste: AtomicBool::new(false),
            hook_generation: AtomicU64::new(1),
            hook_modifier_policy,
            keyboard_hook,
            pointer_lock,
            native_cursor_visibility,
            local_display_probed: AtomicBool::new(false),
            last_seen_ack_seq: AtomicU64::new(initial_ack_seq),
            last_seen_tracked_ack_seq: AtomicU64::new(initial_ack_seq),
            last_seen_security_feedback_seq: AtomicU64::new(initial_security_feedback_seq),
            reconnect_error: Arc::new(Mutex::new(None)),
        });
        let _ = bridge_slot.set(Arc::downgrade(&bridge));
        bridge
    }

    /// 返回当前是否已由本窗口桥接隐藏本地系统光标。
    pub fn is_local_cursor_hidden(&self) -> bool {
        self.native_cursor_visibility.is_local_cursor_hidden()
    }

    /// 可靠输入唯一入队入口（钩子与 GPUI 共用）：队列满时推进屏障 epoch 后重试一次，
    /// 保证粘贴键与其抢同步始终落在同一个 epoch、同一个 FIFO 项中。
    pub(super) fn enqueue_reliable_input(
        &self,
        event: ReliableInputEvent,
        pre_paste: bool,
    ) -> Result<(), String> {
        let mut item = ReliableInputQueueItem::Input {
            event,
            epoch: self.input_sequence.snapshot_epoch(),
            pre_paste,
        };
        for attempt in 0..2 {
            match self.reliable_input_tx.try_send(item) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Full(returned)) => {
                    let epoch = self.input_sequence.mark_overflow();
                    item = match returned {
                        ReliableInputQueueItem::Input {
                            event, pre_paste, ..
                        } => ReliableInputQueueItem::Input {
                            event,
                            pre_paste,
                            epoch,
                        },
                        other => other,
                    };
                    if attempt == 1 {
                        return Err(
                            "The reliable input send queue is full or the session is closed"
                                .to_owned(),
                        );
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err(
                        "The reliable input send queue is full or the session is closed".to_owned(),
                    );
                }
            }
        }
        Err("The reliable input send queue is full or the session is closed".to_owned())
    }

    pub(super) fn spawn_control(
        &self,
        message: ControlMessage,
        label: &'static str,
    ) -> Result<(), String> {
        let transport = self
            .session
            .active_transport()
            .ok_or_else(|| "The current session is not connected yet".to_owned())?;
        let ack_kind = control_message_to_system_kind(&message);
        let tracked_failure = match &message {
            ControlMessage::TrackedSetPrivacyMode { request_seq, .. } => Some((
                nndesk_application::SystemControlKind::PrivacyScreen,
                *request_seq,
            )),
            ControlMessage::TrackedLockRemoteInput { request_seq, .. } => Some((
                nndesk_application::SystemControlKind::LockRemoteInput,
                *request_seq,
            )),
            _ => None,
        };
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = transport.send_control(&message).await {
                warn!(
                    action = label,
                    "Failed to send the session control message: {err}"
                );
                if let Some((action, request_seq)) = tracked_failure {
                    session.push_local_tracked_send_failure(action, request_seq, &err.to_string());
                } else if let Some(action) = ack_kind {
                    session.push_system_control_ack(SystemControlAck {
                        action,
                        accepted: false,
                        detail: Some(format!("Failed to send the command: {err}")),
                    });
                }
            }
        });
        Ok(())
    }
}

impl Drop for DesktopSessionBridge {
    /// 销毁会话桥接句柄时关闭锁鼠、低级键盘钩子与鼠标合并器后台协程，并按引用计数恢复系统光标可见性。
    fn drop(&mut self) {
        self.pointer_lock.set_active(false);
        self.mouse_coalescer.close();
        self.keyboard_hook.update_state(false, false);
        // P2-02：销毁桥接时仅退役本桥自己的隐藏声明；进程级挂起恢复与重试任务
        // 归共享协调器所有，绝不在桥接销毁时取消，确保最后关闭窗口遗留的
        // 原生光标恢复仍继续重试直至 OS 确认可见。
        if let Some(ref target) = *self.window_target.lock().unwrap_or_else(|p| p.into_inner()) {
            clear_session_window_taskbar_identity(target);
            clear_saved_mini_window_rect(target);
        }
        // 销毁路径强制归还本桥所有权计数，不被挂起恢复门禁挡住。
        self.native_cursor_visibility
            .release_hidden_cursor_owner_on_drop();
    }
}
