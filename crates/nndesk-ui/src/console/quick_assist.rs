//! 快速连接视图：精致三段式结构——顶部一体化焦点连接条（智能解析分享口令 + 最近连接胶囊），
//! 下方自适应并排对称双卡：左卡`本机连接凭证`（`quick_assist_local.rs`）与右卡`局域网附近设备 (mDNS)`（`quick_assist_lan.rs`）。
//!
//! 严格适配最小窗宽 `780px`：输入栏与双卡在窄窗下平滑折行，绝不挤爆或截断关键操作按钮。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Entity, FontWeight, Subscription, Window,
    assets::IconName,
    component::{
        Icon,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::AccessMode;

use crate::{
    bridge::SessionLaunchRequest,
    console::{
        MainConsoleView, NoticeKind, quick_assist_lan::render_lan_discovery_card,
        quick_assist_local::render_local_device_card, quick_assist_recent::render_recent_chips_bar,
    },
    theme::ThemeTokens,
};

pub use crate::console::quick_assist_lan::{
    compact_ticket, format_pin, parse_assist_share_input, preferred_lan_address_label,
};
pub use crate::console::quick_assist_lan_connect::{
    LAN_CONNECT_CREDENTIAL_HELP, LAN_CONNECT_CREDENTIAL_PLACEHOLDER,
    build_lan_connect_session_request, build_lan_peer_target_ticket,
};
pub use crate::console::quick_assist_recent::{
    RECENT_ACTION_HIT_SIZE_PX, RECENT_CHIP_MIN_HEIGHT_PX, RecentTargetResolved,
    recent_action_icon_color, recent_favorite_change_notice, resolve_recent_target_info,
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
                        .child("Quick connect"),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child("End-to-end encrypted P2P direct connection; paste a share invite to fill in the ticket and PIN automatically"),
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
        InputState::new(window, cx)
            .placeholder("Paste the peer device ticket / EndpointId / full share invite")
    });
    let credential_input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("PIN / unattended password")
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
                    view.show_notice(
                        NoticeKind::Info,
                        "Recognized the ticket and PIN in the share invite automatically",
                        cx,
                    );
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
        view.assist_error = Some(
            "Please enter the peer EndpointId, an nnd1:... assist ticket or a full share invite"
                .to_owned(),
        );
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
            view.show_notice(
                NoticeKind::Success,
                "Establishing an encrypted P2P connection…",
                cx,
            );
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
                                .child("Connect to remote device"),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.subtle)
                        .child(
                            "Paste a whole WeChat/Feishu share invite to fill it in automatically",
                        ),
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
                        .child(Input::new(&view.assist_target_input).id("assist-target-input")),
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
                            .label("Connect")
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
