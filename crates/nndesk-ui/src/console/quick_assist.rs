//! 快速连接视图：精致三段式结构——顶部一体化焦点连接条（智能解析分享口令 + 最近连接胶囊），
//! 下方自适应并排对称双卡：左卡`本机连接凭证`（`quick_assist_local.rs`）与右卡`局域网附近设备 (mDNS)`（`quick_assist_lan.rs`）。
//!
//! 严格适配最小窗宽 `780px`：输入栏与双卡在窄窗下平滑折行，绝不挤爆或截断关键操作按钮。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Entity, FontWeight, MouseButton, SharedString, Subscription, Window,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::{AccessMode, Device, DeviceId, EndpointIdentity};

use crate::{
    bridge::SessionLaunchRequest,
    console::{
        MainConsoleView, NoticeKind, quick_assist_lan::render_lan_discovery_card,
        quick_assist_local::render_local_device_card,
    },
    theme::ThemeTokens,
};

pub use crate::console::quick_assist_lan::{
    compact_ticket, format_pin, parse_assist_share_input, preferred_lan_address_label,
};

/// 渲染现代三段式快速连接主内容区：顶部焦点连接命令卡 + 下方自适应对称双卡（本机凭证 / mDNS 局域网发现）。
pub fn render(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .id("console-pane-quick-assist")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .px(theme.metrics.main_padding_x)
        .py(theme.metrics.main_padding_y)
        .bg(theme.background)
        .flex()
        .flex_col()
        .gap(px(16.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .text_size(theme.text_title)
                        .font_weight(FontWeight::BOLD)
                        .child("快速连接"),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child("端到端加密 P2P 直连，粘贴分享口令自动拆填票据与验证码"),
                ),
        )
        .child(render_focus_connect_card(view, theme, cx))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_stretch()
                .gap(px(14.0))
                .child(render_local_device_card(view, theme, cx))
                .child(render_lan_discovery_card(view, theme, cx)),
        )
        .into_any_element()
}

/// 初始化快速连接页的目标票据与验证码输入框及其剪贴板口令自动拆填/回车提交订阅。
pub(super) fn init_assist_inputs(
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) -> (Entity<InputState>, Entity<InputState>, Vec<Subscription>) {
    let target_input = cx.new(|cx| {
        InputState::new(window, cx).placeholder("粘贴对端设备票据 / EndpointId / 完整分享口令")
    });
    let credential_input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("验证码 / 无人值守密码")
            .masked(true)
    });
    let target_sub = cx.subscribe_in(
        &target_input,
        window,
        |view, input, event: &InputEvent, window, cx| match event {
            InputEvent::Change if view.ui_prefs.clipboard_assist_auto_detect => {
                let raw = input.read(cx).value().to_string();
                let (parsed_target, parsed_pin) = parse_assist_share_input(&raw);
                if let Some(pin) = parsed_pin
                    && parsed_target != raw.trim()
                {
                    view.assist_target_input.update(cx, |state, cx| {
                        state.set_value(parsed_target, window, cx);
                    });
                    view.assist_credential_input.update(cx, |state, cx| {
                        state.set_value(pin, window, cx);
                    });
                    view.assist_error = None;
                    view.show_notice(NoticeKind::Info, "已自动识别分享口令中的票据与验证码", cx);
                }
            }
            InputEvent::PressEnter { .. }
                if view.active_modal.is_none() && !crate::is_ime_composing(input, window, cx) =>
            {
                submit_assist_connection(view, window, cx)
            }
            _ => {}
        },
    );
    let cred_sub = cx.subscribe_in(
        &credential_input,
        window,
        |view, input, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. })
                && view.active_modal.is_none()
                && !crate::is_ime_composing(input, window, cx)
            {
                submit_assist_connection(view, window, cx);
            }
        },
    );
    (target_input, credential_input, vec![target_sub, cred_sub])
}

/// 统一执行远控连接提交：先尝试智能解析分享口令自动拆填目标与 PIN，再经桥接发起真实 P2P 会话。
pub(crate) fn submit_assist_connection(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    let raw_target = view.assist_target_input.read(cx).value().to_string();
    let (parsed_target, parsed_pin) = parse_assist_share_input(&raw_target);
    if parsed_target.is_empty() {
        view.assist_error =
            Some("请输入对端 EndpointId、nnd1:... 协助票据或完整分享口令".to_owned());
        cx.notify();
        return;
    }

    if parsed_target != raw_target.trim() {
        let clean = parsed_target.clone();
        view.assist_target_input.update(cx, |state, cx| {
            state.set_value(clean, window, cx);
        });
    }

    let raw_cred = view.assist_credential_input.read(cx).value().to_string();
    let credential = if !raw_cred.trim().is_empty() {
        Some(raw_cred.trim().to_owned())
    } else if let Some(pin) = parsed_pin {
        let fill = pin.clone();
        view.assist_credential_input.update(cx, |state, cx| {
            state.set_value(fill, window, cx);
        });
        Some(pin)
    } else {
        None
    };

    let req = SessionLaunchRequest {
        device_id: None,
        target_input: parsed_target.clone(),
        credential,
        access_mode: AccessMode::FullControl,
        profile: view.settings_draft.default_profile.clone(),
        preferred_display_id: None,
    };
    match view.bridge.open_session(req) {
        Ok(()) => {
            view.record_recent_assist_target(&parsed_target);
            view.assist_error = None;
            view.show_notice(NoticeKind::Success, "正在建立 P2P 加密连接…", cx);
        }
        Err(err) => {
            view.assist_error = Some(err);
            cx.notify();
        }
    }
}

/// 渲染顶部焦点连接命令卡（远控他人优先）：自适应组合输入框 + 主按钮 + 最近连接快捷胶囊。
fn render_focus_connect_card(
    view: &MainConsoleView,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_text = view.assist_error.clone();
    let recent_targets = view.recent_assist_targets.clone();

    div()
        .flex()
        .flex_col()
        .min_w_0()
        .p(px(16.0))
        .gap(px(12.0))
        .rounded(theme.radius_panel)
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.surface)
        .shadow_sm()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .w(px(24.0))
                                .h(px(24.0))
                                .rounded(theme.radius_ctrl)
                                .bg(theme.accent_soft)
                                .text_color(theme.accent)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(IconName::Link2).size(px(14.0))),
                        )
                        .child(
                            div()
                                .text_size(theme.text_body)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child("连接远端设备"),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child("支持粘贴微信/飞书整段分享口令自动拆填"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(200.0))
                        .child(Input::new(&view.assist_target_input)),
                )
                .child(
                    div()
                        .w(px(140.0))
                        .flex_shrink_0()
                        .child(Input::new(&view.assist_credential_input)),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new("assist-connect-submit")
                            .primary()
                            .label("发起连接")
                            .on_click(cx.listener(|view, _, window, cx| {
                                submit_assist_connection(view, window, cx);
                            })),
                    ),
                ),
        )
        .when(!recent_targets.is_empty(), |card| {
            card.child(render_recent_chips_bar(view, recent_targets, theme, cx))
        })
        .when_some(error_text, |card, err| {
            card.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.danger)
                    .child(err),
            )
        })
        .into_any_element()
}

/// 最近连接条目解析与设备簿关联结果（支持 `nnd1:` 分享票据与裸 `EndpointId`）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentTargetResolved {
    pub matched_device_id: Option<DeviceId>,
    pub display_name: Option<String>,
    pub chip_label: String,
}

/// 解析最近连接记录中的 `nnd1:` 票据（提取 `endpoint_id` 与对端真实 `device_name`）并与本地设备簿匹配。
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
    }
}

/// 渲染输入栏下方的紧凑「最近连接」胶囊行，支持点击回填、单条移除与一键清空。
fn render_recent_chips_bar(
    view: &MainConsoleView,
    recent_targets: Vec<String>,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let mut tags_row = div().flex().flex_wrap().items_center().gap(px(6.0));
    for target in recent_targets {
        let info = resolve_recent_target_info(&target, &view.devices);
        let chip_label = info.chip_label;
        let target_fill = target.clone();
        let target_remove = target.clone();
        let fill_id = SharedString::from(format!("assist-recent-fill-{target}"));
        let rm_id = SharedString::from(format!("assist-recent-rm-{target}"));

        tags_row = tags_row.child(
            div()
                .h(px(26.0))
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
                .child(
                    div()
                        .id(fill_id)
                        .h_full()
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
                    div()
                        .id(rm_id)
                        .w(px(20.0))
                        .h(px(20.0))
                        .rounded_full()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.subtle)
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
                        .child("最近连接"),
                )
                .child(
                    Button::new("assist-clear-recent")
                        .ghost()
                        .xsmall()
                        .label("清空")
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
