//! 快速连接「最近连接」胶囊：目标解析、设备簿收藏切换与紧凑操作渲染。
//!
//! 收藏仅改善回填效率，不代表受信任或免密授权，文案和状态判断均与真实设备簿记录保持一致。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Hsla, MouseButton, SharedString, TestSupportExt as _,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{Device, DeviceId, EndpointIdentity};

use crate::{
    console::{MainConsoleView, NoticeKind, quick_assist_lan::compact_ticket},
    theme::ThemeTokens,
};

/// 最近连接胶囊的紧凑高度；24px 操作热区居中后上下各留 2px，避免拥挤且满足桌面目标尺寸下限。
pub const RECENT_CHIP_MIN_HEIGHT_PX: f32 = 28.0;
/// 收藏与移除按钮的统一正方形热区；图标仍保持小尺寸，仅扩大可点击范围。
pub const RECENT_ACTION_HIT_SIZE_PX: f32 = 24.0;

/// 最近连接条目解析与设备簿关联结果（支持 `nnd1:` 分享票据与裸 `EndpointId`）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentTargetResolved {
    pub matched_device_id: Option<DeviceId>,
    pub display_name: Option<String>,
    pub chip_label: String,
    /// 仅当设备簿中真实存在匹配记录且已收藏时为 `true`，不等同于受信任授权。
    pub favorite: bool,
}

/// 解析最近连接记录中的票据或节点标识，并与设备簿匹配以驱动名称和收藏图标状态。
pub fn resolve_recent_target_info(target: &str, devices: &[Device]) -> RecentTargetResolved {
    let trimmed = target.trim();
    let (parsed_ep, ticket_name) = if trimmed.starts_with("nnd1:") {
        match nndesk_application::ShareTicket::decode(trimmed) {
            Ok(ticket) => (Some(ticket.address.endpoint_id), ticket.device_name),
            Err(_) => (None, None),
        }
    } else {
        (EndpointIdentity::parse(trimmed).ok(), None)
    };

    let matched = devices.iter().find(|dev| {
        if let Some(ep) = &parsed_ep {
            &dev.endpoint_id == ep
        } else {
            dev.endpoint_id.as_str().eq_ignore_ascii_case(trimmed)
        }
    });

    let clean_ticket_name = ticket_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty() && !nndesk_application::is_placeholder_device_name(n))
        .map(str::to_owned);
    let display_name = matched
        .map(|d| d.name.clone())
        .filter(|n| !nndesk_application::is_placeholder_device_name(n))
        .or(clean_ticket_name);

    let short_code = parsed_ep
        .as_ref()
        .map(EndpointIdentity::short_label)
        .unwrap_or_else(|| compact_ticket(trimmed));
    let chip_label = match &display_name {
        Some(name) => format!("{name} · {short_code}"),
        None => short_code,
    };

    RecentTargetResolved {
        matched_device_id: matched.map(|d| d.id),
        display_name,
        chip_label,
        favorite: matched.is_some_and(|device| device.favorite),
    }
}

/// 返回收藏变化提示，明确“设备簿收藏”不等于信任授权，避免用户误以为已获得免密能力。
pub fn recent_favorite_change_notice(favorite: bool) -> &'static str {
    if favorite {
        "Added to device list favorites for quick filling next time (external connections still need verification)"
    } else {
        "Removed from device list favorites; external connections still need verification"
    }
}

/// 返回操作图标颜色：未选中动作使用 `muted` 而非低对比 `subtle`，已收藏使用强调色，浅深主题均满足非文本对比度。
pub fn recent_action_icon_color(theme: ThemeTokens, favorite_active: bool) -> Hsla {
    if favorite_active {
        theme.accent
    } else {
        theme.muted
    }
}

/// 渲染最近连接胶囊行，在既有回填/移除操作之间加入紧凑收藏按钮，不改变原有持久化记录。
pub(super) fn render_recent_chips_bar(
    view: &MainConsoleView,
    recent_targets: Vec<String>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mut tags_row = div().flex().flex_wrap().items_center().gap(px(6.0));
    for target in recent_targets {
        let info = resolve_recent_target_info(&target, &view.devices);
        let chip_label = info.chip_label;
        let favorite_active = info.matched_device_id.is_some() && info.favorite;
        let target_fill = target.clone();
        let target_remove = target.clone();
        let target_favorite = target.clone();
        let chip_id = SharedString::from(format!("assist-recent-chip-{target}"));
        let fill_id = SharedString::from(format!("assist-recent-fill-{target}"));
        let rm_id = SharedString::from(format!("assist-recent-rm-{target}"));
        let favorite_id = SharedString::from(format!("assist-recent-favorite-{target}"));
        let favorite_tooltip = if favorite_active {
            "Remove from device list favorites (keeps the device record and does not change connection authorization)"
        } else if info.matched_device_id.is_some() {
            "Favorite the device for quick filling (does not mean trusted or passwordless authorization)"
        } else {
            "Add to device list favorites (does not mean trusted or passwordless authorization)"
        };

        tags_row = tags_row.child(
            div()
                .id(chip_id)
                .test_support()
                .min_h(px(RECENT_CHIP_MIN_HEIGHT_PX))
                .pl(px(8.0))
                .pr(px(4.0))
                .rounded_full()
                .border_1()
                .border_color(theme.border)
                .bg(theme.surface_subtle)
                .flex()
                .items_center()
                .gap(px(2.0))
                .text_size(px(11.5))
                .text_color(theme.muted)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id(fill_id)
                        .test_support()
                        .min_h(px(RECENT_ACTION_HIT_SIZE_PX))
                        .px(px(4.0))
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .font_family(ThemeTokens::mono_font_family())
                        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            let val = target_fill.clone();
                            view.assist_target_input.update(cx, |state, cx| {
                                state.set_value(val, window, cx);
                            });
                            view.assist_error = None;
                            cx.notify();
                        }))
                        .child(chip_label),
                )
                .child(
                    Button::new(favorite_id)
                        .ghost()
                        .xsmall()
                        .w(px(RECENT_ACTION_HIT_SIZE_PX))
                        .h(px(RECENT_ACTION_HIT_SIZE_PX))
                        .rounded(px(RECENT_ACTION_HIT_SIZE_PX / 2.0))
                        .icon(if favorite_active {
                            IconName::StarFill
                        } else {
                            IconName::Star
                        })
                        .text_color(recent_action_icon_color(theme, favorite_active))
                        .tooltip(favorite_tooltip)
                        .on_click(cx.listener(move |view, _, _, cx| {
                            cx.stop_propagation();
                            match view.bridge.toggle_recent_target_favorite(&target_favorite) {
                                Ok(Some(device)) => {
                                    let favorite = device.favorite;
                                    view.refresh_snapshots(cx);
                                    view.show_notice(
                                        NoticeKind::Success,
                                        recent_favorite_change_notice(favorite),
                                        cx,
                                    );
                                }
                                Ok(None) => view.show_notice(
                                    NoticeKind::Error,
                                    "Device list favorites are not supported in this environment",
                                    cx,
                                ),
                                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                            }
                        })),
                )
                .child(
                    div()
                        .id(rm_id)
                        .test_support()
                        .w(px(RECENT_ACTION_HIT_SIZE_PX))
                        .h(px(RECENT_ACTION_HIT_SIZE_PX))
                        .flex_shrink_0()
                        .rounded_full()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(recent_action_icon_color(theme, false))
                        .hover(move |style| style.bg(theme.selected).text_color(theme.foreground))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |view, _, _, cx| {
                            cx.stop_propagation();
                            view.recent_assist_targets
                                .retain(|item| item != &target_remove);
                            view.persist_recent_assist_targets();
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::X).size(px(11.5))),
                ),
        );
    }

    div()
        .pt(px(2.0))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child("Recent connections"),
                )
                .child(
                    Button::new("assist-clear-recent")
                        .ghost()
                        .xsmall()
                        .label("Clear")
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.recent_assist_targets.clear();
                            view.persist_recent_assist_targets();
                            cx.notify();
                        })),
                ),
        )
        .child(tags_row)
        .into_any_element()
}
