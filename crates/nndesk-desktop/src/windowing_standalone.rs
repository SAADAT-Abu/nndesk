//! 独立应用窗口线程命令。
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, component::TitleBar, px, size,
};
use nndesk_application::ports::media::DecodedFrame;
use nndesk_domain::SessionId;
use nndesk_media::AtomicLatestFrameSlot;
use nndesk_ui::{StandaloneAppWindowBridge, StandaloneAppWindowSnapshot, StandaloneAppWindowView};
use tracing::warn;

use super::{SESSION_HEIGHT, SESSION_MIN_HEIGHT, SESSION_MIN_WIDTH, SESSION_WIDTH, WindowRegistry};
use crate::{win_window_icon::WindowIconGuard, win_window_ops::SessionWindowTarget};

/// 本地窗口壳标识独立于远端窗口和流代次，重连后仍可复用。
pub enum StandaloneCommand {
    Upsert {
        shell_id: SessionId,
        snapshot: Box<StandaloneAppWindowSnapshot>,
        bridge: Arc<dyn StandaloneAppWindowBridge>,
        frames: Option<Arc<AtomicLatestFrameSlot<DecodedFrame>>>,
    },
    Focus {
        shell_id: SessionId,
    },
    Close {
        shell_id: SessionId,
    },
}

type FrameSlot = Arc<AtomicLatestFrameSlot<DecodedFrame>>;

/// 槽位与窗口绑定在 GUI 线程一起替换，不将异步消息中的旧帧贴上新代次。
struct PresentedStream {
    binding: (u64, Option<u16>, u64),
    frames: Option<FrameSlot>,
}

pub(crate) struct StandaloneWindow {
    handle: AnyWindowHandle,
    view: WeakEntity<StandaloneAppWindowView>,
    target: SessionWindowTarget,
    icon: Option<WindowIconGuard>,
    icon_png: Option<Arc<[u8]>>,
    stream: Rc<RefCell<PresentedStream>>,
}

/// 仅由窗口线程维护外壳与窗口绑定，网络线程只能投递命令。
pub(super) fn handle(
    command: StandaloneCommand,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    match command {
        StandaloneCommand::Upsert {
            shell_id,
            snapshot,
            bridge,
            frames,
        } => {
            let snapshot = *snapshot;
            let existing = registry
                .borrow()
                .standalone_windows
                .get(&shell_id)
                .map(|entry| (entry.handle, entry.view.clone()));
            if let Some((handle, view)) = existing {
                let binding = snapshot.binding();
                let icon_png = snapshot.icon_png.clone();
                let applied = handle.update(cx, |_, window, app| {
                    view.update(app, |view, cx| {
                        view.replace_bridge(bridge, window);
                        view.apply_snapshot(snapshot, window, cx);
                    })
                });
                if matches!(applied, Ok(Ok(()))) {
                    if let Some(entry) = registry.borrow_mut().standalone_windows.get_mut(&shell_id)
                    {
                        *entry.stream.borrow_mut() = PresentedStream { binding, frames };
                        if entry.icon_png != icon_png {
                            entry.icon.take();
                            entry.icon = icon_png.as_deref().and_then(|png| {
                                match WindowIconGuard::apply(&entry.target, png) {
                                    Ok(icon) => Some(icon),
                                    Err(error) => {
                                        warn!(%error, "设置应用窗口图标失败");
                                        None
                                    }
                                }
                            });
                            entry.icon_png = icon_png;
                        }
                    }
                    return;
                }
                registry.borrow_mut().standalone_windows.remove(&shell_id);
                return;
            }
            open(shell_id, snapshot, bridge, frames, registry, cx);
        }
        StandaloneCommand::Focus { shell_id } => {
            let handle = registry
                .borrow()
                .standalone_windows
                .get(&shell_id)
                .map(|entry| entry.handle);
            if let Some(handle) = handle {
                let _ = handle.update(cx, |_, window, _| {
                    crate::win_window_ops::focus_session(window)
                });
            }
        }
        StandaloneCommand::Close { shell_id } => {
            let entry = registry.borrow_mut().standalone_windows.remove(&shell_id);
            if let Some(mut entry) = entry {
                crate::win_taskbar_identity::clear_session_window_taskbar_identity(&entry.target);
                entry.icon.take();
                let _ = entry.handle.update(cx, |_, window, cx| {
                    let _ = entry.view.update(cx, |view, _| view.close(window));
                    window.remove_window();
                });
            }
        }
    }
}

/// 使用实体及句柄的同一生命周期管理原生图标、解绑和图像资源。
fn open(
    shell_id: SessionId,
    snapshot: StandaloneAppWindowSnapshot,
    bridge: Arc<dyn StandaloneAppWindowBridge>,
    frames: Option<FrameSlot>,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(SESSION_WIDTH), px(SESSION_HEIGHT)),
            cx,
        ))),
        window_min_size: Some(size(px(SESSION_MIN_WIDTH), px(SESSION_MIN_HEIGHT))),
        titlebar: Some(TitlebarOptions {
            title: Some(snapshot.app_name.clone().into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };
    let binding = snapshot.binding();
    let icon_png = snapshot.icon_png.clone();
    let stream = Rc::new(RefCell::new(PresentedStream { binding, frames }));
    let stream_for_pump = Rc::clone(&stream);
    let registry_for_close = Rc::clone(registry);
    let registry_for_open = Rc::clone(registry);
    let bridge_on_failure = Arc::clone(&bridge);
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        let target = SessionWindowTarget::from_gpui_window(shell_id, None, window);
        if let Err(error) = crate::win_taskbar_identity::assign_standalone_app_taskbar_identity(
            &target, shell_id, 0,
        ) {
            warn!(%error, "设置应用窗口任务栏身份失败");
        }
        let icon = icon_png
            .as_deref()
            .and_then(|png| match WindowIconGuard::apply(&target, png) {
                Ok(icon) => Some(icon),
                Err(error) => {
                    warn!(%error, "设置应用窗口图标失败");
                    None
                }
            });
        let entity = cx.new(|cx| StandaloneAppWindowView::new(snapshot, bridge, window, cx));
        let registry_for_cleanup = Rc::clone(&registry_for_close);
        entity.update(cx, |view, _| {
            view.set_close_hook(move || {
                crate::win_taskbar_identity::clear_session_window_taskbar_identity(&target);
                registry_for_cleanup
                    .borrow_mut()
                    .standalone_windows
                    .remove(&shell_id);
            });
        });
        let weak = entity.downgrade();
        let close_view = weak.clone();
        window.on_window_should_close(cx, move |window, app| {
            let _ = close_view.update(app, |view, _| view.close(window));
            true
        });
        let pump_view = weak.clone();
        let window_handle = window.window_handle();
        cx.spawn(async move |app| {
            loop {
                app.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let (binding, frame) = {
                    let stream = stream_for_pump.borrow();
                    (
                        stream.binding,
                        stream.frames.as_ref().and_then(|slot| slot.take_latest()),
                    )
                };
                if let (Some(slot), Some(frame)) = (binding.1, frame) {
                    if window_handle
                        .update(app, |_, _, app| {
                            pump_view.update(app, |view, cx| {
                                if let Err(error) = view
                                    .push_decoded_frame_owned(binding.0, slot, binding.2, frame, cx)
                                {
                                    warn!(%error, "应用窗口画面更新失败");
                                }
                            })
                        })
                        .is_err()
                    {
                        break;
                    }
                } else if pump_view.upgrade().is_none() {
                    break;
                }
            }
        })
        .detach();
        registry_for_open.borrow_mut().standalone_windows.insert(
            shell_id,
            StandaloneWindow {
                handle: window.window_handle(),
                view: weak,
                target,
                icon,
                icon_png,
                stream,
            },
        );
        entity
    });
    if let Err(error) = opened {
        warn!(%error, "创建应用窗口失败");
        bridge_on_failure.detach_and_close();
    }
}

/// 已打开的应用窗必须随全局主题设置刷新，而无需重建会话或帧槽。
pub(super) fn refresh_themes(
    registry: &Rc<RefCell<WindowRegistry>>,
    preference: nndesk_application::ports::storage::ThemePreference,
    reduce_motion: bool,
    cx: &mut App,
) {
    let windows: Vec<_> = registry
        .borrow()
        .standalone_windows
        .values()
        .map(|entry| (entry.handle, entry.view.clone()))
        .collect();
    for (handle, view) in windows {
        if let Err(error) = handle.update(cx, |_, window, cx| {
            let appearance = window.appearance();
            let _ = view.update(cx, |_, cx| {
                nndesk_ui::theme::apply_theme_preference(preference, reduce_motion, appearance, cx);
                cx.notify();
            });
            window.refresh();
        }) {
            warn!(%error, "刷新应用窗口主题失败");
        }
    }
}
