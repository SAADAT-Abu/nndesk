//! 主控制台「本机被控中」展开主视图（`< 500` 行）：顶部主题蓝横幅与同账号/远程协助分组踢出清单。
//!
//! @author kongweiguang

use std::collections::HashSet;

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::AccessMode;

use crate::{
    bridge::IncomingControllerSession,
    console::{ConsoleNav, MainConsoleView, NoticeKind},
    controlled_banner::format_duration_hms,
    theme::{
        ThemeTokens,
        ui_surface::{empty_state, os_badge, soft_tag},
    },
};

/// 入站被控会话分组结果：（本账号设备列表、远程协助设备列表、最长持续秒数）。
pub type PartitionedControllers<'a> = (
    Vec<&'a IncomingControllerSession>,
    Vec<&'a IncomingControllerSession>,
    u64,
);

/// 将当前入站被控会话按 `same_account` 拆分为「本账号设备」与「远程协助设备」，并计算最长持续秒数。
pub fn partition_incoming_controllers(
    items: &[IncomingControllerSession],
) -> PartitionedControllers<'_> {
    let mut same_account = Vec::new();
    let mut remote_assist = Vec::new();
    let mut max_secs = 0u64;
    for item in items {
        max_secs = max_secs.max(item.connected_secs);
        if item.same_account {
            same_account.push(item);
        } else {
            remote_assist.push(item);
        }
    }
    (same_account, remote_assist, max_secs)
}

/// 计算入站被控会话集合在刷新前后的导航状态迁移（纯函数，供外置集成测试直接覆盖双态切换契约）：
/// - 空 -> 非空：重置 `dismissed = false`；若当前不在 `Settings`/`Account` 且无活跃模态编辑，自动切至 `BeingControlled`；
/// - 非空 -> 空：重置 `dismissed = false`；若当前停留在 `BeingControlled`，自动切回 `fallback_nav`；
/// - 其余状态保持当前导航与折叠标记不变。
pub fn reconcile_controlled_nav_transition(
    was_empty: bool,
    now_empty: bool,
    current_nav: ConsoleNav,
    has_active_modal: bool,
    current_dismissed: bool,
    fallback_nav: ConsoleNav,
) -> (ConsoleNav, bool) {
    if was_empty && !now_empty {
        let in_protected_surface =
            matches!(current_nav, ConsoleNav::Settings | ConsoleNav::Account) || has_active_modal;
        let next_nav = if in_protected_surface {
            current_nav
        } else {
            ConsoleNav::BeingControlled
        };
        return (next_nav, false);
    }
    if !was_empty && now_empty {
        let next_nav = if current_nav == ConsoleNav::BeingControlled {
            fallback_nav
        } else {
            current_nav
        };
        return (next_nav, false);
    }
    (current_nav, current_dismissed)
}

/// 按对端 `peer_endpoint` 去重统计当前正在控制本机的独立设备台数（避免同一控制端多路会话虚增台数）。
pub fn count_unique_controller_devices(items: &[IncomingControllerSession]) -> usize {
    let mut seen = HashSet::with_capacity(items.len());
    for item in items {
        seen.insert(&item.peer_endpoint);
    }
    seen.len()
}

/// 渲染「本机被控中」展开主内容区。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let total_count = view.incoming_controllers.len();
    let device_count = count_unique_controller_devices(&view.incoming_controllers);
    let (same_account, remote_assist, max_secs) =
        partition_incoming_controllers(&view.incoming_controllers);

    let subtitle_text = if device_count > 0 {
        format!("{device_count} devices are currently controlling this computer")
    } else {
        "All inbound remote control sessions have ended".to_owned()
    };
    let timer_pill = div()
        .px(px(8.0))
        .py(px(2.0))
        .rounded_full()
        .bg(theme.primary_foreground.opacity(0.18))
        .font_family(ThemeTokens::mono_font_family())
        .text_size(theme.text_xs)
        .font_weight(FontWeight::SEMIBOLD)
        .child(format_duration_hms(max_secs));

    let banner = div()
        .id("controlled-view-hero-banner")
        .w_full()
        .flex_shrink_0()
        .p(px(20.0))
        .rounded(theme.radius_panel)
        .bg(theme.accent)
        .text_color(theme.primary_foreground)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(Icon::new(IconName::Shield).size(px(20.0)))
                        .child(
                            div()
                                .text_size(theme.text_title)
                                .font_weight(FontWeight::BOLD)
                                .child("This computer is being controlled"),
                        )
                        .child(timer_pill),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.primary_foreground.opacity(0.9))
                        .child(subtitle_text),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(8.0))
                .when(total_count > 0, |right| {
                    right.child(
                        Button::new("controlled-disconnect-all")
                            .danger()
                            .small()
                            .label("Disconnect all remote control")
                            .on_click(cx.listener(|view, _, _, cx| {
                                match view.bridge.disconnect_all_incoming_controllers() {
                                    Ok(()) => {
                                        view.refresh_snapshots(cx);
                                        view.show_notice(
                                            NoticeKind::Info,
                                            "Disconnected all inbound remote control connections",
                                            cx,
                                        );
                                    }
                                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                                }
                            })),
                    )
                })
                .child(
                    div()
                        .id("controlled-collapse-view")
                        .w(px(28.0))
                        .h(px(28.0))
                        .rounded(theme.radius_ctrl)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(theme.primary_foreground.opacity(0.16))
                        .text_color(theme.primary_foreground)
                        .hover(move |s| s.bg(theme.primary_foreground.opacity(0.26)))
                        .active(move |s| s.bg(theme.primary_foreground.opacity(0.34)))
                        .tooltip(|window, cx| {
                            Tooltip::new("Hide controlled details").build(window, cx)
                        })
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.controlled_view_dismissed = true;
                            let target = view.resolve_fallback_nav();
                            view.select_nav(target, cx);
                        }))
                        .child(Icon::new(IconName::Minimize2).size(px(14.0))),
                ),
        );

    let mut content = div()
        .id("console-pane-being-controlled")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(theme.metrics.section_gap)
        .child(banner);

    if total_count == 0 {
        content = content.child(
            div()
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.border)
                .bg(theme.surface)
                .child(empty_state(
                    theme,
                    IconName::Shield,
                    "No active inbound remote control connections",
                    Some(SharedString::from(
                        "After the remote controller disconnected, screen capture and input injection on this computer stopped immediately",
                    )),
                )),
        );
    } else {
        for (label, group) in [
            ("Devices on this account", &same_account),
            ("Remote assistance devices", &remote_assist),
        ] {
            if !group.is_empty() {
                content = content.child(render_controller_group(label, group, theme, cx));
            }
        }
    }

    content.into_any_element()
}

/// 渲染单个分组（`本账号设备` 或 `远程协助设备`）卡片与会话行。
fn render_controller_group(
    group_title: &'static str,
    sessions: &[&IncomingControllerSession],
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let card_bg = if theme.is_dark() {
        theme.surface
    } else {
        theme.surface_subtle
    };
    let mut list = div()
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.border)
        .bg(card_bg)
        .overflow_hidden()
        .flex()
        .flex_col();

    for (idx, item) in sessions.iter().enumerate() {
        let is_last = idx + 1 == sessions.len();
        let session_id = item.session_id;
        let client_name = item.client_name.clone();
        let client_name_notice = client_name.clone();
        let mode_label = if item.access_mode == AccessMode::ViewOnly {
            "View only"
        } else {
            "Remote control"
        };
        let duration_text = format!("Connected for {}", format_duration_hms(item.connected_secs));

        let kick_btn = Button::new(SharedString::from(format!("controlled-kick-{session_id}")))
            .danger()
            .xsmall()
            .label("Disconnect remote control")
            .on_click(cx.listener(move |view, _, _, cx| {
                match view.bridge.disconnect_incoming_controller(session_id) {
                    Ok(()) => {
                        view.refresh_snapshots(cx);
                        let msg = format!(
                            "Disconnected the remote control connection from “{client_name_notice}”"
                        );
                        view.show_notice(NoticeKind::Info, msg, cx);
                    }
                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                }
            }));

        list = list.child(
            div()
                .id(SharedString::from(format!("controlled-row-{session_id}")))
                .h(px(56.0))
                .px(px(16.0))
                .when(!is_last, |row| row.border_b_1().border_color(theme.border))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(os_badge(theme, item.client_os, true))
                        .child(
                            div()
                                .text_size(theme.text_body)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(client_name),
                        )
                        .child(soft_tag(theme, mode_label)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            div()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(duration_text),
                        )
                        .child(kick_btn),
                ),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(format!("{group_title} {}", sessions.len())),
        )
        .child(list)
        .into_any_element()
}
