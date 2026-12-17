//! 顶栏和画布布局不随连接阶段变化，状态遮罩只覆盖画布。
//! @author kongweiguang

use gpui_kit::{Context, IntoElement, Render, Window, div, prelude::*};

use super::{StandaloneAppWindowView, canvas, menu, overlays, topbar};
use crate::{REMOTE_APP_CAPTURED_KEY_CONTEXT, REMOTE_APP_KEY_CONTEXT, ThemeTokens};

impl Render for StandaloneAppWindowView {
    /// 每次绘制读取当前主题，以便系统外观或偏好变化无需重建窗口。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frames.flush_retired(window);
        let theme = ThemeTokens::current(window, cx);
        div()
            .id("standalone-app")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .text_size(theme.text_body)
            .track_focus(&self.focus)
            .key_context(if self.interaction.accepts_input() {
                REMOTE_APP_CAPTURED_KEY_CONTEXT
            } else {
                REMOTE_APP_KEY_CONTEXT
            })
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_modifiers_changed(cx.listener(Self::modifiers))
            .child(topbar::render(self, window, theme, cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(canvas::render(self, theme, cx))
                    .when(
                        !self.interaction.streaming() || self.waiting_for_frame(),
                        |body| body.child(overlays::render(self, theme, cx)),
                    )
                    .when(self.soft_recovery_state().is_some(), |body| {
                        body.child(overlays::render_soft_pill(self, theme, cx))
                    }),
            )
            .when(self.interaction.menu_open, |root| {
                root.child(menu::render(self, window, theme, cx))
            })
    }
}
