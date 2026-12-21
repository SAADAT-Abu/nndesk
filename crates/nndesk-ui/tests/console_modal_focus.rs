//! 主控制台统一 `ConsoleModal` 键盘焦点生命周期集成回归测试：
//! 覆盖全部模态变体的对话框焦点围栏、尾哨兵唯一挂载、统一 IME 守卫的 Escape 路由与选择器快捷键边界。
//!
//! @author kongweiguang

use nndesk_ui::MainConsoleView;

#[test]
fn every_console_modal_variant_participates_in_dialog_focus_containment() {
    let policies = MainConsoleView::console_modal_focus_policies();
    let kinds: Vec<&str> = policies.iter().map(|policy| policy.kind()).collect();
    assert_eq!(
        kinds,
        vec![
            "RenameDevice",
            "RenameLocalDevice",
            "ConfirmDeleteDevice",
            "ConfirmPowerAction",
            "QuickAppPicker",
            "QuickAppManager",
            "PortForward",
            "ConnectLanPeer",
            "ConfirmDisableHostService",
            "ConfirmClearUnattendedPassword",
        ]
    );

    for policy in &policies {
        assert!(
            policy.wraps_dialog_focus(),
            "{} 必须包裹 track_focus + tab_group + Role::Dialog 焦点围栏",
            policy.kind()
        );
        assert!(
            policy.mounts_end_sentinel(),
            "{} 必须挂载唯一的 app_modal_end 尾哨兵",
            policy.kind()
        );
        let wrapper_sentinel = policy.wrapper_mounts_end_sentinel();
        let child_sentinel = policy.child_embeds_end_sentinel();
        assert!(
            wrapper_sentinel ^ child_sentinel,
            "{} 的尾哨兵不得缺失或重复挂载",
            policy.kind()
        );
    }
}

#[test]
fn end_sentinel_ownership_matches_quick_app_child_views() {
    let policies = MainConsoleView::console_modal_focus_policies();
    let policy_for = |kind: &str| {
        policies
            .iter()
            .find(|policy| policy.kind() == kind)
            .expect("missing console modal policy")
    };
    for kind in [
        "RenameDevice",
        "RenameLocalDevice",
        "ConfirmDeleteDevice",
        "ConfirmPowerAction",
        "PortForward",
        "ConnectLanPeer",
        "ConfirmDisableHostService",
        "ConfirmClearUnattendedPassword",
    ] {
        let policy = policy_for(kind);
        assert!(policy.wrapper_mounts_end_sentinel(), "{kind}");
        assert!(!policy.child_embeds_end_sentinel(), "{kind}");
    }

    for kind in ["QuickAppPicker", "QuickAppManager"] {
        let policy = policy_for(kind);
        assert!(!policy.wrapper_mounts_end_sentinel(), "{kind}");
        assert!(policy.child_embeds_end_sentinel(), "{kind}");
    }
}

#[test]
fn all_modals_use_unified_ime_guarded_escape_and_tab_routing() {
    let policies = MainConsoleView::console_modal_focus_policies();
    let policy_for = |kind: &str| {
        policies
            .iter()
            .find(|policy| policy.kind() == kind)
            .expect("missing console modal policy")
    };
    for policy in &policies {
        assert!(
            policy.contains_tab_focus(),
            "{} 必须由 app_keys 统一围栏 Tab/Shift+Tab",
            policy.kind()
        );
        assert!(
            policy.closes_on_escape(),
            "{} 必须由 app_keys 统一处理 Escape 关闭并归还焦点",
            policy.kind()
        );
        assert!(
            policy.guards_escape_ime(),
            "{} 的 Escape 必须受活动输入框 IME 组字状态保护",
            policy.kind()
        );
    }

    let quick_inputs = [
        "quick_app_search",
        "quick_app_name_input",
        "quick_app_path_input",
    ];
    let port_forward_inputs = [
        "pf_rule_name_input",
        "pf_local_port_input",
        "pf_remote_host_input",
        "pf_remote_port_input",
    ];
    for kind in ["QuickAppPicker", "QuickAppManager"] {
        assert_eq!(policy_for(kind).ime_guard_inputs(), quick_inputs, "{kind}");
    }
    for kind in ["RenameDevice", "RenameLocalDevice"] {
        assert_eq!(
            policy_for(kind).ime_guard_inputs(),
            ["rename_device_input"],
            "{kind}"
        );
    }
    assert_eq!(
        policy_for("PortForward").ime_guard_inputs(),
        port_forward_inputs
    );
    assert_eq!(
        policy_for("ConnectLanPeer").ime_guard_inputs(),
        ["lan_connect_credential_input"]
    );
    for kind in [
        "ConfirmDeleteDevice",
        "ConfirmPowerAction",
        "ConfirmDisableHostService",
        "ConfirmClearUnattendedPassword",
    ] {
        assert!(policy_for(kind).ime_guard_inputs().is_empty(), "{kind}");
    }
}

#[test]
fn picker_shortcuts_and_confirm_classification_stay_scoped() {
    let policies = MainConsoleView::console_modal_focus_policies();
    let policy_for = |kind: &str| {
        policies
            .iter()
            .find(|policy| policy.kind() == kind)
            .expect("missing console modal policy")
    };
    for policy in &policies {
        assert_eq!(
            policy.uses_picker_shortcuts(),
            policy.kind() == "QuickAppPicker",
            "{} 的列表快捷键归属错误",
            policy.kind()
        );
    }

    for kind in [
        "ConfirmDeleteDevice",
        "ConfirmPowerAction",
        "ConfirmDisableHostService",
        "ConfirmClearUnattendedPassword",
    ] {
        assert!(policy_for(kind).is_confirm(), "{kind}");
    }
    for kind in [
        "RenameDevice",
        "RenameLocalDevice",
        "QuickAppPicker",
        "QuickAppManager",
        "PortForward",
        "ConnectLanPeer",
    ] {
        assert!(!policy_for(kind).is_confirm(), "{kind}");
    }
}
