//! 「设置 → 常规」硬件编解码加速状态呈现模型与紧凑设置行渲染模块。
//!
//! 设计原因与约束：
//! - 将状态文案、语义色调、开关禁用态与「重新检测」显示条件抽离为纯函数
//!   `describe_hardware_codec_setting`，便于 `nndesk-ui/tests/` 零窗口断言全部 5 种运行态；
//! - 视觉层级与同卡片「后台系统服务」行严格对齐：仅使用 `ThemeTokens` 语义色（无硬编码色值）、
//!   克制状态圆点、`ghost().small()` 恢复按钮与原生 `Switch`，在浅/深主题下保持清晰可读。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::{HardwareCodecMode, HardwareCodecStatusSnapshot},
    console::{MainConsoleView, settings_tabs::setting_row},
    theme::ThemeTokens,
};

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

/// 纯函数：根据当前本机硬件编解码快照、用户开关偏好与后台重测态推导清晰、克制、无闪烁的设置行文案与控件态。
pub fn describe_hardware_codec_setting(
    status: &HardwareCodecStatusSnapshot,
    user_enabled: bool,
    reprobe_busy: bool,
) -> HardwareCodecRowPresentation {
    if reprobe_busy {
        return HardwareCodecRowPresentation {
            subtitle: "正在隔离检测本机 GPU 硬件编解码能力，不会影响界面稳定性…".to_owned(),
            status_label: "检测中…",
            tone: HardwareCodecTone::Muted,
            switch_checked: user_enabled,
            switch_disabled: true,
            show_reprobe_button: status.mode == HardwareCodecMode::DriverFaultFallback
                || status.mode == HardwareCodecMode::NoHardwareDetected
                || status.mode == HardwareCodecMode::ProbeUnavailable,
        };
    }
    match status.mode {
        HardwareCodecMode::DisabledByEnvOrCli => HardwareCodecRowPresentation {
            subtitle: "已由启动参数或环境变量（NNDESK_DISABLE_HW_CODEC）禁用，当前使用软件编解码"
                .to_owned(),
            status_label: "外部禁用",
            tone: HardwareCodecTone::Muted,
            switch_checked: false,
            switch_disabled: true,
            show_reprobe_button: false,
        },
        HardwareCodecMode::DisabledByUser => HardwareCodecRowPresentation {
            subtitle: "已手动关闭硬件加速，当前使用 OpenH264 软件编解码（H.264 4:2:0 8-bit）"
                .to_owned(),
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
            HardwareCodecRowPresentation {
                subtitle: format!(
                    "检测到显卡驱动异常{code_clause}，已自动切换软件编解码防崩溃；更新显卡驱动后可重新检测"
                ),
                status_label: "已保护降级",
                tone: HardwareCodecTone::Warning,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: user_enabled,
            }
        }
        HardwareCodecMode::NoHardwareDetected => HardwareCodecRowPresentation {
            subtitle: "本机未检测到可用 GPU 硬件编解码器，已自动回退 OpenH264 软件编解码"
                .to_owned(),
            status_label: "软件兜底",
            tone: HardwareCodecTone::Muted,
            switch_checked: user_enabled,
            switch_disabled: false,
            show_reprobe_button: user_enabled,
        },
        HardwareCodecMode::ProbeUnavailable => HardwareCodecRowPresentation {
            subtitle: "本机硬件编解码能力检测暂时超时或未完成，当前临时使用 OpenH264 软件编解码；可点击「重新检测」安全重试"
                .to_owned(),
            status_label: "检测未完成",
            tone: HardwareCodecTone::Warning,
            switch_checked: user_enabled,
            switch_disabled: false,
            show_reprobe_button: user_enabled,
        },
        HardwareCodecMode::Active => {
            let detail = match (status.hw_encoder, status.hw_decoder) {
                (true, true) => "硬编 / 硬解",
                (true, false) => "仅硬编",
                (false, true) => "仅硬解",
                (false, false) => "软件兜底",
            };
            HardwareCodecRowPresentation {
                subtitle: format!("使用 GPU 硬件加速降低延迟与 CPU 占用（当前：{detail}）"),
                status_label: "已就绪",
                tone: HardwareCodecTone::Success,
                switch_checked: user_enabled,
                switch_disabled: false,
                show_reprobe_button: false,
            }
        }
    }
}

/// 当本次启动刚刚捕获显卡驱动异常并自动降级时，生成主控制台单次非阻塞轻提示文案。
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
    Some(format!(
        "检测到显卡驱动异常{code_clause}，已自动切换软件编解码保障稳定启动，可在「设置 → 常规」查看或重新检测"
    ))
}

/// 渲染「设置 → 常规」中的「硬件编解码加速」紧凑设置行（状态圆点 + 可选「重新检测」+ 自动保存开关）。
pub(crate) fn render_hardware_codec_row(
    view: &MainConsoleView,
    show_divider: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let busy = view.hardware_codec_reprobe_busy;
    let presentation = describe_hardware_codec_setting(
        &view.hardware_codec_status,
        view.ui_prefs.hardware_codec_enabled,
        busy,
    );
    let dot_color = match presentation.tone {
        HardwareCodecTone::Success => theme.success,
        HardwareCodecTone::Warning => theme.warning,
        HardwareCodecTone::Muted => theme.muted,
    };
    let status_text_color = match presentation.tone {
        HardwareCodecTone::Success => theme.foreground,
        HardwareCodecTone::Warning => theme.warning,
        HardwareCodecTone::Muted => theme.muted,
    };

    let mut controls = div().flex().items_center().gap(px(10.0)).child(
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(theme.text_xs)
            .text_color(status_text_color)
            .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot_color))
            .child(presentation.status_label),
    );

    if presentation.show_reprobe_button {
        controls = controls.child(
            Button::new("settings-hw-codec-reprobe")
                .ghost()
                .small()
                .disabled(busy)
                .label(if busy { "检测中…" } else { "重新检测" })
                .on_click(cx.listener(|view, _, _, cx| {
                    view.reprobe_hardware_codecs_async(cx);
                })),
        );
    }

    controls = controls.child(
        Switch::new("settings-hardware-codec")
            .checked(presentation.switch_checked)
            .disabled(presentation.switch_disabled || busy)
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
