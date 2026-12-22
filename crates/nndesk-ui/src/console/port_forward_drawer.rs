//! 主控台居中端口映射模态弹框（`540px` 宽，自适应限高 `500px`）：
//! 常用服务快捷模板胶囊（一键填充规则名、推荐空闲端口、`127.0.0.1` 与远端端口）、
//! 本地端口冲突检测与推荐端口、远端内网跳板 IP 说明及按设备隔离的 TCP 规则实时启停、复制与移除。
//!
//! 保留模块名与公开导出以保证外部引用与集成测试完全向后兼容。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::DeviceId;

use crate::{
    console::{MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_popup::popup_surface,
        ui_surface::{empty_state, panel_card, soft_tag},
    },
};

#[path = "port_forward_submit.rs"]
mod submit;
use submit::render_rule_card;
pub(crate) use submit::submit_add_port_forward;
pub use submit::{
    LocalPortConflictAdvice, evaluate_local_port_conflict, evaluate_port_conflict_with,
    evaluate_session_port_conflict, resolve_port_forward_add_feedback,
    resolve_port_forward_toggle_feedback,
};

/// 端口映射弹框顶部的常用开发与运维服务快捷模板描述符。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortForwardQuickTemplate {
    pub id: &'static str,
    pub label: &'static str,
    pub preferred_local_port: u16,
    pub remote_port: u16,
}

/// 1:1 对齐产品规范的常用服务快捷模板集合（`SSH 22` / `RDP 3389` / `MySQL 3306` / `Redis 6379` / `Web 5173` / `Web 8080`）。
pub const PORT_FORWARD_TEMPLATES: [PortForwardQuickTemplate; 6] = [
    PortForwardQuickTemplate {
        id: "pf-tpl-ssh",
        label: "SSH 22",
        preferred_local_port: 10022,
        remote_port: 22,
    },
    PortForwardQuickTemplate {
        id: "pf-tpl-rdp",
        label: "RDP 3389",
        preferred_local_port: 13389,
        remote_port: 3389,
    },
    PortForwardQuickTemplate {
        id: "pf-tpl-mysql",
        label: "MySQL 3306",
        preferred_local_port: 13306,
        remote_port: 3306,
    },
    PortForwardQuickTemplate {
        id: "pf-tpl-redis",
        label: "Redis 6379",
        preferred_local_port: 16379,
        remote_port: 6379,
    },
    PortForwardQuickTemplate {
        id: "pf-tpl-web-5173",
        label: "Web 5173",
        preferred_local_port: 5173,
        remote_port: 5173,
    },
    PortForwardQuickTemplate {
        id: "pf-tpl-web-8080",
        label: "Web 8080",
        preferred_local_port: 8080,
        remote_port: 8080,
    },
];

/// 渲染主控台居中端口映射模态卡片（宽 `540px`，`max_h` 自适应上限 `500px`）。
pub(crate) fn render_port_forward_modal_card(
    view: &MainConsoleView,
    device_id: Option<DeviceId>,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let target_device_id = device_id
        .or_else(|| view.selected_device().map(|device| device.id))
        .or_else(|| view.devices.first().map(|device| device.id));
    let target_name = target_device_id
        .and_then(|id| view.devices.iter().find(|item| item.id == id))
        .map(|device| device.name.clone())
        .unwrap_or_else(|| "Current device".to_owned());
    let card_w = (f32::from(window.viewport_size().width) - 32.0).clamp(340.0, 540.0);
    let max_card_h = (f32::from(window.viewport_size().height) - 32.0).clamp(240.0, 500.0);

    let mut list = div()
        .id("port-forward-rule-list")
        .flex()
        .flex_col()
        .gap(px(8.0));

    if view.port_forward_rules.is_empty() {
        list = list.child(empty_state(
            theme,
            IconName::Network,
            "No port forwarding rules",
            Some(SharedString::from(
                "Click a quick service template above or fill in ports to forward services through an encrypted QUIC tunnel without opening the remote view",
            )),
        ));
    } else {
        for item in &view.port_forward_rules {
            list = list.child(render_rule_card(
                item,
                target_device_id,
                view.port_forward_busy,
                theme,
                cx,
            ));
        }
    }

    popup_surface(theme, px(card_w))
        .id("console-port-forward-modal")
        .max_h(px(max_card_h))
        .p(px(18.0))
        .gap(px(12.0))
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            Icon::new(IconName::Network)
                                .small()
                                .text_color(theme.accent),
                        )
                        .child(
                            div()
                                .text_size(theme.text_heading)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(format!("Port forwarding · {target_name}")),
                        ),
                )
                .child(
                    Button::new("pf-modal-close")
                        .ghost()
                        .xsmall()
                        .icon(IconName::X)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_modal(cx);
                        })),
                ),
        )
        .child(
            div()
                .id("console-port-forward-modal-body")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(render_add_rule_form(view, target_device_id, theme, cx))
                .child(list),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .pt(px(2.0))
                .child(
                    Button::new("pf-modal-refresh")
                        .ghost()
                        .small()
                        .icon(IconName::RefreshCw)
                        .label("Refresh status")
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.refresh_port_forward_rules_for(target_device_id);
                            view.show_notice(
                                NoticeKind::Info,
                                "Port forwarding status refreshed",
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new("pf-modal-done")
                        .small()
                        .label("Done")
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_modal(cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染新增端口映射表单：快捷模板胶囊、规则名称与端口/内网跳板输入、冲突推荐条与异步提交按钮。
fn render_add_rule_form(
    view: &MainConsoleView,
    target_device_id: Option<DeviceId>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = view.port_forward_error.clone();
    let busy = view.port_forward_busy;
    let local_raw = view.pf_local_port_input.read(cx).value().to_string();
    let host_raw = view
        .pf_remote_host_input
        .read(cx)
        .value()
        .trim()
        .to_string();
    let conflict = evaluate_local_port_conflict(&local_raw, view.bridge.as_ref());
    let is_lan_jump = !host_raw.is_empty() && host_raw != "127.0.0.1";

    let mut templates_row = div()
        .id("pf-quick-templates")
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(5.0));
    for tpl in PORT_FORWARD_TEMPLATES {
        let remote_str = tpl.remote_port.to_string();
        let active = view.pf_remote_port_input.read(cx).value().trim() == remote_str;
        templates_row = templates_row.child(
            div()
                .id(tpl.id)
                .px(px(7.0))
                .py(px(3.0))
                .rounded_full()
                .border_1()
                .border_color(if active { theme.accent } else { theme.border })
                .bg(if active {
                    theme.accent_soft
                } else {
                    theme.surface_subtle
                })
                .cursor_pointer()
                .text_size(px(11.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { theme.accent } else { theme.muted })
                .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                .on_click(cx.listener(move |view, _, window, cx| {
                    let rec_local = view
                        .bridge
                        .recommend_available_local_port(tpl.preferred_local_port);
                    view.pf_rule_name_input.update(cx, |state, cx| {
                        state.set_value(tpl.label.to_owned(), window, cx);
                    });
                    view.pf_local_port_input.update(cx, |state, cx| {
                        state.set_value(rec_local.to_string(), window, cx);
                    });
                    view.pf_remote_host_input.update(cx, |state, cx| {
                        state.set_value("127.0.0.1".to_owned(), window, cx);
                    });
                    view.pf_remote_port_input.update(cx, |state, cx| {
                        state.set_value(tpl.remote_port.to_string(), window, cx);
                    });
                    view.port_forward_error = None;
                    cx.notify();
                }))
                .child(tpl.label),
        );
    }

    panel_card(theme)
        .p(px(12.0))
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("New local → remote forward"),
                )
                .child(soft_tag(theme, "TCP · supports internal network jump hosts")),
        )
        .child(templates_row)
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(field_label(theme, "Rule name"))
                        .child(Input::new(&view.pf_rule_name_input)),
                )
                .child(
                    div()
                        .w(px(116.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(field_label(theme, "Local port"))
                        .child(Input::new(&view.pf_local_port_input)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .child(field_label(theme, "Remote host / internal IP"))
                                .when(is_lan_jump, |hdr| {
                                    hdr.child(
                                        div()
                                            .id("pf-reset-localhost")
                                            .flex_shrink_0()
                                            .cursor_pointer()
                                            .text_size(px(10.5))
                                            .text_color(theme.accent)
                                            .child("Switch back to local")
                                            .on_click(cx.listener(|view, _, window, cx| {
                                                view.pf_remote_host_input.update(cx, |s, cx| {
                                                    s.set_value("127.0.0.1".to_owned(), window, cx);
                                                });
                                                cx.notify();
                                            })),
                                    )
                                }),
                        )
                        .child(Input::new(&view.pf_remote_host_input)),
                )
                .child(
                    div()
                        .w(px(116.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(field_label(theme, "Remote port"))
                        .child(Input::new(&view.pf_remote_port_input)),
                ),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.subtle)
                .child("Use 127.0.0.1 as the remote host to reach services on the host itself, or another device IP on the remote LAN (such as 192.168.x.x) as an internal jump host."),
        )
        .when_some(conflict, |card, advice| {
            let rec = advice.recommended_port;
            card.child(
                div()
                    .id("pf-conflict-advice")
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(theme.radius_ctrl)
                    .border_1()
                    .border_color(theme.warning)
                    .bg(theme.surface_subtle)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.0))
                            .text_color(theme.warning_text)
                            .child(advice.reason),
                    )
                    .child(
                        Button::new("pf-apply-recommended-port")
                            .xsmall()
                            .label(format!("Use {rec} instead"))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.pf_local_port_input.update(cx, |state, cx| {
                                    state.set_value(rec.to_string(), window, cx);
                                });
                                view.port_forward_error = None;
                                cx.notify();
                            })),
                    ),
            )
        })
        .when_some(error_text, |card, err| {
            card.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.danger)
                    .child(err),
            )
        })
        .child(
            Button::new("pf-add-rule-submit")
                .primary()
                .w_full()
                .disabled(busy)
                .icon(IconName::Plus)
                .label(if busy {
                    "Establishing the encrypted forwarding tunnel…"
                } else {
                    "Add and start forwarding"
                })
                .on_click(cx.listener(move |view, _, window, cx| {
                    submit_add_port_forward(view, target_device_id, window, cx);
                })),
        )
        .into_any_element()
}

/// 渲染弹框输入字段的小号辅助标签。
fn field_label(theme: ThemeTokens, text: &'static str) -> AnyElement {
    div()
        .text_size(px(11.0))
        .text_color(theme.muted)
        .truncate()
        .child(text)
        .into_any_element()
}
