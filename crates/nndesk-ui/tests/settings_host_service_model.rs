//! 「设置 → 常规」后台系统服务行极简展示模型外置回归测试：
//! 验证默认健康运行态仅状态无按钮、启动过渡态、IPC 离线重试、需重启生效、已停止与未安装动作，
//! 以及非 Windows 平台返回 `None` 隐藏整行。
//!
//! @author kongweiguang

use gpui_kit::px;
use nndesk_ui::{
    HostServiceStatusSnapshot, ThemeTokens,
    console::settings_host_service::{
        HostServiceActionKind, HostServiceActionPresentation, HostServiceTone,
        describe_host_service_setting, host_service_status_colors,
    },
    contrast_ratio,
};

fn service_status(
    supported: bool,
    installed: bool,
    running: bool,
    delegated_active: bool,
    ipc_online: bool,
    starting: bool,
) -> HostServiceStatusSnapshot {
    HostServiceStatusSnapshot {
        supported,
        installed,
        running,
        delegated_active,
        ipc_online,
        starting,
        stopping: false,
        ipc_connection_failed: false,
        desired_config_revision: 0,
        synced_config_revision: 0,
    }
}

/// 验证默认健康运行态展示绿点「运行中」、无主按钮，仅提供克制次级「停用…」动作且忙碌期同步禁用。
#[test]
fn healthy_delegated_online_row_shows_running_status_and_subtle_disable_action() {
    let status = service_status(true, true, true, true, true, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "Running");
    assert_eq!(row.tone, HostServiceTone::Success);
    assert!(
        row.action.is_none(),
        "默认健康运行态绝不暴露显眼主按钮误导用户关闭默认服务"
    );
    assert_eq!(
        row.secondary_action,
        Some(HostServiceActionPresentation {
            kind: HostServiceActionKind::Disable,
            label: "Disable…",
            busy_label: "Disabling…",
            primary: false,
            disabled: false,
        })
    );

    let busy = describe_host_service_setting(&status, Some(HostServiceActionKind::Disable))
        .expect("Windows 支持行应可见");
    let busy_secondary = busy
        .secondary_action
        .expect("忙碌期仍保留次级停用按钮以展示禁用态");
    assert!(busy_secondary.disabled);
    assert_eq!(busy_secondary.kind, HostServiceActionKind::Disable);
}

#[test]
fn starting_row_shows_progress_without_action_buttons() {
    let status = service_status(true, true, true, true, false, true);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "Starting…");
    assert_eq!(row.tone, HostServiceTone::Muted);
    assert!(row.action.is_none());
    assert!(row.secondary_action.is_none());

    // 已确认 Running 且委派在线才能展示健康「运行中」，StartPending 绝不提前冒充已就绪。
    let running = service_status(true, true, true, true, true, false);
    let running_row = describe_host_service_setting(&running, None).expect("Windows 支持行应可见");
    assert_eq!(running_row.status_label, "Running");
    assert_ne!(row.status_label, running_row.status_label);
}

/// 验证服务处于 StopPending 停用过渡态时展示「停用中…」且隐藏主次操作按钮。
#[test]
fn stopping_row_shows_progress_without_action_buttons() {
    let mut status = service_status(true, true, true, true, true, false);
    status.stopping = true;
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "Disabling…");
    assert_eq!(row.tone, HostServiceTone::Muted);
    assert!(row.action.is_none());
    assert!(row.secondary_action.is_none());
}

#[test]
fn failed_ipc_connection_shows_error_status_with_retry_connect_action() {
    let mut status = service_status(true, true, true, true, false, false);
    status.ipc_connection_failed = true;
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "Connection error");
    assert_eq!(row.tone, HostServiceTone::Warning);
    let action = row.action.expect("连接异常必须提供重试连接按钮");
    assert_eq!(action.kind, HostServiceActionKind::RetryConnect);
    assert_eq!(action.label, "Retry connection");
    assert!(!action.primary);
    assert!(!action.disabled);
    assert_eq!(
        row.secondary_action,
        Some(HostServiceActionPresentation {
            kind: HostServiceActionKind::Disable,
            label: "Disable…",
            busy_label: "Disabling…",
            primary: false,
            disabled: false,
        })
    );

    let busy = describe_host_service_setting(&status, Some(HostServiceActionKind::RetryConnect))
        .expect("Windows 支持行应可见");
    assert_eq!(busy.status_label, "Connection error");
    assert!(busy.action.expect("忙碌期保留按钮").disabled);
    assert!(
        busy.secondary_action
            .expect("忙碌期同步禁用次级按钮")
            .disabled
    );
}

/// 验证已运行且启用委派但 IPC 尚未连接（非失败态）时展示「连接中…」与克制「重试连接」，不提前暴露停用动作。
#[test]
fn delegated_but_offline_row_offers_subtle_retry_connect_action() {
    let status = service_status(true, true, true, true, false, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "Connecting…");
    assert_eq!(row.tone, HostServiceTone::Muted);
    let action = row.action.expect("离线委派态必须提供重试连接按钮");
    assert_eq!(action.kind, HostServiceActionKind::RetryConnect);
    assert_eq!(action.label, "Retry connection");
    assert!(!action.primary, "重试连接应为克制 ghost 按钮");
    assert!(!action.disabled);
    assert!(
        row.secondary_action.is_none(),
        "连接中过渡态尚未判定连接异常时不暴露次级停用按钮"
    );

    let busy = describe_host_service_setting(&status, Some(HostServiceActionKind::RetryConnect))
        .expect("Windows 支持行应可见");
    let busy_action = busy.action.expect("忙碌期仍保留按钮以显示禁用态");
    assert!(busy_action.disabled);
}

/// 验证服务已运行但尚未启用委派（需重启生效）时提供主动作「重启生效」与次级动作「停用…」，且忙碌期同步禁用。
#[test]
fn running_but_not_delegated_row_prompts_restart_to_take_effect() {
    let status = service_status(true, true, true, false, false, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "Restart required");
    assert_eq!(row.tone, HostServiceTone::Warning);
    let action = row.action.expect("需重启生效必须提供主按钮");
    assert_eq!(action.kind, HostServiceActionKind::Enable);
    assert_eq!(action.label, "Restart to apply");
    assert_eq!(action.busy_label, "Restarting…");
    assert!(action.primary);
    assert!(!action.disabled);
    assert_eq!(
        row.secondary_action,
        Some(HostServiceActionPresentation {
            kind: HostServiceActionKind::Disable,
            label: "Disable…",
            busy_label: "Disabling…",
            primary: false,
            disabled: false,
        })
    );

    let busy = describe_host_service_setting(&status, Some(HostServiceActionKind::Enable))
        .expect("Windows 支持行应可见");
    let busy_action = busy.action.expect("忙碌期保留重启生效主按钮");
    assert!(busy_action.disabled);
    assert_eq!(busy_action.busy_label, "Restarting…");
    let busy_secondary = busy
        .secondary_action
        .expect("忙碌期保留次级停用按钮并同步禁用");
    assert!(busy_secondary.disabled);
    assert_eq!(busy_secondary.kind, HostServiceActionKind::Disable);
}

#[test]
fn installed_stopped_row_offers_primary_start_service_button() {
    let status = service_status(true, true, false, false, false, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "Stopped");
    assert_eq!(row.tone, HostServiceTone::Warning);
    let action = row.action.expect("已停止态应提供启动服务按钮");
    assert_eq!(action.kind, HostServiceActionKind::Enable);
    assert_eq!(action.label, "Start service");
    assert!(action.primary);

    let busy = describe_host_service_setting(&status, Some(HostServiceActionKind::Enable))
        .expect("Windows 支持行应可见");
    let busy_action = busy.action.expect("忙碌期保留按钮以显示禁用态");
    assert!(busy_action.disabled);
    assert_eq!(busy_action.busy_label, "Starting…");
    assert!(row.secondary_action.is_none());
}

/// 验证已安装且已停止但仍处于委派模式时，同时提供「启动服务」主按钮与「停用…」次级按钮。
#[test]
fn installed_stopped_while_delegated_offers_start_and_disable_actions() {
    let status = service_status(true, true, false, true, false, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "Stopped");
    assert_eq!(row.tone, HostServiceTone::Warning);
    let action = row.action.expect("已停止态应提供启动服务按钮");
    assert_eq!(action.kind, HostServiceActionKind::Enable);
    assert_eq!(action.label, "Start service");
    assert!(action.primary);
    assert_eq!(
        row.secondary_action,
        Some(HostServiceActionPresentation {
            kind: HostServiceActionKind::Disable,
            label: "Disable…",
            busy_label: "Disabling…",
            primary: false,
            disabled: false,
        })
    );
}

/// 验证服务已卸载但桌面仍处于委派模式时提示「已卸载（需重启）」并提供「切回普通模式」主按钮。
#[test]
fn uninstalled_while_delegated_prompts_switch_back_to_normal_mode() {
    let status = service_status(true, false, false, true, false, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "Uninstalled (restart required)");
    assert_eq!(row.tone, HostServiceTone::Warning);
    assert_eq!(
        row.action,
        Some(HostServiceActionPresentation {
            kind: HostServiceActionKind::Disable,
            label: "Switch back to normal mode",
            busy_label: "Switching…",
            primary: true,
            disabled: false,
        })
    );
    assert!(row.secondary_action.is_none());

    let busy = describe_host_service_setting(&status, Some(HostServiceActionKind::Disable))
        .expect("Windows 支持行应可见");
    let busy_action = busy.action.expect("忙碌期保留切回普通模式按钮");
    assert!(busy_action.disabled);
    assert_eq!(busy_action.busy_label, "Switching…");
}

#[test]
fn not_installed_row_offers_primary_enable_system_service_button() {
    let status = service_status(true, false, false, false, false, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "Not installed");
    assert_eq!(row.tone, HostServiceTone::Muted);
    let action = row.action.expect("未安装态应提供启用系统服务按钮");
    assert_eq!(action.kind, HostServiceActionKind::Enable);
    assert_eq!(action.label, "Enable system service");
    assert!(action.primary);
}

#[test]
fn unsupported_platform_hides_row_completely() {
    let status = service_status(false, false, false, false, false, false);
    assert_eq!(describe_host_service_setting(&status, None), None);
}

#[test]
fn host_service_status_text_meets_wcag_aa_contrast_in_both_themes() {
    for dark in [false, true] {
        let theme = ThemeTokens::from_dark(dark, px(16.0));
        let (warn_dot, warn_text) = host_service_status_colors(HostServiceTone::Warning, theme);
        assert_eq!(warn_dot, theme.warning);
        assert_eq!(warn_text, theme.foreground);

        for tone in [
            HostServiceTone::Success,
            HostServiceTone::Warning,
            HostServiceTone::Muted,
        ] {
            let (_dot, text) = host_service_status_colors(tone, theme);
            let ratio = contrast_ratio(text, theme.surface_subtle);
            assert!(
                ratio >= 4.5,
                "dark={dark} tone={tone:?} contrast={ratio:.2} must meet WCAG AA 4.5:1"
            );
        }
    }
}
