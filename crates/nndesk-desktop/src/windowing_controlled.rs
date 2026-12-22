//! 本机被远控桌面置顶防录屏胶囊窗生命周期编排（`windowing` 子模块）：
//! - 当存在入站远控会话时，在主显示器顶部居中偏右按 `388 × 44` 打开无标题栏置顶胶囊窗（Windows 下挂载 `HWND_TOPMOST` + `WDA_EXCLUDEFROMCAPTURE`），并驱动 `1000ms` 读秒刷新同步悬浮窗与主控制台；
//! - 当全部入站远控会话结束或被主动踢出时，立即销毁关闭悬浮胶囊窗并刷新主控制台返回原导航页。
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use gpui_kit::{
    App, AppContext as _, Bounds, Pixels, TitlebarOptions, WindowBounds, WindowDecorations,
    WindowKind, WindowOptions, px, size,
};
use nndesk_ui::{ActiveThemePreferences, HostControlledBannerView};
use tracing::warn;

use super::WindowRegistry;
use crate::{
    runtime::{DesktopRuntime, WindowCommand},
    win_window_ops::configure_host_controlled_banner_window,
};

const BANNER_WIDTH: f32 = 388.0;
const BANNER_HEIGHT: f32 = 44.0;
// macOS 顶部菜单栏 + 刘海安全高度约 37pt，设 48pt 彻底避免悬浮被控胶囊条与系统顶栏重叠遮挡。
#[cfg(target_os = "macos")]
const BANNER_TOP_MARGIN: f32 = 48.0;
#[cfg(not(target_os = "macos"))]
const BANNER_TOP_MARGIN: f32 = 18.0;
const BANNER_RIGHT_BIAS: f32 = 120.0;
const BANNER_EDGE_MARGIN: f32 = 16.0;

/// 同步入站被控状态至主控制台视图与桌面置顶悬浮胶囊窗：非空时打开/刷新胶囊窗，变空时立即关闭。
pub(super) fn sync_incoming_host_banner(
    desktop_runtime: Arc<DesktopRuntime>,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    if let Some((console_handle, weak_console)) = registry.borrow().console.clone() {
        let _ = console_handle.update(cx, |_, _, cx| {
            let _ = weak_console.update(cx, |view, cx| view.refresh_snapshots(cx));
        });
    }

    let controllers = desktop_runtime.incoming_controller_snapshots();
    if controllers.is_empty() {
        let existing = registry.borrow_mut().controlled_banner.take();
        if let Some((handle, _)) = existing {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        return;
    }

    if let Some((handle, weak_banner)) = registry.borrow().controlled_banner.clone() {
        let alive = handle
            .update(cx, |_, window, cx| {
                configure_host_controlled_banner_window(window);
                let _ = weak_banner.update(cx, |view, cx| view.refresh(cx));
            })
            .is_ok();
        if alive {
            return;
        }
        registry.borrow_mut().controlled_banner = None;
    }

    let bounds = compute_banner_bounds(cx);
    let settings = desktop_runtime.cached_settings();
    let theme_prefs = ActiveThemePreferences {
        preference: settings.theme,
        reduce_motion: settings.reduce_motion,
    };
    let bridge = desktop_runtime.ui_bridge();
    let expand_tx = desktop_runtime.window_command_sender();
    let on_expand: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = expand_tx.send(WindowCommand::OpenBeingControlledConsole);
    });

    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        // macOS 胶囊由应用侧自绘拖动区接管（`app_owns_titlebar_drag: true`）：
        // 当 `titlebar` 为 `None` 时 `gpui-pre-macos` 仅使用 `Titled | FullSizeContentView`，
        // 不添加 `NSWindowStyleMask::Closable`（避免原生红叉与左侧 12px 胶囊文本重叠），
        // 同时 `_opaqueRectForWindowMoveWhenInTitlebar` 仍按 `app_owns_titlebar_drag` 返回全视图，
        // `performWindowDragWithEvent:` 与 `is_movable` 保持生效；Windows/Linux 保持原 `Some(...)` 不变。
        titlebar: (!cfg!(target_os = "macos")).then(|| TitlebarOptions {
            title: Some("nnDesk · being controlled".into()),
            appears_transparent: true,
            ..Default::default()
        }),
        focus: false,
        show: true,
        // macOS/Windows 继续使用非激活浮窗 `PopUp`；Linux X11 下 `PopUp` 会设置
        // `override_redirect=1`，导致窗口管理器忽略 `_NET_WM_MOVERESIZE`（`start_window_move()`），
        // 因此 Linux 改用受窗口管理器接管的 `Floating` 保证被控胶囊可正常拖动。
        kind: if cfg!(target_os = "linux") {
            WindowKind::Floating
        } else {
            WindowKind::PopUp
        },
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_min_size: Some(size(px(BANNER_WIDTH), px(BANNER_HEIGHT))),
        window_decorations: Some(WindowDecorations::Client),
        // macOS 上自绘胶囊拖动区由应用侧接管 `start_window_move`，需关闭 AppKit 原生标题栏拖动；
        // Windows/Linux 保持默认值，继续依赖 `WindowControlArea::Drag` 原生命中行为。
        app_owns_titlebar_drag: cfg!(target_os = "macos"),
        ..WindowOptions::default()
    };

    let rt_tick = Arc::clone(&desktop_runtime);
    let reg_tick = Rc::clone(registry);
    let reg_release = Rc::clone(registry);

    match gpui_kit::open_window(window_options, cx, move |window, cx| {
        let target_handle = window.window_handle();
        configure_host_controlled_banner_window(window);

        let entity =
            cx.new(|cx| HostControlledBannerView::new(bridge, on_expand, theme_prefs, window, cx));
        let weak_banner = entity.downgrade();

        cx.observe_release(&entity, move |_view, _cx| {
            let mut guard = reg_release.borrow_mut();
            if guard
                .controlled_banner
                .as_ref()
                .is_some_and(|(h, _)| *h == target_handle)
            {
                guard.controlled_banner = None;
            }
        })
        .detach();

        cx.spawn(async move |app| {
            loop {
                app.background_executor()
                    .timer(Duration::from_secs(1))
                    .await;
                if rt_tick.incoming_controller_snapshots().is_empty() {
                    let rt_close = Arc::clone(&rt_tick);
                    let reg_close = Rc::clone(&reg_tick);
                    app.update(|cx| sync_incoming_host_banner(rt_close, &reg_close, cx));
                    break;
                }
                let alive = weak_banner.update(app, |view, cx| view.refresh(cx)).is_ok();
                if !alive {
                    break;
                }
                let reg_console = Rc::clone(&reg_tick);
                app.update(|cx| {
                    if let Some((console_h, weak_c)) = reg_console.borrow().console.clone() {
                        let _ = console_h.update(cx, |_, _, cx| {
                            let _ = weak_c.update(cx, |view, cx| view.refresh_snapshots(cx));
                        });
                    }
                });
            }
        })
        .detach();

        entity
    }) {
        Ok((any_handle, entity)) => {
            registry.borrow_mut().controlled_banner = Some((any_handle, entity.downgrade()));
        }
        Err(err) => {
            warn!(
                "Failed to open the desktop “This computer is being controlled” pinned capsule window: {err}"
            );
        }
    }
}

fn compute_banner_bounds(cx: &App) -> Bounds<Pixels> {
    let mut bounds = Bounds::centered(None, size(px(BANNER_WIDTH), px(BANNER_HEIGHT)), cx);
    if let Some(display) = cx.primary_display() {
        let db = display.bounds();
        bounds.origin.y = db.origin.y + px(BANNER_TOP_MARGIN);
        let min_x = db.origin.x + px(BANNER_EDGE_MARGIN);
        let max_x =
            (db.origin.x + db.size.width - px(BANNER_WIDTH + BANNER_EDGE_MARGIN)).max(min_x);
        bounds.origin.x = (bounds.origin.x + px(BANNER_RIGHT_BIAS)).clamp(min_x, max_x);
    } else {
        bounds.origin.y = px(BANNER_TOP_MARGIN);
    }
    bounds
}
