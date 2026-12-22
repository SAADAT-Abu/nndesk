//! 共享窗口控制按钮渲染与跨平台关闭拦截登记：
//! - 原生三键在 macOS 保持空输出，Windows 常规态交给 `WindowControlArea` 原生命中测试；
//! - Linux X11/Wayland 后端忽略 `on_hit_test_window_control`，由客户端点击处理器执行
//!   最小化/缩放/关闭，且 server-side decorations 下隐藏自绘三键避免与系统标题栏重复；
//! - Windows 全屏态下原生命中测试被 gpui 短路，改为挂载显式点击动作并由缩放键退出全屏；
//! - 关闭动作统一走 `request_window_close` 拦截链；
//! - `WindowCloseRegistry` 按 `WindowId` 保存每窗口关闭回调，并通过应用级 `on_window_closed` 订阅
//!   在任意真实窗口销毁路径（含程序化 `window.remove_window()`）自动清理，杜绝条目与捕获资源泄漏。
//!
//! @author kongweiguang

use std::{collections::HashMap, rc::Rc};

use gpui_kit::{
    AnyElement, App, Decorations, Global, Pixels, Subscription, Window, WindowControls, WindowId,
    div, prelude::*,
};
#[cfg(not(target_os = "macos"))]
use gpui_kit::{
    Hsla, MouseButton, Role, TestSupportExt, WindowControlArea,
    assets::IconName,
    component::{Icon, Sizable as _},
};

use nndesk_domain::DeviceOs;

use crate::theme::ThemeTokens;
#[cfg(not(target_os = "macos"))]
use crate::{session::input_bridge::current_local_os, window_drag::TitlebarInteractiveExt};

/// 每窗口关闭拦截回调：返回 `true` 允许关闭，`false` 保留窗口并维持后续拦截资格。
type WindowCloseHandler = Rc<dyn Fn(&mut Window, &mut App) -> bool>;

/// 应用级窗口关闭拦截登记表：以 `WindowId` 索引回调并持有应用级窗口销毁订阅，
/// 供 Linux 自绘关闭按钮、系统关闭链与程序化 `remove_window()` 统一清理同一来源。
pub struct WindowCloseRegistry {
    handlers: HashMap<WindowId, WindowCloseHandler>,
    /// 应用生命周期订阅：任何窗口真正销毁时按 `WindowId` 移除登记项，覆盖绕过
    /// `request_window_close` 与 OS `should_close` 的程序化 `window.remove_window()` 路径。
    _window_closed: Subscription,
}

impl Global for WindowCloseRegistry {}

impl WindowCloseRegistry {
    /// 创建登记表并安装应用级 `on_window_closed` 清理订阅；调用前注册表尚未写入全局，
    /// 因此订阅回调只会在后续窗口真正销毁时触发。
    fn new(cx: &mut App) -> Self {
        let subscription = cx.on_window_closed(|cx, window_id| {
            if cx.has_global::<WindowCloseRegistry>() {
                cx.update_global::<WindowCloseRegistry, _>(|registry, _| {
                    registry.handlers.remove(&window_id);
                });
            }
        });
        Self {
            handlers: HashMap::new(),
            _window_closed: subscription,
        }
    }

    /// 判断指定窗口 id 是否仍有已登记的关闭拦截回调；允许关闭或任何窗口销毁后必须为 `false`。
    pub fn contains_window(&self, window_id: WindowId) -> bool {
        self.handlers.contains_key(&window_id)
    }
}

/// 确保 `WindowCloseRegistry` 全局存在并仅安装一次应用级窗口销毁清理订阅，
/// 避免重复初始化导致订阅冗余或漏装清理回调。
fn ensure_window_close_registry(cx: &mut App) {
    if !cx.has_global::<WindowCloseRegistry>() {
        let registry = WindowCloseRegistry::new(cx);
        cx.set_global(registry);
    }
}

/// 为窗口登记关闭拦截回调并安装 GPUI 系统关闭入口：
/// 回调存入 `WindowCloseRegistry` 后，由 Linux 自绘关闭按钮与 OS 关闭链共享同一个 `Rc`；
/// OS 关闭返回 `true` 时同步清理登记项，避免窗口销毁后残留回调。
pub fn register_window_should_close(
    window: &mut Window,
    cx: &mut App,
    handler: impl Fn(&mut Window, &mut App) -> bool + 'static,
) {
    let window_id = window.window_handle().window_id();
    let handler: WindowCloseHandler = Rc::new(handler);
    ensure_window_close_registry(cx);
    cx.update_global::<WindowCloseRegistry, _>(|registry, _| {
        registry.handlers.insert(window_id, Rc::clone(&handler));
    });
    let handler_for_os_close = Rc::clone(&handler);
    window.on_window_should_close(cx, move |window, cx| {
        let allow_close = handler_for_os_close(window, cx);
        if allow_close && cx.has_global::<WindowCloseRegistry>() {
            cx.update_global::<WindowCloseRegistry, _>(|registry, _| {
                registry.handlers.remove(&window_id);
            });
        }
        allow_close
    });
}

/// 请求关闭窗口并统一执行已登记拦截回调：
/// 先克隆回调再调用，避免 Handler 内访问 `cx`/全局状态造成可变借用冲突；
/// 无登记回调或回调返回 `true` 时清理登记项并调用 `window.remove_window()`，
/// 返回 `false` 时保留窗口且不注销回调，供下一次关闭继续询问。
pub fn request_window_close(window: &mut Window, cx: &mut App) {
    let window_id = window.window_handle().window_id();
    let handler = cx
        .try_global::<WindowCloseRegistry>()
        .and_then(|registry| registry.handlers.get(&window_id).cloned());
    let allow_close = match handler {
        Some(handler) => handler(window, cx),
        None => true,
    };
    if allow_close {
        if cx.has_global::<WindowCloseRegistry>() {
            cx.update_global::<WindowCloseRegistry, _>(|registry, _| {
                registry.handlers.remove(&window_id);
            });
        }
        window.remove_window();
    }
}

/// 判断指定平台与窗口装饰模式是否由应用侧自绘窗口控制按钮：
/// - macOS 始终由系统红绿灯承担窗口控制，不绘制右侧三键；
/// - Linux 仅在客户端装饰（CSD）下自绘三键；`Decorations::Server` 时窗口管理器已托管标题栏
///   与控制按钮，继续渲染会与系统三键重复，必须隐藏（无边框 Floating/CSD 请求 Client 时仍保留）；
/// - Windows/未知平台不依赖服务端标题栏，必须保留自绘三键以覆盖隐藏原生标题栏场景。
pub const fn renders_native_window_controls(platform: DeviceOs, decorations: Decorations) -> bool {
    match platform {
        DeviceOs::MacOs => false,
        DeviceOs::Linux => matches!(decorations, Decorations::Client { .. }),
        DeviceOs::Windows | DeviceOs::Unknown => true,
    }
}

/// 判断窗口控制按钮是否需要客户端显式点击动作：
/// - Linux X11/Wayland 忽略 `on_hit_test_window_control`，始终需要客户端显式派发动作；
/// - Windows 非全屏继续走原生 `WM_NCHITTEST` 命中与系统命令，避免重复触发；
/// - Windows 全屏时 gpui-pre-windows 直接短路命中测试，必须改挂显式动作才能恢复点击；
/// - 未知平台沿用 Windows 回退策略，macOS 无自绘三键。
pub const fn uses_explicit_window_controls(platform: DeviceOs, is_fullscreen: bool) -> bool {
    match platform {
        DeviceOs::MacOs => false,
        DeviceOs::Linux => true,
        DeviceOs::Windows | DeviceOs::Unknown => is_fullscreen,
    }
}

/// 统计应用侧实际渲染的右侧系统窗口控制按钮数量：Linux server-side decorations 与 macOS
/// 不渲染自绘三键，返回 `0` 让标题栏布局预算同步收回按钮宽度与分隔线，避免残留空占位。
pub const fn visible_window_control_count_for(
    platform: DeviceOs,
    decorations: Decorations,
    controls: WindowControls,
) -> usize {
    if !renders_native_window_controls(platform, decorations) {
        return 0;
    }
    let minimize = if controls.minimize { 1 } else { 0 };
    let maximize = if controls.maximize { 1 } else { 0 };
    1 + minimize + maximize
}

/// 渲染原生无框窗口控制按钮组（最小化 / 最大化还原 / 关闭）。
///
/// macOS 平台由系统原生红绿灯承担窗口控制，此处保持空输出杜绝右侧重复三键；
/// Linux `Decorations::Server` 下由窗口管理器绘制标题栏与控制键，同样返回空元素避免重复；
/// 其余场景命中交给平台 `WindowControlArea`，并在 Linux 或 Windows 全屏态挂载显式点击动作。
pub fn native_window_controls(
    id_prefix: &'static str,
    height: Pixels,
    window: &Window,
    theme: ThemeTokens,
) -> AnyElement {
    #[cfg(target_os = "macos")]
    {
        let _ = (id_prefix, height, window, theme);
        div().into_any_element()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let platform = current_local_os();
        if !renders_native_window_controls(platform, window.window_decorations()) {
            return div().into_any_element();
        }
        let supported = window.window_controls();
        let is_fullscreen = window.is_fullscreen();
        let explicit_actions = uses_explicit_window_controls(platform, is_fullscreen);
        let mut controls = div()
            .id((id_prefix, 0u32))
            .flex()
            .flex_row()
            .items_center()
            .flex_shrink_0()
            .h(height);

        if supported.minimize {
            controls = controls.child(window_control_button(
                (id_prefix, 1u32),
                WindowControlArea::Min,
                IconName::WindowMinimize,
                "Minimize window",
                height,
                explicit_actions,
                theme,
            ));
        }

        if supported.maximize {
            let (icon, label) = if is_fullscreen {
                (IconName::WindowRestore, "Exit full screen")
            } else if window.is_maximized() {
                (IconName::WindowRestore, "Restore window")
            } else {
                (IconName::WindowMaximize, "Maximize window")
            };
            controls = controls.child(window_control_button(
                (id_prefix, 2u32),
                WindowControlArea::Max,
                icon,
                label,
                height,
                explicit_actions,
                theme,
            ));
        }

        controls
            .child(window_control_button(
                (id_prefix, 3u32),
                WindowControlArea::Close,
                IconName::WindowClose,
                "Close window",
                height,
                explicit_actions,
                theme,
            ))
            .into_any_element()
    }
}

/// 渲染单个系统窗口控制按钮，关闭按钮悬停采用语义窗口关闭红底配高对比白字；
/// 必须在外层标题栏已提升为拖动区后为自身命中框添加 `.occlude()`，否则 Windows 原生命中检测
/// 按插入顺序先看到父级 `Drag` 会把最小化/最大化/关闭全部抢成 `HTCAPTION`，导致三键点击失效；
/// `explicit_actions` 仅在 Linux（后端忽略 `on_hit_test_window_control`）与 Windows 全屏
/// （gpui 短路命中测试）启用，挂载客户端点击处理并执行最小化/缩放/关闭窗口动作，
/// 非全屏 Windows 保持仅原生命中路径以杜绝系统命令与显式回调双重点击。
#[cfg(not(target_os = "macos"))]
fn window_control_button(
    id: (&'static str, u32),
    area: WindowControlArea,
    icon: IconName,
    aria_label: &'static str,
    height: Pixels,
    explicit_actions: bool,
    theme: ThemeTokens,
) -> AnyElement {
    let is_close = matches!(area, WindowControlArea::Close);
    let hover_bg: Hsla = if is_close {
        theme.window_close_hover
    } else {
        theme.hover
    };
    let active_bg: Hsla = if is_close {
        theme.window_close_hover.opacity(0.85)
    } else {
        theme.selected
    };
    let hover_fg: Hsla = if is_close {
        theme.primary_foreground
    } else {
        theme.foreground
    };

    div()
        .id(id)
        .titlebar_occlude()
        .w(theme.metrics.window_control_width)
        .h(height)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .text_color(theme.muted)
        .role(Role::Button)
        .aria_label(aria_label)
        .window_control_area(area)
        .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
        .active(move |style| style.bg(active_bg).text_color(hover_fg))
        .when(explicit_actions, |button| {
            button
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    dispatch_window_control_action(area, window, cx);
                })
        })
        .child(Icon::new(icon).small())
        .test_support()
        .into_any_element()
}

/// Linux 客户端自绘窗口三键的语义动作：与具体 `Window` 解耦，便于单测用记录目标锁定映射。
#[cfg(not(target_os = "macos"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowControlAction {
    Minimize,
    Zoom,
    Close,
}

/// 将 `WindowControlArea` 映射为客户端动作；`Drag` 区域与非控制区不产生任何窗口动作。
#[cfg(not(target_os = "macos"))]
pub(crate) const fn window_control_action(area: WindowControlArea) -> Option<WindowControlAction> {
    match area {
        WindowControlArea::Min => Some(WindowControlAction::Minimize),
        WindowControlArea::Max => Some(WindowControlAction::Zoom),
        WindowControlArea::Close => Some(WindowControlAction::Close),
        WindowControlArea::Drag => None,
    }
}

/// 窗口控制动作执行目标抽象：生产由 `Window` 实现，外置测试用记录桩验证 Linux 三键
/// 分别派发最小化/缩放/关闭，不触发测试平台未实现的系统调用。
#[cfg(not(target_os = "macos"))]
pub(crate) trait WindowControlTarget {
    /// 请求平台最小化窗口；测试实现可仅记录动作以避开测试平台未实现的最小化调用。
    fn minimize_window(&self);

    /// 请求平台缩放/最大化切换窗口；测试实现可仅记录动作以避开未实现的缩放调用。
    fn zoom_window(&self);

    /// 请求关闭窗口；生产 `Window` 实现必须经过 `request_window_close` 统一拦截链。
    fn close_window(&mut self, cx: &mut App);
}

#[cfg(not(target_os = "macos"))]
impl WindowControlTarget for Window {
    /// 代理到平台最小化请求。
    fn minimize_window(&self) {
        Window::minimize_window(self);
    }

    /// 代理到平台缩放/最大化切换请求；全屏态下该键语义统一为退出全屏，
    /// 避免 Windows 全屏窗口调用系统最大化命令无效或无法回到窗口态。
    fn zoom_window(&self) {
        if self.is_fullscreen() {
            self.toggle_fullscreen();
        } else {
            Window::zoom_window(self);
        }
    }

    /// 走统一关闭拦截链，保证 Linux 自绘关闭键与系统关闭行为一致。
    fn close_window(&mut self, cx: &mut App) {
        request_window_close(self, cx);
    }
}

/// 按 `WindowControlArea` 派发 Linux 客户端窗口动作；动作映射集中在 `window_control_action` 中保证无歧义。
#[cfg(not(target_os = "macos"))]
pub(crate) fn dispatch_window_control_action<T: WindowControlTarget>(
    area: WindowControlArea,
    target: &mut T,
    cx: &mut App,
) {
    match window_control_action(area) {
        Some(WindowControlAction::Minimize) => target.minimize_window(),
        Some(WindowControlAction::Zoom) => target.zoom_window(),
        Some(WindowControlAction::Close) => target.close_window(cx),
        None => {}
    }
}

#[cfg(test)]
#[path = "../../tests/suites/window_controls.rs"]
mod tests;
