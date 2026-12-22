//! GPUI 原生窗口编排根模块：负责主控制台无框窗口（980×640）、单连接多屏会话窗口注册表、
//! 持久化远程终端窗口、独立文件传输窗口、跨窗聚焦前置与托盘生命周期协调。
//!
//! @author kongweiguang

#[path = "windowing_acceptance.rs"]
mod acceptance;
#[path = "windowing_controlled.rs"]
mod controlled;
#[path = "windowing_macos_menu.rs"]
mod macos_menu;
#[path = "windowing_sessions.rs"]
mod sessions;
#[path = "windowing_standalone.rs"]
mod standalone;
#[path = "windowing_terminals.rs"]
mod terminals;

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, component::TitleBar, px, size,
};
use nndesk_domain::{AccessMode, DeviceId, SessionId, StreamProfile};
use nndesk_ui::LocalShortcutAction;
use nndesk_ui::{
    FileTransferView, HostControlledBannerView, MainConsoleView, RemoteSessionView,
    SessionLaunchRequest, TerminalView, application_title,
};
use tracing::warn;

use acceptance::{
    AcceptanceLoopbackHost, prepare_acceptance_fixture, resolve_isolated_acceptance_mode,
};
use controlled::sync_incoming_host_banner;
use sessions::{
    open_or_focus_file_transfer_window, open_remote_session_window, refresh_all_transfer_windows,
};
pub use standalone::StandaloneCommand;
use terminals::{open_or_focus_terminal_window, refresh_all_window_themes};

use crate::{
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::{record_gui_thread, sync_system_cursor_visibility},
    single_instance::SingleInstanceShutdownHandle,
    tray::{DesktopTray, TrayAction},
};

const CONSOLE_WIDTH: f32 = 980.0;
const CONSOLE_HEIGHT: f32 = 640.0;
const CONSOLE_MIN_WIDTH: f32 = 780.0;
const CONSOLE_MIN_HEIGHT: f32 = 520.0;
pub(crate) const SESSION_WIDTH: f32 = 1280.0;
pub(crate) const SESSION_HEIGHT: f32 = 760.0;
pub(crate) const SESSION_MIN_WIDTH: f32 = 520.0;
pub(crate) const SESSION_MIN_HEIGHT: f32 = 340.0;
pub(crate) const FILE_TRANSFER_WIDTH: f32 = 1040.0;
pub(crate) const FILE_TRANSFER_HEIGHT: f32 = 680.0;
pub(crate) const FILE_TRANSFER_MIN_WIDTH: f32 = 860.0;
pub(crate) const FILE_TRANSFER_MIN_HEIGHT: f32 = 540.0;
pub(crate) const TERMINAL_WIDTH: f32 = 980.0;
pub(crate) const TERMINAL_HEIGHT: f32 = 620.0;
pub(crate) const TERMINAL_MIN_WIDTH: f32 = 680.0;
pub(crate) const TERMINAL_MIN_HEIGHT: f32 = 420.0;

/// GPUI 主线程窗口句柄注册表（支持主会话窗、单连接拆出的副屏窗、文件传输窗与持久化远程终端窗）。
#[derive(Default)]
pub(crate) struct WindowRegistry {
    pub(crate) console: Option<(AnyWindowHandle, WeakEntity<MainConsoleView>)>,
    pub(crate) controlled_banner: Option<(AnyWindowHandle, WeakEntity<HostControlledBannerView>)>,
    pub(crate) sessions: HashMap<SessionId, (AnyWindowHandle, WeakEntity<RemoteSessionView>)>,
    pub(crate) secondary_sessions:
        HashMap<(SessionId, u16), (AnyWindowHandle, WeakEntity<RemoteSessionView>)>,
    pub(crate) file_transfer_windows:
        HashMap<DeviceId, (AnyWindowHandle, WeakEntity<FileTransferView>)>,
    pub(crate) terminal_windows: HashMap<DeviceId, (AnyWindowHandle, WeakEntity<TerminalView>)>,
    pub(crate) opening_terminals: HashSet<DeviceId>,
    pub(crate) standalone_windows: HashMap<SessionId, standalone::StandaloneWindow>,
}

/// 启动原生 GPUI 事件循环，打开主控制台窗口并持续响应多窗口命令与托盘事件。
pub fn run_native_windows(
    desktop_runtime: Arc<DesktopRuntime>,
    single_instance_shutdown: Option<SingleInstanceShutdownHandle>,
) {
    record_gui_thread();
    crate::win_taskbar_identity::apply_process_taskbar_identity();
    let acceptance_mode = resolve_isolated_acceptance_mode();
    let loopback_host = if acceptance_mode.as_deref() == Some("session-loopback") {
        AcceptanceLoopbackHost::start(&desktop_runtime)
    } else {
        None
    };
    if let Some(mode) = acceptance_mode.as_deref() {
        prepare_acceptance_fixture(&desktop_runtime, mode, loopback_host.as_ref());
    }
    let loopback_launch = loopback_host
        .as_ref()
        .map(|h| (h.share_ticket.clone(), h.pin.clone()));
    let runtime_for_cleanup = desktop_runtime.runtime_handle.clone();

    let enable_tray = acceptance_mode.is_none();
    let reopen_cmd_tx = desktop_runtime.window_command_sender();
    let application = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);
    application.on_reopen(move |_cx| {
        let _ = reopen_cmd_tx.send(WindowCommand::FocusConsoleWindow);
    });
    application.run(move |cx| {
        record_gui_thread();
        gpui_kit::init(cx);
        nndesk_ui::bind_remote_passthrough_keys(cx);
        let registry = Rc::new(RefCell::new(WindowRegistry::default()));
        let quitting = Rc::new(Cell::new(false));
        let tray = if enable_tray {
            DesktopTray::try_create().map(Rc::new)
        } else {
            None
        };
        let tray_active = tray.is_some();
        macos_menu::install_platform_app_menus(
            Rc::clone(&registry),
            Rc::clone(&quitting),
            tray_active,
            single_instance_shutdown.clone(),
            cx,
        );

        if !open_console_window(
            Arc::clone(&desktop_runtime),
            &registry,
            &quitting,
            tray_active,
            cx,
        ) {
            cx.quit();
            return;
        }
        sync_incoming_host_banner(Arc::clone(&desktop_runtime), &registry, cx);

        let cmd_rx = desktop_runtime.take_window_command_receiver();
        let rt_for_windows = Arc::clone(&desktop_runtime);
        let reg_for_loop = Rc::clone(&registry);
        let quit_for_loop = Rc::clone(&quitting);
        let tray_for_loop = tray.clone();
        let si_shutdown_for_loop = single_instance_shutdown.clone();
        cx.spawn(async move |app| {
            loop {
                app.background_executor()
                    .timer(Duration::from_millis(30))
                    .await;
                if let Some(tray_handle) = &tray_for_loop {
                    while let Some(action) = tray_handle.poll_action() {
                        let rt = Arc::clone(&rt_for_windows);
                        let reg = Rc::clone(&reg_for_loop);
                        let quit_flag = Rc::clone(&quit_for_loop);
                        let si_handle = si_shutdown_for_loop.clone();
                        app.update(|cx| match action {
                            TrayAction::ShowConsole => {
                                cx.activate(true);
                                focus_or_reopen_console_window(
                                    rt,
                                    &reg,
                                    &quit_flag,
                                    tray_active,
                                    cx,
                                );
                            }
                            TrayAction::Quit => {
                                if let Some(h) = &si_handle {
                                    h.begin_shutdown();
                                }
                                quit_flag.set(true);
                                cx.quit();
                            }
                        });
                    }
                }
                if let Some(rx) = &cmd_rx {
                    while let Ok(cmd) = rx.try_recv() {
                        let rt = Arc::clone(&rt_for_windows);
                        let reg = Rc::clone(&reg_for_loop);
                        let quit_flag = Rc::clone(&quit_for_loop);
                        let si_handle = si_shutdown_for_loop.clone();
                        app.update(|cx| {
                            handle_window_command(
                                cmd,
                                rt,
                                &reg,
                                &quit_flag,
                                tray_active,
                                si_handle.as_ref(),
                                cx,
                            )
                        });
                    }
                }
            }
        })
        .detach();

        if let Some((share_ticket, pin)) = loopback_launch {
            let rt_for_loopback = Arc::clone(&desktop_runtime);
            let req = SessionLaunchRequest {
                device_id: None,
                target_input: share_ticket,
                credential: Some(pin),
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                preferred_display_id: Some(0),
            };
            if let Err(err) = rt_for_loopback.launch_viewer_session(req) {
                warn!("Acceptance loopback session failed to start automatically: {err}");
            }
        }
    });

    if let Some(host) = loopback_host {
        host.shutdown(&runtime_for_cleanup);
    }
}

/// 打开主控制台窗口并绑定关闭拦截与周期性后台增量刷新。
fn open_console_window(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    cx: &mut App,
) -> bool {
    let bridge = desktop_runtime.ui_bridge();
    let rt_for_poll = Arc::clone(&desktop_runtime);
    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(CONSOLE_WIDTH), px(CONSOLE_HEIGHT)),
            cx,
        ))),
        window_min_size: Some(size(px(CONSOLE_MIN_WIDTH), px(CONSOLE_MIN_HEIGHT))),
        titlebar: Some(TitlebarOptions {
            title: Some(application_title().into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };

    let quit_flag = Rc::clone(quitting);
    match gpui_kit::open_window(window_options, cx, move |window, cx| {
        nndesk_ui::register_window_should_close(window, cx, move |window, _cx| {
            if quit_flag.get() || !tray_active {
                true
            } else {
                if !crate::win_window_ops::hide_console_window_to_tray(window) {
                    window.minimize_window();
                }
                false
            }
        });

        let entity = cx.new(|cx| MainConsoleView::new(bridge, window, cx));
        let weak_console = entity.downgrade();
        cx.spawn(async move |app| {
            loop {
                app.background_executor()
                    .timer(Duration::from_millis(1200))
                    .await;
                rt_for_poll.trigger_background_devices_refresh();
                let alive = weak_console
                    .update(app, |view, cx| view.refresh_snapshots(cx))
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
        entity
    }) {
        Ok((any_handle, entity)) => {
            registry.borrow_mut().console = Some((any_handle, entity.downgrade()));
            true
        }
        Err(err) => {
            warn!("Failed to open the nnDesk main console window: {err}");
            false
        }
    }
}

/// 激活并前置已有主控制台窗口（自动恢复已隐藏至托盘或最小化的窗口）；若窗口已销毁则自动重新打开。
fn focus_or_reopen_console_window(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    cx: &mut App,
) {
    let entry = registry.borrow().console.clone();
    if let Some((handle, weak_console)) = entry {
        let restored = handle.update(cx, |_, window, cx| {
            let was_hidden = crate::win_window_ops::restore_console_window_from_tray(window);
            if !was_hidden {
                window.activate_window();
            }
            let _ = weak_console.update(cx, |view, cx| view.refresh_snapshots(cx));
            was_hidden
        });
        if let Ok(was_hidden) = restored {
            if was_hidden {
                // 等待异步 `SW_SHOW` / `SW_RESTORE` 落地后再激活一次，避免窗口尚未可见时落空并减少 GPUI 冗余合成 Alt 键。
                cx.spawn(async move |app| {
                    app.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                    app.update(|cx| {
                        let _ = handle.update(cx, |_, window, _| window.activate_window());
                    });
                })
                .detach();
            }
            return;
        }
        registry.borrow_mut().console = None;
    }
    let _ = open_console_window(desktop_runtime, registry, quitting, tray_active, cx);
}

/// 在 GPUI 主线程处理窗口请求：同步还原/激活原生窗口，后台编辑失败仅提示原因而不重建控制台。
fn handle_window_command(
    cmd: WindowCommand,
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    single_instance_shutdown: Option<&SingleInstanceShutdownHandle>,
    cx: &mut App,
) {
    match cmd {
        WindowCommand::Standalone(command) => {
            standalone::handle(*command, registry, cx);
        }
        WindowCommand::OpenSessionWindow { session } => {
            open_remote_session_window(desktop_runtime, session, None, registry, cx);
        }
        WindowCommand::OpenSecondaryDisplayWindow {
            session,
            display_id,
        } => {
            open_remote_session_window(desktop_runtime, session, Some(display_id), registry, cx);
        }
        WindowCommand::CloseSecondaryDisplayWindow {
            session_id,
            display_id,
        } => {
            let entry = registry
                .borrow_mut()
                .secondary_sessions
                .remove(&(session_id, display_id));
            if let Some((handle, _)) = entry {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        }
        WindowCommand::FocusSessionWindow { session_id } => {
            let entry = registry.borrow().sessions.get(&session_id).cloned();
            if let Some((handle, _)) = entry
                && let Err(err) = handle.update(cx, |_, window, _| {
                    crate::win_window_ops::focus_session(window)
                })
            {
                warn!(%err, "Failed to focus the session window");
            }
        }
        WindowCommand::CloseSessionWindow { session_id } => {
            let mut to_close = Vec::new();
            {
                let mut guard = registry.borrow_mut();
                if let Some((h, _)) = guard.sessions.remove(&session_id) {
                    to_close.push(h);
                }
                let sec_keys: Vec<(SessionId, u16)> = guard
                    .secondary_sessions
                    .keys()
                    .filter(|(sid, _)| *sid == session_id)
                    .copied()
                    .collect();
                for key in sec_keys {
                    if let Some((h, _)) = guard.secondary_sessions.remove(&key) {
                        to_close.push(h);
                    }
                }
            }
            for handle in to_close {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        }
        WindowCommand::FocusConsoleWindow => {
            cx.activate(true);
            focus_or_reopen_console_window(desktop_runtime, registry, quitting, tray_active, cx);
        }
        WindowCommand::OpenConsoleShortcutSettings => {
            activate_console_and_run(
                desktop_runtime,
                registry,
                quitting,
                tray_active,
                cx,
                |v, cx| {
                    v.open_keyboard_settings_tab(cx);
                },
            );
        }
        WindowCommand::AppEditFailed(detail) => {
            if let Some((handle, _)) = registry.borrow().console.clone()
                && let Err(err) = handle.update(cx, |_, window, cx| {
                    drop(window.prompt(
                        gpui_kit::PromptLevel::Critical,
                        "Failed to save the app",
                        Some(&detail),
                        &["OK"],
                        cx,
                    ));
                })
            {
                warn!("Failed to show the app save error: {err}");
            }
        }
        WindowCommand::ConfigSyncResult { revision, result } => {
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, _, cx| {
                    let _ = weak_console.update(cx, |view, cx| {
                        view.apply_config_sync_result(revision, result, cx);
                    });
                });
            }
        }
        WindowCommand::SettingsSaveFailed(error) => {
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, _, cx| {
                    let _ = weak_console.update(cx, |view, cx| {
                        view.apply_settings_save_rollback_error(error, cx);
                    });
                });
            }
        }
        WindowCommand::UnattendedPasswordResult {
            operation_id,
            cleared,
            result,
        } => {
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = weak_console.update(cx, |view, cx| {
                        view.finish_unattended_password_operation(
                            operation_id,
                            cleared,
                            result,
                            window,
                            cx,
                        );
                    });
                });
            }
        }
        WindowCommand::RefreshConsoleSnapshots => {
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, _, cx| {
                    let _ = weak_console.update(cx, |view, cx| view.refresh_snapshots(cx));
                });
            }
        }
        WindowCommand::RefreshTransferSnapshots => {
            refresh_all_transfer_windows(registry, cx);
            let entry = registry.borrow().console.clone();
            if let Some((handle, weak_console)) = entry {
                let _ = handle.update(cx, |_, _, cx| {
                    let _ = weak_console.update(cx, |view, cx| view.refresh_snapshots(cx));
                });
            }
        }
        WindowCommand::OpenFileTransferWindow { device_id } => {
            cx.activate(true);
            open_or_focus_file_transfer_window(desktop_runtime, device_id, registry, cx);
        }
        WindowCommand::OpenTerminalWindow { device_id } => {
            cx.activate(true);
            open_or_focus_terminal_window(desktop_runtime, device_id, registry, cx);
        }
        WindowCommand::OpenConsoleFileDrawer { device_id } => {
            activate_console_and_run(
                desktop_runtime,
                registry,
                quitting,
                tray_active,
                cx,
                move |v, cx| v.open_file_drawer_for(device_id, cx),
            );
        }
        WindowCommand::OpenConsolePortForwardDrawer { device_id } => {
            activate_console_and_run(
                desktop_runtime,
                registry,
                quitting,
                tray_active,
                cx,
                move |v, cx| v.open_port_forward_drawer_for(device_id, cx),
            );
        }
        WindowCommand::RefreshAllThemes {
            preference,
            reduce_motion,
        } => {
            refresh_all_window_themes(registry, preference, reduce_motion, cx);
            standalone::refresh_themes(registry, preference, reduce_motion, cx);
        }
        WindowCommand::SyncSystemCursorVisibility => {
            // P2-01：执行同步并回报真实结果；`sync_system_cursor_visibility` 内部
            // 分配新的单调序号并将结果写入结果槽，供桥接层重试任务精确关联。
            let _ = sync_system_cursor_visibility();
        }
        WindowCommand::SyncIncomingHostState => {
            sync_incoming_host_banner(desktop_runtime, registry, cx);
        }
        WindowCommand::OpenBeingControlledConsole => {
            activate_console_and_run(
                desktop_runtime,
                registry,
                quitting,
                tray_active,
                cx,
                |v, cx| {
                    v.open_being_controlled_view(cx);
                },
            );
        }
        WindowCommand::SessionLocalShortcut {
            session_id,
            secondary_display_id,
            action,
        } => {
            dispatch_session_local_shortcut(registry, session_id, secondary_display_id, action, cx);
        }
        WindowCommand::QuitApplication => {
            if let Some(h) = single_instance_shutdown {
                h.begin_shutdown();
            }
            quitting.set(true);
            cx.quit();
        }
    }
}

/// 将底层钩子捕获的本地保留快捷键派发到精确的会话/副屏视图并在 GPUI 主线程执行。
fn dispatch_session_local_shortcut(
    registry: &Rc<RefCell<WindowRegistry>>,
    session_id: SessionId,
    secondary_display_id: Option<u16>,
    action: LocalShortcutAction,
    cx: &mut App,
) {
    let entry = {
        let reg = registry.borrow();
        match secondary_display_id {
            Some(display_id) => reg
                .secondary_sessions
                .get(&(session_id, display_id))
                .cloned(),
            None => reg.sessions.get(&session_id).cloned(),
        }
    };
    let Some((handle, weak_view)) = entry else {
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        let _ = weak_view.update(cx, |view, cx| {
            view.apply_local_shortcut_from_hook(action, window, cx);
        });
    });
}

/// 激活并前置主控制台窗口后在视图上下文中执行一次命令回调。
fn activate_console_and_run(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    quitting: &Rc<Cell<bool>>,
    tray_active: bool,
    cx: &mut App,
    action: impl FnOnce(&mut MainConsoleView, &mut gpui_kit::Context<MainConsoleView>),
) {
    cx.activate(true);
    focus_or_reopen_console_window(desktop_runtime, registry, quitting, tray_active, cx);
    let entry = registry.borrow().console.clone();
    if let Some((handle, weak_console)) = entry {
        let _ = handle.update(cx, |_, _, cx| {
            let _ = weak_console.update(cx, action);
        });
    }
}
