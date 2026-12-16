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
#[path = "mouse_coalescer.rs"]
pub mod mouse_coalescer;
#[path = "session_bridge_os.rs"]
mod os_state;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use crossbeam_channel::Sender;
use nndesk_application::{ControlMessage, ReliableInputEvent};
use nndesk_domain::AccessMode;
use nndesk_ui::{SystemControlAck, UiAppBridge};
use tokio::sync::mpsc;
use tracing::warn;

pub use mouse_coalescer::{CoalescedMouseEvent, MouseMoveCoalescer};
use os_state::{control_message_to_system_kind, decrement_hidden_cursor_owners};
pub use os_state::{
    hidden_cursor_owner_count, is_gui_thread, is_real_gui_thread, record_gui_thread,
    sync_system_cursor_visibility,
};

use crate::{
    port_forward_runtime::PortForwardRuntime,
    runtime::WindowCommand,
    transfer_manager::TransferManager,
    viewer_session::LiveViewerSession,
    win_cursor_lock::{PointerLockHandle, new_pointer_lock_handle_with_callback},
    win_key_hook::{KeyboardHookHandle, register_session_keyboard_hook},
    win_taskbar_identity::{
        assign_session_window_taskbar_identity, clear_session_window_taskbar_identity,
    },
    win_window_ops::{SessionWindowTarget, clear_saved_mini_window_rect},
};

const RELIABLE_INPUT_QUEUE_CAPACITY: usize = 512;

pub(super) enum ReliableInputQueueItem {
    Input(ReliableInputEvent),
    ReleaseAllModifiers,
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
    pub(super) mouse_coalescer: Arc<MouseMoveCoalescer>,
    pub(super) pending_release_all: Arc<AtomicBool>,
    pub(super) keyboard_hook: KeyboardHookHandle,
    pub(super) pointer_lock: PointerLockHandle,
    pub(super) local_cursor_hidden: AtomicBool,
    pub(super) local_display_probed: AtomicBool,
    pub(super) last_seen_ack_seq: AtomicU64,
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
            warn!("为远控会话窗口设置统一任务栏分组 AppUserModelID 失败：{err}");
        }
        *self.window_target.lock().unwrap_or_else(|p| p.into_inner()) = Some(target);
    }

    fn build(
        session: Arc<LiveViewerSession>,
        secondary_display_id: Option<u16>,
        window_cmd_tx: Option<Sender<WindowCommand>>,
        transfer_manager: Option<Arc<TransferManager>>,
        port_forward_runtime: Option<Arc<PortForwardRuntime>>,
        ui_bridge: Option<Arc<dyn UiAppBridge>>,
    ) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel::<ReliableInputQueueItem>(RELIABLE_INPUT_QUEUE_CAPACITY);
        let pending_release_all = Arc::new(AtomicBool::new(false));
        let orch = Arc::clone(&session.orchestrator);
        let release_flag = Arc::clone(&pending_release_all);
        session.runtime.spawn(async move {
            while let Some(item) = rx.recv().await {
                match item {
                    ReliableInputQueueItem::Input(event) => {
                        if let Err(err) = orch.send_reliable_input(event).await {
                            warn!("串行 FIFO 泵发送可靠输入事件失败：{err}");
                        }
                    }
                    ReliableInputQueueItem::ReleaseAllModifiers => {
                        release_flag.store(false, Ordering::Release);
                        let _ = orch.release_all_modifiers().await;
                    }
                }
                if release_flag.swap(false, Ordering::AcqRel) {
                    let _ = orch.release_all_modifiers().await;
                }
            }
            if release_flag.swap(false, Ordering::AcqRel) {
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
        let keyboard_hook = register_session_keyboard_hook(
            session.session_id(),
            Arc::new(move |ev| {
                sess_for_hook.record_user_interaction();
                let _ = hook_input_tx.try_send(ReliableInputQueueItem::Input(ev));
            }),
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
        Arc::new(Self {
            session,
            secondary_display_id,
            window_cmd_tx,
            transfer_manager,
            port_forward_runtime,
            ui_bridge,
            window_target: Mutex::new(None),
            reliable_input_tx: tx,
            mouse_coalescer,
            pending_release_all,
            keyboard_hook,
            pointer_lock,
            local_cursor_hidden: AtomicBool::new(false),
            local_display_probed: AtomicBool::new(false),
            last_seen_ack_seq: AtomicU64::new(initial_ack_seq),
            reconnect_error: Arc::new(Mutex::new(None)),
        })
    }

    /// 返回当前是否已由本窗口桥接隐藏本地系统光标。
    pub fn is_local_cursor_hidden(&self) -> bool {
        self.local_cursor_hidden.load(Ordering::Acquire)
    }

    pub(super) fn apply_or_dispatch_cursor_visibility(&self) {
        if !is_gui_thread()
            && let Some(tx) = &self.window_cmd_tx
            && tx.send(WindowCommand::SyncSystemCursorVisibility).is_ok()
        {
            return;
        }
        sync_system_cursor_visibility();
    }

    pub(super) fn release_hidden_cursor_owner(&self) {
        if decrement_hidden_cursor_owners() == 1 {
            self.apply_or_dispatch_cursor_visibility();
        }
    }

    pub(super) fn spawn_control(
        &self,
        message: ControlMessage,
        label: &'static str,
    ) -> Result<(), String> {
        let transport = self
            .session
            .active_transport()
            .ok_or_else(|| "当前会话尚未建立连接".to_owned())?;
        let ack_kind = control_message_to_system_kind(&message);
        let session = Arc::clone(&self.session);
        self.session.runtime.spawn(async move {
            if let Err(err) = transport.send_control(&message).await {
                warn!(action = label, "发送会话控制消息失败：{err}");
                if let Some(action) = ack_kind {
                    session.push_system_control_ack(SystemControlAck {
                        action,
                        accepted: false,
                        detail: Some(format!("指令发送失败：{err}")),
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
        if let Some(ref target) = *self.window_target.lock().unwrap_or_else(|p| p.into_inner()) {
            clear_session_window_taskbar_identity(target);
            clear_saved_mini_window_rect(target);
        }
        if self.local_cursor_hidden.swap(false, Ordering::AcqRel) {
            self.release_hidden_cursor_owner();
        }
    }
}
