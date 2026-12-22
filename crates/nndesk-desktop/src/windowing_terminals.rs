//! 持久化远程终端独立窗口打开/聚焦与全窗口主题广播编排（`windowing` 子模块）：
//! - 点击「远程终端」时先在后台异步建立（或复用）免视频轻量 Plane 0+3 连接并预拉取 `SessionsListed`，
//!   随后在 GPUI 主线程零阻塞挂载 `TerminalView`；
//! - 关闭终端窗口仅释放本地转发桥接器，远端最多 5 个持久化 PTY 会话继续在后台常驻。
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, component::TitleBar, px, size,
};
use nndesk_application::{SystemControlKind, ports::storage::ThemePreference};
use nndesk_domain::{DeviceId, SessionId};
use nndesk_ui::{
    ActiveThemePreferences, FileTransferView, RemoteSessionView, SystemControlAck,
    TerminalSessionBridge, TerminalView, theme::apply_theme_preference,
};
use tokio::sync::oneshot;
use tracing::warn;

use super::{
    TERMINAL_HEIGHT, TERMINAL_MIN_HEIGHT, TERMINAL_MIN_WIDTH, TERMINAL_WIDTH, WindowRegistry,
};
use crate::{runtime::DesktopRuntime, terminal_client::DesktopTerminalBridge};

/// 激活已有远程终端独立窗口；若尚未打开则后台预热 Plane 3 终端桥接后弹出 `980×620` 原生终端窗口。
pub(super) fn open_or_focus_terminal_window(
    desktop_runtime: Arc<DesktopRuntime>,
    device_id: DeviceId,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let existing = registry.borrow().terminal_windows.get(&device_id).cloned();
    if let Some((handle, _)) = existing {
        if handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            return;
        }
        registry.borrow_mut().terminal_windows.remove(&device_id);
    }

    if !registry.borrow_mut().opening_terminals.insert(device_id) {
        return;
    }
    desktop_runtime.mark_terminal_window_open(device_id);

    let (tx, rx) = oneshot::channel();
    let rt_connect = Arc::clone(&desktop_runtime);
    desktop_runtime.runtime_handle.spawn(async move {
        let res = DesktopTerminalBridge::connect_and_prefetch(rt_connect, device_id).await;
        let _ = tx.send(res);
    });

    let reg_async = Rc::clone(registry);
    let rt_async = Arc::clone(&desktop_runtime);
    cx.spawn(async move |app| {
        let connect_res = rx.await;
        app.update(|cx| {
            reg_async.borrow_mut().opening_terminals.remove(&device_id);
            match connect_res {
                Ok(Ok(bridge)) => {
                    mount_terminal_window(rt_async, device_id, bridge, &reg_async, cx);
                }
                Ok(Err(err)) => {
                    rt_async.mark_terminal_window_closed(device_id);
                    warn!(%device_id, "Failed to open the persistent remote terminal: {err}");
                    if let Some(session) =
                        rt_async.find_viewer_session_for_effective_device(device_id)
                    {
                        session.push_system_control_ack(SystemControlAck {
                            action: SystemControlKind::LaunchApp,
                            accepted: false,
                            detail: Some(format!("Failed to open the remote terminal: {err}")),
                        });
                    }
                }
                Err(_) => {
                    rt_async.mark_terminal_window_closed(device_id);
                }
            }
        });
    })
    .detach();
}

fn mount_terminal_window(
    desktop_runtime: Arc<DesktopRuntime>,
    device_id: DeviceId,
    bridge: Arc<DesktopTerminalBridge>,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let device_name = desktop_runtime.resolve_device_display_name(device_id);
    let settings = desktop_runtime.cached_settings();
    let preference = settings.theme;
    let reduce_motion = settings.reduce_motion;
    let title = format!("Remote terminal · {device_name}");

    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(TERMINAL_WIDTH), px(TERMINAL_HEIGHT)),
            cx,
        ))),
        window_min_size: Some(size(px(TERMINAL_MIN_WIDTH), px(TERMINAL_MIN_HEIGHT))),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };

    let bridge_for_close = Arc::clone(&bridge);
    let bridge_for_release = Arc::clone(&bridge);
    let rt_for_close = Arc::clone(&desktop_runtime);
    let rt_for_release = Arc::clone(&desktop_runtime);
    let reg_for_close = Rc::clone(registry);
    let reg_for_release = Rc::clone(registry);

    match gpui_kit::open_window(window_options, cx, move |window, cx| {
        let target_handle = window.window_handle();
        let appearance = window.appearance();
        nndesk_ui::register_window_should_close(window, cx, move |_window, _cx| {
            bridge_for_close.shutdown();
            let matched = {
                let mut guard = reg_for_close.borrow_mut();
                if guard
                    .terminal_windows
                    .get(&device_id)
                    .is_some_and(|(h, _)| *h == target_handle)
                {
                    guard.terminal_windows.remove(&device_id);
                    true
                } else {
                    false
                }
            };
            if matched {
                rt_for_close.mark_terminal_window_closed(device_id);
            }
            true
        });

        let trait_bridge: Arc<dyn TerminalSessionBridge> = bridge;
        let entity = cx.new(|cx| {
            apply_theme_preference(preference, reduce_motion, appearance, cx);
            TerminalView::new(device_name, trait_bridge, window, cx)
        });
        cx.observe_release(&entity, move |_view, _cx| {
            bridge_for_release.shutdown();
            let matched = {
                let mut guard = reg_for_release.borrow_mut();
                if guard
                    .terminal_windows
                    .get(&device_id)
                    .is_some_and(|(h, _)| *h == target_handle)
                {
                    guard.terminal_windows.remove(&device_id);
                    true
                } else {
                    false
                }
            };
            if matched {
                rt_for_release.mark_terminal_window_closed(device_id);
            }
        })
        .detach();
        entity
    }) {
        Ok((any_handle, entity)) => {
            registry
                .borrow_mut()
                .terminal_windows
                .insert(device_id, (any_handle, entity.downgrade()));
        }
        Err(err) => {
            desktop_runtime.mark_terminal_window_closed(device_id);
            warn!(%device_id, "Failed to mount the persistent remote terminal window: {err}");
        }
    }
}

/// 将新主题偏好广播到所有主/副屏远程会话窗口、独立文件传输窗口与持久化远程终端窗口。
pub(super) fn refresh_all_window_themes(
    registry: &Rc<RefCell<WindowRegistry>>,
    preference: ThemePreference,
    reduce_motion: bool,
    cx: &mut App,
) {
    let sessions: Vec<(SessionId, AnyWindowHandle, WeakEntity<RemoteSessionView>)> = registry
        .borrow()
        .sessions
        .iter()
        .map(|(sid, (handle, weak))| (*sid, *handle, weak.clone()))
        .collect();
    let mut dead_ids = Vec::new();
    for (sid, handle, weak) in sessions {
        let updated = handle.update(cx, |_, window, cx| {
            let appearance = window.appearance();
            let _ = weak.update(cx, |_, cx| {
                apply_theme_preference(preference, reduce_motion, appearance, cx);
                cx.notify();
            });
            window.refresh();
        });
        if updated.is_err() {
            dead_ids.push(sid);
        }
    }
    if !dead_ids.is_empty() {
        let mut guard = registry.borrow_mut();
        for sid in dead_ids {
            guard.sessions.remove(&sid);
        }
    }

    let secondary: Vec<(
        (SessionId, u16),
        AnyWindowHandle,
        WeakEntity<RemoteSessionView>,
    )> = registry
        .borrow()
        .secondary_sessions
        .iter()
        .map(|(key, (handle, weak))| (*key, *handle, weak.clone()))
        .collect();
    let mut dead_sec = Vec::new();
    for (key, handle, weak) in secondary {
        let updated = handle.update(cx, |_, window, cx| {
            let appearance = window.appearance();
            let _ = weak.update(cx, |_, cx| {
                apply_theme_preference(preference, reduce_motion, appearance, cx);
                cx.notify();
            });
            window.refresh();
        });
        if updated.is_err() {
            dead_sec.push(key);
        }
    }
    if !dead_sec.is_empty() {
        let mut guard = registry.borrow_mut();
        for key in dead_sec {
            guard.secondary_sessions.remove(&key);
        }
    }

    let transfer_windows: Vec<(DeviceId, AnyWindowHandle, WeakEntity<FileTransferView>)> = registry
        .borrow()
        .file_transfer_windows
        .iter()
        .map(|(did, (handle, weak))| (*did, *handle, weak.clone()))
        .collect();
    let prefs = ActiveThemePreferences {
        preference,
        reduce_motion,
    };
    let mut dead_transfer_ids = Vec::new();
    for (did, handle, weak) in transfer_windows {
        let updated = handle.update(cx, |_, window, cx| {
            let _ = weak.update(cx, |view, cx| {
                view.sync_theme(prefs, window, cx);
            });
            window.refresh();
        });
        if updated.is_err() {
            dead_transfer_ids.push(did);
        }
    }
    if !dead_transfer_ids.is_empty() {
        let mut guard = registry.borrow_mut();
        for did in dead_transfer_ids {
            guard.file_transfer_windows.remove(&did);
        }
    }

    let term_windows: Vec<(DeviceId, AnyWindowHandle, WeakEntity<TerminalView>)> = registry
        .borrow()
        .terminal_windows
        .iter()
        .map(|(did, (handle, weak))| (*did, *handle, weak.clone()))
        .collect();
    let mut dead_term_ids = Vec::new();
    for (did, handle, weak) in term_windows {
        let updated = handle.update(cx, |_, window, cx| {
            let appearance = window.appearance();
            let _ = weak.update(cx, |_, cx| {
                apply_theme_preference(preference, reduce_motion, appearance, cx);
                cx.notify();
            });
            window.refresh();
        });
        if updated.is_err() {
            dead_term_ids.push(did);
        }
    }
    if !dead_term_ids.is_empty() {
        let mut guard = registry.borrow_mut();
        for did in dead_term_ids {
            guard.terminal_windows.remove(&did);
        }
    }

    // 与受控胶囊刷新相同，先结束快照的不可变借用，再允许更新回调重入注册表。
    let existing_banner = registry.borrow().controlled_banner.clone();
    if let Some((banner_handle, weak_banner)) = existing_banner
        && banner_handle
            .update(cx, |_, window, cx| {
                let _ = weak_banner.update(cx, |view, cx| {
                    view.apply_theme(preference, reduce_motion, window, cx);
                });
                window.refresh();
            })
            .is_err()
    {
        let mut guard = registry.borrow_mut();
        if guard
            .controlled_banner
            .as_ref()
            .is_some_and(|(handle, _)| *handle == banner_handle)
        {
            guard.controlled_banner = None;
        }
    }
}
