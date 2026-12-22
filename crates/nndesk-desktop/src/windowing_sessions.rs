//! 远程桌面主/副屏窗口与独立双栏文件传输窗口编排（`windowing` 子模块）：
//! - 在窗口创建瞬间提取精确 `SessionWindowTarget` 注入 `DesktopSessionBridge`（绑定精确 HWND 置顶/透明度/小窗与 Win32 RawInput）；
//! - 拆出的独立副屏窗口绑定 `(Arc<LiveViewerSession>, display_id)`，关闭副屏窗口仅发 `UnsubscribeDisplay`，绝不误断主连接或锁屏！
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, component::TitleBar, px, size,
};
use nndesk_application::{ControlMessage, RemotePowerAction, ShutdownDeadline};
use nndesk_domain::{DeviceId, SessionId};
use nndesk_ui::{ActiveThemePreferences, FileTransferView, RemoteSessionView};
use tracing::warn;

use super::{
    FILE_TRANSFER_HEIGHT, FILE_TRANSFER_MIN_HEIGHT, FILE_TRANSFER_MIN_WIDTH, FILE_TRANSFER_WIDTH,
    SESSION_HEIGHT, SESSION_MIN_HEIGHT, SESSION_MIN_WIDTH, SESSION_WIDTH, WindowRegistry,
};
use crate::{
    runtime::DesktopRuntime,
    session_bridge::DesktopSessionBridge,
    viewer_session::{
        LiveViewerSession, SNAPSHOT_POLL_INTERVAL_MS, should_sync_snapshot_before_frame,
    },
    win_window_ops::SessionWindowTarget,
};

/// 激活已有独立文件传输窗口；若尚未打开则按 `1040×680`（最小 `860×540`）居中创建新原生窗口。
pub(super) fn open_or_focus_file_transfer_window(
    desktop_runtime: Arc<DesktopRuntime>,
    device_id: DeviceId,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let existing = registry
        .borrow()
        .file_transfer_windows
        .get(&device_id)
        .cloned();
    if let Some((handle, weak_view)) = existing {
        let ok = handle
            .update(cx, |_, window, cx| {
                window.activate_window();
                let _ = weak_view.update(cx, |view, cx| view.refresh_transfers(cx));
            })
            .is_ok();
        if ok {
            return;
        }
        registry
            .borrow_mut()
            .file_transfer_windows
            .remove(&device_id);
    }

    let device_name = desktop_runtime.resolve_device_display_name(device_id);
    let settings = desktop_runtime.cached_settings();
    let theme_prefs = ActiveThemePreferences {
        preference: settings.theme,
        reduce_motion: settings.reduce_motion,
    };
    let bridge = desktop_runtime.ui_bridge();
    let title = format!("File transfer · {device_name}");

    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(FILE_TRANSFER_WIDTH), px(FILE_TRANSFER_HEIGHT)),
            cx,
        ))),
        window_min_size: Some(size(
            px(FILE_TRANSFER_MIN_WIDTH),
            px(FILE_TRANSFER_MIN_HEIGHT),
        )),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };

    let rt_for_close = Arc::clone(&desktop_runtime);
    let reg_for_close = Rc::clone(registry);
    let rt_for_release = Arc::clone(&desktop_runtime);
    let reg_for_release = Rc::clone(registry);
    desktop_runtime.mark_transfer_window_open(device_id);

    match gpui_kit::open_window(window_options, cx, move |window, cx| {
        let target_handle = window.window_handle();
        nndesk_ui::register_window_should_close(window, cx, move |_window, _cx| {
            let matched = {
                let mut guard = reg_for_close.borrow_mut();
                if guard
                    .file_transfer_windows
                    .get(&device_id)
                    .is_some_and(|(handle, _)| *handle == target_handle)
                {
                    guard.file_transfer_windows.remove(&device_id);
                    true
                } else {
                    false
                }
            };
            if matched {
                rt_for_close.mark_transfer_window_closed(device_id);
            }
            true
        });

        let entity = cx.new(|cx| {
            FileTransferView::new(device_id, device_name, bridge, theme_prefs, window, cx)
        });
        cx.observe_release(&entity, move |_view, _cx| {
            let matched = {
                let mut guard = reg_for_release.borrow_mut();
                if guard
                    .file_transfer_windows
                    .get(&device_id)
                    .is_some_and(|(handle, _)| *handle == target_handle)
                {
                    guard.file_transfer_windows.remove(&device_id);
                    true
                } else {
                    false
                }
            };
            if matched {
                rt_for_release.mark_transfer_window_closed(device_id);
            }
        })
        .detach();
        entity
    }) {
        Ok((any_handle, entity)) => {
            registry
                .borrow_mut()
                .file_transfer_windows
                .insert(device_id, (any_handle, entity.downgrade()));
        }
        Err(err) => {
            desktop_runtime.mark_transfer_window_closed(device_id);
            warn!(%device_id, "Failed to open the separate dual-pane file transfer window: {err}");
        }
    }
}

/// 增量刷新全部已打开的文件传输独立窗口队列进度。
pub(super) fn refresh_all_transfer_windows(registry: &Rc<RefCell<WindowRegistry>>, cx: &mut App) {
    let entries: Vec<(DeviceId, AnyWindowHandle, WeakEntity<FileTransferView>)> = registry
        .borrow()
        .file_transfer_windows
        .iter()
        .map(|(did, (handle, weak))| (*did, *handle, weak.clone()))
        .collect();
    let mut dead_ids = Vec::new();
    for (did, handle, weak) in entries {
        if handle
            .update(cx, |_, _, cx| {
                let _ = weak.update(cx, |view, cx| view.refresh_transfers(cx));
            })
            .is_err()
        {
            dead_ids.push(did);
        }
    }
    if !dead_ids.is_empty() {
        let mut guard = registry.borrow_mut();
        for did in dead_ids {
            guard.file_transfer_windows.remove(&did);
        }
    }
}

/// 为指定 `LiveViewerSession` 打开原生主会话窗口（`secondary_display_id == None`）或共享同一底层会话的独立副屏窗口（`Some(display_id)`）。
pub(super) fn open_remote_session_window(
    desktop_runtime: Arc<DesktopRuntime>,
    session: Arc<LiveViewerSession>,
    secondary_display_id: Option<u16>,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let session_id = session.session_id();
    if let Some(did) = secondary_display_id
        && let Some((existing_handle, _)) = registry
            .borrow()
            .secondary_sessions
            .get(&(session_id, did))
            .cloned()
    {
        if existing_handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            return;
        }
        registry
            .borrow_mut()
            .secondary_sessions
            .remove(&(session_id, did));
    }

    let mut initial_snapshot = session.snapshot();
    if let Some(did) = secondary_display_id {
        initial_snapshot.active_display_id = Some(did);
    }
    let session_title_name = session.device_name();
    let title = match secondary_display_id {
        Some(did) => format!(
            "{session_title_name} · Display {} · nnDesk secondary display",
            did + 1
        ),
        None => format!("{session_title_name} · nnDesk remote desktop"),
    };
    let bridge = DesktopSessionBridge::with_desktop_hooks_and_ui_for_display(
        Arc::clone(&session),
        secondary_display_id,
        desktop_runtime.window_command_sender(),
        Arc::clone(&desktop_runtime.transfer_manager),
        Arc::clone(&desktop_runtime.port_forward_runtime),
        desktop_runtime.ui_bridge(),
    );
    let device_name = session_title_name;

    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(SESSION_WIDTH), px(SESSION_HEIGHT)),
            cx,
        ))),
        window_min_size: Some(size(px(SESSION_MIN_WIDTH), px(SESSION_MIN_HEIGHT))),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };

    let rt_for_pump = Arc::clone(&desktop_runtime);
    let session_for_err = Arc::clone(&session);
    let reg_for_cleanup = Rc::clone(registry);

    match gpui_kit::open_window(window_options, cx, move |window, cx| {
        let win_target =
            SessionWindowTarget::from_gpui_window(session_id, secondary_display_id, window);
        bridge.attach_window_on_gui_thread(win_target);
        nndesk_ui::register_window_should_close(window, cx, move |_window, _cx| {
            // 在窗口 HWND 销毁前主动清回 `PKEY_AppUserModel_ID = VT_EMPTY`，防止 Shell 属性表残留。
            crate::win_taskbar_identity::clear_session_window_taskbar_identity(&win_target);
            true
        });

        let entity =
            cx.new(|cx| RemoteSessionView::new(device_name, initial_snapshot, bridge, window, cx));

        let weak_view = entity.downgrade();
        let session_for_pump = Arc::clone(&session);
        let ui_wakeup = match secondary_display_id {
            Some(did) => session_for_pump.display_ui_wakeup(did),
            None => session_for_pump.ui_wakeup(),
        };
        cx.spawn(async move |app| {
            let mut last_snapshot_at = std::time::Instant::now()
                .checked_sub(Duration::from_millis(SNAPSHOT_POLL_INTERVAL_MS))
                .unwrap_or_else(std::time::Instant::now);
            let mut last_seen_cursor_seq = 0u64;
            let mut last_seen_ack_seq = session_for_pump.latest_system_control_ack_seq();
            // 本窗口上次同步的光标脏版本号：变化时立即重绘，静态桌面下无需等待视频帧。
            let cursor_display_id = secondary_display_id
                .or_else(|| session_for_pump.snapshot().active_display_id)
                .unwrap_or(0);
            let mut last_cursor_revision =
                session_for_pump.cursor_revision_for_display(cursor_display_id);
            loop {
                let notified = ui_wakeup.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let latest_frame = match secondary_display_id {
                    Some(did) => session_for_pump.take_latest_decoded_frame_for_display(did),
                    None => session_for_pump.take_latest_decoded_frame_for_render(),
                };
                let pending_cursor = match session_for_pump.cursor_shape_since(last_seen_cursor_seq)
                {
                    Some((seq, shape)) => {
                        last_seen_cursor_seq = seq;
                        Some(shape)
                    }
                    None => None,
                };
                let latest_ack_seq = session_for_pump.latest_system_control_ack_seq();
                let has_pending_acks = latest_ack_seq > last_seen_ack_seq;
                let force_refresh = session_for_pump.take_force_ui_refresh();
                // 光标脏版本号变化（位置/可见性/形状/呈现迁移/能力更新）必须立即触发重绘，
                // 即使当前没有新视频帧到达（静态桌面场景）。
                let active_cursor_display = secondary_display_id
                    .or_else(|| session_for_pump.snapshot().active_display_id)
                    .unwrap_or(0);
                let current_cursor_revision =
                    session_for_pump.cursor_revision_for_display(active_cursor_display);
                let cursor_dirty = current_cursor_revision != last_cursor_revision;
                if cursor_dirty {
                    last_cursor_revision = current_cursor_revision;
                }
                // 任何新解码帧到达都必须先同步最新快照（阶段/代次），绝不因 240ms 窗口跳过同步。
                let should_sync_snapshot = should_sync_snapshot_before_frame(
                    force_refresh,
                    latest_frame.is_some(),
                    last_snapshot_at.elapsed().as_millis() as u64,
                );
                if latest_frame.is_none()
                    && pending_cursor.is_none()
                    && !has_pending_acks
                    && !should_sync_snapshot
                    && !cursor_dirty
                {
                    let wait_for = Duration::from_millis(SNAPSHOT_POLL_INTERVAL_MS)
                        .saturating_sub(last_snapshot_at.elapsed())
                        .clamp(Duration::from_millis(16), Duration::from_millis(120));
                    tokio::select! {
                        biased;
                        _ = notified => {}
                        _ = app.background_executor().timer(wait_for) => {}
                    }
                    continue;
                }
                // 仅用会话级单调序号驱动窗口唤醒与泵送节奏；真正的回执载荷统一由
                // 该窗口专属 `DesktopSessionBridge` 游标在 `drain_and_apply_system_control_acks` 内消费，
                // 避免窗口泵与渲染轮询各自直读同一队列导致同一条 ACK 被重复提交。
                let drain_pending_acks = if has_pending_acks {
                    last_seen_ack_seq = latest_ack_seq;
                    true
                } else {
                    false
                };
                let next_snapshot = if should_sync_snapshot {
                    last_snapshot_at = std::time::Instant::now();
                    let mut s = session_for_pump.snapshot();
                    if let Some(did) = secondary_display_id {
                        s.active_display_id = Some(did);
                    }
                    Some(s)
                } else {
                    None
                };
                let uac_warning = session_for_pump.uac_warning();
                let session_for_img = Arc::clone(&session_for_pump);
                let alive = weak_view
                    .update(app, |view, cx| {
                        // 必须先应用快照再推入新解码帧：进入新流 `Streaming` 时快照会清空旧代残帧，
                        // 若先推帧再清空会把刚到位的首帧擦掉并触发假等待。
                        if let Some(snap) = next_snapshot {
                            view.apply_snapshot(snap, cx);
                            view.set_uac_secure_desktop_warning(uac_warning, cx);
                        }
                        if let Some(frame) = latest_frame {
                            let presented_seq = frame.frame_seq;
                            if let Some(rendered_img) = view.push_decoded_frame_owned(frame, cx) {
                                match secondary_display_id {
                                    Some(did) => {
                                        session_for_img
                                            .record_rendered_image_for_display(did, rendered_img);
                                        // 帧真正上屏后通知协调器提交到期的光标呈现迁移。
                                        if session_for_img
                                            .record_frame_presented_for_display(did, presented_seq)
                                        {
                                            cx.notify();
                                        }
                                    }
                                    None => {
                                        session_for_img.record_rendered_image(rendered_img);
                                        let active_id = session_for_img
                                            .snapshot()
                                            .active_display_id
                                            .unwrap_or(0);
                                        if session_for_img.record_frame_presented_for_display(
                                            active_id,
                                            presented_seq,
                                        ) {
                                            cx.notify();
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(cursor_shape) = pending_cursor {
                            view.push_cursor_shape(&cursor_shape, cx);
                        }
                        if cursor_dirty {
                            // 光标状态变化：同步最新快照并立即重绘，静态桌面下零延迟响应。
                            view.sync_cursor_snapshot_from_bridge(cx);
                            view.sync_local_cursor_visibility();
                            cx.notify();
                        }
                        if drain_pending_acks {
                            view.drain_and_apply_system_control_acks(cx);
                        }
                        if force_refresh {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    if let Some(did) = secondary_display_id {
                        reg_for_cleanup
                            .borrow_mut()
                            .secondary_sessions
                            .remove(&(session_id, did));
                        let session_cleanup = Arc::clone(&session_for_pump);
                        let rt_handle = session_cleanup.runtime.clone();
                        rt_handle.spawn(async move {
                            let _ = session_cleanup.unsubscribe_detached_display(did).await;
                        });
                    } else {
                        let orphan_secondaries: Vec<AnyWindowHandle> = {
                            let mut guard = reg_for_cleanup.borrow_mut();
                            guard.sessions.remove(&session_id);
                            let keys: Vec<(SessionId, u16)> = guard
                                .secondary_sessions
                                .keys()
                                .filter(|(sid, _)| *sid == session_id)
                                .copied()
                                .collect();
                            keys.into_iter()
                                .filter_map(|k| guard.secondary_sessions.remove(&k).map(|(h, _)| h))
                                .collect()
                        };
                        app.update(|cx| {
                            for h in orphan_secondaries {
                                let _ = h.update(cx, |_, window, _| window.remove_window());
                            }
                        });
                        let session_cleanup = Arc::clone(&session_for_pump);
                        let rt_cleanup = Arc::clone(&rt_for_pump);
                        rt_cleanup.remove_viewer_session(session_cleanup.session_id());
                        let rt_handle = session_cleanup.runtime.clone();
                        rt_handle.spawn(async move {
                            if session_cleanup.take_lock_on_disconnect()
                                && let Some(transport) = session_cleanup.active_transport()
                            {
                                let _ = tokio::time::timeout(Duration::from_millis(250), async {
                                    let _ = transport
                                        .send_control(&ControlMessage::PowerAction(
                                            RemotePowerAction::LockScreen,
                                        ))
                                        .await;
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                })
                                .await;
                            }
                            let _ = session_cleanup
                                .disconnect_and_stop(
                                    "session window closed",
                                    ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                                )
                                .await;
                            rt_cleanup.remove_viewer_session(session_cleanup.session_id());
                            rt_cleanup
                                .reclaim_idle_file_transport(session_cleanup.effective_device_id());
                        });
                    }
                    break;
                }
            }
        })
        .detach();

        entity
    }) {
        Ok((any_handle, entity)) => match secondary_display_id {
            Some(did) => {
                registry
                    .borrow_mut()
                    .secondary_sessions
                    .insert((session_id, did), (any_handle, entity.downgrade()));
            }
            None => {
                registry
                    .borrow_mut()
                    .sessions
                    .insert(session_id, (any_handle, entity.downgrade()));
            }
        },
        Err(err) => {
            warn!("Failed to open the remote desktop session window: {err}");
            if let Some(did) = secondary_display_id {
                let rt_handle = session_for_err.runtime.clone();
                rt_handle.spawn(async move {
                    let _ = session_for_err.unsubscribe_detached_display(did).await;
                });
            } else {
                desktop_runtime.remove_viewer_session(session_for_err.session_id());
                let rt_handle = session_for_err.runtime.clone();
                rt_handle.spawn(async move {
                    let _ = session_for_err
                        .disconnect_and_stop(
                            "session window open failed",
                            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                        )
                        .await;
                });
            }
        }
    }
}
