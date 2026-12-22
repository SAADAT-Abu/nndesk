//! 本机被远控桌面置顶安全胶囊窗生命周期编排（`windowing` 子模块）：
//! - 当存在入站远控会话时，按 `388 × 44` 打开无标题栏置顶胶囊窗：macOS/Linux 保持顶部原位置与采集行为；
//!   Windows 隐藏创建并在首帧后按主屏工作区底部居中无焦点显示（WDA_NONE 主控可见、本地输入保护 subclass）；
//! - 后续 `1000ms` 读秒刷新仅幂等维护窗口属性与视图内容，不重置本地拖动后的位置；
//! - 当全部入站远控会话结束或被主动踢出时，立即销毁关闭悬浮胶囊窗并刷新主控制台返回原导航页。
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Pixels, TitlebarOptions, WeakEntity,
    WindowBounds, WindowDecorations, WindowKind, WindowOptions, px, size,
};
use nndesk_ui::controlled_banner::HostBannerLocalActionGuard;
use nndesk_ui::{ActiveThemePreferences, HostControlledBannerView};
use tracing::warn;

use super::WindowRegistry;
#[cfg(windows)]
use crate::win_window_ops::{
    active_host_controlled_banner_local_press_generation, controlled_banner_window_hwnd,
    position_host_controlled_banner_window_initial, show_host_controlled_banner_window_no_activate,
    take_host_controlled_banner_action_authorization_for_generation,
};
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

/// 将本地胶囊按钮的手势授权请求转发到对应 HWND；句柄提取失败时所有动作均失败关闭。
#[cfg(windows)]
struct WindowsBannerLocalActionGuard {
    hwnd: Option<isize>,
}

#[cfg(windows)]
impl HostBannerLocalActionGuard for WindowsBannerLocalActionGuard {
    /// 读取该胶囊窗口当前有效的本地按下代次，缺失句柄或输入状态时返回 None。
    fn active_local_press_generation(&self) -> Option<u64> {
        self.hwnd
            .and_then(active_host_controlled_banner_local_press_generation)
    }

    /// 按绑定代次消费一次性授权；句柄缺失、错窗或错代次一律返回 false。
    fn take_action_authorization(&self, expected_generation: u64) -> bool {
        self.hwnd.is_some_and(|hwnd| {
            take_host_controlled_banner_action_authorization_for_generation(
                hwnd,
                expected_generation,
            )
        })
    }
}

/// 既有胶囊窗刷新后的编排结果：保留当前槽位，或继续执行下方新建流程。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ExistingBannerOutcome {
    Keep,
    Rebuild,
}

/// 按旧句柄清理槽位的结果，区分正常清理、已缺失与重入替换，避免误删新窗口。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BannerClearOutcome {
    Cleared,
    Missing,
    Replaced,
}

/// 注册表槽位访问抽象：让借用释放、重入清理和句柄匹配规则可用纯 fake 注册表回归。
pub(super) trait ControlledBannerSlot {
    type Handle: Clone + PartialEq;
    type Banner: Clone;

    /// 返回槽位只读引用；快照克隆必须在独立语句中完成，避免把 `Ref` 带入刷新回调。
    fn banner_slot(&self) -> &Option<(Self::Handle, Self::Banner)>;

    /// 返回槽位可变引用；只允许在已经释放旧借用的独立 `borrow_mut` 守卫内使用。
    fn banner_slot_mut(&mut self) -> &mut Option<(Self::Handle, Self::Banner)>;
}

impl ControlledBannerSlot for WindowRegistry {
    type Handle = AnyWindowHandle;
    type Banner = WeakEntity<HostControlledBannerView>;

    /// 将注册表中的受控胶囊字段暴露给通用编排辅助，不改变其所有权。
    fn banner_slot(&self) -> &Option<(Self::Handle, Self::Banner)> {
        &self.controlled_banner
    }

    /// 仅在调用方持有可变借用时暴露字段，句柄匹配清理由通用辅助统一执行。
    fn banner_slot_mut(&mut self) -> &mut Option<(Self::Handle, Self::Banner)> {
        &mut self.controlled_banner
    }
}

/// 只清理与旧句柄匹配的槽位；发生重入替换时明确保留新槽位。
fn clear_option_if_matching<H: PartialEq, B>(
    slot: &mut Option<(H, B)>,
    expected: &H,
) -> BannerClearOutcome {
    if slot
        .as_ref()
        .is_some_and(|(current, _)| current == expected)
    {
        *slot = None;
        BannerClearOutcome::Cleared
    } else if slot.is_some() {
        BannerClearOutcome::Replaced
    } else {
        BannerClearOutcome::Missing
    }
}

/// 在独立可变借用中清理匹配槽位，绝不携带之前的不可变 `Ref` 进入清理。
pub(super) fn clear_banner_if_matching<S: ControlledBannerSlot>(
    registry: &RefCell<S>,
    expected: &S::Handle,
) -> BannerClearOutcome {
    let mut guard = registry.borrow_mut();
    clear_option_if_matching(guard.banner_slot_mut(), expected)
}

/// 刷新既有胶囊窗：先在独立语句中克隆快照并释放 `Ref`，失败后按句柄清理再决定是否重建。
/// 若刷新期间已经重入安装新窗口，保留新槽位且不再重复新建，防止旧失败路径覆盖新窗口。
pub(super) fn sync_existing_banner_slot<S: ControlledBannerSlot>(
    registry: &RefCell<S>,
    refresh: impl FnOnce(&S::Handle, &S::Banner) -> bool,
) -> ExistingBannerOutcome {
    let existing = registry.borrow().banner_slot().clone();
    let Some((handle, banner)) = existing else {
        return ExistingBannerOutcome::Rebuild;
    };
    if refresh(&handle, &banner) {
        return ExistingBannerOutcome::Keep;
    }
    match clear_banner_if_matching(registry, &handle) {
        BannerClearOutcome::Cleared | BannerClearOutcome::Missing => ExistingBannerOutcome::Rebuild,
        BannerClearOutcome::Replaced => ExistingBannerOutcome::Keep,
    }
}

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

    let existing_outcome = sync_existing_banner_slot(registry, |handle, weak_banner| {
        handle
            .update(cx, |_, window, cx| {
                if !configure_host_controlled_banner_window(window) {
                    warn!("刷新被控胶囊窗原生属性失败，移除旧窗口并尝试重建");
                    window.remove_window();
                    return false;
                }
                let refreshed = weak_banner.update(cx, |view, cx| view.refresh(cx)).is_ok();
                if !refreshed {
                    warn!("刷新被控胶囊窗视图失败，移除旧窗口并尝试重建");
                    window.remove_window();
                }
                refreshed
            })
            .unwrap_or(false)
    });
    if existing_outcome == ExistingBannerOutcome::Keep {
        return;
    }

    let bounds = compute_banner_bounds(cx);
    let settings = desktop_runtime.cached_settings();
    let theme_prefs = ActiveThemePreferences {
        preference: settings.theme,
        reduce_motion: settings.reduce_motion,
    };
    let bridge = desktop_runtime.ui_bridge();
    let expand_tx = desktop_runtime.window_command_sender();
    let on_expand_tx = expand_tx.clone();
    let on_expand: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = on_expand_tx.send(WindowCommand::OpenBeingControlledConsole);
    });
    let failure_tx = expand_tx.clone();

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
        // Windows 先隐藏创建，待 open_window 完成首帧绘制后再以 SW_SHOWNOACTIVATE 延迟显示。
        show: !cfg!(windows),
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
        let configured = configure_host_controlled_banner_window(window);
        #[cfg(windows)]
        let positioned = configured && position_host_controlled_banner_window_initial(window);
        #[cfg(not(windows))]
        let positioned = true;
        let ready = configured && positioned;
        #[cfg(windows)]
        if ready {
            window.bounds_changed(cx);
        }
        #[cfg(windows)]
        let local_action_guard: Option<Arc<dyn HostBannerLocalActionGuard>> =
            Some(Arc::new(WindowsBannerLocalActionGuard {
                hwnd: controlled_banner_window_hwnd(window),
            }));
        #[cfg(not(windows))]
        let local_action_guard: Option<Arc<dyn HostBannerLocalActionGuard>> = None;

        let entity = cx.new(|cx| {
            HostControlledBannerView::new(
                bridge,
                on_expand,
                theme_prefs,
                local_action_guard,
                window,
                cx,
            )
        });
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

        // 首帧根视图绘制完成后再同步 GPUI 视口并无焦点显示；任何失败都统一回退主控台。
        window.defer(cx, move |window, _cx| {
            if !ready {
                warn!("被控胶囊窗配置或定位失败，移除隐藏窗口并回退主控台断开入口");
                window.remove_window();
                let _ = failure_tx.send(WindowCommand::OpenBeingControlledConsole);
            } else {
                #[cfg(windows)]
                {
                    window.bounds_changed(_cx);
                    if !show_host_controlled_banner_window_no_activate(window) {
                        warn!("被控胶囊窗延迟显示失败，移除窗口并回退主控台断开入口");
                        window.remove_window();
                        let _ = failure_tx.send(WindowCommand::OpenBeingControlledConsole);
                    }
                }
            }
        });

        entity
    }) {
        Ok((any_handle, entity)) => {
            registry.borrow_mut().controlled_banner = Some((any_handle, entity.downgrade()));
        }
        Err(err) => {
            warn!("打开桌面「本机被控中」置顶胶囊窗失败：{err}，回退主控台断开入口");
            let _ = expand_tx.send(WindowCommand::OpenBeingControlledConsole);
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

#[cfg(test)]
#[path = "../tests/suites/windowing_controlled.rs"]
mod tests;
