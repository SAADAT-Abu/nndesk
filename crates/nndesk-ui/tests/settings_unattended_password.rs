//! 无人值守密码异步最终回执的纯模型回归：操作隔离、成功清空语义与失败重试文案。
//!
//! @author kongweiguang

use nndesk_ui::console::{
    NoticeKind,
    settings_view::security_tab::{
        should_apply_unattended_password_result, unattended_password_result_notice,
    },
};

#[test]
fn only_matching_pending_operation_can_apply_result() {
    assert!(should_apply_unattended_password_result(Some(7), 7));
    assert!(!should_apply_unattended_password_result(Some(8), 7));
    assert!(!should_apply_unattended_password_result(None, 7));
}

#[test]
fn successful_write_and_clear_have_distinct_final_notices() {
    let (kind, text) = unattended_password_result_notice(false, &Ok(()));
    assert_eq!(kind, NoticeKind::Success);
    assert_eq!(text, "无人值守密码已写入");

    let (kind, text) = unattended_password_result_notice(true, &Ok(()));
    assert_eq!(kind, NoticeKind::Success);
    assert_eq!(text, "无人值守密码已清除");
}

#[test]
fn failed_write_and_clear_preserve_actionable_error_and_retry_copy() {
    let (kind, text) = unattended_password_result_notice(false, &Err("Vault 拒绝写入".to_owned()));
    assert_eq!(kind, NoticeKind::Error);
    assert!(text.contains("保存无人值守密码失败"));
    assert!(text.contains("Vault 拒绝写入"));
    assert!(text.contains("保留输入后重试"));

    let (kind, text) = unattended_password_result_notice(true, &Err("旧凭据仍存在".to_owned()));
    assert_eq!(kind, NoticeKind::Error);
    assert!(text.contains("清除无人值守密码失败"));
    assert!(text.contains("旧凭据仍存在"));
    assert!(text.contains("保留输入后重试"));
}
