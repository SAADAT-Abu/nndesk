//! 主控制台 `40px` 自定义无框极简标题栏：2B 陶瓷白·苹果蓝品牌图标 + `nnDesk`、拖动区、
//! 按需 `[更新]`、`[账号]`、`[设置]` 工具图标簇与原生窗口控制。
//!
//! 应用设置与账号同步统一收口于标题栏右侧工具簇，让左侧边栏纯粹聚焦设备与连接；
//! 仅在检测到新版本、下载/待安装或更新异常时于账号图标左侧按需展示带语义圆点的「更新」图标，确保日常零噪点。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, MouseButton, Role, SharedString, Window,
    assets::IconName,
    component::{Icon, Sizable as _, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};

use crate::{
    console::{ConsoleNav, MainConsoleView},
    session::input_bridge::current_local_os,
    theme::{
        ThemeTokens,
        ui_surface::{
            brand_mark, console_titlebar_budget, native_window_controls, titlebar_separator,
            visible_window_control_count,
        },
    },
    window_drag::{TitlebarInteractiveExt, WindowDragRegion},
};

/// 标题栏右侧常驻工具按钮稳定标识顺序（按需 `[更新]` 图标位于其左侧），供外置测试核验顶栏设置入口契约。
pub const TITLEBAR_FIXED_TOOL_IDS: [&str; 2] = ["titlebar-account", "titlebar-settings"];

/// 渲染主控制台顶部 `40px` 自定义无框极简标题栏：整条标题栏提升为外层 `WindowDragRegion`，
/// 品牌、空白边距与按钮间隙全部可拖，右侧交互图标与原生三键各自精确 `.occlude()` 防拖动抢占；
/// 保留左侧 `76px` 红绿灯安全区与右侧 Windows 三键布局预算。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let height = theme.metrics.titlebar_height;
    let account_active = view.active_nav == ConsoleNav::Account;
    let settings_active = view.active_nav == ConsoleNav::Settings;
    let show_update = view.update_status.has_titlebar_indicator();
    let update_active = show_update && view.update_panel.is_open();
    // 仅模态弹窗阻断顶栏拖动；右下角更新浮层自带 `.occlude()` 非阻塞，不得禁用标题栏拖动。
    let overlay_blocked = view.active_modal.is_some();
    let update_is_error = view.update_status.is_error();
    let update_tip = view
        .update_status
        .titlebar_tooltip()
        .unwrap_or_else(|| "App updates".to_owned());
    let update_dot_color = if update_is_error {
        theme.danger
    } else {
        theme.accent
    };
    let budget = console_titlebar_budget(
        current_local_os(),
        f32::from(theme.metrics.window_control_width),
        visible_window_control_count(window),
    );

    WindowDragRegion::new("console-titlebar")
        .overlay_blocked(overlay_blocked)
        .h(height)
        .w_full()
        .flex_shrink_0()
        .pl(px(budget.left_inset_px))
        .pr(px(budget.right_edge_padding_px))
        .bg(theme.background)
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .id("console-titlebar-brand")
                .flex()
                .items_center()
                .gap(px(9.0))
                .h_full()
                .flex_shrink_0()
                .child(brand_mark(22.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("nnDesk"),
                ),
        )
        .child(
            div()
                .id("console-titlebar-drag-space")
                .flex_1()
                .min_w(px(48.0))
                .h_full(),
        )
        .child(
            div()
                .flex()
                .items_center()
                .h_full()
                .flex_shrink_0()
                .gap(px(2.0))
                .when(show_update, |right| {
                    right.child(titlebar_icon_button(
                        TitlebarIconButtonSpec {
                            id: "titlebar-update",
                            icon: IconName::CircleArrowUp,
                            tooltip: SharedString::from(update_tip),
                            active: update_active,
                            active_color: update_dot_color,
                            badge_dot_color: Some(update_dot_color),
                        },
                        theme,
                        cx.listener(|view, _, _, cx| {
                            view.toggle_update_panel_from_titlebar(cx);
                        }),
                    ))
                })
                .child(titlebar_icon_button(
                    TitlebarIconButtonSpec {
                        id: "titlebar-account",
                        icon: IconName::User,
                        tooltip: SharedString::from("Account & device sync"),
                        active: account_active,
                        active_color: theme.accent,
                        badge_dot_color: None,
                    },
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.toggle_account_nav(cx);
                    }),
                ))
                .child(titlebar_icon_button(
                    TitlebarIconButtonSpec {
                        id: "titlebar-settings",
                        icon: IconName::Settings,
                        tooltip: SharedString::from("App settings"),
                        active: settings_active,
                        active_color: theme.accent,
                        badge_dot_color: None,
                    },
                    theme,
                    cx.listener(|view, _, _, cx| {
                        view.toggle_settings_nav(cx);
                    }),
                ))
                .when(budget.show_right_window_controls, |right| {
                    right
                        .child(titlebar_separator(theme))
                        .child(native_window_controls(
                            "console-win-ctrl",
                            height,
                            window,
                            theme,
                        ))
                }),
        )
        .into_any_element()
}

/// 标题栏右侧单个 `32×30` 图标功能按钮的渲染参数集合。
struct TitlebarIconButtonSpec {
    id: &'static str,
    icon: IconName,
    tooltip: SharedString,
    active: bool,
    active_color: Hsla,
    badge_dot_color: Option<Hsla>,
}

/// 渲染标题栏右侧 `32×30` 图标功能按钮：
/// 激活态保持清晰的选中底色与语义色，悬停时维持语义前景与柔和强调底色而不退化为中性灰；
/// 精确命中框通过 `.titlebar_occlude()` 排除外层标题栏拖动区，防止按钮被 Windows 原生 `HTCAPTION` 或显式拖动抢占。
fn titlebar_icon_button(
    spec: TitlebarIconButtonSpec,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let tip = spec.tooltip.clone();
    let active_color = spec.active_color;
    let active_hover_bg = active_color.opacity(if theme.is_dark() { 0.22 } else { 0.14 });

    div()
        .id(spec.id)
        .titlebar_occlude()
        .role(Role::Button)
        .aria_label(spec.tooltip)
        .relative()
        .w(px(32.0))
        .h(px(30.0))
        .rounded(theme.radius_ctrl)
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .text_color(if spec.active {
            active_color
        } else {
            theme.muted
        })
        .when(spec.active, |btn| {
            btn.bg(theme.selected)
                .hover(move |style| style.bg(active_hover_bg).text_color(active_color))
        })
        .when(!spec.active, |btn| {
            btn.hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
        })
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(Icon::new(spec.icon).small())
        .when_some(spec.badge_dot_color, |btn, dot_color| {
            btn.child(
                div()
                    .id((spec.id, 1u32))
                    .absolute()
                    .top(px(5.0))
                    .right(px(5.0))
                    .w(px(5.5))
                    .h(px(5.5))
                    .rounded_full()
                    .bg(dot_color),
            )
        })
        .into_any_element()
}
