//! 设备详情核心工作台编排：顶部设备指挥卡（`device_hero_preview.rs`）+ 独立留白的 2×2 模块化「快捷工具」网格。
//!
//! 彻底告别深蓝光圈 Hero 大图与紧贴底部的五格连体条，采用原生精密工作台布局：
//! - 区块 A：顶部设备指挥卡（身份、状态与主次连接 CTA）；
//! - 区块 B：2×2 等宽水平工具卡网格（`文件传输` / `远程终端` / `端口映射` / `电源与运维`），
//!   离线时对实时远端工具诚实降透并提示，端口映射与电源运维保持可达。
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, MouseButton, Role, anchored, assets::IconName,
    component::Icon, deferred, div, prelude::*, px,
};
use nndesk_domain::{Device, StreamProfile};

#[path = "device_hero_preview.rs"]
mod preview;
use preview::render_device_command_card;

use crate::{
    console::{
        MainConsoleView, NoticeKind, device_detail::render_more_actions_popover,
        modals::ConsoleModal,
    },
    theme::ThemeTokens,
};

/// 设备详情 2×2 快捷工具网格固定标题集合，供测试与审查校验工作台工具入口契约。
pub const HERO_ACTION_LABELS: [&str; 4] = [
    "File transfer",
    "Remote terminal",
    "Port forwarding",
    "Power & maintenance",
];

/// 渲染 Apple HIG 风格柔和语义状态胶囊：在线采用浅翠绿底+绿点+清晰翠绿字，离线采用柔和中性灰底。
pub(super) fn render_command_status_pill(
    theme: ThemeTokens,
    online: bool,
    label: &'static str,
) -> AnyElement {
    let (bg, border, fg, dot) = if online {
        (
            theme
                .success
                .opacity(if theme.is_dark() { 0.16 } else { 0.10 }),
            theme
                .success
                .opacity(if theme.is_dark() { 0.34 } else { 0.24 }),
            theme.success,
            theme.success_dot,
        )
    } else {
        (
            theme.surface_subtle,
            theme.border,
            theme.muted,
            theme.os_offline,
        )
    };
    div()
        .px(px(8.0))
        .py(px(2.5))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .gap(px(5.0))
        .flex_shrink_0()
        .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot))
        .child(
            div()
                .text_size(theme.text_xs)
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(label),
        )
        .into_any_element()
}

/// 离线且无活跃连接时点击远端实时工具卡的统一提示文案。
pub const OFFLINE_HERO_ACTION_NOTE: &str =
    "The device is offline. Please wait until it is online before doing this";

/// 渲染设备详情上半部工作台：顶部设备指挥卡 + 独立留白的 2×2「快捷工具」网格。
pub fn render_hero_card(
    view: &MainConsoleView,
    device: &Device,
    online: bool,
    active_sessions: usize,
    default_profile: StreamProfile,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let command_card = render_device_command_card(
        view,
        device,
        online,
        active_sessions,
        default_profile,
        theme,
        cx,
    );
    let tools_grid = render_quick_tools_grid(view, device, online, active_sessions, theme, cx);

    div()
        .id("device-workbench-primary")
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(22.0))
        .child(command_card)
        .child(tools_grid)
        .into_any_element()
}

/// 渲染「快捷工具」分区：两行两列等宽水平交互卡片（间距 `12px`），每张卡片自带柔和图标槽与清晰功能说明。
fn render_quick_tools_grid(
    view: &MainConsoleView,
    device: &Device,
    online: bool,
    active_sessions: usize,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let device_name = device.name.clone();
    let reachable = online || active_sessions > 0;
    let has_wol = device.wol.is_some();
    let files_opening = view.file_transfer_opening_for == Some(device_id);
    let terminal_opening = view.terminal_opening_for == Some(device_id);
    let pf_modal_active = matches!(
        view.active_modal,
        Some(ConsoleModal::PortForward {
            device_id: Some(id)
        }) if id == device_id
    );

    let files_card = render_tool_card(
        ToolCardSpec {
            id: "hero-act-files",
            icon: IconName::FolderOpen,
            title: "File transfer",
            subtitle: "Dual-pane file manager with fast resumable transfers",
            active: files_opening,
            dimmed: !reachable,
            busy_label: files_opening.then_some("Opening…"),
        },
        theme,
        cx.listener(move |view, _, _, cx| {
            if !reachable {
                view.show_notice(NoticeKind::Info, OFFLINE_HERO_ACTION_NOTE, cx);
            } else if !files_opening {
                view.open_file_transfer_for(device_id, cx);
            }
        }),
    );

    let terminal_card = render_tool_card(
        ToolCardSpec {
            id: "hero-act-terminal",
            icon: IconName::SquareTerminal,
            title: "Remote terminal",
            subtitle: "Multi-tab native command line sessions",
            active: reachable && terminal_opening,
            dimmed: !reachable,
            busy_label: terminal_opening.then_some("Opening…"),
        },
        theme,
        cx.listener(move |view, _, _, cx| {
            if !reachable {
                view.show_notice(NoticeKind::Info, OFFLINE_HERO_ACTION_NOTE, cx);
            } else if !terminal_opening {
                view.open_terminal_for(device_id, cx);
            }
        }),
    );

    let port_forward_card = render_tool_card(
        ToolCardSpec {
            id: "hero-act-port-forward",
            icon: IconName::Network,
            title: "Port forwarding",
            subtitle: if reachable {
                "Securely forward remote internal services to local ports"
            } else {
                "Supports preconfiguring remote forwarding rules while offline"
            },
            active: pf_modal_active,
            dimmed: false,
            busy_label: None,
        },
        theme,
        cx.listener(move |view, _, _, cx| {
            view.open_port_forward_modal_for(Some(device_id), cx);
        }),
    );

    let power_card_host = div()
        .relative()
        .flex_1()
        .min_w(px(210.0))
        .child(render_tool_card(
            ToolCardSpec {
                id: "hero-act-more",
                icon: IconName::Power,
                title: "Power & maintenance",
                subtitle: "Wake, restart or shut down the remote device",
                active: view.more_actions_open,
                dimmed: false,
                busy_label: None,
            },
            theme,
            cx.listener(|view, _, window, cx| {
                view.more_actions_open = !view.more_actions_open;
                view.device_menu_open = false;
                window.focus(&view.focus_handle, cx);
                cx.stop_propagation();
                cx.notify();
            }),
        ))
        .when(view.more_actions_open, |host| {
            host.child(
                div().absolute().top_full().right_0().child(
                    deferred(
                        anchored()
                            .anchor(Anchor::TopRight)
                            .snap_to_window_with_margin(px(8.0))
                            .child(render_more_actions_popover(
                                device_id,
                                device_name,
                                reachable,
                                has_wol,
                                theme,
                                cx,
                            )),
                    )
                    .with_priority(1),
                ),
            )
        });

    div()
        .id("device-quick-tools-section")
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child("Quick tools"),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.0))
                        .child(div().flex_1().min_w(px(210.0)).child(files_card))
                        .child(div().flex_1().min_w(px(210.0)).child(terminal_card)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.0))
                        .child(div().flex_1().min_w(px(210.0)).child(port_forward_card))
                        .child(power_card_host),
                ),
        )
        .into_any_element()
}

/// 2×2 快捷工具单张水平交互卡片的参数集合。
struct ToolCardSpec {
    id: &'static str,
    icon: IconName,
    title: &'static str,
    subtitle: &'static str,
    active: bool,
    dimmed: bool,
    busy_label: Option<&'static str>,
}

/// 渲染单张水平交互工具卡：左侧柔和底圆角图标槽 + 中间双行标题说明 + 右侧状态或轻箭头。
fn render_tool_card(
    spec: ToolCardSpec,
    theme: ThemeTokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let dimmed = spec.dimmed;
    let busy = spec.busy_label.is_some();
    let card_bg = if theme.is_dark() {
        theme.surface
    } else {
        theme.surface_subtle
    };

    div()
        .id(spec.id)
        .role(Role::Button)
        .aria_label(spec.title)
        .w_full()
        .px(px(14.0))
        .py(px(13.0))
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(if spec.active && !dimmed {
            theme.accent
        } else {
            theme.border
        })
        .bg(if spec.active && !dimmed {
            theme.selected
        } else {
            card_bg
        })
        .flex()
        .items_center()
        .gap(px(12.0))
        .when(dimmed, |card| card.opacity(0.48).cursor_not_allowed())
        .when(!dimmed && !busy, |card| {
            card.cursor_pointer()
                .hover(move |style| style.bg(theme.hover).border_color(theme.border_strong))
        })
        .when(busy && !dimmed, |card| card.opacity(0.75))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(
            div()
                .w(px(36.0))
                .h(px(36.0))
                .flex_shrink_0()
                .rounded(px(8.0))
                .bg(if dimmed {
                    theme.hover
                } else {
                    theme.accent_soft
                })
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(spec.icon).size(px(17.0)).text_color(if dimmed {
                    theme.subtle
                } else {
                    theme.accent
                })),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .truncate()
                        .child(spec.title),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .truncate()
                        .child(spec.subtitle),
                ),
        )
        .child(if let Some(label) = spec.busy_label {
            div()
                .flex_shrink_0()
                .text_size(theme.text_xs)
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.accent)
                .child(label)
                .into_any_element()
        } else {
            Icon::new(IconName::ChevronRight)
                .size(px(14.0))
                .text_color(theme.subtle)
                .into_any_element()
        })
        .into_any_element()
}
