//! 远程会话顶栏「安全状态」单一真值模型、精致双色盾牌徽章与快捷防护卡片。
//!
//! 设计原因与约束：
//! - 顶栏盾牌图标与弹层头部共用 `resolve_security_status`，彻底根治 macOS/Linux 上顶栏中性灰、
//!   展开弹层却误亮橙色「需关注」告警的状态分裂；
//! - 采用 `ShieldCheck` / `ShieldAlert` / `ShieldKeyhole` 三态语义矢量图标叠加微透明同色系描边底徽章，
//!   在浅/深双主题下兼具精致质感与克制信息层级，零硬编码色值。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, MouseButton, SharedString, Window,
    assets::IconName,
    component::{Icon, tooltip::Tooltip},
    div,
    prelude::*,
    px,
};
use nndesk_domain::{DeviceOs, PrivacyScreenMode};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        capture_policy::can_open_session_topbar_popovers,
    },
    theme::{
        ThemeTokens,
        ui_popup::{PopupSwitchRowSpec, popup_surface, popup_switch_row},
    },
};

/// 远程会话安全状态三态等级（顶栏徽章与安全弹层共享唯一真值）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SecurityStatusLevel {
    /// 已开启防窥模式、断开自动锁屏或锁定远端键鼠中的任意一项主动防护。
    Protected,
    /// 被控端支持防窥模式（按宿主机真实能力矩阵上报），但尚未开启任何主动会话防护项。
    Attention,
    /// 端到端 TLS 1.3 加密通道已就绪，且被控端当前未启用防窥能力时保持克制中性态。
    Standard,
}

/// 顶栏安全盾牌与弹层头部共用的纯展示决策快照。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SecurityStatusSummary {
    pub level: SecurityStatusLevel,
    pub icon: IconName,
    pub badge_label: &'static str,
    pub tooltip: &'static str,
}

/// 按当前已确认防护状态与平台能力解析安全状态单一真值，杜绝顶栏与弹层口径不一致。
pub const fn resolve_security_status(
    privacy_enabled: bool,
    lock_on_disconnect: bool,
    remote_input_locked: bool,
    privacy_supported: bool,
) -> SecurityStatusSummary {
    if privacy_enabled || lock_on_disconnect || remote_input_locked {
        SecurityStatusSummary {
            level: SecurityStatusLevel::Protected,
            icon: IconName::ShieldCheck,
            badge_label: "已防护",
            tooltip: "安全状态：已防护（点击管理）",
        }
    } else if privacy_supported {
        SecurityStatusSummary {
            level: SecurityStatusLevel::Attention,
            icon: IconName::ShieldAlert,
            badge_label: "建议防护",
            tooltip: "安全状态：未开启防窥或自动锁屏（点击设置）",
        }
    } else {
        SecurityStatusSummary {
            level: SecurityStatusLevel::Standard,
            icon: IconName::ShieldKeyhole,
            badge_label: "加密连接",
            tooltip: "安全状态：端到端加密（点击管理）",
        }
    }
}

/// 根据当前视图实时状态构造 `SecurityStatusSummary`。
pub fn current_security_status(view: &RemoteSessionView) -> SecurityStatusSummary {
    let privacy_supported = view
        .feature_capability(SessionFeature::PrivacyScreen)
        .enabled;
    let control_ack = view.control_ack_snapshot();
    resolve_security_status(
        control_ack.privacy_screen_enabled,
        view.lock_on_disconnect,
        control_ack.remote_input_locked,
        privacy_supported,
    )
}

/// 解析安全盾牌在浅/深双主题下的语义前景色、柔和徽章底色与细描边色（零硬编码色值）。
fn security_badge_colors(level: SecurityStatusLevel, theme: ThemeTokens) -> (Hsla, Hsla, Hsla) {
    let dark = theme.is_dark();
    match level {
        SecurityStatusLevel::Protected => (
            theme.success,
            theme.success.opacity(if dark { 0.16 } else { 0.10 }),
            theme.success.opacity(if dark { 0.36 } else { 0.26 }),
        ),
        SecurityStatusLevel::Attention => (
            theme.warning,
            theme.warning.opacity(if dark { 0.16 } else { 0.10 }),
            theme.warning.opacity(if dark { 0.36 } else { 0.26 }),
        ),
        SecurityStatusLevel::Standard => (
            theme.muted,
            theme.surface,
            if dark {
                theme.border_strong
            } else {
                theme.border
            },
        ),
    }
}

/// 渲染精致双色盾牌徽章内核（供顶栏触发器与安全状态弹层头部共用）。
fn render_security_shield_emblem(
    status: SecurityStatusSummary,
    theme: ThemeTokens,
    box_size: f32,
    icon_size: f32,
) -> AnyElement {
    let (fg, bg, border) = security_badge_colors(status.level, theme);
    div()
        .w(px(box_size))
        .h(px(box_size))
        .rounded(px(7.0))
        .border_1()
        .border_color(border)
        .bg(bg)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .text_color(fg)
        .child(Icon::new(status.icon).size(px(icon_size)))
        .into_any_element()
}

/// 渲染顶栏右侧紧邻控制中心的「安全状态」精致盾牌徽章触发器，内置悬停提亮、展开态高亮与会话终态禁用保护。
pub fn render_security_status_trigger(
    view: &RemoteSessionView,
    open: bool,
    compact_bar: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let disabled = !can_open_session_topbar_popovers(view.snapshot.phase);
    let status = current_security_status(view);
    let (fg, rest_bg, rest_border) = security_badge_colors(status.level, theme);
    let hover_bg = match status.level {
        SecurityStatusLevel::Protected => {
            theme
                .success
                .opacity(if theme.is_dark() { 0.24 } else { 0.16 })
        }
        SecurityStatusLevel::Attention => {
            theme
                .warning
                .opacity(if theme.is_dark() { 0.24 } else { 0.16 })
        }
        SecurityStatusLevel::Standard => theme.hover,
    };
    let hover_fg = match status.level {
        SecurityStatusLevel::Standard => theme.foreground,
        _ => fg,
    };
    let active_bg = if open { theme.selected } else { rest_bg };
    let active_border = if open {
        match status.level {
            SecurityStatusLevel::Standard => theme.accent,
            _ => fg.opacity(0.65),
        }
    } else {
        rest_border
    };

    div()
        .id("session-security-status-trigger")
        .w(px(if compact_bar { 26.0 } else { 28.0 }))
        .h(px(26.0))
        .flex_shrink_0()
        .rounded(theme.radius_ctrl)
        .border_1()
        .border_color(active_border)
        .bg(active_bg)
        .flex()
        .items_center()
        .justify_center()
        .text_color(fg)
        .when(!disabled, |btn| {
            btn.cursor_pointer().hover(move |style| {
                style
                    .bg(if open { theme.selected } else { hover_bg })
                    .border_color(if open {
                        active_border
                    } else {
                        fg.opacity(0.45)
                    })
                    .text_color(hover_fg)
            })
        })
        .when(disabled, |btn| btn.opacity(0.45).cursor_not_allowed())
        .when(!open, |btn| {
            let tip = if disabled {
                "会话已结束，重连后可查看安全状态"
            } else {
                status.tooltip
            };
            btn.tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |view, _, window, cx| {
            if !disabled {
                view.toggle_security_popover(window, cx);
            }
            cx.stop_propagation();
        }))
        .child(Icon::new(status.icon).size(px(14.5)))
        .into_any_element()
}

/// 渲染点击顶栏盾牌图标弹出的「安全状态」快捷防护卡片：
/// 全部开关行整行可点、禁用项点击明确反馈中文原因，并自动钳制高度防紧凑小窗裁切。
pub fn render_security_popover(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let status = current_security_status(view);
    let (status_color, pill_bg, pill_border) = security_badge_colors(status.level, theme);
    let control_ack = view.control_ack_snapshot();
    let privacy_enabled = control_ack.privacy_screen_enabled;
    let privacy_mode = control_ack.privacy_mode;
    let privacy_pending = control_ack.pending_privacy_screen.is_some();
    let host_muted = control_ack.host_muted;
    let mute_pending = control_ack.pending_host_mute.is_some();
    let remote_input_locked = control_ack.remote_input_locked;
    let lock_input_pending = control_ack.pending_remote_input_lock.is_some();
    let privacy_cap = view.feature_capability(SessionFeature::PrivacyScreen);
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);
    let mute_cap = view.feature_capability(SessionFeature::HostMute);
    let lock_input_cap = view.feature_capability(SessionFeature::LockRemoteInput);

    let privacy_reason = privacy_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "远端暂不支持防窥黑屏".to_owned());
    let privacy_subtitle = if !privacy_cap.enabled {
        privacy_reason.clone()
    } else if privacy_pending {
        "正在等待被控端确认…".to_owned()
    } else {
        match (privacy_mode, view.snapshot.remote_os) {
            (PrivacyScreenMode::BlackoutCurtain, _) => "已开启隐私黑屏".to_owned(),
            (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::Windows)) if vd_cap.enabled => {
                "已关闭物理屏（虚拟屏接管真熄屏）".to_owned()
            }
            (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::Windows)) => {
                "已开启纯黑幕布（无虚拟屏驱动回退）".to_owned()
            }
            (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::MacOs)) => {
                "已开启全黑 Gamma 真熄屏".to_owned()
            }
            (PrivacyScreenMode::MonitorPowerOff, _) => "已关闭物理屏".to_owned(),
            (PrivacyScreenMode::Off, _) => "未开启，旁人可见远端屏幕".to_owned(),
        }
    };

    let lock_input_reason = lock_input_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "远端暂不支持锁定本地键鼠".to_owned());
    let lock_input_subtitle = if !lock_input_cap.enabled {
        lock_input_reason.clone()
    } else if lock_input_pending {
        "正在等待被控端确认…".to_owned()
    } else if remote_input_locked {
        "已锁定被控端物理键鼠输入".to_owned()
    } else {
        "未锁定，被控端可同时操作".to_owned()
    };

    let mute_reason = mute_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "远端暂不支持远程静音".to_owned());
    let mute_subtitle = if !mute_cap.enabled {
        mute_reason.clone()
    } else if mute_pending {
        "正在等待被控端确认…".to_owned()
    } else if host_muted {
        "已静默远端外放（主控端仍可收听）".to_owned()
    } else {
        "静默远端本机外放，不影响主控端收听声音".to_owned()
    };

    let privacy_disabled = !privacy_cap.enabled || privacy_pending;
    let lock_input_disabled = !lock_input_cap.enabled || lock_input_pending;
    let mute_disabled = !mute_cap.enabled || mute_pending;
    let priv_toast = if privacy_pending {
        "正在等待被控端确认防窥切换…".to_owned()
    } else {
        privacy_reason
    };
    let lock_input_toast = if lock_input_pending {
        "正在等待被控端确认键鼠锁定状态…".to_owned()
    } else {
        lock_input_reason
    };
    let mute_toast = if mute_pending {
        "正在等待被控端确认静音切换…".to_owned()
    } else {
        mute_reason
    };
    let max_body_height = (f32::from(window.viewport_size().height) - 48.0).max(80.0);

    let panel = popup_surface(theme, px(296.0))
        .id("session-security-popover-scroll")
        .p(px(12.0))
        .gap(px(4.0))
        .max_h(px(max_body_height))
        .overflow_y_scroll()
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .px(px(4.0))
                .pb(px(9.0))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(render_security_shield_emblem(status, theme, 24.0, 14.0))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child("安全状态"),
                        ),
                )
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(2.0))
                        .rounded_full()
                        .border_1()
                        .border_color(pill_border)
                        .bg(pill_bg)
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(status_color)
                        .child(status.badge_label),
                ),
        )
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sec-pop-privacy",
                label: SharedString::from("防窥黑屏"),
                subtitle: Some(SharedString::from(privacy_subtitle)),
                checked: privacy_enabled,
                disabled: privacy_disabled,
                border_bottom: true,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                let target = if *checked {
                    PrivacyScreenMode::BlackoutCurtain
                } else {
                    PrivacyScreenMode::Off
                };
                view.set_privacy_mode(target, cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, priv_toast.clone(), cx);
            }))),
        ))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sec-pop-lock-input",
                label: SharedString::from("锁定键鼠"),
                subtitle: Some(SharedString::from(lock_input_subtitle)),
                checked: remote_input_locked,
                disabled: lock_input_disabled,
                border_bottom: true,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_lock_remote_input(cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, lock_input_toast.clone(), cx);
            }))),
        ))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sec-pop-mute",
                label: SharedString::from("静音远端扬声器"),
                subtitle: Some(SharedString::from(mute_subtitle)),
                checked: host_muted,
                disabled: mute_disabled,
                border_bottom: true,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_host_muted(cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, mute_toast.clone(), cx);
            }))),
        ))
        .child(popup_switch_row(
            PopupSwitchRowSpec {
                id: "sec-pop-autolock",
                label: SharedString::from("断开后自动锁屏"),
                subtitle: Some(SharedString::from(if view.lock_on_disconnect {
                    "结束远控后自动锁定远端桌面"
                } else {
                    "未开启"
                })),
                checked: view.lock_on_disconnect,
                disabled: false,
                border_bottom: false,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_lock_on_disconnect(*checked, cx);
            }),
            None,
        ))
        .child(
            div()
                .flex_shrink_0()
                .mt(px(2.0))
                .pt(px(8.0))
                .px(px(6.0))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(px(5.0))
                .text_size(px(11.0))
                .text_color(theme.subtle)
                .child(Icon::new(IconName::Lock).size(px(11.0)))
                .child("TLS 1.3 端到端加密通道保护中"),
        );

    div()
        .id("session-security-popover")
        .occlude()
        .pt(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(panel)
        .into_any_element()
}
