//! 局域网附近设备的凭据确认模态、纯请求构造与敏感输入生命周期。
//!
//! 行内「连接」只打开此模态，绝不直接提交空凭据；票据仅作为隐藏目标保留，凭据不进入设备簿或最近记录。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Entity, Focusable as _, FontWeight, Role, Subscription,
    TestSupportExt as _, Window,
    assets::IconName,
    component::{
        Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::transport::DiscoveredLanPeer;
use nndesk_domain::{AccessMode, DeviceOs, StreamProfile};

use crate::{
    bridge::SessionLaunchRequest,
    console::{
        MainConsoleView, NoticeKind,
        modals::{ConsoleModal, render_modal_header},
    },
    theme::{ThemeTokens, ui_popup::popup_surface, ui_surface::os_badge},
};

/// LAN 凭据输入框占位文案，明确空凭据仅用于已信任或同账号免密连接。
pub const LAN_CONNECT_CREDENTIAL_PLACEHOLDER: &str =
    "Enter the 6-digit PIN or unattended password (can be empty for trusted devices)";
/// LAN 凭据分流说明，与桌面端 `resolve_launch_auth_strategy` 的真实鉴权策略保持一致。
pub const LAN_CONNECT_CREDENTIAL_HELP: &str = "Leave empty to try a passwordless connection as a trusted/same-account device; 6 digits are verified as a temporary PIN; other text is verified as the unattended password";

/// 将 mDNS 发现快照编码为隐藏连接目标，完整保留直连地址、设备名和 OS，编码失败时退回节点标识。
pub fn build_lan_peer_target_ticket(peer: &DiscoveredLanPeer) -> String {
    let endpoint_fallback = peer.endpoint_id.as_str().to_owned();
    nndesk_application::ShareTicket {
        address: nndesk_application::ports::transport::PeerAddress {
            endpoint_id: peer.endpoint_id.clone(),
            relay_url: None,
            direct_addrs: peer.addresses.clone(),
        },
        device_name: Some(peer.device_name.clone()),
        os: Some(peer.os),
    }
    .encode()
    .unwrap_or(endpoint_fallback)
}

/// 返回局域网设备的展示用系统名称，避免把 `DeviceOs` 的 Rust 枚举形式直接放到界面。
pub(super) const fn lan_peer_os_label(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::Windows => "Windows",
        DeviceOs::MacOs => "macOS",
        DeviceOs::Linux => "Linux",
        DeviceOs::Unknown => "Unknown system",
    }
}

/// 构造 LAN 会话请求，仅对凭据做首尾空白裁剪；空凭据映射为 `None` 以走受信任/同账号策略。
///
/// 目标票据原样保留，访问模式和画质配置由调用方显式传入，避免渲染回调重复拼装请求字段。
pub fn build_lan_connect_session_request(
    target_ticket: &str,
    credential: &str,
    profile: StreamProfile,
) -> SessionLaunchRequest {
    let trimmed = credential.trim();
    SessionLaunchRequest {
        device_id: None,
        target_input: target_ticket.to_owned(),
        credential: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
        access_mode: AccessMode::FullControl,
        profile,
        preferred_display_id: None,
    }
}

/// 初始化掩码凭据输入及 Enter 提交订阅，IME 组字期间不提交，避免截断中文候选。
pub(super) fn init_lan_connect_input(
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) -> (Entity<InputState>, Subscription) {
    let input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(LAN_CONNECT_CREDENTIAL_PLACEHOLDER)
            .masked(true)
    });
    let subscription = cx.subscribe_in(
        &input,
        window,
        |view, input, event: &InputEvent, window, cx| match event {
            InputEvent::Change
                if matches!(
                    &view.active_modal,
                    Some(ConsoleModal::ConnectLanPeer { .. })
                ) && view.lan_connect_error.is_some() =>
            {
                view.lan_connect_error = None;
                cx.notify();
            }
            InputEvent::PressEnter { .. }
                if matches!(
                    &view.active_modal,
                    Some(ConsoleModal::ConnectLanPeer { .. })
                ) && !crate::is_ime_composing(input, window, cx) =>
            {
                submit_lan_connection(view, window, cx);
            }
            _ => {}
        },
    );
    (input, subscription)
}

impl MainConsoleView {
    /// 打开 LAN 连接确认模态并聚焦凭据输入；目标票据只保存在模态状态中，不渲染也不写入设备簿。
    pub(super) fn open_lan_connect_modal(
        &mut self,
        peer: &DiscoveredLanPeer,
        peer_address_label: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_lan_connect_credential(window, cx);
        self.active_modal = Some(ConsoleModal::ConnectLanPeer {
            peer_name: peer.device_name.clone(),
            peer_address_label: peer_address_label.to_owned(),
            peer_os: peer.os,
            target_ticket: build_lan_peer_target_ticket(peer),
        });
        let input_focus = self.lan_connect_credential_input.read(cx).focus_handle(cx);
        self.begin_modal_focus(&input_focus, window, cx);
        cx.notify();
    }

    /// 清空 LAN 临时凭据与错误状态；仅在确有文本时写输入框，避免无关模态关闭触发多余重绘。
    pub(crate) fn clear_lan_connect_credential(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let has_credential = !self
            .lan_connect_credential_input
            .read(cx)
            .value()
            .is_empty();
        self.lan_connect_error = None;
        if has_credential {
            self.lan_connect_credential_input.update(cx, |state, cx| {
                state.set_value("", window, cx);
            });
        }
    }

    /// 关闭模态并立即清除 LAN 凭据，成功、取消、右上角关闭和 Escape 共用此敏感数据回收路径。
    pub(crate) fn close_modal_and_clear_lan_credential(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_modal(cx);
        self.clear_lan_connect_credential(window, cx);
    }
}

/// 提交当前 LAN 模态；失败保留弹层和输入供更正，成功才记录最近目标、清密并归还焦点。
fn submit_lan_connection(
    view: &mut MainConsoleView,
    window: &mut Window,
    cx: &mut Context<MainConsoleView>,
) {
    let (target_ticket, peer_name) = match view.active_modal.clone() {
        Some(ConsoleModal::ConnectLanPeer {
            target_ticket,
            peer_name,
            ..
        }) => (target_ticket, peer_name),
        _ => return,
    };
    let credential = view
        .lan_connect_credential_input
        .read(cx)
        .value()
        .to_string();
    let request = build_lan_connect_session_request(
        &target_ticket,
        &credential,
        view.settings_draft.default_profile.clone(),
    );
    match view.bridge.open_session(request) {
        Ok(()) => {
            view.record_recent_assist_target(&target_ticket);
            view.close_modal_and_clear_lan_credential(window, cx);
            view.show_notice(
                NoticeKind::Success,
                format!("Connecting directly to {peer_name} over the LAN…"),
                cx,
            );
        }
        Err(err) => {
            view.lan_connect_error = Some(err);
            cx.notify();
        }
    }
}

/// 渲染 LAN 凭据确认卡片；只展示设备名、OS 和局域网地址，隐藏票据与凭据均不落入界面文本。
pub(super) fn render_lan_connect_modal(
    view: &MainConsoleView,
    peer_name: &str,
    peer_address_label: &str,
    peer_os: DeviceOs,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let error_note = view.lan_connect_error.clone();
    popup_surface(theme, px(420.0))
        .p(px(18.0))
        .gap(px(12.0))
        .child(render_modal_header(
            theme,
            IconName::Link2,
            theme.accent,
            "Connect to LAN device",
            "modal-lan-connect-close",
            cx,
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(os_badge(theme, peer_os, true))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(theme.text_heading)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(peer_name.to_owned()),
                        )
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .truncate()
                                .child(format!(
                                    "{} · {}",
                                    lan_peer_os_label(peer_os),
                                    peer_address_label
                                )),
                        ),
                ),
        )
        .child(
            div()
                .text_size(theme.text_xs)
                .line_height(gpui_kit::relative(1.45))
                .text_color(theme.muted)
                .child(LAN_CONNECT_CREDENTIAL_HELP),
        )
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.subtle)
                .child("The credentials are only used for this connection and are not saved to the device list or recent connections."),
        )
        .child(Input::new(&view.lan_connect_credential_input).id("lan_connect_credential_input"))
        .when_some(error_note, |card, err| {
            card.child(
                div()
                    .id("lan_connect_error")
                    .test_support()
                    .role(Role::Alert)
                    .aria_label(err.clone())
                    .text_size(theme.text_xs)
                    .text_color(theme.danger)
                    .child(err),
            )
        })
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .pt(px(4.0))
                .child(
                    Button::new("modal-lan-connect-cancel")
                        .small()
                        .label("Cancel")
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.close_modal_and_clear_lan_credential(window, cx);
                        })),
                )
                .child(
                    Button::new("modal-lan-connect-submit")
                        .primary()
                        .small()
                        .label("Connect")
                        .on_click(cx.listener(|view, _, window, cx| {
                            submit_lan_connection(view, window, cx);
                        })),
                ),
        )
        .into_any_element()
}
