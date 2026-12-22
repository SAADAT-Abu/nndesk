//! 远控会话窗口居中端口映射弹框的单条规则卡片渲染子模块。
//!
//! 拆离自 `session/port_forward_modal.rs` 以确保主弹框模块篇幅精炼（`< 380` 行）。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::PortForwardRuleView,
    session::RemoteSessionView,
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, soft_tag, status_dot},
    },
};

/// 渲染会话弹框内的单条端口映射规则卡片（状态点 + `rule.name` + 内网跳板标签 + 复制地址 + `Switch` + 删除）。
pub(super) fn render_session_rule_row(
    item: &PortForwardRuleView,
    busy: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let rule = &item.rule;
    let rule_id = rule.id;
    let active = rule.enabled && item.active_local_addr.is_some();
    let local_display = item
        .active_local_addr
        .clone()
        .unwrap_or_else(|| format!("{}:{}", rule.bind_host, rule.bind_port));
    let local_copy = local_display.clone();
    let remote_display = format!("{}:{}", rule.target_host, rule.target_port);
    let is_jump =
        rule.target_host != "127.0.0.1" && !rule.target_host.eq_ignore_ascii_case("localhost");
    let display_name = if rule.name.trim().is_empty() {
        format!("TCP :{} → {}", rule.bind_port, remote_display)
    } else {
        rule.name.clone()
    };

    panel_card(theme)
        .id(SharedString::from(format!("sess-pf-card-{rule_id}")))
        .p(px(10.0))
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(status_dot(theme, active))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(display_name),
                        )
                        .when(is_jump, |l| l.child(soft_tag(theme, "Internal jump host")))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.text_xs)
                                .text_color(if active {
                                    theme.success_text
                                } else {
                                    theme.muted
                                })
                                .child(if active { "Running" } else { "Stopped" }),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            Button::new(SharedString::from(format!("sess-pf-copy-{rule_id}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .label("Copy address")
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    match view.bridge.copy_to_clipboard(&local_copy) {
                                        Ok(()) => view.show_banner_note(
                                            format!(
                                                "Copied the local forwarding address {local_copy}"
                                            ),
                                            cx,
                                        ),
                                        Err(err) => view.show_error_banner(err, cx),
                                    }
                                })),
                        )
                        .child(
                            Switch::new(SharedString::from(format!("sess-pf-sw-{rule_id}")))
                                .checked(rule.enabled)
                                .disabled(busy)
                                .on_click(cx.listener(move |view, checked: &bool, _, cx| {
                                    view.toggle_session_port_forward_async(rule_id, *checked, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("sess-pf-del-{rule_id}")))
                                .ghost()
                                .xsmall()
                                .disabled(busy)
                                .icon(IconName::Trash)
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.remove_session_port_forward_async(rule_id, cx);
                                })),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .font_family(ThemeTokens::mono_font_family())
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(local_display)
                .child(
                    Icon::new(IconName::ArrowRight)
                        .size(px(12.0))
                        .text_color(theme.subtle),
                )
                .child(div().truncate().child(remote_display)),
        )
        .into_any_element()
}
