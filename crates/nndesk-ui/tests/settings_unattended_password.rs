//! 无人值守密码异步最终回执、安全页验证区块展示模型及内存桥接校验/清除事务外置回归测试。
//!
//! @author kongweiguang

use nndesk_application::ports::storage::AppSettings;
use nndesk_domain::EndpointIdentity;
use nndesk_ui::{
    AssistAuthMode, InMemoryUiBridge, UiAppBridge,
    console::{
        NoticeKind,
        settings_view::security_tab::{
            SecurityAuthSectionPresentation, describe_security_auth_section,
            should_apply_unattended_password_result, unattended_password_button_label,
            unattended_password_placeholder, unattended_password_result_notice,
        },
    },
};

/// 构造用于验证无人值守密码校验与清除事务的最小内存桥接夹具。
fn make_bridge() -> InMemoryUiBridge {
    let local = EndpointIdentity::parse("nnd1local00001").expect("valid local endpoint");
    InMemoryUiBridge::new(local, Vec::new(), Vec::new(), AppSettings::default())
}

#[test]
fn only_matching_pending_operation_can_apply_result() {
    assert!(should_apply_unattended_password_result(Some(7), 7));
    assert!(!should_apply_unattended_password_result(Some(8), 7));
    assert!(!should_apply_unattended_password_result(None, 7));
}

/// 验证保存成功与清除成功各自返回语义明确的完成轻提示。
#[test]
fn successful_write_and_clear_have_distinct_final_notices() {
    let (kind, text) = unattended_password_result_notice(false, &Ok(()));
    assert_eq!(kind, NoticeKind::Success);
    assert_eq!(text, "Unattended password saved");

    let (kind, text) = unattended_password_result_notice(true, &Ok(()));
    assert_eq!(kind, NoticeKind::Success);
    assert_eq!(text, "Unattended password cleared");
}

/// 验证保存失败保留重试提示，而清除失败仅展示原因且不附带输入保留文案。
#[test]
fn failed_write_and_clear_preserve_actionable_error_and_retry_copy() {
    let (kind, text) = unattended_password_result_notice(false, &Err("Vault 拒绝写入".to_owned()));
    assert_eq!(kind, NoticeKind::Error);
    assert!(text.contains("Failed to save the unattended password"));
    assert!(text.contains("Vault 拒绝写入"));
    assert!(text.contains("Keep your input and retry"));

    let (kind, text) = unattended_password_result_notice(true, &Err("旧凭据仍存在".to_owned()));
    assert_eq!(kind, NoticeKind::Error);
    assert_eq!(
        text,
        "Failed to clear the unattended password: 旧凭据仍存在"
    );
    assert!(!text.contains("Keep your input and retry"));
}

#[test]
fn timeout_notice_does_not_duplicate_retry_prompt_and_busy_button_label_tracks_intent() {
    let (kind, text) = unattended_password_result_notice(
        false,
        &Err("服务确认超时：后台系统服务未在限时内响应".to_owned()),
    );
    assert_eq!(kind, NoticeKind::Error);
    assert_eq!(
        text,
        "Failed to save the unattended password: 服务确认超时：后台系统服务未在限时内响应. Keep your input and retry"
    );
    assert_eq!(text.matches("Keep your input and retry").count(), 1);

    assert_eq!(
        unattended_password_button_label(false, false, false),
        "Save password"
    );
    assert_eq!(
        unattended_password_button_label(false, false, true),
        "Update password"
    );
    assert_eq!(
        unattended_password_button_label(false, true, false),
        "Save password"
    );
    assert_eq!(
        unattended_password_button_label(false, true, true),
        "Update password"
    );
    assert_eq!(
        unattended_password_button_label(true, false, false),
        "Saving…"
    );
    assert_eq!(
        unattended_password_button_label(true, false, true),
        "Saving…"
    );
    assert_eq!(
        unattended_password_button_label(true, true, false),
        "Clearing…"
    );
    assert_eq!(
        unattended_password_button_label(true, true, true),
        "Clearing…"
    );
}

/// 验证「设置 → 安全」外部验证方式与无人值守密码区块在全组合矩阵下的展示模型与占位文案。
#[test]
fn describe_security_auth_section_covers_full_policy_and_password_matrix() {
    assert_eq!(
        unattended_password_placeholder(false),
        "Please enter an unattended password of at least 6 characters"
    );
    assert_eq!(
        unattended_password_placeholder(true),
        "Enter a new password to update (at least 6 characters)"
    );

    // 1. 关闭允许外部设备接入：禁用策略切换并隐藏密码配置区，已设历史密码时展示紧凑清理行
    for auth_mode in [
        AssistAuthMode::PinOnly,
        AssistAuthMode::UnattendedOnly,
        AssistAuthMode::Both,
    ] {
        for configured in [false, true] {
            let p = describe_security_auth_section(false, auth_mode, configured);
            assert_eq!(
                p,
                SecurityAuthSectionPresentation {
                    mode_controls_disabled: true,
                    subtitle: "Takes effect after enabling “Allow external device access”",
                    subtitle_is_warning: false,
                    show_password_section: false,
                    password_status_label: if configured {
                        "Unattended password set"
                    } else {
                        "No password set yet"
                    },
                    password_status_is_warning: false,
                    show_clear_button: false,
                    show_inactive_password_manage_row: configured,
                },
                "allow_incoming=false auth_mode={auth_mode:?} configured={configured}"
            );
            assert_eq!(
                p.show_inactive_password_manage_row,
                !p.show_password_section && configured
            );
        }
    }

    // 2. 允许外部接入 + 仅无人值守密码（未设密码）：密码状态呈警告态，不显示清除按钮与紧凑清理行
    assert_eq!(
        describe_security_auth_section(true, AssistAuthMode::UnattendedOnly, false),
        SecurityAuthSectionPresentation {
            mode_controls_disabled: false,
            subtitle: "Choose temporary PIN only, unattended password only, or allow both for verifying access",
            subtitle_is_warning: false,
            show_password_section: true,
            password_status_label: "No password set yet; external devices cannot verify connections now",
            password_status_is_warning: true,
            show_clear_button: false,
            show_inactive_password_manage_row: false,
        }
    );

    // 3. 允许外部接入 + 仅无人值守密码（已设密码）：显示常规状态与「清除…」，隐藏紧凑清理行
    assert_eq!(
        describe_security_auth_section(true, AssistAuthMode::UnattendedOnly, true),
        SecurityAuthSectionPresentation {
            mode_controls_disabled: false,
            subtitle: "Choose temporary PIN only, unattended password only, or allow both for verifying access",
            subtitle_is_warning: false,
            show_password_section: true,
            password_status_label: "Unattended password set",
            password_status_is_warning: false,
            show_clear_button: true,
            show_inactive_password_manage_row: false,
        }
    );

    // 4. 允许外部接入 + 两者均可（未设 / 已设密码）：始终显示密码区且不标红警告
    assert_eq!(
        describe_security_auth_section(true, AssistAuthMode::Both, false),
        SecurityAuthSectionPresentation {
            mode_controls_disabled: false,
            subtitle: "Choose temporary PIN only, unattended password only, or allow both for verifying access",
            subtitle_is_warning: false,
            show_password_section: true,
            password_status_label: "No password set yet",
            password_status_is_warning: false,
            show_clear_button: false,
            show_inactive_password_manage_row: false,
        }
    );
    assert_eq!(
        describe_security_auth_section(true, AssistAuthMode::Both, true),
        SecurityAuthSectionPresentation {
            mode_controls_disabled: false,
            subtitle: "Choose temporary PIN only, unattended password only, or allow both for verifying access",
            subtitle_is_warning: false,
            show_password_section: true,
            password_status_label: "Unattended password set",
            password_status_is_warning: false,
            show_clear_button: true,
            show_inactive_password_manage_row: false,
        }
    );

    // 5. 允许外部接入 + 仅临时验证码（未设 / 已设密码）：隐藏密码区且不展示密码区内清除按钮，已设密码时展示紧凑清理行
    for configured in [false, true] {
        let p = describe_security_auth_section(true, AssistAuthMode::PinOnly, configured);
        assert_eq!(
            p,
            SecurityAuthSectionPresentation {
                mode_controls_disabled: false,
                subtitle: "Choose temporary PIN only, unattended password only, or allow both for verifying access",
                subtitle_is_warning: false,
                show_password_section: false,
                password_status_label: if configured {
                    "Unattended password set"
                } else {
                    "No password set yet"
                },
                password_status_is_warning: false,
                show_clear_button: false,
                show_inactive_password_manage_row: configured,
            }
        );
        assert!(!p.show_clear_button, "PinOnly 不应显示密码区内清除按钮");
        assert_eq!(
            p.show_inactive_password_manage_row,
            !p.show_password_section && configured
        );
    }
}

/// 验证内存桥接写入无人值守密码时先裁剪首尾空白再按 Unicode 字符数校验至少 6 位，且空白输入执行清空。
#[test]
fn in_memory_bridge_validates_unattended_password_with_trim_and_char_count() {
    let bridge = make_bridge();
    assert!(!bridge.unattended_password_configured());

    // 不足 6 个 ASCII 字符（含前后空白）必须被裁剪后拒绝
    for invalid in ["12345", "  12345  ", "密码一二三"] {
        let err = bridge
            .set_unattended_password(invalid)
            .expect_err("不足 6 位字符（含多字节字符与空白填充）应被拒绝");
        assert!(
            err.contains("at least 6 characters"),
            "unexpected error: {err}"
        );
        assert!(!bridge.unattended_password_configured());
    }

    // 6 个多字节中文字符按字符数应合法通过
    bridge
        .set_unattended_password("密码一二三四")
        .expect("6 个 Unicode 字符应视为合法密码");
    assert!(bridge.unattended_password_configured());

    // 写入过短密码失败时不得覆盖既有已配置状态
    bridge
        .set_unattended_password("abc")
        .expect_err("过短更新应失败");
    assert!(bridge.unattended_password_configured());

    // 仅含空白的输入视为清空配置
    bridge
        .set_unattended_password("   ")
        .expect("纯空白输入应清空配置");
    assert!(!bridge.unattended_password_configured());

    // 首尾带空白但有效主体满足 6 位仍可保存，空串再次清空
    bridge
        .set_unattended_password("  secret  ")
        .expect("裁剪后满足 6 位应保存成功");
    assert!(bridge.unattended_password_configured());
    bridge.set_unattended_password("").expect("空串应清空配置");
    assert!(!bridge.unattended_password_configured());
}

/// 验证 `clear_unattended_password_with_operation` 清除密码并在 `UnattendedOnly` 或显式要求时回退至 `PinOnly`。
#[test]
fn clear_unattended_password_with_operation_clears_secret_and_handles_auth_fallback() {
    let bridge = make_bridge();

    // 1. 处于 UnattendedOnly 时即使传入 fallback_to_pin_only=false 也必须自动回退为 PinOnly
    let mut prefs = bridge.ui_preferences();
    prefs.assist_auth_mode = AssistAuthMode::UnattendedOnly;
    bridge.save_ui_preferences(prefs).expect("保存初始验证模式");
    assert!(
        bridge
            .set_unattended_password_with_operation(1, "secret12")
            .expect("带操作 ID 写入应成功")
    );
    assert!(bridge.unattended_password_configured());

    assert!(
        bridge
            .clear_unattended_password_with_operation(2, false)
            .expect("清除事务应同步成功")
    );
    assert!(!bridge.unattended_password_configured());
    assert_eq!(
        bridge.ui_preferences().assist_auth_mode,
        AssistAuthMode::PinOnly
    );

    // 2. 处于 Both 且 fallback_to_pin_only=false 时保留 Both 模式
    let mut prefs = bridge.ui_preferences();
    prefs.assist_auth_mode = AssistAuthMode::Both;
    bridge.save_ui_preferences(prefs).expect("切换至 Both");
    bridge
        .set_unattended_password_with_operation(3, "secret12")
        .expect("写入密码");
    assert!(
        bridge
            .clear_unattended_password_with_operation(4, false)
            .expect("清除事务应同步成功")
    );
    assert!(!bridge.unattended_password_configured());
    assert_eq!(
        bridge.ui_preferences().assist_auth_mode,
        AssistAuthMode::Both
    );

    // 3. 处于 Both 且显式传入 fallback_to_pin_only=true 时同步回退为 PinOnly
    bridge
        .set_unattended_password_with_operation(5, "secret12")
        .expect("再次写入密码");
    assert!(
        bridge
            .clear_unattended_password_with_operation(6, true)
            .expect("显式回退清除事务应同步成功")
    );
    assert!(!bridge.unattended_password_configured());
    assert_eq!(
        bridge.ui_preferences().assist_auth_mode,
        AssistAuthMode::PinOnly
    );
}
