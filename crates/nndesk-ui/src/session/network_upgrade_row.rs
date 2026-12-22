//! 网络详情中仅在中继路径上出现的直连升级操作行。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context,
    component::{
        Disableable, Sizable,
        button::{Button, ButtonCustomVariant, ButtonVariants},
    },
    div,
    prelude::*,
    px,
};

use super::P2pUpgradeActionModel;
use crate::{
    session::{RemoteSessionView, capabilities::BannerTone},
    theme::ThemeTokens,
};

/// 状态与按钮共用一行；只在可操作时注册回调，轻提示仅反馈请求是否受理。
pub(super) fn render(
    action: P2pUpgradeActionModel,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .whitespace_nowrap()
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(action.status_text)
        .child(
            Button::new("net-pop-upgrade-p2p")
                .xsmall()
                .outline()
                .custom(
                    ButtonCustomVariant::new(cx)
                        .color(theme.border_strong)
                        .foreground(theme.foreground)
                        .hover(theme.hover)
                        .active(theme.selected),
                )
                .h(px(22.0))
                .px(px(8.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.background.opacity(0.0))
                .label(action.button_label)
                .disabled(action.button_disabled)
                .tab_stop(!action.button_disabled)
                .when(action.button_disabled, |button| {
                    button.opacity(0.5).cursor_not_allowed()
                })
                .when(!action.button_disabled, |button| {
                    button.on_click(cx.listener(|view, _, _, cx| {
                        cx.stop_propagation();
                        if view.path_feedback.manual_p2p_upgrade_pending() {
                            return;
                        }
                        let message = if view.bridge.trigger_p2p_upgrade() {
                            view.path_feedback
                                .begin_manual_p2p_upgrade(std::time::Instant::now());
                            cx.notify();
                            "Started trying to switch to a P2P direct connection…"
                        } else {
                            "Cannot start switching right now. Please try again later"
                        };
                        view.show_banner_with_tone(BannerTone::Info, message, cx);
                    }))
                }),
        )
        .into_any_element()
}
