//! 控制中心「安全」分页：隐私防窥模式三段直选（关闭 / 隐私黑屏 / 关闭物理屏）、
//! 锁定远端键鼠、静音远端扬声器、断开后自动锁屏/恢复音量及快捷安全指令 `Ctrl+Alt+Del`。
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Context, SharedString, assets::IconName, div, prelude::*, px};
use nndesk_domain::{AccessMode, DeviceOs, PrivacyScreenMode};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::{BannerTone, SessionFeature},
        control_center_kit::{
            AppleSwitchRowSpec, apple_action_button, apple_group_card, apple_section_header,
            apple_segment_item, apple_segmented_trough, apple_switch_row,
        },
        input_bridge::{LocalShortcutAction, format_local_shortcut},
    },
    theme::ThemeTokens,
};

/// 远端扬声器静音与「断开后恢复远端声音设置」开关的统一门控结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostAudioSwitchGate {
    pub mute_enabled: bool,
    pub restore_enabled: bool,
    /// 不可用时的清晰中文原因（仅观看/未串流/远端不支持）。
    pub disabled_reason: Option<String>,
    /// 仅断连恢复开关的附加门禁原因（例如能力矩阵尚未确认）。
    pub restore_disabled_reason: Option<String>,
}

/// 统一计算宿主音频相关开关可用性：
/// - 静音开关仅在「已串流 + 完整控制模式 + 远端支持静音 + 无在途静音请求」时可操作；
/// - 断连恢复开关同样要求已串流、完整控制、远端支持静音且无在途恢复请求，避免仅观看/不支持时仍显示可点开关。
pub fn evaluate_host_audio_switch_gates(
    streaming: bool,
    full_control: bool,
    supports_host_mute: bool,
    mute_pending: bool,
    restore_pending: bool,
) -> HostAudioSwitchGate {
    let disabled_reason = if !streaming {
        Some("会话尚未进入串流阶段，暂不可调整远端音频".to_owned())
    } else if !full_control {
        Some("当前为仅观看模式，无法控制远端扬声器与断连音频恢复".to_owned())
    } else if !supports_host_mute {
        Some("远端暂不支持远程静音外放，无法启用扬声器静音与断连恢复".to_owned())
    } else {
        None
    };
    HostAudioSwitchGate {
        mute_enabled: streaming && full_control && supports_host_mute && !mute_pending,
        restore_enabled: streaming && full_control && supports_host_mute && !restore_pending,
        disabled_reason,
        restore_disabled_reason: None,
    }
}

/// 在通用门禁之上，要求断连恢复必须取得明确的远端能力矩阵；旧版未知能力不影响静音开关兼容行为。
pub fn evaluate_host_audio_switch_gates_with_confirmation(
    streaming: bool,
    full_control: bool,
    supports_host_mute: bool,
    mute_pending: bool,
    restore_pending: bool,
    capability_confirmed: bool,
) -> HostAudioSwitchGate {
    let mut gate = evaluate_host_audio_switch_gates(
        streaming,
        full_control,
        supports_host_mute,
        mute_pending,
        restore_pending,
    );
    if !capability_confirmed {
        gate.restore_enabled = false;
        if gate.disabled_reason.is_none() {
            gate.restore_disabled_reason =
                Some("尚未确认远端扬声器静音能力，暂不可恢复断连音频设置".to_owned());
        }
    }
    gate
}

/// 恢复开关与动作共用的唯一门禁；当前已勾选状态绝不能绕过不可用原因。
pub fn restore_host_audio_switch_disabled(
    gate: &HostAudioSwitchGate,
    _restore_host_audio: bool,
) -> bool {
    !gate.restore_enabled
}

/// 生成隐私防窥模式卡片底部的可读状态与行为说明（纯函数，便于外置回归测试校验双平台真熄屏与回退口径）。
///
/// 设计原因：
/// - `MonitorPowerOff` 在 Windows 已升级为「虚拟屏接管 + CCD 断开物理屏真熄屏（无驱动平滑回退纯黑幕布）」，
///   在 macOS 已升级为「两阶段零泄密防捕获黑幕 + 全黑 Gamma 真熄屏」；
/// - 统一以宿主机真实下发的 `HostPlatformCapabilities`（防窥与虚拟屏能力）与 `remote_os` 给出诚实、清晰、
///   含物理紧急退出快捷键（`Ctrl+Alt+P` / `⌃⌥P`）的人性化说明。
pub fn format_privacy_mode_hint(
    mode: PrivacyScreenMode,
    remote_os: Option<DeviceOs>,
    supports_virtual_display: bool,
    privacy_supported: bool,
    privacy_pending: bool,
    disabled_reason: Option<&str>,
) -> String {
    if !privacy_supported {
        return disabled_reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("远端暂不支持防窥模式")
            .to_owned();
    }
    if privacy_pending {
        return "正在等待被控端确认防窥模式切换…".to_owned();
    }
    match (mode, remote_os) {
        (PrivacyScreenMode::Off, Some(DeviceOs::Windows)) if supports_virtual_display => {
            "「关闭物理屏」由虚拟屏接管真熄屏，断连自动恢复；本机按 Ctrl+Alt+P 可紧急退出"
                .to_owned()
        }
        (PrivacyScreenMode::Off, Some(DeviceOs::Windows)) => {
            "「关闭物理屏」在未装虚拟屏驱动时将平滑回退为纯黑幕布；本机按 Ctrl+Alt+P 可紧急退出"
                .to_owned()
        }
        (PrivacyScreenMode::Off, Some(DeviceOs::MacOs)) => {
            "「关闭物理屏」启用零泄密黑幕与全黑 Gamma 真熄屏；本机按 ⌃⌥P 可紧急退出".to_owned()
        }
        (PrivacyScreenMode::Off, _) => {
            "开启后可遮挡远端屏幕防旁窥；「关闭物理屏」优先真熄屏，不支持时平滑回退黑幕布"
                .to_owned()
        }
        (PrivacyScreenMode::BlackoutCurtain, Some(DeviceOs::MacOs)) => {
            "已开启防捕获隐私黑屏，仅你可见桌面；本机按 ⌃⌥P 可紧急退出防窥".to_owned()
        }
        (PrivacyScreenMode::BlackoutCurtain, _) => {
            "已开启防捕获隐私黑屏，仅你可见桌面；本机按 Ctrl+Alt+P 可紧急退出并锁屏".to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::Windows))
            if supports_virtual_display =>
        {
            "已由虚拟屏接管并真断开物理屏输出，断连自动点亮；本机按 Ctrl+Alt+P 可紧急退出"
                .to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::Windows)) => {
            "未装虚拟屏驱动，已平滑回退纯黑防窥幕布（安装驱动后可真断物理屏输出）".to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, Some(DeviceOs::MacOs)) => {
            "已启用全黑 Gamma 真熄屏与防捕获黑幕，断连自动恢复；本机按 ⌃⌥P 可紧急退出".to_owned()
        }
        (PrivacyScreenMode::MonitorPowerOff, _) => {
            "已开启物理屏真熄屏（无驱动时平滑回退黑幕布），断连后自动恢复".to_owned()
        }
    }
}

/// 在防窥模式处于待对账或恢复未完成态时生成控制中心优先恢复提示，引导用户点击「关闭」完成恢复。
pub fn format_privacy_recovery_hint(
    privacy_supported: bool,
    privacy_pending: bool,
    reconcile_required: bool,
    recovery_pending: bool,
) -> Option<&'static str> {
    if !privacy_supported || privacy_pending {
        return None;
    }
    if recovery_pending {
        Some("远端防窥资源恢复未完成，请点击「关闭」重新执行恢复")
    } else if reconcile_required {
        Some("上一防窥请求确认超时，实际状态待确认，请点击「关闭」尝试恢复")
    } else {
        None
    }
}

/// 生成控制中心「锁定远端键鼠」开关行副标题，如实反映等待确认、恢复未完成与待对账态。
pub fn format_control_center_input_lock_subtitle(
    pending: bool,
    reconcile_required: bool,
    recovery_pending: bool,
) -> &'static str {
    if pending {
        "正在等待被控端确认…"
    } else if recovery_pending {
        "恢复未完成，点击重新解锁"
    } else if reconcile_required {
        "状态待确认，点击尝试解锁恢复"
    } else {
        "屏蔽远端本地物理键鼠输入"
    }
}

/// 渲染控制中心「安全」分页：高频隐私三态一步直选，彻底消除飞出子菜单。
pub(crate) fn render_security_tab(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let privacy_cap = view.feature_capability(SessionFeature::PrivacyScreen);
    let vd_cap = view.feature_capability(SessionFeature::VirtualDisplay);
    let mute_cap = view.feature_capability(SessionFeature::HostMute);
    let lock_cap = view.feature_capability(SessionFeature::LockRemoteInput);
    let cad_cap = view.feature_capability(SessionFeature::CtrlAltDel);

    let control_ack = view.control_ack_snapshot();
    let privacy_pending = control_ack.pending_privacy_screen.is_some();
    let privacy_reconcile = control_ack.privacy_reconcile_required();
    let privacy_recovery_pending = control_ack.privacy_recovery_pending;
    let mute_pending = control_ack.pending_host_mute.is_some();
    // 恢复策略与静音共用同一控制通道且没有独立回执；静音请求在途时保守锁定恢复开关，避免竞态。
    let restore_pending = mute_pending;
    let lock_pending = control_ack.pending_remote_input_lock.is_some();
    let lock_reconcile = control_ack.input_lock_reconcile_required();
    let lock_recovery_pending = control_ack.input_lock_recovery_pending;
    let privacy_mode = control_ack.privacy_mode;
    let host_audio_gate = evaluate_host_audio_switch_gates_with_confirmation(
        view.is_streaming(),
        view.effective_access_mode() == AccessMode::FullControl,
        mute_cap.enabled,
        mute_pending,
        restore_pending,
        view.snapshot.remote_capabilities.is_some(),
    );

    let privacy_disabled = !privacy_cap.enabled || privacy_pending;
    let privacy_reason = if privacy_pending {
        "正在等待被控端确认防窥切换…".to_owned()
    } else {
        privacy_cap
            .disabled_reason
            .clone()
            .unwrap_or_else(|| "远端暂不支持防窥模式".to_owned())
    };
    let privacy_status = if !privacy_cap.enabled {
        privacy_cap.badge_or_default()
    } else if privacy_pending {
        "确认中…"
    } else if privacy_recovery_pending {
        "恢复未完成"
    } else if privacy_reconcile {
        "状态待确认"
    } else {
        match privacy_mode {
            PrivacyScreenMode::Off => "未开启",
            PrivacyScreenMode::BlackoutCurtain => "隐私黑屏",
            PrivacyScreenMode::MonitorPowerOff => "物理屏已关",
        }
    };

    let mut privacy_trough = apple_segmented_trough(theme);
    for (id, label, mode) in [
        ("cc-sec-priv-off", "关闭", PrivacyScreenMode::Off),
        (
            "cc-sec-priv-curtain",
            "隐私黑屏",
            PrivacyScreenMode::BlackoutCurtain,
        ),
        (
            "cc-sec-priv-poweroff",
            "关闭物理屏",
            PrivacyScreenMode::MonitorPowerOff,
        ),
    ] {
        // 待对账或恢复未完成时仅保留「关闭」可点用于安全恢复，其余开启/切屏分段置灰并提示先恢复。
        let recovery_blocked =
            (privacy_reconcile || privacy_recovery_pending) && mode != PrivacyScreenMode::Off;
        let item_disabled = privacy_disabled || recovery_blocked;
        let reason = if recovery_blocked && !privacy_disabled {
            if privacy_recovery_pending {
                "被控端防窥资源恢复未完成，请先点击「关闭」恢复".to_owned()
            } else {
                "上一防窥请求状态待确认，请先点击「关闭」恢复".to_owned()
            }
        } else {
            privacy_reason.clone()
        };
        privacy_trough = privacy_trough.child(apple_segment_item(
            id,
            label,
            privacy_mode == mode,
            item_disabled,
            theme,
            cx.listener(move |view, _, _, cx| {
                if item_disabled {
                    view.show_banner_with_tone(BannerTone::Info, reason.clone(), cx);
                } else {
                    view.set_privacy_mode(mode, cx);
                }
            }),
        ));
    }

    let privacy_hint = format_privacy_recovery_hint(
        privacy_cap.enabled,
        privacy_pending,
        privacy_reconcile,
        privacy_recovery_pending,
    )
    .map(str::to_owned)
    .unwrap_or_else(|| {
        format_privacy_mode_hint(
            privacy_mode,
            view.snapshot.remote_os,
            vd_cap.enabled,
            privacy_cap.enabled,
            privacy_pending,
            privacy_cap.disabled_reason.as_deref(),
        )
    });

    let privacy_card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            "隐私防窥模式",
            Some(SharedString::from(privacy_status)),
        ))
        .child(privacy_trough)
        .child(
            div()
                .px(px(2.0))
                .text_size(px(11.0))
                .line_height(px(15.0))
                .text_color(theme.muted)
                .child(privacy_hint),
        );

    let lock_reason = if lock_pending {
        "正在等待被控端确认键鼠锁定状态…".to_owned()
    } else {
        lock_cap
            .disabled_reason
            .clone()
            .unwrap_or_else(|| "远端不支持锁定本地键鼠".to_owned())
    };
    let mute_reason = if mute_pending {
        "正在等待被控端确认静音切换…".to_owned()
    } else {
        host_audio_gate
            .disabled_reason
            .clone()
            .or_else(|| mute_cap.disabled_reason.clone())
            .unwrap_or_else(|| "远端不支持静音外放".to_owned())
    };
    let mute_disabled_badge =
        if !view.is_streaming() || view.effective_access_mode() != AccessMode::FullControl {
            Some("不可用")
        } else if !mute_cap.enabled {
            Some(mute_cap.badge_or_default())
        } else {
            None
        };
    let restore_disabled =
        restore_host_audio_switch_disabled(&host_audio_gate, control_ack.restore_host_audio);
    let restore_reason = host_audio_gate
        .restore_disabled_reason
        .clone()
        .or_else(|| host_audio_gate.disabled_reason.clone())
        .unwrap_or_else(|| "当前不可设置断开后恢复远端声音".to_owned());
    let restore_disabled_badge = if !view.is_streaming() {
        Some("未串流")
    } else if view.effective_access_mode() != AccessMode::FullControl {
        Some("仅观看")
    } else if !mute_cap.enabled {
        Some("不支持")
    } else if host_audio_gate.restore_disabled_reason.is_some() {
        Some("待确认")
    } else {
        None
    };
    let restore_subtitle = if restore_disabled {
        restore_reason.clone()
    } else {
        "结束远控时自动还原远端扬声器设置".to_owned()
    };

    let switches_card = apple_group_card(theme)
        .child(apple_section_header(theme, "会话防护开关", None))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-sec-lock-input",
                label: SharedString::from("锁定远端键鼠"),
                subtitle: Some(SharedString::from(
                    format_control_center_input_lock_subtitle(
                        lock_pending,
                        lock_reconcile,
                        lock_recovery_pending,
                    ),
                )),
                checked: control_ack.remote_input_locked,
                disabled: !lock_cap.enabled || lock_pending,
                disabled_badge: (!lock_cap.enabled).then(|| lock_cap.badge_or_default()),
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_lock_remote_input(cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, lock_reason.clone(), cx);
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-sec-host-mute",
                label: SharedString::from("静音远端扬声器"),
                subtitle: Some(SharedString::from(if mute_pending {
                    "正在等待被控端确认…"
                } else {
                    "静默远端本机外放，不影响主控端收听声音"
                })),
                checked: control_ack.host_muted,
                disabled: !host_audio_gate.mute_enabled,
                disabled_badge: mute_disabled_badge,
            },
            theme,
            cx.listener(|view, _, _, cx| {
                view.toggle_host_muted(cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, mute_reason.clone(), cx);
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-sec-autolock",
                label: SharedString::from("断开后自动锁屏"),
                subtitle: Some(SharedString::from("结束远控时自动锁定远端系统桌面")),
                checked: view.lock_on_disconnect,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_lock_on_disconnect(*checked, cx);
            }),
            None,
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-sec-restore-audio",
                label: SharedString::from("断开后恢复远端音量"),
                subtitle: Some(SharedString::from(restore_subtitle)),
                checked: control_ack.restore_host_audio,
                disabled: restore_disabled,
                disabled_badge: restore_disabled_badge,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.set_restore_host_audio(*checked, cx);
            }),
            Some(Box::new(cx.listener(move |view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, restore_reason.clone(), cx);
            }))),
        ));

    let cad_sc = format_local_shortcut(LocalShortcutAction::SendCtrlAltDel);
    let cad_reason = cad_cap
        .disabled_reason
        .clone()
        .unwrap_or_else(|| "远端不支持 Ctrl+Alt+Del 安全组合键".to_owned());
    let cad_card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            "快捷安全指令",
            Some(SharedString::from(cad_sc)),
        ))
        .child(apple_action_button(
            "cc-sec-cad",
            Some(IconName::Shield),
            "发送 Ctrl+Alt+Del",
            false,
            !cad_cap.enabled,
            theme,
            cx.listener(move |view, _, window, cx| {
                if cad_cap.enabled {
                    view.send_ctrl_alt_del(Some(window), cx);
                } else {
                    view.show_banner_with_tone(BannerTone::Info, cad_reason.clone(), cx);
                }
            }),
        ));

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(privacy_card)
        .child(switches_card)
        .child(cad_card)
        .into_any_element()
}
