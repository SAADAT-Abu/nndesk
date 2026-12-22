//! 远程协助左卡「本机协助凭证」纯展示模型、凭证合法性校验与「开机自动启动」系统服务托管说明文案外置回归测试。
//!
//! @author kongweiguang

use nndesk_ui::{
    AssistAuthMode, HostServiceStatusSnapshot,
    console::{
        quick_assist_local::{
            DelegatedHostReadiness, LocalAssistCardPresentation, LocalAssistPrimaryAction,
            LocalAssistStatusTone, PAUSED_TICKET_COPY_SUCCESS_NOTICE,
            classify_delegated_host_readiness, copy_guard_rejection_notice,
            describe_local_assist_card, is_valid_share_ticket, is_valid_temporary_pin,
            ticket_copy_guard_rejection_notice,
        },
        settings_view::auto_start_setting_description,
    },
};

const EXPECTED_PAUSED_BANNER_TEXT: &str = "External temporary PINs and the unattended password are paused; only authorized trusted devices can connect to this computer. This computer's ticket only provides the direct address and node identity, with no access authorization";

/// 构造指定字段的后台系统服务状态快照，简化各平台、过渡态与委派激活状态组合测试。
fn host_service_snapshot(
    supported: bool,
    installed: bool,
    running: bool,
    delegated_active: bool,
    starting: bool,
    stopping: bool,
) -> HostServiceStatusSnapshot {
    HostServiceStatusSnapshot {
        supported,
        installed,
        running,
        delegated_active,
        ipc_online: false,
        starting,
        stopping,
        ipc_connection_failed: false,
        desired_config_revision: 0,
        synced_config_revision: 0,
    }
}

/// 验证 `describe_local_assist_card` 在凭证均就绪时 `allow_incoming × AssistAuthMode × unattended_configured`
/// 全部 12 种组合下的状态标签、暂停横幅、凭证操作禁用态、临时 PIN/无人值守槽位与主按钮投影。
#[test]
fn describe_local_assist_card_covers_all_12_combinations() {
    let cases = [
        // 1-2: allow_incoming = true, PinOnly (未设/已设密码表现一致)
        (
            true,
            AssistAuthMode::PinOnly,
            false,
            LocalAssistCardPresentation {
                status_tag: "Accepting connections",
                status_tone: LocalAssistStatusTone::Ready,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: false,
                paused_banner_text: "",
                show_temp_pin_block: true,
                temp_pin_secondary_note: None,
                show_unattended_only_slot: false,
                unattended_only_ready: false,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: false,
                refresh_pin_disabled: false,
                primary_action: LocalAssistPrimaryAction::CopyShareBundle,
                primary_button_label: "Copy share invite",
                primary_button_disabled: false,
            },
        ),
        (
            true,
            AssistAuthMode::PinOnly,
            true,
            LocalAssistCardPresentation {
                status_tag: "Accepting connections",
                status_tone: LocalAssistStatusTone::Ready,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: false,
                paused_banner_text: "",
                show_temp_pin_block: true,
                temp_pin_secondary_note: None,
                show_unattended_only_slot: false,
                unattended_only_ready: false,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: false,
                refresh_pin_disabled: false,
                primary_action: LocalAssistPrimaryAction::CopyShareBundle,
                primary_button_label: "Copy share invite",
                primary_button_disabled: false,
            },
        ),
        // 3-4: allow_incoming = true, UnattendedOnly (未设密码引导前往安全设置 / 已设密码复制协助票据)
        (
            true,
            AssistAuthMode::UnattendedOnly,
            false,
            LocalAssistCardPresentation {
                status_tag: "Password needed",
                status_tone: LocalAssistStatusTone::Warning,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: false,
                paused_banner_text: "",
                show_temp_pin_block: false,
                temp_pin_secondary_note: None,
                show_unattended_only_slot: true,
                unattended_only_ready: false,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: true,
                refresh_pin_disabled: true,
                primary_action: LocalAssistPrimaryAction::GoToSecuritySettings,
                primary_button_label: "Go to security settings",
                primary_button_disabled: false,
            },
        ),
        (
            true,
            AssistAuthMode::UnattendedOnly,
            true,
            LocalAssistCardPresentation {
                status_tag: "Accepting connections",
                status_tone: LocalAssistStatusTone::Ready,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: false,
                paused_banner_text: "",
                show_temp_pin_block: false,
                temp_pin_secondary_note: None,
                show_unattended_only_slot: true,
                unattended_only_ready: true,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: true,
                refresh_pin_disabled: true,
                primary_action: LocalAssistPrimaryAction::CopyTicketOnly,
                primary_button_label: "Copy assist ticket",
                primary_button_disabled: false,
            },
        ),
        // 5-6: allow_incoming = true, Both (临时 PIN 区块附带是否已设无人值守密码补充提示)
        (
            true,
            AssistAuthMode::Both,
            false,
            LocalAssistCardPresentation {
                status_tag: "Accepting connections",
                status_tone: LocalAssistStatusTone::Ready,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: false,
                paused_banner_text: "",
                show_temp_pin_block: true,
                temp_pin_secondary_note: Some("No unattended password set"),
                show_unattended_only_slot: false,
                unattended_only_ready: false,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: false,
                refresh_pin_disabled: false,
                primary_action: LocalAssistPrimaryAction::CopyShareBundle,
                primary_button_label: "Copy share invite",
                primary_button_disabled: false,
            },
        ),
        (
            true,
            AssistAuthMode::Both,
            true,
            LocalAssistCardPresentation {
                status_tag: "Accepting connections",
                status_tone: LocalAssistStatusTone::Ready,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: false,
                paused_banner_text: "",
                show_temp_pin_block: true,
                temp_pin_secondary_note: Some("Unattended password also supported"),
                show_unattended_only_slot: false,
                unattended_only_ready: false,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: false,
                refresh_pin_disabled: false,
                primary_action: LocalAssistPrimaryAction::CopyShareBundle,
                primary_button_label: "Copy share invite",
                primary_button_disabled: false,
            },
        ),
        // 7-12: allow_incoming = false（暂停 PIN/刷新/完整分享；就绪票据仍允许离线寻址复制）
        (
            false,
            AssistAuthMode::PinOnly,
            false,
            LocalAssistCardPresentation {
                status_tag: "Paused",
                status_tone: LocalAssistStatusTone::Muted,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: true,
                paused_banner_text: EXPECTED_PAUSED_BANNER_TEXT,
                show_temp_pin_block: true,
                temp_pin_secondary_note: None,
                show_unattended_only_slot: false,
                unattended_only_ready: false,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: true,
                refresh_pin_disabled: true,
                primary_action: LocalAssistPrimaryAction::CopyShareBundle,
                primary_button_label: "Copy share invite",
                primary_button_disabled: true,
            },
        ),
        (
            false,
            AssistAuthMode::PinOnly,
            true,
            LocalAssistCardPresentation {
                status_tag: "Paused",
                status_tone: LocalAssistStatusTone::Muted,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: true,
                paused_banner_text: EXPECTED_PAUSED_BANNER_TEXT,
                show_temp_pin_block: true,
                temp_pin_secondary_note: None,
                show_unattended_only_slot: false,
                unattended_only_ready: false,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: true,
                refresh_pin_disabled: true,
                primary_action: LocalAssistPrimaryAction::CopyShareBundle,
                primary_button_label: "Copy share invite",
                primary_button_disabled: true,
            },
        ),
        (
            false,
            AssistAuthMode::UnattendedOnly,
            false,
            LocalAssistCardPresentation {
                status_tag: "Paused",
                status_tone: LocalAssistStatusTone::Muted,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: true,
                paused_banner_text: EXPECTED_PAUSED_BANNER_TEXT,
                show_temp_pin_block: false,
                temp_pin_secondary_note: None,
                show_unattended_only_slot: true,
                unattended_only_ready: false,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: true,
                refresh_pin_disabled: true,
                primary_action: LocalAssistPrimaryAction::GoToSecuritySettings,
                primary_button_label: "Go to security settings",
                primary_button_disabled: true,
            },
        ),
        (
            false,
            AssistAuthMode::UnattendedOnly,
            true,
            LocalAssistCardPresentation {
                status_tag: "Paused",
                status_tone: LocalAssistStatusTone::Muted,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: true,
                paused_banner_text: EXPECTED_PAUSED_BANNER_TEXT,
                show_temp_pin_block: false,
                temp_pin_secondary_note: None,
                show_unattended_only_slot: true,
                unattended_only_ready: true,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: true,
                refresh_pin_disabled: true,
                primary_action: LocalAssistPrimaryAction::CopyTicketOnly,
                primary_button_label: "Copy assist ticket",
                primary_button_disabled: true,
            },
        ),
        (
            false,
            AssistAuthMode::Both,
            false,
            LocalAssistCardPresentation {
                status_tag: "Paused",
                status_tone: LocalAssistStatusTone::Muted,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: true,
                paused_banner_text: EXPECTED_PAUSED_BANNER_TEXT,
                show_temp_pin_block: true,
                temp_pin_secondary_note: Some("No unattended password set"),
                show_unattended_only_slot: false,
                unattended_only_ready: false,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: true,
                refresh_pin_disabled: true,
                primary_action: LocalAssistPrimaryAction::CopyShareBundle,
                primary_button_label: "Copy share invite",
                primary_button_disabled: true,
            },
        ),
        (
            false,
            AssistAuthMode::Both,
            true,
            LocalAssistCardPresentation {
                status_tag: "Paused",
                status_tone: LocalAssistStatusTone::Muted,
                host_service_ready: true,
                host_service_banner_text: None,
                show_paused_banner: true,
                paused_banner_text: EXPECTED_PAUSED_BANNER_TEXT,
                show_temp_pin_block: true,
                temp_pin_secondary_note: Some("Unattended password also supported"),
                show_unattended_only_slot: false,
                unattended_only_ready: false,
                show_credential_initializing_hint: false,
                copy_ticket_disabled: false,
                copy_pin_disabled: true,
                refresh_pin_disabled: true,
                primary_action: LocalAssistPrimaryAction::CopyShareBundle,
                primary_button_label: "Copy share invite",
                primary_button_disabled: true,
            },
        ),
    ];

    let local_host = HostServiceStatusSnapshot::default();
    for (allow_incoming, auth_mode, unattended_configured, expected) in cases {
        let actual = describe_local_assist_card(
            allow_incoming,
            auth_mode,
            unattended_configured,
            true,
            true,
            &local_host,
        );
        assert_eq!(
            actual, expected,
            "allow_incoming={allow_incoming}, auth_mode={auth_mode:?}, unattended_configured={unattended_configured}"
        );
    }
}

/// 验证 6 位临时验证码与协助票据的格式校验能准确拒绝占位文本、空白与未就绪字符串。
#[test]
fn credential_validators_reject_placeholders_and_accept_ready_values() {
    assert!(is_valid_temporary_pin("000000"));
    assert!(is_valid_temporary_pin("847291"));
    for invalid_pin in [
        "",
        "------",
        "12345",
        "1234567",
        "12345a",
        " 12345",
        "１２３４５６",
    ] {
        assert!(
            !is_valid_temporary_pin(invalid_pin),
            "placeholder or invalid PIN must be rejected: {invalid_pin:?}"
        );
    }

    assert!(is_valid_share_ticket("nnd1:local0000"));
    assert!(is_valid_share_ticket("  nnd1:abc  "));
    assert!(is_valid_share_ticket("abcdefgh"));
    for invalid_ticket in [
        "",
        "   ",
        "------",
        "---",
        "nnd1:ab...cd",
        "nnd1:ab…cd",
        "正在生成...",
        "short",
    ] {
        assert!(
            !is_valid_share_ticket(invalid_ticket),
            "placeholder or invalid ticket must be rejected: {invalid_ticket:?}"
        );
    }
}

/// 验证临时验证码或协助票据未就绪（如占位符 `"------"` / 无效票据）时禁用复制与分享动作，同时保持前往安全设置按钮可用。
#[test]
fn unready_credentials_disable_copy_and_share_while_keeping_security_settings_enabled() {
    let pin_ready = is_valid_temporary_pin("------");
    let ticket_ready = is_valid_share_ticket("------");
    assert!(!pin_ready);
    assert!(!ticket_ready);

    let local_host = HostServiceStatusSnapshot::default();

    // PinOnly：仅 PIN 未就绪时禁用复制 PIN 与复制分享口令，显示初始化提示，保留票据复制与手动刷新 PIN
    let pin_pending = describe_local_assist_card(
        true,
        AssistAuthMode::PinOnly,
        false,
        pin_ready,
        true,
        &local_host,
    );
    assert!(pin_pending.show_credential_initializing_hint);
    assert!(!pin_pending.copy_ticket_disabled);
    assert!(pin_pending.copy_pin_disabled);
    assert!(!pin_pending.refresh_pin_disabled);
    assert_eq!(
        pin_pending.primary_action,
        LocalAssistPrimaryAction::CopyShareBundle
    );
    assert!(pin_pending.primary_button_disabled);

    // PinOnly：仅票据未就绪时禁用复制票据与复制分享口令，不误弹 PIN 初始化提示
    let ticket_pending = describe_local_assist_card(
        true,
        AssistAuthMode::PinOnly,
        false,
        true,
        ticket_ready,
        &local_host,
    );
    assert!(!ticket_pending.show_credential_initializing_hint);
    assert!(ticket_pending.copy_ticket_disabled);
    assert!(!ticket_pending.copy_pin_disabled);
    assert!(!ticket_pending.refresh_pin_disabled);
    assert!(ticket_pending.primary_button_disabled);

    // Both：PIN 与票据均未就绪时禁用复制与分享，仍允许手动刷新 PIN
    let both_pending = describe_local_assist_card(
        true,
        AssistAuthMode::Both,
        true,
        pin_ready,
        is_valid_share_ticket("nnd1:ab...cd"),
        &local_host,
    );
    assert!(both_pending.show_credential_initializing_hint);
    assert!(both_pending.copy_ticket_disabled);
    assert!(both_pending.copy_pin_disabled);
    assert!(!both_pending.refresh_pin_disabled);
    assert!(both_pending.primary_button_disabled);

    // UnattendedOnly + 已设密码：不依赖临时 PIN，但票据未就绪时禁用复制票据，票据就绪后立即恢复可用
    let unattended_waiting_ticket = describe_local_assist_card(
        true,
        AssistAuthMode::UnattendedOnly,
        true,
        pin_ready,
        ticket_ready,
        &local_host,
    );
    assert!(!unattended_waiting_ticket.show_credential_initializing_hint);
    assert!(unattended_waiting_ticket.copy_ticket_disabled);
    assert!(unattended_waiting_ticket.copy_pin_disabled);
    assert!(unattended_waiting_ticket.refresh_pin_disabled);
    assert_eq!(
        unattended_waiting_ticket.primary_action,
        LocalAssistPrimaryAction::CopyTicketOnly
    );
    assert!(unattended_waiting_ticket.primary_button_disabled);

    let unattended_ready_without_pin = describe_local_assist_card(
        true,
        AssistAuthMode::UnattendedOnly,
        true,
        pin_ready,
        true,
        &local_host,
    );
    assert!(!unattended_ready_without_pin.copy_ticket_disabled);
    assert!(!unattended_ready_without_pin.primary_button_disabled);

    // UnattendedOnly + 未设密码：即便票据与 PIN 均未就绪，「前往安全设置」主按钮仍必须保持可点击
    let goto_settings = describe_local_assist_card(
        true,
        AssistAuthMode::UnattendedOnly,
        false,
        pin_ready,
        ticket_ready,
        &local_host,
    );
    assert!(!goto_settings.show_credential_initializing_hint);
    assert!(goto_settings.copy_ticket_disabled);
    assert!(goto_settings.copy_pin_disabled);
    assert!(goto_settings.refresh_pin_disabled);
    assert_eq!(
        goto_settings.primary_action,
        LocalAssistPrimaryAction::GoToSecuritySettings
    );
    assert!(
        !goto_settings.primary_button_disabled,
        "前往安全设置不受凭证占位态阻塞"
    );

    // 暂停外部接入时同样禁用「前往安全设置」且不展示初始化提示
    let paused_goto = describe_local_assist_card(
        false,
        AssistAuthMode::UnattendedOnly,
        false,
        pin_ready,
        ticket_ready,
        &local_host,
    );
    assert!(!paused_goto.show_credential_initializing_hint);
    assert!(paused_goto.primary_button_disabled);
}

/// 验证委派模式与非委派本地模式下的左卡状态徽章、横幅提示与复制/刷新门禁：
/// 委派未就绪（离线、停用中、已卸载、连接/同步中、断连/端点校验拒绝）绝不虚报「可被接入」或放行陈旧凭证复制。
#[test]
fn delegated_host_readiness_gates_status_and_copy_actions_honestly() {
    // 1. 非委派本地模式（即使服务已安装但未激活委派）：桌面进程自行承载连接，「可被接入」且允许复制
    let non_delegated_installed = host_service_snapshot(true, true, true, false, false, false);
    assert_eq!(
        classify_delegated_host_readiness(&non_delegated_installed),
        DelegatedHostReadiness::NotDelegated
    );
    assert_eq!(
        copy_guard_rejection_notice(true, &non_delegated_installed),
        None
    );
    let local_card = describe_local_assist_card(
        true,
        AssistAuthMode::PinOnly,
        false,
        true,
        true,
        &non_delegated_installed,
    );
    assert_eq!(local_card.status_tag, "Accepting connections");
    assert_eq!(local_card.status_tone, LocalAssistStatusTone::Ready);
    assert!(local_card.host_service_ready);
    assert_eq!(local_card.host_service_banner_text, None);
    assert!(!local_card.copy_ticket_disabled);
    assert!(!local_card.copy_pin_disabled);
    assert!(!local_card.refresh_pin_disabled);
    assert!(!local_card.primary_button_disabled);

    // 2. 委派已就绪（运行中 + IPC 在线 + 配置修订已收敛）：恢复「可被接入」并允许复制
    let delegated_ready = HostServiceStatusSnapshot {
        ipc_online: true,
        desired_config_revision: 4,
        synced_config_revision: 4,
        ..host_service_snapshot(true, true, true, true, false, false)
    };
    assert_eq!(
        classify_delegated_host_readiness(&delegated_ready),
        DelegatedHostReadiness::Ready
    );
    assert_eq!(copy_guard_rejection_notice(true, &delegated_ready), None);
    let ready_card = describe_local_assist_card(
        true,
        AssistAuthMode::Both,
        true,
        true,
        true,
        &delegated_ready,
    );
    assert_eq!(ready_card.status_tag, "Accepting connections");
    assert_eq!(ready_card.status_tone, LocalAssistStatusTone::Ready);
    assert!(ready_card.host_service_ready);
    assert_eq!(ready_card.host_service_banner_text, None);
    assert!(!ready_card.copy_ticket_disabled);
    assert!(!ready_card.copy_pin_disabled);
    assert!(!ready_card.primary_button_disabled);

    // 3. 委派离线态（服务已停止 / 停用中 / 已卸载待重启）
    let offline_cases = [
        (
            "stopped",
            host_service_snapshot(true, true, false, true, false, false),
        ),
        (
            "stopping",
            host_service_snapshot(true, true, false, true, false, true),
        ),
        (
            "uninstalled_while_delegated",
            host_service_snapshot(true, false, false, true, false, false),
        ),
    ];
    for (name, snap) in offline_cases {
        assert_eq!(
            classify_delegated_host_readiness(&snap),
            DelegatedHostReadiness::Offline,
            "case={name}"
        );
        assert!(
            copy_guard_rejection_notice(true, &snap).is_some(),
            "case={name} 必须阻断点击复制"
        );
        let card =
            describe_local_assist_card(true, AssistAuthMode::PinOnly, false, true, true, &snap);
        assert_ne!(
            card.status_tag, "Accepting connections",
            "case={name} 禁止虚报可被接入"
        );
        assert_eq!(card.status_tag, "Service offline", "case={name}");
        assert_eq!(card.status_tone, LocalAssistStatusTone::Warning);
        assert!(!card.host_service_ready);
        assert!(card.host_service_banner_text.is_some());
        assert!(card.copy_ticket_disabled);
        assert!(card.copy_pin_disabled);
        assert!(card.refresh_pin_disabled);
        assert!(card.primary_button_disabled);
    }

    // 4. 委派断开 / 端点校验拒绝态（EndpointRejected 与 IPC 断连均置位 ipc_connection_failed）
    let disconnected_or_rejected = HostServiceStatusSnapshot {
        ipc_connection_failed: true,
        ..host_service_snapshot(true, true, true, true, false, false)
    };
    assert_eq!(
        classify_delegated_host_readiness(&disconnected_or_rejected),
        DelegatedHostReadiness::Disconnected
    );
    assert!(copy_guard_rejection_notice(true, &disconnected_or_rejected).is_some());
    for auth_mode in [
        AssistAuthMode::PinOnly,
        AssistAuthMode::Both,
        AssistAuthMode::UnattendedOnly,
    ] {
        let card = describe_local_assist_card(
            true,
            auth_mode,
            true,
            true,
            true,
            &disconnected_or_rejected,
        );
        assert_eq!(
            card.status_tag, "Service disconnected",
            "auth_mode={auth_mode:?}"
        );
        assert_eq!(card.status_tone, LocalAssistStatusTone::Warning);
        assert!(!card.host_service_ready);
        assert!(card.host_service_banner_text.is_some());
        assert!(card.copy_ticket_disabled);
        assert!(card.copy_pin_disabled);
        assert!(card.refresh_pin_disabled);
        assert!(card.primary_button_disabled);
    }

    // 5. 委派连接/启动/配置同步中
    let connecting_cases = [
        (
            "starting",
            host_service_snapshot(true, true, true, true, true, false),
        ),
        (
            "connecting_or_restarting",
            host_service_snapshot(true, true, true, true, false, false),
        ),
        (
            "syncing_config_revision",
            HostServiceStatusSnapshot {
                ipc_online: true,
                desired_config_revision: 5,
                synced_config_revision: 4,
                ..host_service_snapshot(true, true, true, true, false, false)
            },
        ),
    ];
    for (name, snap) in connecting_cases {
        assert_eq!(
            classify_delegated_host_readiness(&snap),
            DelegatedHostReadiness::Connecting,
            "case={name}"
        );
        assert!(copy_guard_rejection_notice(true, &snap).is_some());
        let card = describe_local_assist_card(
            true,
            AssistAuthMode::UnattendedOnly,
            true,
            true,
            true,
            &snap,
        );
        assert_eq!(card.status_tag, "Connecting to service", "case={name}");
        assert_eq!(card.status_tone, LocalAssistStatusTone::Muted);
        assert!(!card.host_service_ready);
        assert!(card.host_service_banner_text.is_some());
        assert!(card.copy_ticket_disabled);
        assert!(card.copy_pin_disabled);
        assert!(card.refresh_pin_disabled);
        assert!(card.primary_button_disabled);
    }

    // 6. 委派未就绪且尚未设置无人值守密码：严禁复制票据，但保留「前往安全设置」导航入口可用
    let goto_while_offline = describe_local_assist_card(
        true,
        AssistAuthMode::UnattendedOnly,
        false,
        true,
        true,
        &disconnected_or_rejected,
    );
    assert_eq!(goto_while_offline.status_tag, "Service disconnected");
    assert!(goto_while_offline.copy_ticket_disabled);
    assert_eq!(
        goto_while_offline.primary_action,
        LocalAssistPrimaryAction::GoToSecuritySettings
    );
    assert!(!goto_while_offline.primary_button_disabled);

    // 7. 入站主动暂停时优先展示「已暂停」，不叠加重复服务横幅
    let paused_while_disconnected = describe_local_assist_card(
        false,
        AssistAuthMode::PinOnly,
        false,
        true,
        true,
        &disconnected_or_rejected,
    );
    assert_eq!(paused_while_disconnected.status_tag, "Paused");
    assert!(paused_while_disconnected.show_paused_banner);
    assert_eq!(paused_while_disconnected.host_service_banner_text, None);
    assert!(paused_while_disconnected.copy_ticket_disabled);
    assert!(paused_while_disconnected.copy_pin_disabled);
    assert!(paused_while_disconnected.primary_button_disabled);
    assert!(copy_guard_rejection_notice(false, &delegated_ready).is_some());
}

/// 验证暂停外部接入只放开就绪票据的离线寻址复制，PIN/刷新/完整分享及陈旧缓存复制仍严格受阻。
#[test]
fn paused_access_allows_only_ready_ticket_copy_and_blocks_stale_credentials() {
    let local_ready = HostServiceStatusSnapshot::default();
    for ticket_ready in [false, true] {
        let card = describe_local_assist_card(
            false,
            AssistAuthMode::Both,
            true,
            true,
            ticket_ready,
            &local_ready,
        );
        assert_eq!(card.status_tag, "Paused");
        assert!(card.show_paused_banner);
        assert_eq!(card.paused_banner_text, EXPECTED_PAUSED_BANNER_TEXT);
        assert!(card.paused_banner_text.contains("with no access auth"));
        assert_eq!(card.copy_ticket_disabled, !ticket_ready);
        assert!(card.copy_pin_disabled);
        assert!(card.refresh_pin_disabled);
        assert!(card.primary_button_disabled);
    }

    assert_eq!(ticket_copy_guard_rejection_notice(&local_ready), None);
    assert!(copy_guard_rejection_notice(false, &local_ready).is_some());
    assert!(
        PAUSED_TICKET_COPY_SUCCESS_NOTICE
            .contains("only for addressing trusted/same-account devices")
    );
    assert!(PAUSED_TICKET_COPY_SUCCESS_NOTICE.contains("external access is currently paused"));

    let delegated_ready = HostServiceStatusSnapshot {
        ipc_online: true,
        desired_config_revision: 3,
        synced_config_revision: 3,
        ..host_service_snapshot(true, true, true, true, false, false)
    };
    assert_eq!(ticket_copy_guard_rejection_notice(&delegated_ready), None);

    let unavailable = [
        host_service_snapshot(true, true, false, true, false, false),
        host_service_snapshot(true, true, true, true, true, false),
        HostServiceStatusSnapshot {
            ipc_connection_failed: true,
            ..host_service_snapshot(true, true, true, true, false, false)
        },
        HostServiceStatusSnapshot {
            ipc_online: true,
            desired_config_revision: 4,
            synced_config_revision: 3,
            ..host_service_snapshot(true, true, true, true, false, false)
        },
    ];
    for snapshot in unavailable {
        assert!(
            ticket_copy_guard_rejection_notice(&snapshot).is_some(),
            "委派未就绪时不得复制陈旧票据：{snapshot:?}"
        );
        let card = describe_local_assist_card(
            false,
            AssistAuthMode::PinOnly,
            false,
            true,
            true,
            &snapshot,
        );
        assert!(card.copy_ticket_disabled);
        assert!(card.copy_pin_disabled);
        assert!(card.refresh_pin_disabled);
        assert!(card.primary_button_disabled);
    }
}

/// 验证「开机自动启动」设置行描述仅在受支持、已安装、运行中、非启停过渡且委派模式已激活时切换为托管文案。
#[test]
fn auto_start_setting_description_distinguishes_running_host_service() {
    const DELEGATED_DESC: &str = "Start the console automatically at system login (the background host is kept resident by the system service)";
    const NORMAL_DESC: &str =
        "Start nnDesk automatically at system login, keeping the device online and reachable";

    let fully_active = host_service_snapshot(true, true, true, true, false, false);
    assert_eq!(
        auto_start_setting_description(&fully_active),
        DELEGATED_DESC
    );

    let cases = [
        (
            "unsupported",
            host_service_snapshot(false, true, true, true, false, false),
        ),
        (
            "not_installed",
            host_service_snapshot(true, false, true, true, false, false),
        ),
        (
            "not_running",
            host_service_snapshot(true, true, false, true, false, false),
        ),
        (
            "starting",
            host_service_snapshot(true, true, true, true, true, false),
        ),
        (
            "stopping",
            host_service_snapshot(true, true, true, true, false, true),
        ),
        (
            "delegated_inactive_needs_restart",
            host_service_snapshot(true, true, true, false, false, false),
        ),
    ];
    for (name, snapshot) in cases {
        assert_eq!(
            auto_start_setting_description(&snapshot),
            NORMAL_DESC,
            "case={name} must use normal auto-start description"
        );
    }
}
