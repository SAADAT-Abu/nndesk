//! 远程会话顶栏信号格与「网络与画面详情」监控浮层视图渲染。
//!
//! 纯数据模型与格式化逻辑拆离在 `session/network_stats_model.rs`，本模块聚焦 GPUI 触发胶囊与分段浮层绘制。
//!
//! @author kongweiguang

#[path = "network_stats_model.rs"]
mod model;
#[path = "network_upgrade_row.rs"]
mod upgrade_row;

pub use model::{
    MetricSeverity, NetworkPopoverInput, NetworkPopoverModel, P2pUpgradeActionModel,
    SignalQualitySummary, SignalQualityTone, build_signal_trigger_tooltip, evaluate_signal_quality,
    format_bandwidth_label, format_capture_method_label, format_codec_accel_label,
    format_codec_mode_label, format_encrypted_channel_label, format_local_os_label_for,
    format_remote_os_label, format_resolution_label, resolve_capture_method_label,
};

use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, MouseButton, SharedString, Window,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};
use nndesk_domain::TelemetrySnapshot;

use crate::{
    link_diagnostics_panel::{LinkDiagSectionSpec, render_link_diagnostics_section},
    session::{
        RemoteSessionView,
        input_bridge::{LocalShortcutAction, current_local_os, format_local_shortcut},
        telemetry_hud::FrameDelaySeverity,
    },
    theme::{
        ThemeTokens,
        ui_popup::{PopupSwitchRowSpec, popup_divider, popup_surface, popup_switch_row},
    },
    window_drag::TitlebarInteractiveExt,
};

/// 将信号语义色调映射为当前浅/深主题语义色（零硬编码色值）。
pub const fn signal_tone_color(tone: SignalQualityTone, theme: ThemeTokens) -> Hsla {
    match tone {
        SignalQualityTone::Good => theme.success,
        SignalQualityTone::Fair => theme.warning,
        SignalQualityTone::Poor => theme.danger,
        SignalQualityTone::Connecting => theme.subtle,
    }
}

/// 渲染三格圆角信号强度条（顶栏触发器与详情浮层头部共用同一几何与配色）。
pub fn render_signal_bars(level: u8, active_color: Hsla, theme: ThemeTokens) -> AnyElement {
    let inactive = theme.border_strong;
    div()
        .flex()
        .items_end()
        .flex_shrink_0()
        .gap(px(2.0))
        .h(px(11.0))
        .child(
            div()
                .w(px(2.5))
                .h(px(4.0))
                .rounded(px(1.0))
                .bg(if level >= 1 { active_color } else { inactive }),
        )
        .child(
            div()
                .w(px(2.5))
                .h(px(7.0))
                .rounded(px(1.0))
                .bg(if level >= 2 { active_color } else { inactive }),
        )
        .child(
            div()
                .w(px(2.5))
                .h(px(10.0))
                .rounded(px(1.0))
                .bg(if level >= 3 { active_color } else { inactive }),
        )
        .into_any_element()
}

/// 渲染顶栏可点击信号格 + 会话计时器触发胶囊：悬停与展开态均有清晰反馈，会话终态时禁用弹层触发；
/// 精确命中框 `.titlebar_occlude()` 防止该胶囊被外层整条顶栏拖动区抢占点击。
pub fn render_signal_indicator_trigger(
    telemetry: &TelemetrySnapshot,
    elapsed_text: String,
    show_elapsed_timer: bool,
    open: bool,
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let quality = evaluate_signal_quality(telemetry);
    let signal_color = signal_tone_color(quality.tone, theme);
    let tip = SharedString::from(if disabled {
        "The session has ended; reconnect to view link details".to_owned()
    } else {
        build_signal_trigger_tooltip(telemetry)
    });
    let badge_bg = signal_color.opacity(if theme.is_dark() { 0.16 } else { 0.12 });

    div()
        .id("session-net-indicator")
        .titlebar_occlude()
        .h(px(26.0))
        .px(px(6.0))
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(if open {
            theme.border_strong
        } else {
            theme.background.opacity(0.0)
        })
        .bg(if open {
            theme.selected
        } else {
            theme.background.opacity(0.0)
        })
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .font_family(ThemeTokens::mono_font_family())
        .text_size(theme.text_xs)
        .text_color(if open { theme.foreground } else { theme.muted })
        .when(!disabled, |el| {
            el.cursor_pointer().hover(move |style| {
                style
                    .bg(if open { theme.selected } else { theme.hover })
                    .border_color(if open {
                        theme.border_strong
                    } else {
                        theme.border
                    })
                    .text_color(theme.foreground)
            })
        })
        .when(disabled, |el| el.opacity(0.45).cursor_not_allowed())
        .when(!open, |el| {
            el.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |view, _, window, cx| {
            if !disabled {
                view.toggle_network_popover(window, cx);
            }
            cx.stop_propagation();
        }))
        .child(
            div()
                .w(px(18.0))
                .h(px(18.0))
                .rounded(px(5.0))
                .bg(badge_bg)
                .flex()
                .items_center()
                .justify_center()
                .child(render_signal_bars(quality.bars, signal_color, theme)),
        )
        .when(show_elapsed_timer, |el| el.child(elapsed_text))
        .into_any_element()
}

/// 渲染顶栏信号格展开的「网络与画面详情」浮层：结构极简、列对齐精准、自带右下角监控浮窗一键开关。
pub fn render_network_stats_popover(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let model = NetworkPopoverModel::build_with_pending(
        NetworkPopoverInput {
            telemetry: &view.snapshot.telemetry,
            force_relay: view.force_relay_enabled || view.snapshot.force_relay,
            negotiated: view.snapshot.negotiated.as_ref(),
            effective_res: view.effective_resolution(),
            remote_os: view.snapshot.remote_os,
            hardware_codec_enabled: view.control_ack_snapshot().hardware_codec_enabled,
            local_os: current_local_os(),
            local_arch: std::env::consts::ARCH,
            client_version: env!("CARGO_PKG_VERSION"),
        },
        view.path_feedback.manual_p2p_upgrade_pending(),
    );
    let signal_color = signal_tone_color(model.signal.tone, theme);
    let rtt_color = match model.signal.tone {
        SignalQualityTone::Fair => theme.warning,
        SignalQualityTone::Poor => theme.danger,
        SignalQualityTone::Good | SignalQualityTone::Connecting => theme.foreground,
    };
    let frm_color = match model.frame_delay_severity {
        FrameDelaySeverity::Normal => theme.foreground,
        FrameDelaySeverity::Warning => theme.warning,
        FrameDelaySeverity::Critical => theme.danger,
    };
    let loss_color = match model.loss_severity {
        MetricSeverity::Normal => theme.foreground,
        MetricSeverity::Warning => theme.warning,
        MetricSeverity::Critical => theme.danger,
    };
    let channel_color = if model.channel_is_relay {
        theme.warning
    } else {
        theme.foreground
    };
    let codec_accel_color = if view.control_ack_snapshot().hardware_codec_enabled
        && (model.codec_accel_label.contains("软编")
            || model.codec_accel_label.contains("软解")
            || model.codec_accel_label.contains("SW encode")
            || model.codec_accel_label.contains("SW decode"))
    {
        theme.warning
    } else {
        theme.foreground
    };
    let hud_shortcut = format_local_shortcut(LocalShortcutAction::ToggleTelemetryHud);
    let max_body_height = (f32::from(window.viewport_size().height) - 48.0).max(80.0);
    let copy_summary = model.format_copy_summary();

    let panel = popup_surface(theme, px(284.0))
        .id("session-network-popover-scroll")
        .px(px(8.0))
        .py(px(10.0))
        .max_h(px(max_body_height))
        .overflow_y_scroll()
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(6.0))
                .pb(px(9.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(render_signal_bars(model.signal.bars, signal_color, theme))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child("Network latency: "),
                        )
                        .child(
                            div()
                                .font_family(ThemeTokens::mono_font_family())
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rtt_color)
                                .child(model.rtt_label),
                        ),
                )
                .child(
                    div()
                        .id("net-pop-copy-summary")
                        .w(px(22.0))
                        .h(px(22.0))
                        .rounded(px(5.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(theme.subtle)
                        .hover(move |s| s.bg(theme.hover).text_color(theme.foreground))
                        .tooltip(|window, cx| {
                            Tooltip::new("Copy network and video details").build(window, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |view, _, _, cx| {
                            match view.bridge.copy_to_clipboard(&copy_summary) {
                                Ok(()) => {
                                    view.show_banner_note("Copied network and video details", cx)
                                }
                                Err(err) => view.show_error_banner(err, cx),
                            }
                            cx.stop_propagation();
                        }))
                        .child(Icon::new(IconName::Copy).size(px(12.0))),
                ),
        )
        .child(popup_divider(theme))
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .px(px(6.0))
                .py(px(4.0))
                .child(stat_row(
                    "Frame latency: ",
                    model.frame_delay_label,
                    frm_color,
                    theme,
                ))
                .child(stat_row(
                    "Frame rate: ",
                    model.fps_label,
                    theme.foreground,
                    theme,
                ))
                .child(stat_row(
                    "Bandwidth: ",
                    model.bandwidth_label,
                    theme.foreground,
                    theme,
                ))
                .child(stat_row(
                    "Packet loss: ",
                    model.loss_label,
                    loss_color,
                    theme,
                )),
        )
        .child(popup_divider(theme))
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .px(px(6.0))
                .py(px(4.0))
                .child(stat_row(
                    "Encrypted channel: ",
                    model.channel_label.to_owned(),
                    channel_color,
                    theme,
                ))
                .when_some(model.p2p_upgrade_action, |section, action| {
                    section.child(upgrade_row::render(action, theme, cx))
                })
                .child(stat_row(
                    model.remote_addr_row_label,
                    model.remote_ip_label,
                    theme.foreground,
                    theme,
                ))
                .child(stat_row(
                    "Controller IP: ",
                    model.local_ip_label,
                    theme.foreground,
                    theme,
                ))
                .child(stat_row(
                    "Client version: ",
                    model.client_version_label,
                    theme.foreground,
                    theme,
                ))
                .child(stat_row(
                    "Controller OS: ",
                    model.local_os_label,
                    theme.foreground,
                    theme,
                ))
                .child(stat_row(
                    "Host OS: ",
                    model.remote_os_label.to_owned(),
                    theme.foreground,
                    theme,
                )),
        )
        .child(popup_divider(theme))
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .px(px(6.0))
                .py(px(4.0))
                .child(stat_row(
                    "Video resolution: ",
                    model.resolution_label,
                    theme.foreground,
                    theme,
                ))
                .child(stat_row(
                    "Codec: ",
                    model.codec_accel_label.to_owned(),
                    codec_accel_color,
                    theme,
                ))
                .child(stat_row(
                    "Encoding mode: ",
                    model.codec_mode_label,
                    theme.foreground,
                    theme,
                ))
                .child(stat_row(
                    "Capture method: ",
                    model.capture_method_label,
                    theme.foreground,
                    theme,
                )),
        )
        .child(popup_divider(theme))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "net-pop-corner-hud",
                label: SharedString::from("Bottom-right performance overlay"),
                subtitle: Some(SharedString::from(format!("Shortcut {hud_shortcut}"))),
                checked: view.hud_visible,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_telemetry_hud(cx);
            }),
            None,
        ))
        .child(popup_divider(theme))
        .child(render_link_diagnostics_section(
            LinkDiagSectionSpec {
                id_prefix: "net-pop",
                expanded: view.link_diag.expanded,
                compact: true,
                model: view.build_session_link_diag_model(),
                on_toggle: cx.listener(|view, _, _, cx| {
                    view.toggle_session_link_diag(cx);
                    cx.stop_propagation();
                }),
                on_run_probe: cx.listener(|view, _, _, cx| {
                    view.trigger_session_link_diag(cx);
                    cx.stop_propagation();
                }),
                on_copy_rules: cx.listener(|view, _, _, cx| {
                    view.copy_session_proxy_rules(cx);
                    cx.stop_propagation();
                }),
                on_copy_ai_prompt: cx.listener(|view, _, _, cx| {
                    view.copy_session_ai_prompt(cx);
                    cx.stop_propagation();
                }),
            },
            theme,
        ));

    div()
        .id("session-network-popover")
        .occlude()
        .pt(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(panel)
        .into_any_element()
}

/// 渲染详情浮层内双列对齐的键值对行：左侧固定 `86px` 弱标签列，右侧等宽数据列防溢出截断。
fn stat_row(
    label: &'static str,
    value: String,
    value_color: Hsla,
    theme: ThemeTokens,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .min_w_0()
        .line_height(px(18.0))
        .child(
            div()
                .w(px(86.0))
                .flex_shrink_0()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(ThemeTokens::mono_font_family())
                .text_size(theme.text_xs)
                .text_color(value_color)
                .child(value),
        )
        .into_any_element()
}
