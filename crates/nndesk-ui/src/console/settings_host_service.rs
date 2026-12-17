//! 「设置 → 常规」后台系统服务行的纯展示模型与极简渲染模块：
//!
//! 设计原因与约束：
//! - Windows 安装器默认安装并启动 `NNDeskHostService`，本行应以「状态诚实、恢复优先」为原则：
//!   正常运行态仅展示绿色状态点与「运行中」，绝不暴露显眼的「停用服务」按钮误导用户关闭默认服务；
//! - 仅当服务启动过渡中、IPC 连接异常、需要重启生效、已停止或未安装时提供最小必要动作按钮；
//!   停用/卸载后端 API 保持存在供安装器与测试使用，但不在常规设置默认暴露；
//! - 所有文案与按钮可见性集中在 `describe_host_service_setting` 纯函数，便于外部 `tests/` 确定性断言。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context,
    component::{
        Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};

use crate::{
    bridge::HostServiceStatusSnapshot,
    console::{MainConsoleView, settings_tabs::setting_row},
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
}

/// 纯函数：根据 SCM 运行态、委派 IPC 态与当前忙碌动作推导极简状态行展示模型。
///
/// 不支持平台返回 `None` 由设置页隐藏整行；正常健康委派态不暴露停用按钮。
pub fn describe_host_service_setting(
    status: &HostServiceStatusSnapshot,
    busy: Option<HostServiceActionKind>,
) -> Option<HostServiceRowPresentation> {
    if !status.supported {
        return None;
    }
    if status.starting {
        return Some(HostServiceRowPresentation {
            status_label: "启动中…",
            tone: HostServiceTone::Muted,
            action: None,
        });
    }
    if status.running {
        if !status.delegated_active {
            return Some(HostServiceRowPresentation {
                status_label: "需重启生效",
                tone: HostServiceTone::Warning,
                action: Some(HostServiceActionPresentation {
                    kind: HostServiceActionKind::Enable,
                    label: "重启生效",
                    busy_label: "重启中…",
                    primary: true,
                    disabled: busy.is_some(),
                }),
            });
        }
        if !status.ipc_online {
            return Some(HostServiceRowPresentation {
                status_label: "连接中…",
                tone: HostServiceTone::Muted,
                action: Some(HostServiceActionPresentation {
                    kind: HostServiceActionKind::RetryConnect,
                    label: "重试连接",
                    busy_label: "重试中…",
                    primary: false,
                    disabled: busy.is_some(),
                }),
            });
        }
        return Some(HostServiceRowPresentation {
            status_label: "运行中",
            tone: HostServiceTone::Success,
            action: None,
        });
    }
    if status.installed {
        return Some(HostServiceRowPresentation {
            status_label: "已停止",
            tone: HostServiceTone::Warning,
            action: Some(HostServiceActionPresentation {
                kind: HostServiceActionKind::Enable,
                label: "启动服务",
                busy_label: "启动中…",
                primary: true,
                disabled: busy.is_some(),
            }),
        });
    }
    Some(HostServiceRowPresentation {
        status_label: "未安装",
        tone: HostServiceTone::Muted,
        action: Some(HostServiceActionPresentation {
            kind: HostServiceActionKind::Enable,
            label: "启用系统服务",
            busy_label: "启用中…",
            primary: true,
            disabled: busy.is_some(),
        }),
    })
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
    let dot_color = match presentation.tone {
        HostServiceTone::Success => theme.success,
        HostServiceTone::Warning => theme.warning,
        HostServiceTone::Muted => theme.muted,
    };
    let status_text_color = match presentation.tone {
        HostServiceTone::Success => theme.foreground,
        HostServiceTone::Warning => theme.warning,
        HostServiceTone::Muted => theme.muted,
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
    if let Some(action) = presentation.action {
        let busy = view.host_service_busy == Some(action.kind);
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
        } else {
            button = button.ghost();
        }
        controls = controls.child(match action.kind {
            HostServiceActionKind::Enable => button.on_click(cx.listener(|view, _, window, cx| {
                view.toggle_host_service_async(true, window, cx);
            })),
            HostServiceActionKind::Disable => {
                button.on_click(cx.listener(|view, _, window, cx| {
                    view.toggle_host_service_async(false, window, cx);
                }))
            }
            HostServiceActionKind::RetryConnect => {
                button.on_click(cx.listener(|view, _, _, cx| {
                    view.retry_host_service_connection_async(cx);
                }))
            }
        });
    }
    Some(setting_row(
        "后台系统服务",
        "支持息屏唤醒、锁屏界面远程解锁及操作 UAC 管理员窗口",
        show_divider,
        theme,
        controls.into_any_element(),
    ))
}
