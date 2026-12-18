//! 「设置 → 常规」后台系统服务行极简展示模型外置回归测试：
//! 验证默认健康运行态仅状态无按钮、启动过渡态、IPC 离线重试、需重启生效、已停止与未安装动作，
//! 以及非 Windows 平台返回 `None` 隐藏整行。
//!
//! @author kongweiguang

use nndesk_ui::{
    HostServiceStatusSnapshot,
    console::settings_host_service::{
        HostServiceActionKind, HostServiceTone, describe_host_service_setting,
    },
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
        ipc_connection_failed: false,
        desired_config_revision: 0,
        synced_config_revision: 0,
    }
}

#[test]
fn healthy_delegated_online_row_is_status_only_without_disable_button() {
    let status = service_status(true, true, true, true, true, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "运行中");
    assert_eq!(row.tone, HostServiceTone::Success);
    assert!(
        row.action.is_none(),
        "默认健康运行态绝不暴露显眼停用按钮误导用户关闭默认服务"
    );
}

#[test]
fn starting_row_shows_progress_without_action_buttons() {
    let status = service_status(true, true, true, true, false, true);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "启动中…");
    assert_eq!(row.tone, HostServiceTone::Muted);
    assert!(row.action.is_none());

    // 已确认 Running 且委派在线才能展示健康「运行中」，StartPending 绝不提前冒充已就绪。
    let running = service_status(true, true, true, true, true, false);
    let running_row = describe_host_service_setting(&running, None).expect("Windows 支持行应可见");
    assert_eq!(running_row.status_label, "运行中");
    assert_ne!(row.status_label, running_row.status_label);
}

#[test]
fn failed_ipc_connection_shows_error_status_with_retry_connect_action() {
    let mut status = service_status(true, true, true, true, false, false);
    status.ipc_connection_failed = true;
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "连接异常");
    assert_eq!(row.tone, HostServiceTone::Warning);
    let action = row.action.expect("连接异常必须提供重试连接按钮");
    assert_eq!(action.kind, HostServiceActionKind::RetryConnect);
    assert_eq!(action.label, "重试连接");
    assert!(!action.primary);
    assert!(!action.disabled);

    let busy = describe_host_service_setting(&status, Some(HostServiceActionKind::RetryConnect))
        .expect("Windows 支持行应可见");
    assert_eq!(busy.status_label, "连接异常");
    assert!(busy.action.expect("忙碌期保留按钮").disabled);
}

#[test]
fn delegated_but_offline_row_offers_subtle_retry_connect_action() {
    let status = service_status(true, true, true, true, false, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "连接中…");
    let action = row.action.expect("离线委派态必须提供重试连接按钮");
    assert_eq!(action.kind, HostServiceActionKind::RetryConnect);
    assert_eq!(action.label, "重试连接");
    assert!(!action.primary, "重试连接应为克制 ghost 按钮");
    assert!(!action.disabled);

    let busy = describe_host_service_setting(&status, Some(HostServiceActionKind::RetryConnect))
        .expect("Windows 支持行应可见");
    let busy_action = busy.action.expect("忙碌期仍保留按钮以显示禁用态");
    assert!(busy_action.disabled);
}

#[test]
fn running_but_not_delegated_row_prompts_restart_to_take_effect() {
    let status = service_status(true, true, true, false, false, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "需重启生效");
    assert_eq!(row.tone, HostServiceTone::Warning);
    let action = row.action.expect("需重启生效必须提供主按钮");
    assert_eq!(action.kind, HostServiceActionKind::Enable);
    assert_eq!(action.label, "重启生效");
    assert!(action.primary);
}

#[test]
fn installed_stopped_row_offers_primary_start_service_button() {
    let status = service_status(true, true, false, false, false, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "已停止");
    assert_eq!(row.tone, HostServiceTone::Warning);
    let action = row.action.expect("已停止态应提供启动服务按钮");
    assert_eq!(action.kind, HostServiceActionKind::Enable);
    assert_eq!(action.label, "启动服务");
    assert!(action.primary);

    let busy = describe_host_service_setting(&status, Some(HostServiceActionKind::Enable))
        .expect("Windows 支持行应可见");
    let busy_action = busy.action.expect("忙碌期保留按钮以显示禁用态");
    assert!(busy_action.disabled);
    assert_eq!(busy_action.busy_label, "启动中…");
}

#[test]
fn not_installed_row_offers_primary_enable_system_service_button() {
    let status = service_status(true, false, false, false, false, false);
    let row = describe_host_service_setting(&status, None).expect("Windows 支持行应可见");
    assert_eq!(row.status_label, "未安装");
    assert_eq!(row.tone, HostServiceTone::Muted);
    let action = row.action.expect("未安装态应提供启用系统服务按钮");
    assert_eq!(action.kind, HostServiceActionKind::Enable);
    assert_eq!(action.label, "启用系统服务");
    assert!(action.primary);
}

#[test]
fn unsupported_platform_hides_row_completely() {
    let status = service_status(false, false, false, false, false, false);
    assert_eq!(describe_host_service_setting(&status, None), None);
}
