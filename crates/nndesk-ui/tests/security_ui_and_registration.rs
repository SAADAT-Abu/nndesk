//! Issues #32/#33/#34 桌面端注册策略、权限中文映射与安全开关门控回归测试。
//!
//! @author kongweiguang

use nndesk_application::ports::storage::AppSettings;
use nndesk_application::ports::system::{PermissionStatus, PlatformPermissionState};
use nndesk_domain::{AccessMode, DeviceOs, EndpointIdentity};
use nndesk_ui::{
    HostPlatformCapabilities, InMemoryUiBridge, RegistrationError, RegistrationErrorKind,
    RegistrationMode, SessionFeature, UiAppBridge,
    console::{
        account_view::{
            AccountRequestScope, INVITE_REQUIRED_PLACEHOLDER, UNKNOWN_INVITE_PLACEHOLDER,
            account_request_scope_matches, normalize_account_server_url,
            registration_error_guidance, registration_invite_code, registration_mode_clears_invite,
            registration_policy_presentation, validate_registration_submission,
        },
        quick_assist_local::permission_settings_opened_notice_for,
    },
    evaluate_feature_capability, evaluate_host_audio_switch_gates,
    evaluate_host_audio_switch_gates_with_confirmation, localize_permission_label,
    permission_banner_summary, resolve_effective_access_mode, restore_host_audio_switch_disabled,
};

fn sample_caps(missing: Vec<&str>) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: false,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: false,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: false,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: false,
        supports_remote_terminal: false,
        missing_permissions: missing.into_iter().map(str::to_owned).collect(),
    }
}

/// Raw permission keys (like `input_injection`) must never leak into UI strings, and unrelated
/// missing permissions must not pollute HostMute capability reasons.
#[test]
fn permissions_are_localized_and_feature_scoped_without_raw_key_leaks() {
    assert_eq!(
        localize_permission_label("input_injection"),
        "Accessibility (input control) permission"
    );
    assert_eq!(
        localize_permission_label("screen_recording"),
        "Screen recording permission"
    );
    assert_eq!(
        localize_permission_label("system_audio"),
        "System audio recording permission"
    );
    let unknown = localize_permission_label("vendor_custom_key");
    assert_eq!(unknown, "Required system permissions");
    assert!(!unknown.contains("vendor_custom_key"));

    let caps = sample_caps(vec![
        "input_injection",
        "screen_recording",
        "vendor_custom_key",
    ]);

    // HostMute has NO permission dependency: unsupported reason must not mention input/screen permissions.
    let mute =
        evaluate_feature_capability(SessionFeature::HostMute, Some(DeviceOs::MacOs), Some(&caps));
    assert!(!mute.enabled);
    let mute_reason = mute.disabled_reason.expect("mute disabled reason");
    assert!(!mute_reason.contains("input_injection"));
    assert!(!mute_reason.contains("screen_recording"));
    assert!(!mute_reason.contains("Accessibility"));
    assert!(!mute_reason.contains("Screen recording"));
    assert!(!mute_reason.contains("vendor_custom_key"));
    assert!(!mute_reason.contains("Required system permissions"));

    // LockRemoteInput only references input injection permission, localized.
    let lock = evaluate_feature_capability(
        SessionFeature::LockRemoteInput,
        Some(DeviceOs::MacOs),
        Some(&caps),
    );
    assert!(!lock.enabled);
    let lock_reason = lock.disabled_reason.expect("lock disabled reason");
    assert!(lock_reason.contains("Accessibility (input control) permission"));
    assert!(!lock_reason.contains("input_injection"));
    assert!(!lock_reason.contains("Screen recording"));
    assert!(!lock_reason.contains("vendor_custom_key"));

    // SystemAudio references system_audio / screen_recording, not input_injection.
    let audio = evaluate_feature_capability(
        SessionFeature::SystemAudio,
        Some(DeviceOs::MacOs),
        Some(&caps),
    );
    assert!(!audio.enabled);
    let audio_reason = audio.disabled_reason.expect("audio disabled reason");
    assert!(audio_reason.contains("Screen recording permission"));
    assert!(audio_reason.contains("Required system permissions"));
    assert!(!audio_reason.contains("input control"));
    assert!(!audio_reason.contains("input_injection"));
    assert!(!audio_reason.contains("vendor_custom_key"));

    // Supported HostMute stays enabled even when unrelated permissions are missing.
    let supported = HostPlatformCapabilities {
        supports_host_mute: true,
        ..sample_caps(vec!["input_injection"])
    };
    let mute_ok = evaluate_feature_capability(
        SessionFeature::HostMute,
        Some(DeviceOs::MacOs),
        Some(&supported),
    );
    assert!(mute_ok.enabled);
    assert_eq!(mute_ok.disabled_reason, None);

    // Permission banner summary must localize raw keys and unknown keys.
    let state = PlatformPermissionState {
        screen_capture: PermissionStatus::Denied,
        input_injection: PermissionStatus::Denied,
        audio_capture: PermissionStatus::Granted,
        missing_permissions: vec!["input_injection".to_owned(), "vendor_custom_key".to_owned()],
        guidance: Some("请开启 input_injection 与 vendor_custom_key".to_owned()),
    };
    let (summary, primary) = permission_banner_summary(&state).expect("banner summary");
    assert!(summary.contains("Accessibility (input control) permission"));
    assert!(summary.contains("Required system permissions"));
    assert!(!summary.contains("input_injection"));
    assert!(!summary.contains("vendor_custom_key"));
    assert!(!summary.contains("请开启 input_injection"));
    assert_eq!(primary, "input_injection");
}

/// 打开系统权限设置后的提示在 macOS 上包含升级后移除旧 TCC 条目指引且不泄漏内部权限键，其余平台保持原提示。
#[test]
fn permission_settings_opened_notice_guides_macos_upgrade_recovery_without_raw_keys() {
    let mac_notice = permission_settings_opened_notice_for(DeviceOs::MacOs);
    assert!(mac_notice.contains("after an upgrade"));
    assert!(mac_notice.contains("remove the old nnDesk entry"));
    assert!(mac_notice.contains("add and authorize the current app again"));
    assert!(mac_notice.contains("restart nnDesk"));
    for raw_key in [
        "input_injection",
        "screen_capture",
        "screen_recording",
        "audio_capture",
    ] {
        assert!(
            !mac_notice.contains(raw_key),
            "macOS permission notice must not leak internal key {raw_key}: {mac_notice}"
        );
    }

    for os in [DeviceOs::Windows, DeviceOs::Linux, DeviceOs::Unknown] {
        assert_eq!(
            permission_settings_opened_notice_for(os),
            "Opened the system permission settings; it becomes ready automatically once authorized"
        );
    }
}

/// Both mute and restore-on-disconnect switches must be gated by streaming + full control + support.
#[test]
fn host_audio_switches_require_streaming_full_control_and_mute_support() {
    let unconfirmed = evaluate_feature_capability(SessionFeature::HostMute, None, None);
    assert!(unconfirmed.enabled, "旧版未知能力仍保持静音开关兼容行为");
    let unconfirmed_gate = evaluate_host_audio_switch_gates_with_confirmation(
        true,
        true,
        unconfirmed.enabled,
        false,
        false,
        false,
    );
    assert!(unconfirmed_gate.mute_enabled);
    assert!(!unconfirmed_gate.restore_enabled);
    assert!(
        unconfirmed_gate
            .restore_disabled_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("not confirmed yet"))
    );

    let ok = evaluate_host_audio_switch_gates(true, true, true, false, false);
    assert!(ok.mute_enabled && ok.restore_enabled);
    assert_eq!(ok.disabled_reason, None);

    let view_only = evaluate_host_audio_switch_gates(true, false, true, false, false);
    assert!(!view_only.mute_enabled && !view_only.restore_enabled);
    assert!(
        view_only
            .disabled_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("View-only"))
    );
    assert_eq!(
        resolve_effective_access_mode(AccessMode::FullControl, true),
        AccessMode::ViewOnly
    );
    assert_eq!(
        resolve_effective_access_mode(AccessMode::FullControl, false),
        AccessMode::FullControl
    );
    let local_override_gate = evaluate_host_audio_switch_gates(
        true,
        resolve_effective_access_mode(AccessMode::FullControl, true) == AccessMode::FullControl,
        true,
        false,
        false,
    );
    assert!(!local_override_gate.mute_enabled && !local_override_gate.restore_enabled);

    let unsupported = evaluate_host_audio_switch_gates(true, true, false, false, false);
    assert!(!unsupported.mute_enabled && !unsupported.restore_enabled);
    assert!(
        unsupported
            .disabled_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("does not support"))
    );

    let not_streaming = evaluate_host_audio_switch_gates(false, true, true, false, false);
    assert!(!not_streaming.mute_enabled && !not_streaming.restore_enabled);
    assert!(
        not_streaming
            .disabled_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("stream"))
    );

    let mute_pending = evaluate_host_audio_switch_gates(true, true, true, true, false);
    assert!(!mute_pending.mute_enabled);
    assert!(mute_pending.restore_enabled);

    let restore_pending = evaluate_host_audio_switch_gates(true, true, true, false, true);
    assert!(restore_pending.mute_enabled);
    assert!(!restore_pending.restore_enabled);
}

/// The checked value must never make the restore row or its action bypass a closed gate.
#[test]
fn restore_switch_and_action_stay_blocked_when_checked_true() {
    for (scenario, streaming, full_control, supported) in [
        ("pre-streaming", false, true, true),
        ("view-only", true, false, true),
        ("unsupported", true, true, false),
    ] {
        let gate = evaluate_host_audio_switch_gates_with_confirmation(
            streaming,
            full_control,
            supported,
            false,
            false,
            true,
        );
        assert!(!gate.restore_enabled, "{scenario} gate must be closed");
        assert!(
            restore_host_audio_switch_disabled(&gate, true),
            "{scenario}: restore_host_audio=true must not make the switch clickable"
        );
        assert!(
            restore_host_audio_switch_disabled(&gate, false),
            "{scenario}: the shared row/action gate must also block dispatch"
        );
    }

    let allowed =
        evaluate_host_audio_switch_gates_with_confirmation(true, true, true, false, false, true);
    assert!(!restore_host_audio_switch_disabled(&allowed, true));
}

/// Registration policy presentation and client-side validation cover all four states cleanly.
#[test]
fn registration_policy_presentation_and_validation_cover_all_modes() {
    let open = registration_policy_presentation(RegistrationMode::Open);
    assert!(!open.show_invite_code);
    assert!(!open.invite_code_required);
    assert!(!open.submit_blocked);
    assert!(
        open.status_badge
            .is_some_and(|b| b.contains("open registration"))
    );
    assert_eq!(open.notice, None);
    assert!(validate_registration_submission(RegistrationMode::Open, None).is_ok());
    assert!(validate_registration_submission(RegistrationMode::Open, Some("")).is_ok());

    let invite = registration_policy_presentation(RegistrationMode::Invite);
    assert!(invite.show_invite_code);
    assert!(invite.invite_code_required);
    assert!(!invite.submit_blocked);
    assert_eq!(invite.status_badge, Some("Invite registration"));
    assert_eq!(invite.invite_placeholder, INVITE_REQUIRED_PLACEHOLDER);
    assert!(
        invite
            .invite_caption
            .is_some_and(|c| c.contains("administrator")
                && !c.contains("INVITE_CODE")
                && !c.contains(".env"))
    );
    assert!(validate_registration_submission(RegistrationMode::Invite, None).is_err());
    assert!(validate_registration_submission(RegistrationMode::Invite, Some("   ")).is_err());
    assert!(validate_registration_submission(RegistrationMode::Invite, Some("INV-1")).is_ok());

    let closed = registration_policy_presentation(RegistrationMode::Closed);
    assert!(!closed.show_invite_code);
    assert!(closed.submit_blocked);
    assert!(closed.status_badge.is_some_and(|b| b.contains("closed")));
    assert!(
        closed
            .notice
            .is_some_and(|n| n.contains("closed new account registration")
                && n.contains("Existing accounts can sign in directly"))
    );
    assert!(validate_registration_submission(RegistrationMode::Closed, Some("INV-1")).is_err());

    let unknown = registration_policy_presentation(RegistrationMode::Unknown);
    assert!(unknown.show_invite_code);
    assert!(!unknown.invite_code_required);
    assert!(!unknown.submit_blocked);
    assert_eq!(unknown.status_badge, None);
    assert_eq!(unknown.invite_placeholder, UNKNOWN_INVITE_PLACEHOLDER);
    assert!(unknown.invite_placeholder.contains("optional"));
    assert!(validate_registration_submission(RegistrationMode::Unknown, None).is_ok());

    assert_eq!(
        registration_invite_code(RegistrationMode::Open, " SECRET "),
        None
    );
    assert_eq!(
        registration_invite_code(RegistrationMode::Closed, " SECRET "),
        None
    );
    assert_eq!(
        registration_invite_code(RegistrationMode::Invite, " INV-1 "),
        Some("INV-1".to_owned())
    );
    assert_eq!(
        registration_invite_code(RegistrationMode::Unknown, "  "),
        None
    );
    assert!(registration_mode_clears_invite(RegistrationMode::Open));
    assert!(registration_mode_clears_invite(RegistrationMode::Closed));
    assert!(!registration_mode_clears_invite(RegistrationMode::Invite));
    assert!(!registration_mode_clears_invite(RegistrationMode::Unknown));

    assert_eq!(RegistrationMode::parse("open"), RegistrationMode::Open);
    assert_eq!(
        RegistrationMode::parse(" INVITE "),
        RegistrationMode::Invite
    );
    assert_eq!(RegistrationMode::parse("closed"), RegistrationMode::Closed);
    assert_eq!(
        RegistrationMode::parse("anything"),
        RegistrationMode::Unknown
    );
}

/// Structured registration errors map to friendly actionable Chinese guidance without string matching.
#[test]
fn registration_error_classification_maps_to_actionable_guidance() {
    let invite = RegistrationError::new(
        RegistrationErrorKind::InviteCodeInvalid,
        "邀请码无效或缺失（forbidden）",
        Some(30),
    );
    assert_eq!(invite.kind.as_wire(), "invite_code_invalid");
    let invite_guidance = registration_error_guidance(&invite);
    assert!(invite_guidance.contains("invite code"));
    assert!(
        invite_guidance.contains("administrator"),
        "{}",
        invite_guidance
    );
    assert!(!invite_guidance.contains("INVITE_CODE"));
    assert!(invite_guidance.contains("30 s"));
    assert!(!invite_guidance.contains("(forbidden)"));

    let closed = RegistrationError::new(
        RegistrationErrorKind::RegistrationClosed,
        "注册已关闭（forbidden）",
        None,
    );
    assert_eq!(closed.kind.as_wire(), "registration_closed");
    let closed_guidance = registration_error_guidance(&closed);
    assert!(closed_guidance.contains("closed registration"));
    assert!(!closed_guidance.contains("(forbidden)"));

    let other = RegistrationError::other("网络连接失败");
    assert_eq!(registration_error_guidance(&other), "网络连接失败");
    let forbidden = RegistrationError::other("（forbidden）input_injection");
    let sanitized = registration_error_guidance(&forbidden);
    assert!(!sanitized.contains("forbidden"));
    assert!(!sanitized.contains("input_injection"));
    for raw in [
        "inviteCode",
        "raw_error_code",
        "INV-2026",
        "https://desk.example.com/?invite_code=SECRET",
    ] {
        let guidance = registration_error_guidance(&RegistrationError::other(raw));
        assert_eq!(
            guidance,
            "The operation did not complete. Please check the server and account info and retry",
            "raw server token must not be rendered: {raw}"
        );
    }
}

/// Async outcomes are scoped to both normalized URL and form revision, not just a request counter.
#[test]
fn registration_request_scope_rejects_stale_url_and_form_revision() {
    let scope = AccountRequestScope {
        normalized_url: normalize_account_server_url(" https://desk.example.com/ "),
        form_revision: 7,
    };
    assert_eq!(scope.normalized_url, "https://desk.example.com");
    assert!(account_request_scope_matches(
        &scope,
        "https://desk.example.com/",
        7
    ));
    assert!(!account_request_scope_matches(
        &scope,
        "https://other.example.com",
        7
    ));
    assert!(!account_request_scope_matches(
        &scope,
        "https://desk.example.com",
        8
    ));
}

/// In-memory bridge exposes read-only registration policy probe and accepts invite code submission.
#[test]
fn inmemory_bridge_probe_and_invite_registration_work_cleanly() {
    let endpoint = EndpointIdentity::parse("b87e34129900aabbccddfaae").expect("valid endpoint");
    let bridge = InMemoryUiBridge::new(endpoint, Vec::new(), Vec::new(), AppSettings::default());

    let probe = bridge
        .probe_server_registration_policy("https://nndesk.example.com/")
        .expect("probe policy");
    assert_eq!(probe.registration_mode, RegistrationMode::Open);
    assert_eq!(
        probe.relay_url.as_deref(),
        Some("https://nndesk.example.com")
    );
    assert!(!bridge.account_snapshot().signed_in);

    let snapshot = bridge
        .register_account(
            "https://nndesk.example.com",
            "alice",
            "strong-pass-99",
            Some(" INV-2026 "),
        )
        .expect("invite registration succeeds");
    assert!(snapshot.signed_in);
    assert_eq!(snapshot.username.as_deref(), Some("alice"));

    bridge.logout_account().expect("logout");
    let optional = bridge
        .register_account("https://nndesk.example.com", "bob", "strong-pass-99", None)
        .expect("registration without invite also works on open/unknown");
    assert!(optional.signed_in);
    assert_eq!(optional.username.as_deref(), Some("bob"));
}
