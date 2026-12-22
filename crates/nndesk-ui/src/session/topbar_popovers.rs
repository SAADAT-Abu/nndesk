//! 远程桌面会话顶栏的轻量快捷弹层与麦克风按钮：虚拟屏扩展选择器与顶栏麦克风透传按钮。
//!
//! 安全状态盾牌与快捷防护卡片已拆离至 `session/security_popover.rs`，
//! 信号格与网络详情浮层拆离至 `session/network_popover.rs`，保持单文件 `<350` 行高内聚。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, MouseButton, SharedString, Window,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};
use nndesk_application::ports::media::VirtualDisplaySpec;

use crate::{
    session::{
        RemoteSessionView, ResolutionPreset,
        capabilities::{BannerTone, SessionFeature},
    },
    theme::{
        ThemeTokens,
        ui_popup::{
            popup_divider, popup_surface, submenu_group_title, submenu_option_row,
            submenu_option_row_disabled_with_badge,
        },
    },
    window_drag::TitlebarInteractiveExt,
};

/// 顶栏快捷麦克风按钮点击后的确定性动作。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TopbarMicClickAction {
    /// 开启或关闭虚拟麦克风透传。
    ToggleMicPassthrough,
    /// 开启或关闭扬声器语音对讲。
    ToggleVoiceIntercom,
    /// 当前等待回执或两路均不可用时展示清晰中文提示。
    ShowNotice(String),
}

/// 顶栏 `[🎙]` 快捷按钮的纯渲染与交互状态模型，同时反映虚拟麦克风与语音对讲状态以消除隐私误导。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TopbarMicButtonState {
    /// 任一语音上行通道（虚拟麦克风或语音对讲）处于开启态时为 `true`，顶栏必须高亮并展示实心麦克风图标。
    pub active: bool,
    /// 当前是否允许直接触发切换操作。
    pub clickable: bool,
    /// 悬停提示文案。
    pub tooltip: String,
    /// 点击后的目标行为。
    pub click_action: TopbarMicClickAction,
}

/// 解析顶栏快捷麦克风按钮的视觉状态、提示文案与点击行为：
/// - 虚拟麦克风开启 → 高亮，点击关闭虚拟麦克风；
/// - 语音对讲开启 → 高亮，点击关闭语音对讲；
/// - 两路皆关 → 灰态 `MicOff`，优先开启虚拟麦克风，否则回落开启语音对讲，否则弹出清晰引导提示。
pub fn resolve_topbar_mic_button_state(
    mic_supported: bool,
    mic_disabled_reason: Option<&str>,
    intercom_supported: bool,
    intercom_disabled_reason: Option<&str>,
    mic_enabled: bool,
    voice_intercom_enabled: bool,
    pending: bool,
) -> TopbarMicButtonState {
    let active = mic_enabled || voice_intercom_enabled;
    if pending {
        let wait_msg = "Waiting for the host to confirm the voice channel switch…".to_owned();
        return TopbarMicButtonState {
            active,
            clickable: false,
            tooltip: wait_msg.clone(),
            click_action: TopbarMicClickAction::ShowNotice(wait_msg),
        };
    }
    if mic_enabled {
        return TopbarMicButtonState {
            active: true,
            clickable: true,
            tooltip: "Virtual microphone (on · click to turn off)".to_owned(),
            click_action: TopbarMicClickAction::ToggleMicPassthrough,
        };
    }
    if voice_intercom_enabled {
        return TopbarMicButtonState {
            active: true,
            clickable: true,
            tooltip: "Voice chat (on · click to turn off)".to_owned(),
            click_action: TopbarMicClickAction::ToggleVoiceIntercom,
        };
    }
    if mic_supported {
        return TopbarMicButtonState {
            active: false,
            clickable: true,
            tooltip: "Virtual microphone (off · click to turn on)".to_owned(),
            click_action: TopbarMicClickAction::ToggleMicPassthrough,
        };
    }
    if intercom_supported {
        return TopbarMicButtonState {
            active: false,
            clickable: true,
            tooltip: "Voice chat (off · click to turn on)".to_owned(),
            click_action: TopbarMicClickAction::ToggleVoiceIntercom,
        };
    }
    let reason = mic_disabled_reason
        .or(intercom_disabled_reason)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            "The host has no virtual microphone sound card configured and no usable speakers. Configure it in “Settings → Drivers” on the host".to_owned()
        });
    TopbarMicButtonState {
        active: false,
        clickable: false,
        tooltip: reason.clone(),
        click_action: TopbarMicClickAction::ShowNotice(reason),
    }
}

/// 渲染顶栏右侧 `[🎙 麦克风快捷开关]` 按钮；同时反映虚拟麦克风与语音对讲态，不可用或确认在途时点击同样弹出明确中文状态说明；
/// 精确命中框 `.titlebar_occlude()` 避免被外层整条顶栏拖动区抢占点击或触发错误拖动。
pub fn render_mic_toggle_button(
    state: TopbarMicButtonState,
    compact_bar: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let tip = SharedString::from(state.tooltip);
    let click_action = state.click_action;

    div()
        .id("session-mic-toggle")
        .titlebar_occlude()
        .w(px(if compact_bar { 26.0 } else { 28.0 }))
        .h(px(26.0))
        .flex_shrink_0()
        .rounded(theme.radius_ctrl)
        .flex()
        .items_center()
        .justify_center()
        .when(state.clickable, |btn| btn.cursor_pointer())
        .when(!state.clickable, |btn| {
            btn.opacity(0.45).cursor_not_allowed()
        })
        .text_color(if state.active {
            theme.accent
        } else {
            theme.muted
        })
        .when(state.active, |btn| btn.bg(theme.accent_soft))
        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |view, _, window, cx| {
            view.dismiss_open_menus_with_focus(window, cx);
            match &click_action {
                TopbarMicClickAction::ToggleMicPassthrough => view.toggle_mic_passthrough(cx),
                TopbarMicClickAction::ToggleVoiceIntercom => view.toggle_voice_intercom(cx),
                TopbarMicClickAction::ShowNotice(msg) => {
                    view.show_banner_with_tone(BannerTone::Info, msg.clone(), cx);
                }
            }
            cx.stop_propagation();
        }))
        .child(
            Icon::new(if state.active {
                IconName::Mic
            } else {
                IconName::MicOff
            })
            .size(px(15.0)),
        )
        .into_any_element()
}

/// 渲染顶栏右侧 `[🔊 本地静音]` 快捷按钮（拆离自 `topbar.rs` 以维持单文件 `<= 500` 行）；
/// 精确命中框 `.titlebar_occlude()` 与邻近按钮间隙分隔，保证静音按钮可点且间隙仍可拖。
pub fn render_audio_toggle_button(
    audio_supported: bool,
    disabled_reason: Option<String>,
    audio_enabled: bool,
    width: gpui_kit::Pixels,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let reason = disabled_reason
        .unwrap_or_else(|| "The host does not support system audio capture yet".to_owned());
    let audio_tip = SharedString::from(if !audio_supported {
        reason.clone()
    } else if audio_enabled {
        "Playing audio locally (click to mute)".to_owned()
    } else {
        "Muted locally (click to turn on sound)".to_owned()
    });
    div()
        .id("session-audio-toggle")
        .titlebar_occlude()
        .w(width)
        .h(px(26.0))
        .rounded(theme.radius_ctrl)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .when(audio_supported, |btn| btn.cursor_pointer())
        .when(!audio_supported, |btn| {
            btn.opacity(0.45).cursor_not_allowed()
        })
        .text_color(if audio_supported && audio_enabled {
            theme.accent
        } else {
            theme.muted
        })
        .when(audio_supported && audio_enabled, |btn| {
            btn.bg(theme.accent_soft)
        })
        .hover(move |style| style.bg(theme.hover).text_color(theme.foreground))
        .tooltip(move |w, cx| Tooltip::new(audio_tip.clone()).build(w, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |view, _, window, cx| {
            view.dismiss_open_menus_with_focus(window, cx);
            if audio_supported {
                view.toggle_audio_mute_quick(Some(window), cx);
            } else {
                view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
            }
            cx.stop_propagation();
        }))
        .child(
            Icon::new(if audio_supported && audio_enabled {
                IconName::Volume2
            } else {
                IconName::VolumeX
            })
            .size(px(14.5)),
        )
        .into_any_element()
}

/// 渲染顶栏展开的显示器切换与扩展虚拟屏/独占虚拟屏规格菜单（含视口安全高度钳制与滚动）。
pub fn render_display_picker_popover(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let active_id = view.snapshot.active_display_id.unwrap_or(0);
    let has_virtual = view.snapshot.displays.iter().any(|d| d.is_virtual);
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);
    let local_spec = VirtualDisplaySpec {
        make_primary: false,
        ..view.local_display_spec
    };
    let local_label = format!(
        "New extended virtual display ({}×{} @ {}Hz)",
        local_spec.width, local_spec.height, local_spec.refresh_hz
    );
    let max_body_height = (f32::from(window.viewport_size().height) - 48.0).max(80.0);

    let mut panel = popup_surface(theme, px(264.0))
        .id("session-display-picker-scroll")
        .p(px(8.0))
        .max_h(px(max_body_height))
        .overflow_y_scroll();

    if !view.snapshot.displays.is_empty() {
        panel = panel.child(submenu_group_title(theme, "Switch display"));
        let switcher_labels =
            super::display_resolution_model::build_display_switcher_labels(&view.snapshot.displays);
        for (display_id, label) in switcher_labels {
            let stable_id = SharedString::from(format!("topbar-add-disp-{display_id}"));
            panel = panel.child(
                submenu_option_row(stable_id, theme, label, display_id == active_id, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.close_topbar_popovers();
                        view.select_display(display_id, cx);
                        view.dismiss_menus_restoring_capture(window, cx);
                    })),
            );
        }
        panel = panel.child(popup_divider(theme));
    }

    panel = panel.child(submenu_group_title(
        theme,
        "Virtual displays (up to 3 extended)",
    ));
    if vd_cap.enabled {
        panel = panel
            .child(
                submenu_option_row("topbar-add-vd-local", theme, local_label, false, false)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.dismiss_menus_restoring_capture(window, cx);
                        view.create_next_virtual_display(window, cx);
                    })),
            )
            .child(
                submenu_option_row(
                    "topbar-add-vd-4k",
                    theme,
                    "Switch to dedicated virtual display · 4K @ 120Hz",
                    has_virtual && view.resolution_preset == ResolutionPreset::P2160,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.dismiss_menus_restoring_capture(window, cx);
                    view.request_virtual_display(
                        VirtualDisplaySpec::super_screen(3840, 2160, 120),
                        Some(ResolutionPreset::P2160),
                        Some(window),
                        cx,
                    );
                })),
            )
            .child(
                submenu_option_row(
                    "topbar-add-vd-physical",
                    theme,
                    "Use physical displays only",
                    !has_virtual,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.dismiss_menus_restoring_capture(window, cx);
                    view.restore_physical_displays(window, cx);
                })),
            );
    } else {
        let badge = vd_cap.badge_or_default();
        let r1 = vd_cap.disabled_reason.unwrap_or_else(|| {
            "The remote has no virtual display driver installed. Install it with one click in “Settings → Drivers” on the host".to_owned()
        });
        let r2 = r1.clone();
        panel = panel
            .child(submenu_option_row_disabled_with_badge(
                "topbar-add-vd-local",
                theme,
                local_label,
                badge,
                r1.clone(),
                cx.listener(move |view, _, _, cx| {
                    view.show_banner_with_tone(BannerTone::Info, r1.clone(), cx);
                }),
            ))
            .child(submenu_option_row_disabled_with_badge(
                "topbar-add-vd-4k",
                theme,
                "Switch to dedicated virtual display · 4K @ 120Hz",
                badge,
                r2.clone(),
                cx.listener(move |view, _, _, cx| {
                    view.show_banner_with_tone(BannerTone::Info, r2.clone(), cx);
                }),
            ))
            .child(
                submenu_option_row(
                    "topbar-add-vd-physical",
                    theme,
                    "Use physical displays only",
                    !has_virtual,
                    false,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.dismiss_menus_restoring_capture(window, cx);
                    if has_virtual {
                        view.restore_physical_displays(window, cx);
                    }
                })),
            );
    }

    div()
        .id("session-display-picker-popover")
        .occlude()
        .pt(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(panel)
        .into_any_element()
}
