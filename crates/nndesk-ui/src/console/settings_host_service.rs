//! 「设置 → 常规」后台系统服务行的纯展示模型与极简渲染模块：
//!
//! 设计原因与约束：
//! - Windows 安装器默认安装并启动 `NNDeskHostService`，本行以「状态诚实、恢复优先」为原则，
//!   同时通过克制的次级 `ghost` 动作与二次确认弹层支持受控停用或切回普通模式；
//! - 启动/停用过渡中隐藏操作按钮，异常态优先提供启用/重启/重连入口；
//! - 所有文案与按钮可见性集中在 `describe_host_service_setting` 纯函数，便于外部 `tests/` 确定性断言。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Hsla,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
};

use crate::{
    bridge::HostServiceStatusSnapshot,
    console::{
        MainConsoleView,
        modals::ConsoleModal,
        settings_tabs::{
            SettingStatusTone, setting_row, setting_status_colors, setting_status_indicator,
        },
    },
    theme::ThemeTokens,
};

/// 后台系统服务行状态圆点的语义色调（严格映射 `ThemeTokens`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostServiceTone {
    Success,
    Warning,
    Muted,
}

/// 后台系统服务行可执行的后台动作分类（用于忙碌态禁用与文案切换）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostServiceActionKind {
    Enable,
    Disable,
    RetryConnect,
}

/// 后台系统服务行可选的单个动作按钮描述。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostServiceActionPresentation {
    pub kind: HostServiceActionKind,
    pub label: &'static str,
    pub busy_label: &'static str,
    pub primary: bool,
    pub disabled: bool,
}

/// 后台系统服务行的完整纯展示模型。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostServiceRowPresentation {
    pub status_label: &'static str,
    pub tone: HostServiceTone,
    pub action: Option<HostServiceActionPresentation>,
    pub secondary_action: Option<HostServiceActionPresentation>,
}

/// 构造「停用…」次级克制动作描述（供健康运行态、连接异常态与已停止委派态复用）。
const fn disable_secondary_action(
    busy: Option<HostServiceActionKind>,
) -> HostServiceActionPresentation {
    HostServiceActionPresentation {
        kind: HostServiceActionKind::Disable,
        label: "Disable…",
        busy_label: "Disabling…",
        primary: false,
        disabled: busy.is_some(),
    }
}

/// 纯函数：根据 SCM 运行态、委派 IPC 态与当前忙碌动作推导极简状态行展示模型。
///
/// 不支持平台返回 `None` 由设置页隐藏整行；各过渡态与异常态均如实映射主次按钮。
pub fn describe_host_service_setting(
    status: &HostServiceStatusSnapshot,
    busy: Option<HostServiceActionKind>,
) -> Option<HostServiceRowPresentation> {
    if !status.supported {
        return None;
    }
    if status.starting {
        return Some(HostServiceRowPresentation {
            status_label: "Starting…",
            tone: HostServiceTone::Muted,
            action: None,
            secondary_action: None,
        });
    }
    if status.stopping {
        return Some(HostServiceRowPresentation {
            status_label: "Disabling…",
            tone: HostServiceTone::Muted,
            action: None,
            secondary_action: None,
        });
    }
    if status.running {
        if !status.delegated_active {
            return Some(HostServiceRowPresentation {
                status_label: "Restart required",
                tone: HostServiceTone::Warning,
                action: Some(HostServiceActionPresentation {
                    kind: HostServiceActionKind::Enable,
                    label: "Restart to apply",
                    busy_label: "Restarting…",
                    primary: true,
                    disabled: busy.is_some(),
                }),
                secondary_action: Some(disable_secondary_action(busy)),
            });
        }
        if !status.ipc_online {
            let (status_label, tone) = if status.ipc_connection_failed {
                ("Connection error", HostServiceTone::Warning)
            } else {
                ("Connecting…", HostServiceTone::Muted)
            };
            return Some(HostServiceRowPresentation {
                status_label,
                tone,
                action: Some(HostServiceActionPresentation {
                    kind: HostServiceActionKind::RetryConnect,
                    label: "Retry connection",
                    busy_label: "Retrying…",
                    primary: false,
                    disabled: busy.is_some(),
                }),
                secondary_action: status
                    .ipc_connection_failed
                    .then_some(disable_secondary_action(busy)),
            });
        }
        return Some(HostServiceRowPresentation {
            status_label: "Running",
            tone: HostServiceTone::Success,
            action: None,
            secondary_action: Some(disable_secondary_action(busy)),
        });
    }
    if status.installed {
        return Some(HostServiceRowPresentation {
            status_label: "Stopped",
            tone: HostServiceTone::Warning,
            action: Some(HostServiceActionPresentation {
                kind: HostServiceActionKind::Enable,
                label: "Start service",
                busy_label: "Starting…",
                primary: true,
                disabled: busy.is_some(),
            }),
            secondary_action: status
                .delegated_active
                .then_some(disable_secondary_action(busy)),
        });
    }
    if status.delegated_active {
        return Some(HostServiceRowPresentation {
            status_label: "Uninstalled (restart required)",
            tone: HostServiceTone::Warning,
            action: Some(HostServiceActionPresentation {
                kind: HostServiceActionKind::Disable,
                label: "Switch back to normal mode",
                busy_label: "Switching…",
                primary: true,
                disabled: busy.is_some(),
            }),
            secondary_action: None,
        });
    }
    Some(HostServiceRowPresentation {
        status_label: "Not installed",
        tone: HostServiceTone::Muted,
        action: Some(HostServiceActionPresentation {
            kind: HostServiceActionKind::Enable,
            label: "Enable system service",
            busy_label: "Enabling…",
            primary: true,
            disabled: busy.is_some(),
        }),
        secondary_action: None,
    })
}

/// 将后台系统服务状态色调映射为共享状态指示器语义色调。
const fn to_setting_status_tone(tone: HostServiceTone) -> SettingStatusTone {
    match tone {
        HostServiceTone::Success => SettingStatusTone::Success,
        HostServiceTone::Warning => SettingStatusTone::Warning,
        HostServiceTone::Muted => SettingStatusTone::Muted,
    }
}

/// 返回后台系统服务行状态指示圆点与文字前景色，供视图渲染与外置 WCAG AA 对比度测试共享单一真值。
pub const fn host_service_status_colors(tone: HostServiceTone, theme: ThemeTokens) -> (Hsla, Hsla) {
    setting_status_colors(to_setting_status_tone(tone), theme)
}

/// 渲染后台系统服务行单个动作按钮（主动作与次级动作共用，按是否存在次级按钮区分带框重连与 ghost）。
fn render_host_service_action_button(
    action: HostServiceActionPresentation,
    busy_kind: Option<HostServiceActionKind>,
    use_ghost: bool,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let busy = busy_kind == Some(action.kind);
    let label = if busy {
        action.busy_label
    } else {
        action.label
    };
    let button_id = match action.kind {
        HostServiceActionKind::Enable => "settings-host-service-enable",
        HostServiceActionKind::Disable => "settings-host-service-disable",
        HostServiceActionKind::RetryConnect => "settings-host-service-retry-connect",
    };
    let mut button = Button::new(button_id)
        .small()
        .disabled(action.disabled)
        .label(label);
    if action.primary {
        button = button.primary();
    } else if use_ghost {
        button = button.ghost();
    }
    match action.kind {
        HostServiceActionKind::Enable => button
            .on_click(cx.listener(|view, _, window, cx| {
                view.enable_host_service_async(window, cx);
            }))
            .into_any_element(),
        HostServiceActionKind::Disable => button
            .on_click(cx.listener(|view, _, window, cx| {
                if view.host_service_status.installed {
                    view.open_confirm_modal(ConsoleModal::ConfirmDisableHostService, window, cx);
                } else {
                    view.disable_host_service_async(window, cx);
                }
            }))
            .into_any_element(),
        HostServiceActionKind::RetryConnect => button
            .on_click(cx.listener(|view, _, _, cx| {
                view.retry_host_service_connection_async(cx);
            }))
            .into_any_element(),
    }
}

/// 渲染「设置 → 常规」中的极简后台系统服务行；不支持平台不返回任何元素。
pub(crate) fn render_host_service_row(
    view: &MainConsoleView,
    show_divider: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> Option<AnyElement> {
    let presentation =
        describe_host_service_setting(&view.host_service_status, view.host_service_busy)?;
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
    let has_secondary = presentation.secondary_action.is_some();
    if let Some(action) = presentation.action {
        // 存在次级「停用…」按钮时，非主色主动作（如异常态「重试连接」）保持带框默认按钮以区分主次层级。
        controls = controls.child(render_host_service_action_button(
            action,
            view.host_service_busy,
            !has_secondary,
            cx,
        ));
    }
    if let Some(secondary) = presentation.secondary_action {
        controls = controls.child(render_host_service_action_button(
            secondary,
            view.host_service_busy,
            true,
            cx,
        ));
    }
    Some(setting_row(
        "Background system service",
        "Supports waking from screen-off, remote unlock at the lock screen and operating UAC administrator windows",
        show_divider,
        theme,
        controls.into_any_element(),
    ))
}
