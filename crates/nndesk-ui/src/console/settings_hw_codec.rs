//! 「设置 → 常规」硬件编解码加速状态呈现模型与紧凑设置行渲染模块。
//!
//! 设计原因与约束：
//! - 将状态文案、语义色调、开关禁用态、忙碌操作分类与「重新检测」显示条件抽离为纯函数
//!   `describe_hardware_codec_setting`，便于 `nndesk-ui/tests/` 零窗口断言全部角色分叉；
//! - 区分「后台系统服务未连接」与「旧版服务在线但缺失 DTO（状态未知）」，保留本机外部禁用与
//!   角色不对等外部禁用下的健康侧能力，绝不把软件编码包装成完整硬件加速就绪；
//! - 视觉层级与同卡片「后台系统服务」行严格对齐：仅使用 `ThemeTokens` 语义色（无硬编码色值）、
//!   克制状态圆点、`ghost().small()` 恢复按钮与原生 `Switch`，在浅/深主题下保持清晰可读。
//!
//! @author kongweiguang

#[path = "settings_hw_codec_outcome.rs"]
mod outcome;

pub use outcome::describe_hardware_codec_outcome_notice;
use outcome::{external_disable_subtitle, platform_unsupported_subtitle};

use gpui_kit::{
    AnyElement, Context, Hsla,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        switch::Switch,
    },
    div,
    prelude::*,
};

use crate::{
    bridge::{
        HardwareCodecMode, HardwareCodecSource, HardwareCodecStatusSnapshot,
        HostServiceStatusSnapshot,
    },
    console::{
        MainConsoleView, SettingsSyncOperation,
        settings_tabs::{
            SettingStatusTone, setting_row, setting_status_colors, setting_status_indicator,
        },
    },
    theme::ThemeTokens,
};

/// 硬件编解码正在执行的操作分类，用于精确呈现关闭/启用/重测忙碌文案并避免重复「检测中…」。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HardwareCodecBusyKind {
    Enabling,
    Disabling,
    Reprobing,
}

/// 硬件编解码状态指示点的语义色调分类（与 `ThemeTokens` 严格映射）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HardwareCodecTone {
    Success,
    Warning,
    Muted,
}

/// 「设置 → 常规」硬件编解码加速行的纯视图展示模型。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HardwareCodecRowPresentation {
    pub subtitle: String,
    pub status_label: &'static str,
    pub tone: HardwareCodecTone,
    pub switch_checked: bool,
    pub switch_disabled: bool,
    pub show_reprobe_button: bool,
}

/// 主控制台硬件编解码故障轻提示去重键：同一故障事件只提示一次，避免 1s 轮询反复弹出。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HardwareCodecFaultNoticeKey {
    pub mode: HardwareCodecMode,
    pub source: HardwareCodecSource,
    pub fault_recorded_at_unix: Option<u64>,
    pub fault_code_hex: Option<String>,
}

/// 构造当前故障状态的轻提示去重键。
pub fn hardware_codec_fault_notice_key(
    status: &HardwareCodecStatusSnapshot,
) -> HardwareCodecFaultNoticeKey {
    HardwareCodecFaultNoticeKey {
        mode: status.mode,
        source: status.source,
        fault_recorded_at_unix: status.fault_recorded_at_unix,
        fault_code_hex: status.fault_code_hex.clone(),
    }
}

/// 纯函数：仅在出现新的首次驱动故障事件（与上次已提示键不同）时返回待提示文案与键。
pub fn take_new_hardware_codec_fault_notice(
    status: &HardwareCodecStatusSnapshot,
    last_key: Option<&HardwareCodecFaultNoticeKey>,
) -> Option<(HardwareCodecFaultNoticeKey, String)> {
    let text = startup_driver_fault_notice_text(status)?;
    let key = hardware_codec_fault_notice_key(status);
    if last_key == Some(&key) {
        return None;
    }
    Some((key, text))
}

/// 构造忙碌操作文案与状态标签，避免进行中重复展示「检测中…」或错误宣称已就绪。
fn busy_presentation(
    busy: HardwareCodecBusyKind,
    user_enabled: bool,
) -> HardwareCodecRowPresentation {
    let (status_label, subtitle) = match busy {
        HardwareCodecBusyKind::Enabling => (
            "Enabling…",
            "Enabling hardware encoding acceleration and syncing the background service…",
        ),
        HardwareCodecBusyKind::Disabling => (
            "Turning off…",
            "Turning off hardware encoding acceleration and syncing the background service…",
        ),
        HardwareCodecBusyKind::Reprobing => (
            "Detecting…",
            "Detecting hardware encoding capabilities of this computer and the background service…",
        ),
    };
    HardwareCodecRowPresentation {
        subtitle: subtitle.to_owned(),
        status_label,
        tone: HardwareCodecTone::Muted,
        switch_checked: user_enabled,
        switch_disabled: true,
        show_reprobe_button: false,
    }
}

/// 平台不支持时的只读展示模型；保留用户持久化意愿，但不提供会触发无效探测的开关或重测入口。
fn platform_unsupported_presentation(
    status: &HardwareCodecStatusSnapshot,
    user_enabled: bool,
) -> HardwareCodecRowPresentation {
    HardwareCodecRowPresentation {
        subtitle: platform_unsupported_subtitle(status).to_owned(),
        status_label: "Not supported on this platform yet",
        tone: HardwareCodecTone::Muted,
        switch_checked: user_enabled,
        switch_disabled: true,
        show_reprobe_button: false,
    }
}

/// 判断开关动作是否允许进入异步流程；外部策略与平台不支持均不得产生忙碌态。
pub fn can_toggle_hardware_codec(status: &HardwareCodecStatusSnapshot) -> bool {
    !matches!(
        status.mode,
        HardwareCodecMode::PlatformUnsupported
            | HardwareCodecMode::DisabledByEnvOrCli
            | HardwareCodecMode::DisabledByPolicy
    )
}

/// 判断重测动作是否允许进入异步流程；用户关闭及外部/平台禁用时没有可执行的硬件探测。
pub fn can_reprobe_hardware_codecs(status: &HardwareCodecStatusSnapshot) -> bool {
    !matches!(
        status.mode,
        HardwareCodecMode::PlatformUnsupported
            | HardwareCodecMode::DisabledByEnvOrCli
            | HardwareCodecMode::DisabledByPolicy
            | HardwareCodecMode::DisabledByUser
    )
}

/// 纯函数：根据当前硬件编解码快照、用户开关偏好与忙碌操作推导清晰、克制、无闪烁的设置行文案与控件态。
pub fn describe_hardware_codec_setting(
    status: &HardwareCodecStatusSnapshot,
    user_enabled: bool,
    busy: Option<HardwareCodecBusyKind>,
) -> HardwareCodecRowPresentation {
    // 即使调用方误传了忙碌标记，平台终态也不得被「启用中/检测中」覆盖。
    if status.mode == HardwareCodecMode::PlatformUnsupported {
        return platform_unsupported_presentation(status, user_enabled);
    }
    if let Some(kind) = busy {
        return busy_presentation(kind, user_enabled);
    }
    if matches!(
        status.mode,
        HardwareCodecMode::DisabledByEnvOrCli | HardwareCodecMode::DisabledByPolicy
    ) {
        return HardwareCodecRowPresentation {
            subtitle: external_disable_subtitle(status).to_owned(),
            status_label: if status.mode == HardwareCodecMode::DisabledByPolicy {
                "Disabled by policy"
            } else {
                "Disabled externally"
            },
            tone: HardwareCodecTone::Muted,
            switch_checked: false,
            switch_disabled: true,
            show_reprobe_button: false,
        };
    }
    if status.service_delegated && status.service_legacy_no_codec_dto {
        let subtitle = if status.hw_decoder {
            "Local hardware decoding available; the current service version cannot report hardware encoding capability"
        } else {
            "The current service version cannot report hardware encoding capability"
        };
        return HardwareCodecRowPresentation {
            subtitle: subtitle.to_owned(),
            status_label: "Status unknown",
            tone: HardwareCodecTone::Muted,
            switch_checked: user_enabled,
            switch_disabled: false,
            show_reprobe_button: false,
        };
    }
    if status.service_delegated && !status.service_connected {
        let subtitle = if status.hw_decoder {
            "Syncing the background system service hardware capabilities; local decoding is ready"
        } else {
            "Connecting to the background system service…"
        };
        return HardwareCodecRowPresentation {
            subtitle: subtitle.to_owned(),
            status_label: "Connecting to service",
            tone: HardwareCodecTone::Muted,
            switch_checked: user_enabled,
            switch_disabled: false,
            show_reprobe_button: false,
        };
    }
    match status.mode {
        HardwareCodecMode::DisabledByEnvOrCli | HardwareCodecMode::DisabledByPolicy => {
            unreachable!("External disabling is handled in the earlier branch")
        }
        HardwareCodecMode::PlatformUnsupported => {
            platform_unsupported_presentation(status, user_enabled)
        }
        HardwareCodecMode::DisabledByUser => HardwareCodecRowPresentation {
            subtitle: "Hardware acceleration turned off manually; OpenH264 software encoding is in use".to_owned(),
            status_label: "Software mode",
            tone: HardwareCodecTone::Muted,
            switch_checked: false,
            switch_disabled: false,
            show_reprobe_button: false,
        },
        HardwareCodecMode::DriverFaultFallback => {
            let code_clause = status
                .fault_code_hex
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(|c| format!(" ({c})"))
                .unwrap_or_default();
            let subtitle = match (status.service_delegated, status.source, status.hw_decoder) {
                (true, HardwareCodecSource::HostService, true) => format!(
                    "The background system service detected a graphics driver fault{code_clause}; switched to software encoding, local hardware decoding is available (software encode / hardware decode)"
                ),
                (true, HardwareCodecSource::HostService, false) => {
                    format!("The background system service detected a graphics driver fault{code_clause}; switched to software encoding")
                }
                (true, HardwareCodecSource::Both, true) => format!(
                    "Both this computer and the background system service detected a graphics driver fault{code_clause}; switched to software encoding, local hardware decoding is available (software encode / hardware decode)"
                ),
                (true, HardwareCodecSource::Both, false) => {
                    format!("Both this computer and the background system service detected a graphics driver fault{code_clause}; switched to software encoding and decoding")
                }
                // P2-01：本机驱动故障 + 服务侧临时探测不可用时，source=Local（故障证据仅来自本机），
                // hw_encoder=false 诚实反映后台编码暂不可用。文案必须区分「本机驱动崩溃」与
                // 「后台检测未完成」，绝不把服务侧 ProbeUnavailable 升级误报为驱动崩溃。
                (true, HardwareCodecSource::Local, _) if !status.hw_encoder => format!(
                    "This computer detected a graphics driver fault{code_clause}; local decoding was downgraded for protection; background encoding is unavailable for now, you can detect again"
                ),
                _ if status.hw_encoder => format!(
                    "This computer detected a graphics driver fault{code_clause}; local decoding fell back to software; background hardware encoding is available (hardware encode / software decode)"
                ),
                _ => format!("Graphics driver fault detected{code_clause}; switched to software encoding and decoding for protection"),
            };
            HardwareCodecRowPresentation {
                subtitle,
                status_label: "Downgraded for protection",
                tone: HardwareCodecTone::Warning,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: user_enabled,
            }
        }
        HardwareCodecMode::NoHardwareDetected => HardwareCodecRowPresentation {
            subtitle: "No usable GPU hardware codec detected; software encoding is in use".to_owned(),
            status_label: "Software fallback",
            tone: HardwareCodecTone::Muted,
            switch_checked: user_enabled,
            switch_disabled: false,
            show_reprobe_button: user_enabled,
        },
        HardwareCodecMode::ProbeUnavailable => {
            let service_side = status.service_delegated
                && matches!(
                    status.source,
                    HardwareCodecSource::HostService | HardwareCodecSource::Both
                );
            let subtitle = if service_side {
                if status.hw_decoder {
                    "Background system service detection has not finished; software encoding is used for now; local hardware decoding is available (software encode / hardware decode), you can detect again"
                        .to_owned()
                } else {
                    "Background system service detection has not finished; software encoding is used for now; you can detect again".to_owned()
                }
            } else if status.hw_encoder {
                "Local hardware codec detection has not finished; software decoding is used for now; background hardware encoding is available (hardware encode / software decode), you can detect again"
                    .to_owned()
            } else {
                "Local hardware codec detection has not finished; software encoding and decoding are used for now; you can detect again".to_owned()
            };
            HardwareCodecRowPresentation {
                subtitle,
                status_label: "Detection not finished",
                tone: HardwareCodecTone::Warning,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: user_enabled,
            }
        }
        HardwareCodecMode::Active => match (status.hw_encoder, status.hw_decoder) {
            (true, true) => HardwareCodecRowPresentation {
                subtitle: "Uses GPU hardware acceleration to lower latency and CPU usage (hardware encode / hardware decode)".to_owned(),
                status_label: "Ready",
                tone: HardwareCodecTone::Success,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: false,
            },
            (true, false) => HardwareCodecRowPresentation {
                subtitle: "Hardware encoding available; controller decoding falls back to software for now (hardware encode / software decode)".to_owned(),
                status_label: "Partial acceleration",
                tone: HardwareCodecTone::Success,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: false,
            },
            (false, true) => HardwareCodecRowPresentation {
                subtitle: if status.service_delegated {
                    "The background service uses software encoding for now; local hardware decoding is available (software encode / hardware decode)".to_owned()
                } else {
                    "Only local hardware decoding is available (software encode / hardware decode)".to_owned()
                },
                status_label: "Partial acceleration",
                tone: HardwareCodecTone::Success,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: user_enabled,
            },
            (false, false) => HardwareCodecRowPresentation {
                subtitle: "No usable GPU hardware codec detected; software encoding is in use".to_owned(),
                status_label: "Software fallback",
                tone: HardwareCodecTone::Muted,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: user_enabled,
            },
        },
    }
}

/// 当本次启动/首份快照刚刚捕获显卡驱动异常并自动降级时，生成主控制台单次非阻塞轻提示文案。
///
/// 按 `service_delegated`、`source` 与 `hw_encoder` / `hw_decoder` 真实角色能力分别说明，
/// 与 `describe_hardware_codec_setting` 保持单一口径（避免后台编码故障但本机硬解仍可用时误报「软件编解码」）。
pub fn startup_driver_fault_notice_text(status: &HardwareCodecStatusSnapshot) -> Option<String> {
    if !status.freshly_tripped_fault || status.mode != HardwareCodecMode::DriverFaultFallback {
        return None;
    }
    let code_clause = status
        .fault_code_hex
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| format!(" ({c})"))
        .unwrap_or_default();
    let message = match (status.service_delegated, status.source, status.hw_decoder) {
        (true, HardwareCodecSource::HostService, true) => format!(
            "The background system service detected a graphics driver fault{code_clause} and switched to software encoding automatically for stability (local hardware decoding is still available). You can view or detect again in “Settings → General”"
        ),
        (true, HardwareCodecSource::HostService, false) => format!(
            "The background system service detected a graphics driver fault{code_clause} and switched to software encoding automatically for stability. You can view or detect again in “Settings → General”"
        ),
        (true, HardwareCodecSource::Both, true) => format!(
            "Both this computer and the background system service detected a graphics driver fault{code_clause} and switched to software encoding automatically for stability (local hardware decoding is still available). You can view or detect again in “Settings → General”"
        ),
        (true, HardwareCodecSource::Both, false) => format!(
            "Both this computer and the background system service detected a graphics driver fault{code_clause} and switched to software encoding and decoding automatically for stability. You can view or detect again in “Settings → General”"
        ),
        (true, HardwareCodecSource::Local, _) if !status.hw_encoder => format!(
            "This computer detected a graphics driver fault{code_clause}; local decoding switched to software automatically for a stable start (background encoding is unavailable for now). You can view or detect again in “Settings → General”"
        ),
        _ if status.hw_encoder => format!(
            "This computer detected a graphics driver fault{code_clause}; local decoding fell back to software automatically for a stable start (background hardware encoding is still available). You can view or detect again in “Settings → General”"
        ),
        _ => format!(
            "Graphics driver fault detected{code_clause}; switched to software encoding and decoding automatically for a stable start. You can view or detect again in “Settings → General”"
        ),
    };
    Some(message)
}

/// 判断异步失败回执是否已过期；更新请求已经确认到该 revision 时不得再弹出旧错误。
pub fn config_sync_error_is_stale(host_service: &HostServiceStatusSnapshot, revision: u64) -> bool {
    revision > 0 && host_service.synced_config_revision >= revision
}

/// 判断指定失败操作是否已被完整配置修订确认覆盖。
///
/// 连通性、硬编模式和其他设置操作都不能替代revision门禁；有更新的 desired 正在等待时也不清除旧错误。
pub fn settings_sync_error_recovered(
    host_service: &HostServiceStatusSnapshot,
    failed_config_revision: u64,
) -> bool {
    failed_config_revision > 0
        && host_service.supported
        && host_service.installed
        && host_service.running
        && !host_service.starting
        && host_service.delegated_active
        && host_service.ipc_online
        && host_service.desired_config_revision >= failed_config_revision
        && host_service.synced_config_revision >= failed_config_revision
        && host_service.synced_config_revision >= host_service.desired_config_revision
}

/// 判定指定成功操作是否能清除当前错误；配置错误必须额外通过revision门禁。
pub fn settings_sync_error_cleared_by_operation(
    error_operation: Option<SettingsSyncOperation>,
    success_operation: SettingsSyncOperation,
    host_service: &HostServiceStatusSnapshot,
) -> bool {
    match error_operation {
        Some(SettingsSyncOperation::ConfigRevision(failed_revision))
            if matches!(
                success_operation,
                SettingsSyncOperation::ConfigRevision(_) | SettingsSyncOperation::RetryHostService
            ) =>
        {
            settings_sync_error_recovered(host_service, failed_revision)
        }
        Some(error_operation) => error_operation == success_operation,
        None => false,
    }
}

/// 将硬件编解码状态色调映射为共享设置行指示器语义色调。
const fn to_setting_status_tone(tone: HardwareCodecTone) -> SettingStatusTone {
    match tone {
        HardwareCodecTone::Success => SettingStatusTone::Success,
        HardwareCodecTone::Warning => SettingStatusTone::Warning,
        HardwareCodecTone::Muted => SettingStatusTone::Muted,
    }
}

/// 返回硬件编解码行状态指示圆点与文字前景色，供视图渲染与外置 WCAG AA 对比度测试共享单一真值。
pub const fn hardware_codec_status_colors(
    tone: HardwareCodecTone,
    theme: ThemeTokens,
) -> (Hsla, Hsla) {
    setting_status_colors(to_setting_status_tone(tone), theme)
}

/// 渲染「设置 → 常规」中的「硬件编解码加速」紧凑设置行（状态圆点 + 可选「重新检测」+ 自动保存开关）。
pub(crate) fn render_hardware_codec_row(
    view: &MainConsoleView,
    show_divider: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let busy = view.hardware_codec_busy;
    let presentation = describe_hardware_codec_setting(
        &view.hardware_codec_status,
        view.ui_prefs.hardware_codec_enabled,
        busy,
    );

    let mut controls =
        div()
            .flex()
            .items_center()
            .gap(theme.metrics.gap)
            .child(setting_status_indicator(
                presentation.status_label,
                to_setting_status_tone(presentation.tone),
                theme,
            ));

    if presentation.show_reprobe_button {
        controls = controls.child(
            Button::new("settings-hw-codec-reprobe")
                .ghost()
                .small()
                .disabled(busy.is_some())
                .label("Detect again")
                .on_click(cx.listener(|view, _, _, cx| {
                    view.reprobe_hardware_codecs_async(cx);
                })),
        );
    }

    controls = controls.child(
        Switch::new("settings-hardware-codec")
            .checked(presentation.switch_checked)
            .disabled(presentation.switch_disabled || busy.is_some())
            .on_click(cx.listener(|view, checked: &bool, _, cx| {
                view.toggle_hardware_codec_async(*checked, cx);
            })),
    );

    setting_row(
        "Hardware encoding acceleration",
        &presentation.subtitle,
        show_divider,
        theme,
        controls.into_any_element(),
    )
}
