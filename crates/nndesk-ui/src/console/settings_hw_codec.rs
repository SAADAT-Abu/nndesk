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
        HardwareCodecBusyKind::Enabling => ("启用中…", "正在启用硬件编解码加速并同步后台服务…"),
        HardwareCodecBusyKind::Disabling => ("关闭中…", "正在关闭硬件编解码加速并同步后台服务…"),
        HardwareCodecBusyKind::Reprobing => ("检测中…", "正在检测本机与后台服务的硬件编解码能力…"),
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
        status_label: "平台暂不支持",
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
                "策略禁用"
            } else {
                "外部禁用"
            },
            tone: HardwareCodecTone::Muted,
            switch_checked: false,
            switch_disabled: true,
            show_reprobe_button: false,
        };
    }
    if status.service_delegated && status.service_legacy_no_codec_dto {
        let subtitle = if status.hw_decoder {
            "本机硬件解码可用；当前服务版本无法报告硬件编码能力"
        } else {
            "当前服务版本无法报告硬件编码能力"
        };
        return HardwareCodecRowPresentation {
            subtitle: subtitle.to_owned(),
            status_label: "状态未知",
            tone: HardwareCodecTone::Muted,
            switch_checked: user_enabled,
            switch_disabled: false,
            show_reprobe_button: false,
        };
    }
    if status.service_delegated && !status.service_connected {
        let subtitle = if status.hw_decoder {
            "正在同步后台系统服务硬件能力，本机解码已就绪"
        } else {
            "正在连接后台系统服务…"
        };
        return HardwareCodecRowPresentation {
            subtitle: subtitle.to_owned(),
            status_label: "服务连接中",
            tone: HardwareCodecTone::Muted,
            switch_checked: user_enabled,
            switch_disabled: false,
            show_reprobe_button: false,
        };
    }
    match status.mode {
        HardwareCodecMode::DisabledByEnvOrCli | HardwareCodecMode::DisabledByPolicy => {
            unreachable!("外部禁用已在前置分支处理")
        }
        HardwareCodecMode::PlatformUnsupported => {
            platform_unsupported_presentation(status, user_enabled)
        }
        HardwareCodecMode::DisabledByUser => HardwareCodecRowPresentation {
            subtitle: "已手动关闭硬件加速，当前使用 OpenH264 软件编解码".to_owned(),
            status_label: "软件模式",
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
                .map(|c| format!("（{c}）"))
                .unwrap_or_default();
            let subtitle = match (status.service_delegated, status.source, status.hw_decoder) {
                (true, HardwareCodecSource::HostService, true) => format!(
                    "后台系统服务检测到显卡驱动异常{code_clause}，已切换软件编码，本机硬件解码可用（软编 / 硬解）"
                ),
                (true, HardwareCodecSource::HostService, false) => {
                    format!("后台系统服务检测到显卡驱动异常{code_clause}，已切换软件编码")
                }
                (true, HardwareCodecSource::Both, true) => format!(
                    "本机与后台系统服务均检测到显卡驱动异常{code_clause}，已切换软件编码，本机硬件解码可用（软编 / 硬解）"
                ),
                (true, HardwareCodecSource::Both, false) => {
                    format!("本机与后台系统服务均检测到显卡驱动异常{code_clause}，已切换软件编解码")
                }
                // P2-01：本机驱动故障 + 服务侧临时探测不可用时，source=Local（故障证据仅来自本机），
                // hw_encoder=false 诚实反映后台编码暂不可用。文案必须区分「本机驱动崩溃」与
                // 「后台检测未完成」，绝不把服务侧 ProbeUnavailable 升级误报为驱动崩溃。
                (true, HardwareCodecSource::Local, _) if !status.hw_encoder => format!(
                    "本机检测到显卡驱动异常{code_clause}，本机解码已保护降级；后台编码暂不可用，可重新检测"
                ),
                _ if status.hw_encoder => format!(
                    "本机检测到显卡驱动异常{code_clause}，本机解码已回退软件；后台硬件编码可用（硬编 / 软解）"
                ),
                _ => format!("检测到显卡驱动异常{code_clause}，已切换软件编解码保护"),
            };
            HardwareCodecRowPresentation {
                subtitle,
                status_label: "已保护降级",
                tone: HardwareCodecTone::Warning,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: user_enabled,
            }
        }
        HardwareCodecMode::NoHardwareDetected => HardwareCodecRowPresentation {
            subtitle: "未检测到可用 GPU 硬件编解码器，当前使用软件编解码".to_owned(),
            status_label: "软件兜底",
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
                    "后台系统服务检测未完成，暂用软件编码；本机硬件解码可用（软编 / 硬解），可重新检测"
                        .to_owned()
                } else {
                    "后台系统服务检测未完成，暂用软件编码；可重新检测".to_owned()
                }
            } else if status.hw_encoder {
                "本机硬件编解码检测未完成，暂用软件解码；后台硬件编码可用（硬编 / 软解），可重新检测"
                    .to_owned()
            } else {
                "本机硬件编解码检测未完成，暂用软件编解码；可重新检测".to_owned()
            };
            HardwareCodecRowPresentation {
                subtitle,
                status_label: "检测未完成",
                tone: HardwareCodecTone::Warning,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: user_enabled,
            }
        }
        HardwareCodecMode::Active => match (status.hw_encoder, status.hw_decoder) {
            (true, true) => HardwareCodecRowPresentation {
                subtitle: "使用 GPU 硬件加速降低延迟与 CPU 占用（硬编 / 硬解）".to_owned(),
                status_label: "已就绪",
                tone: HardwareCodecTone::Success,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: false,
            },
            (true, false) => HardwareCodecRowPresentation {
                subtitle: "硬件编码可用，主控解码暂用软件回退（硬编 / 软解）".to_owned(),
                status_label: "部分加速",
                tone: HardwareCodecTone::Success,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: false,
            },
            (false, true) => HardwareCodecRowPresentation {
                subtitle: if status.service_delegated {
                    "后台服务暂用软件编码，本机硬件解码可用（软编 / 硬解）".to_owned()
                } else {
                    "仅本机硬件解码可用（软编 / 硬解）".to_owned()
                },
                status_label: "部分加速",
                tone: HardwareCodecTone::Success,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: user_enabled,
            },
            (false, false) => HardwareCodecRowPresentation {
                subtitle: "未检测到可用 GPU 硬件编解码器，当前使用软件编解码".to_owned(),
                status_label: "软件兜底",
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
        .map(|c| format!("（{c}）"))
        .unwrap_or_default();
    let message = match (status.service_delegated, status.source, status.hw_decoder) {
        (true, HardwareCodecSource::HostService, true) => format!(
            "后台系统服务检测到显卡驱动异常{code_clause}，已自动切换软件编码保障稳定运行（本机硬件解码仍可用），可在「设置 → 常规」查看或重新检测"
        ),
        (true, HardwareCodecSource::HostService, false) => format!(
            "后台系统服务检测到显卡驱动异常{code_clause}，已自动切换软件编码保障稳定运行，可在「设置 → 常规」查看或重新检测"
        ),
        (true, HardwareCodecSource::Both, true) => format!(
            "本机与后台系统服务均检测到显卡驱动异常{code_clause}，已自动切换软件编码保障稳定运行（本机硬件解码仍可用），可在「设置 → 常规」查看或重新检测"
        ),
        (true, HardwareCodecSource::Both, false) => format!(
            "本机与后台系统服务均检测到显卡驱动异常{code_clause}，已自动切换软件编解码保障稳定运行，可在「设置 → 常规」查看或重新检测"
        ),
        (true, HardwareCodecSource::Local, _) if !status.hw_encoder => format!(
            "本机检测到显卡驱动异常{code_clause}，本机解码已自动切换软件保障稳定启动（后台编码暂不可用），可在「设置 → 常规」查看或重新检测"
        ),
        _ if status.hw_encoder => format!(
            "本机检测到显卡驱动异常{code_clause}，本机解码已自动回退软件保障稳定启动（后台硬件编码仍可用），可在「设置 → 常规」查看或重新检测"
        ),
        _ => format!(
            "检测到显卡驱动异常{code_clause}，已自动切换软件编解码保障稳定启动，可在「设置 → 常规」查看或重新检测"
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
                .label("重新检测")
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
        "硬件编解码加速",
        &presentation.subtitle,
        show_divider,
        theme,
        controls.into_any_element(),
    )
}
