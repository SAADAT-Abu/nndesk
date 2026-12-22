//! 远程桌面会话生命周期覆盖层：多阶段连接卡片、断线重连顶缘条、失败态与可交互 UIPI 高权限提示横幅。
//!
//! 全部覆盖层均挂载 `.occlude()` 阻断底层画布鼠标穿透，且不在包裹子级 `Button` 的外层遮罩上注册冗余 `on_click`/`on_mouse_down` 抢占点击识别；
//! 危险电源二次确认弹层拆离至 `overlays_power.rs` 以保持单文件 `< 500` 行。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use nndesk_domain::SessionPhase;

#[path = "overlays_failed.rs"]
mod failed;
#[path = "overlays_offered_files.rs"]
mod offered_files;
#[path = "overlays_power.rs"]
mod power;
#[path = "overlays_waiting.rs"]
mod waiting;

pub use failed::{
    FailedCardPresentation, build_failed_card_copy_text, build_failed_card_presentation,
    classify_failed_card_guidance,
};
pub use offered_files::{format_offered_files_bar_title, render_offered_files_bar};
pub use power::render_power_confirm_overlay;
pub use waiting::{
    WAITING_FIRST_FRAME_CALM_COPY, WAITING_FIRST_FRAME_COPY, WAITING_FIRST_FRAME_DELAYED_AFTER,
    WAITING_FIRST_FRAME_DISCONNECT_REASON, WAITING_FIRST_FRAME_GUIDANCE, WAITING_RECONNECT_LABEL,
    WAITING_RECONNECT_PENDING_LABEL, WAITING_REFRESH_COOLDOWN,
    WAITING_REQUEST_ELEVATION_PENDING_LABEL, WAITING_REQUEST_FRAME_LABEL,
    WAITING_REQUEST_FRAME_PENDING_LABEL, WaitingFrameOverlayModel, WaitingFrameRecoveryAction,
    WaitingFrameStage, WaitingOverlayKeyAction, dispatch_waiting_frame_recovery_action,
    resolve_waiting_overlay_key_action, should_reset_waiting_refresh_cooldown,
    should_show_waiting_frame_elevation_button,
};

use failed::render_failed_card;
use waiting::render_waiting_first_frame_card;

use crate::{session::RemoteSessionView, theme::ThemeTokens};

/// UIPI / 安全桌面高权限提示横幅的简明左侧说明文案。
pub const UIPI_WARNING_BANNER_COPY: &str = "The remote is showing an elevated window (such as Task Manager); enable the host system service to control it";

/// UIPI 高权限提示横幅的一键提权动作按钮文案。
pub const UIPI_ELEVATION_ACTION_LABEL: &str = "Enable elevated control";

/// 根据当前会话阶段与首帧到达态渲染连接中、等待首帧、断线重连或失败恢复覆盖层。
///
/// 彻底杜绝 `Streaming` 无首帧或 `Closed` 携带异常原因时留下无解释纯黑画布。
pub fn render_phase_overlay(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> Option<AnyElement> {
    match view.snapshot.phase {
        SessionPhase::ResolvingPeer
        | SessionPhase::ConnectingTransport
        | SessionPhase::Authenticating
        | SessionPhase::NegotiatingStream => Some(render_connecting_card(view, theme, cx)),
        SessionPhase::Streaming if view.frame_store.current_image().is_none() => {
            Some(render_waiting_first_frame_card(view, theme, cx))
        }
        SessionPhase::Failed => Some(render_failed_card(view, "Connection failed", theme, cx)),
        SessionPhase::Closed if view.snapshot.last_error.is_some() => {
            Some(render_failed_card(view, "Session interrupted", theme, cx))
        }
        _ => None,
    }
}

/// 渲染被控端命中高完整性窗口（如任务管理器 / 管理员程序）或 UAC 安全桌面时的可操作顶缘胶囊横幅。
///
/// 设计原因与视觉取舍：
/// - 全部颜色严格消费 `ThemeTokens` 语义色（`popup_surface` + `popup_border` 克制描边 + `warning` 盾牌图标），
///   拒绝整圈高饱和黄色告警框抢夺远端桌面画面的视觉重心；
/// - 右侧提供原生 `Button`「启用高权限控制」（触发 `bridge.request_input_elevation()` 并在在途期间防连点）
///   与 `×` 关闭按钮（仅在当前高权限拦截周期内收起，离开高权限窗口再进入时重新触发）。
pub fn render_uac_warning_bar(
    view: &RemoteSessionView,
    max_bar_width: gpui_kit::Pixels,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let elevation_pending = view.uipi_elevation.is_pending();

    div()
        .id("session-uac-warning-bar")
        .occlude()
        .max_w(max_bar_width)
        .pl(px(12.0))
        .pr(px(6.0))
        .py(px(5.0))
        .rounded_full()
        .border_1()
        .border_color(theme.popup_border)
        .bg(theme.popup_surface)
        .text_size(theme.text_xs)
        .text_color(theme.foreground)
        .shadow_md()
        .flex()
        .items_center()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    div().flex_shrink_0().flex().items_center().child(
                        Icon::new(IconName::Shield)
                            .size(px(14.0))
                            .text_color(theme.warning),
                    ),
                )
                .child(div().min_w_0().truncate().child(UIPI_WARNING_BANNER_COPY)),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    Button::new("session-uac-request-elevation")
                        .xsmall()
                        .disabled(elevation_pending)
                        .label(if elevation_pending {
                            "Requesting…"
                        } else {
                            UIPI_ELEVATION_ACTION_LABEL
                        })
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.request_remote_input_elevation(window, cx);
                        })),
                )
                .child(
                    Button::new("session-uac-dismiss")
                        .ghost()
                        .xsmall()
                        .icon(IconName::X)
                        .tooltip("Hide tip")
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.dismiss_uac_warning_bar(window, cx);
                        })),
                ),
        )
        .into_any_element()
}

/// 渲染多阶段建链居中轻卡片（寻址 → P2P 打洞 → 鉴权 → 协商画面），附带真实取消入口。
fn render_connecting_card(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let stage_text = match view.snapshot.phase {
        SessionPhase::ResolvingPeer => "Resolving the peer node address…",
        SessionPhase::ConnectingTransport => {
            "Running P2P hole punching for a direct connection (falls back to an encrypted relay automatically on failure)…"
        }
        SessionPhase::Authenticating => "Verifying identity credentials and access permissions…",
        SessionPhase::NegotiatingStream => {
            "Negotiating display topology and hardware codec parameters…"
        }
        _ => "",
    };

    div()
        .id("session-connecting-overlay")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("session-connecting-card-scroll")
                .w(px(360.0))
                .max_w_full()
                .max_h_full()
                .overflow_y_scroll()
                .p(px(20.0))
                .rounded(theme.radius_panel)
                .border_1()
                .border_color(theme.popup_border)
                .bg(theme.popup_surface)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("Connecting to {}", view.device_name)),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(stage_text),
                )
                .child(
                    div().flex().justify_end().pt(px(4.0)).child(
                        Button::new("session-connect-cancel")
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.disconnect_session("User cancelled the connection", cx);
                            })),
                    ),
                ),
        )
        .into_any_element()
}

/// 渲染断线重连中顶缘非破坏胶囊（由父级顶缘垂直容器统一定位，不与 UAC 提示或全屏悬浮栏重叠）。
pub fn render_reconnecting_bar(
    attempt: u32,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    div()
        .id("session-reconnecting-bar")
        .occlude()
        .px(px(14.0))
        .py(px(8.0))
        .rounded_full()
        .border_1()
        .border_color(theme.warning)
        .bg(theme.popup_surface)
        .shadow_md()
        .flex()
        .items_center()
        .gap(px(10.0))
        .text_size(theme.text_xs)
        .child(format!(
            "Connection interrupted, reconnect attempt {attempt} (last frame kept)"
        ))
        .child(
            Button::new("session-reconnect-now")
                .xsmall()
                .label("Retry now")
                .on_click(cx.listener(|view, _, _, cx| {
                    view.trigger_reconnect_from_overlay(cx);
                })),
        )
        .child(
            Button::new("session-reconnect-exit")
                .xsmall()
                .ghost()
                .label("Exit")
                .on_click(cx.listener(|view, _, _, cx| {
                    view.disconnect_session("User exited during reconnection", cx);
                })),
        )
        .into_any_element()
}
