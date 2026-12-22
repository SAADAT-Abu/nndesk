//! 内聚克制的「白话链路诊断」GPUI 折叠区渲染组件（`link_diagnostics_panel` 视图子模块）。
//!
//! 设计约束：
//! - 100% 语义令牌（`ThemeTokens`），零硬编码色值；
//! - 五态圆点配色（`Neutral` 中性灰 / `Probing` 主强调色 / `Good` / `Warning` / `Critical`）；
//! - 诊断结论标题取消单行硬截断，允许在 `284px` 紧凑浮层内自然折行（最多 2 行）完整呈现；
//! - 单机模式（`remote_env_line == None`）自动隐藏「对端：」行，复制按钮支持 1.5s `"已复制 ✓"` 瞬时态。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, FontWeight, Hsla, MouseButton, SharedString, Window,
    assets::IconName,
    component::{Disableable as _, Icon, Sizable as _, button::Button},
    div,
    prelude::*,
    px,
};
use nndesk_application::DiagHealthLevel;

use super::{DiagVisualTone, LinkDiagPanelModel};
use crate::theme::ThemeTokens;

/// 将三态诊断健康等级映射为 `ThemeTokens` 语义色（保留向后兼容）。
pub const fn diag_level_color(level: DiagHealthLevel, theme: ThemeTokens) -> Hsla {
    match level {
        DiagHealthLevel::Good => theme.success,
        DiagHealthLevel::Warning => theme.warning,
        DiagHealthLevel::Critical => theme.danger,
    }
}

/// 将五态诊断视觉语气映射为 `ThemeTokens` 语义色（`Neutral` 灰点绝不误报绿/红）。
pub const fn diag_tone_color(tone: DiagVisualTone, theme: ThemeTokens) -> Hsla {
    match tone {
        DiagVisualTone::Neutral => theme.subtle,
        DiagVisualTone::Probing => theme.accent,
        DiagVisualTone::Good => theme.success,
        DiagVisualTone::Warning => theme.warning,
        DiagVisualTone::Critical => theme.danger,
    }
}

/// 渲染共享「白话链路诊断」折叠区的回调与样式配置包。
pub struct LinkDiagSectionSpec<F1, F2, F3, F4>
where
    F1: Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    F2: Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    F3: Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    F4: Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
{
    pub id_prefix: &'static str,
    pub expanded: bool,
    pub compact: bool,
    pub model: LinkDiagPanelModel,
    pub on_toggle: F1,
    pub on_run_probe: F2,
    pub on_copy_rules: F3,
    pub on_copy_ai_prompt: F4,
}

/// 渲染内聚克制的「白话链路诊断」折叠区（供会话顶栏 `network_popover` 与主控台 `settings_tabs` 共用）。
pub fn render_link_diagnostics_section<F1, F2, F3, F4>(
    spec: LinkDiagSectionSpec<F1, F2, F3, F4>,
    theme: ThemeTokens,
) -> AnyElement
where
    F1: Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    F2: Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    F3: Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    F4: Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
{
    let LinkDiagSectionSpec {
        id_prefix,
        expanded,
        compact,
        model,
        on_toggle,
        on_run_probe,
        on_copy_rules,
        on_copy_ai_prompt,
    } = spec;
    let tone_color = diag_tone_color(model.tone, theme);
    let badge_text_color = match model.tone {
        DiagVisualTone::Neutral => theme.subtle,
        DiagVisualTone::Probing => theme.accent,
        _ => theme.muted,
    };
    let toggle_id = SharedString::from(format!("{id_prefix}-diag-toggle"));
    let probe_id = SharedString::from(format!("{id_prefix}-diag-probe"));
    let rules_id = SharedString::from(format!("{id_prefix}-diag-rules"));
    let ai_id = SharedString::from(format!("{id_prefix}-diag-ai"));

    let header = div()
        .id(toggle_id)
        .h(px(if compact { 28.0 } else { 32.0 }))
        .px(px(6.0))
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .cursor_pointer()
        .hover(move |s| s.bg(theme.hover))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_toggle)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(px(12.0))
                    .text_color(theme.muted),
                )
                .child(
                    div()
                        .text_size(if compact {
                            theme.text_xs
                        } else {
                            theme.text_sm
                        })
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child("Link diagnostics"),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(div().w(px(6.0)).h(px(6.0)).rounded(px(3.0)).bg(tone_color))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(badge_text_color)
                        .child(model.collapsed_badge),
                ),
        );

    if !expanded {
        return header.into_any_element();
    }

    let body = div()
        .mt(px(4.0))
        .mx(px(if compact { 4.0 } else { 0.0 }))
        .p(px(if compact { 8.0 } else { 10.0 }))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface_subtle)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    div()
                        .mt(px(5.0))
                        .w(px(7.0))
                        .h(px(7.0))
                        .flex_shrink_0()
                        .rounded(px(3.5))
                        .bg(tone_color),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .line_height(px(17.0))
                        .text_size(theme.text_xs)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(model.headline),
                ),
        )
        .child(
            div()
                .text_size(theme.text_xs)
                .line_height(px(17.0))
                .text_color(theme.muted)
                .child(model.detail),
        )
        .child(diag_env_row("Local:", model.local_env_line, theme))
        .when_some(model.remote_env_line, |b, remote_line| {
            b.child(diag_env_row("Peer:", remote_line, theme))
        })
        .child(
            div()
                .min_w_0()
                .line_height(px(16.0))
                .font_family(ThemeTokens::mono_font_family())
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(model.metrics_line),
        )
        .child(
            div()
                .pt(px(2.0))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(
                    Button::new(probe_id)
                        .outline()
                        .xsmall()
                        .disabled(model.probe_button_disabled)
                        .label(model.probe_button_label)
                        .on_click(on_run_probe),
                )
                .child(
                    Button::new(rules_id)
                        .outline()
                        .xsmall()
                        .min_w(px(88.0))
                        .label(model.rules_button_label)
                        .on_click(on_copy_rules),
                )
                .child(
                    Button::new(ai_id)
                        .outline()
                        .xsmall()
                        .min_w(px(124.0))
                        .label(model.ai_button_label)
                        .on_click(on_copy_ai_prompt),
                ),
        );

    div()
        .flex()
        .flex_col()
        .child(header)
        .child(body)
        .into_any_element()
}

/// 渲染诊断面板内单端网络环境行（`本机：` / `对端：`），自然折行保证 284px 弹层内 TUN 与 IPv6 永不截断。
fn diag_env_row(label: &'static str, value: String, theme: ThemeTokens) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap(px(4.0))
        .min_w_0()
        .line_height(px(16.0))
        .child(
            div()
                .w(px(38.0))
                .flex_shrink_0()
                .text_size(theme.text_xs)
                .text_color(theme.subtle)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(ThemeTokens::mono_font_family())
                .text_size(theme.text_xs)
                .text_color(theme.foreground)
                .child(value),
        )
        .into_any_element()
}
