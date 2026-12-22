//! 远控会话窗口内聚居中端口映射模态弹框（`< 500` 行）：
//! - 在当前远控窗口中央通过 `deferred(...).with_priority(DEFERRED_PRIORITY_MODAL)` 直接弹出，无需跳回主控制台；
//! - 弹框打开期间纳入 `has_blocking_overlay()` 与 `dismiss_top_overlay_on_escape`，自动暂停 OS 键盘钩子与锁鼠，
//!   输入框打字、回车提交与 `Esc` 关闭完全归属本地弹框；关闭后无损归还画布焦点与钩子。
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

#[path = "port_forward_modal_row.rs"]
mod row;
use row::render_session_rule_row;

use crate::{
    console::port_forward_drawer::{PORT_FORWARD_TEMPLATES, evaluate_session_port_conflict},
    session::{RemoteSessionView, capabilities::BannerTone},
    theme::{
        ThemeTokens,
        ui_popup::popup_surface,
        ui_surface::{empty_state, panel_card, soft_tag},
    },
};

/// 渲染远控会话窗口内的居中端口映射模态遮罩与卡片（支持窄窗与 `520×340` 小窗自适应滚动）。
pub(crate) fn render(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let vw = f32::from(window.viewport_size().width);
    let vh = f32::from(window.viewport_size().height);
    let card_w = (vw - 24.0).clamp(320.0, 540.0);
    let max_card_h = (vh - 28.0).clamp(220.0, 500.0);
    let local_raw = view.pf_local_port_input.read(cx).value().to_string();
    let host_raw = view
        .pf_remote_host_input
        .read(cx)
        .value()
        .trim()
        .to_string();
    let is_lan_jump = !host_raw.is_empty() && host_raw != "127.0.0.1";
    let conflict = evaluate_session_port_conflict(&local_raw, view.bridge.as_ref());

    let mut templates_row = div()
        .id("session-pf-templates")
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(5.0));
    for tpl in PORT_FORWARD_TEMPLATES {
        let active =
            view.pf_remote_port_input.read(cx).value().trim() == tpl.remote_port.to_string();
        templates_row = templates_row.child(
            div()
                .id(SharedString::from(format!("sess-{}", tpl.id)))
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
                    let rec = view
                        .bridge
                        .recommend_available_local_port(tpl.preferred_local_port);
                    view.pf_name_input
                        .update(cx, |s, cx| s.set_value(tpl.label.to_owned(), window, cx));
                    view.pf_local_port_input
                        .update(cx, |s, cx| s.set_value(rec.to_string(), window, cx));
                    view.pf_remote_host_input
                        .update(cx, |s, cx| s.set_value("127.0.0.1".to_owned(), window, cx));
                    view.pf_remote_port_input.update(cx, |s, cx| {
                        s.set_value(tpl.remote_port.to_string(), window, cx);
                    });
                    view.port_forward_error = None;
                    cx.notify();
                }))
                .child(tpl.label),
        );
    }

    let mut list = div().flex().flex_col().gap(px(8.0));
    if view.port_forward_rules.is_empty() {
        list = list.child(empty_state(
            theme,
            IconName::Network,
            "No port forwarding rules",
            Some(SharedString::from(
                "Click a quick service template above or enter ports to start forwarding immediately within the current remote control session",
            )),
        ));
    } else {
        for item in &view.port_forward_rules {
            list = list.child(render_session_rule_row(
                item,
                view.port_forward_busy,
                theme,
                cx,
            ));
        }
    }

    div()
        .id("session-port-forward-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(12.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            popup_surface(theme, px(card_w))
                .id("session-port-forward-modal")
                .max_h(px(max_card_h))
                .p(px(16.0))
                .gap(px(10.0))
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
                                        .child(format!("Port forwarding · {}", view.device_name)),
                                ),
                        )
                        .child(
                            Button::new("session-pf-close")
                                .ghost()
                                .xsmall()
                                .icon(IconName::X)
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.close_session_port_forward_modal(window, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .id("session-port-forward-body")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            panel_card(theme)
                                .p(px(10.0))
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
                                        .child(labeled_input(
                                            "Rule name",
                                            &view.pf_name_input,
                                            None,
                                            theme,
                                        ))
                                        .child(labeled_input(
                                            "Local port",
                                            &view.pf_local_port_input,
                                            Some(116.0),
                                            theme,
                                        )),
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
                                                        .child(
                                                            div()
                                                                .text_size(px(11.0))
                                                                .text_color(theme.muted)
                                                                .truncate()
                                                                .child("Remote host / internal IP"),
                                                        )
                                                        .when(is_lan_jump, |hdr| {
                                                            hdr.child(
                                                                div()
                                                                    .id("sess-pf-reset-localhost")
                                                                    .flex_shrink_0()
                                                                    .cursor_pointer()
                                                                    .text_size(px(10.5))
                                                                    .text_color(theme.accent)
                                                                    .child("Switch back to local")
                                                                    .on_click(cx.listener(
                                                                        |view, _, window, cx| {
                                                                            view.pf_remote_host_input
                                                                                .update(cx, |s, cx| {
                                                                                    s.set_value(
                                                                                        "127.0.0.1".to_owned(),
                                                                                        window,
                                                                                        cx,
                                                                                    );
                                                                                });
                                                                            cx.notify();
                                                                        },
                                                                    )),
                                                            )
                                                        }),
                                                )
                                                .child(Input::new(&view.pf_remote_host_input)),
                                        )
                                        .child(labeled_input(
                                            "Remote port",
                                            &view.pf_remote_port_input,
                                            Some(116.0),
                                            theme,
                                        )),
                                )
                                .when_some(conflict, |card, advice| {
                                    let rec = advice.recommended_port;
                                    card.child(
                                        div()
                                            .px(px(8.0))
                                            .py(px(5.0))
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
                                                Button::new("sess-pf-use-rec")
                                                    .xsmall()
                                                    .label(format!("Use {rec} instead"))
                                                    .on_click(cx.listener(
                                                        move |view, _, window, cx| {
                                                            view.pf_local_port_input.update(
                                                                cx,
                                                                |s, cx| {
                                                                    s.set_value(
                                                                        rec.to_string(),
                                                                        window,
                                                                        cx,
                                                                    )
                                                                },
                                                            );
                                                            view.port_forward_error = None;
                                                            cx.notify();
                                                        },
                                                    )),
                                            ),
                                    )
                                })
                                .when_some(view.port_forward_error.clone(), |card, err| {
                                    card.child(
                                        div()
                                            .text_size(theme.text_xs)
                                            .text_color(theme.danger)
                                            .child(err),
                                    )
                                })
                                .child(
                                    Button::new("sess-pf-submit")
                                        .primary()
                                        .w_full()
                                        .disabled(view.port_forward_busy)
                                        .icon(IconName::Plus)
                                        .label(if view.port_forward_busy {
                                            "Starting forwarding…"
                                        } else {
                                            "Add and start forwarding"
                                        })
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.submit_session_port_forward(window, cx);
                                        })),
                                ),
                        )
                        .child(list),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            Button::new("sess-pf-refresh")
                                .ghost()
                                .small()
                                .icon(IconName::RefreshCw)
                                .label("Refresh status")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.port_forward_rules = view.bridge.port_forward_rules();
                                    view.show_banner_with_tone(
                                        BannerTone::Info,
                                        "Port forwarding status refreshed",
                                        cx,
                                    );
                                })),
                        )
                        .child(Button::new("sess-pf-done").small().label("Done").on_click(
                            cx.listener(|view, _, window, cx| {
                                view.close_session_port_forward_modal(window, cx);
                            }),
                        )),
                ),
        )
        .into_any_element()
}

/// 渲染带顶部小标签的输入框列。
fn labeled_input(
    label: &'static str,
    state: &gpui_kit::Entity<gpui_kit::component::input::InputState>,
    fixed_w: Option<f32>,
    theme: ThemeTokens,
) -> AnyElement {
    let col = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.muted)
                .truncate()
                .child(label),
        )
        .child(Input::new(state));
    match fixed_w {
        Some(w) => col.w(px(w)).flex_shrink_0().into_any_element(),
        None => col.flex_1().min_w_0().into_any_element(),
    }
}
