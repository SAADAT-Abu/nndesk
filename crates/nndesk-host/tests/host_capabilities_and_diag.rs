//! 无头被控端（`nndesk-host`）扩展能力声明、采集后端标签与零阻塞网络环境快照回归测试。
//!
//! @author kongweiguang

use nndesk_application::AuthMethod;
use nndesk_host::{
    fs_browser::list_directory_with_guard_blocking,
    host_file_security::build_headless_file_access_guard,
    host_net_diag::{
        HOST_EXT_FEATURE_BITS, build_host_peer_capabilities_ext,
        default_platform_capture_backend_label, interactive_app_desktop,
        peer_supports_live_preview, read_local_net_env_fast,
    },
};
use nndesk_infrastructure::FileAccessOperation;
use nndesk_protocol::{
    FEAT_APPS_CATALOG_V2, FEAT_DIAG_PROBE, FEAT_MOBILE_VIEWPORT_FIT, FEAT_REMOTE_FILE_OFFER,
    FEAT_STANDALONE_APP, FEAT_STANDALONE_APP_CATALOG, FEAT_STANDALONE_INPUT_EPOCH,
    FEAT_STANDALONE_LIVE_PREVIEW, FEAT_WEBRTC_SIGNAL, FileBrowserFrame, PeerCapabilitiesExtInfo,
};

/// 仅 Windows 交互桌面可宣告独立应用与目录能力，其余位必须完整，切换编码器也不能改变协议能力。
#[test]
fn headless_host_capabilities_ext_and_fast_net_env_are_consistent() {
    let backend = default_platform_capture_backend_label();
    assert!(!backend.is_empty());

    let hw_msg = build_host_peer_capabilities_ext(true, backend);
    let hw_info = PeerCapabilitiesExtInfo::from_message(&hw_msg).expect("PeerCapabilitiesExt");
    let interactive = cfg!(windows) && interactive_app_desktop();
    assert_eq!(hw_info.supports(FEAT_STANDALONE_APP), interactive);
    assert_eq!(hw_info.supports(FEAT_STANDALONE_APP_CATALOG), interactive);
    assert_eq!(hw_info.supports(FEAT_STANDALONE_LIVE_PREVIEW), interactive);
    assert_eq!(hw_info.supports(FEAT_STANDALONE_INPUT_EPOCH), interactive);
    assert_eq!(
        hw_info.feature_bits
            | FEAT_STANDALONE_APP
            | FEAT_STANDALONE_APP_CATALOG
            | FEAT_STANDALONE_LIVE_PREVIEW
            | FEAT_STANDALONE_INPUT_EPOCH,
        HOST_EXT_FEATURE_BITS
    );
    assert!(hw_info.supports(nndesk_protocol::FEAT_APP_ICONS));
    assert!(hw_info.hw_encode);
    assert_eq!(hw_info.capture_backend, backend);
    for bit in [
        FEAT_DIAG_PROBE,
        FEAT_REMOTE_FILE_OFFER,
        FEAT_MOBILE_VIEWPORT_FIT,
        FEAT_APPS_CATALOG_V2,
        FEAT_WEBRTC_SIGNAL,
    ] {
        assert!(hw_info.supports(bit));
    }

    let sw_msg = build_host_peer_capabilities_ext(false, backend);
    let sw_info = PeerCapabilitiesExtInfo::from_message(&sw_msg).expect("PeerCapabilitiesExt");
    assert_eq!(sw_info.feature_bits, hw_info.feature_bits);
    assert!(!sw_info.hw_encode);

    let env = read_local_net_env_fast();
    assert!(env.missing_permissions.is_empty());
}

/// 只有握手期确实宣告实时预览位的主控端才免于旧版降级重建，旧端或缺失能力按旧版处理。
#[test]
fn handshake_capabilities_select_legacy_recovery_without_misclassifying_new_viewers() {
    let live = PeerCapabilitiesExtInfo {
        feature_bits: FEAT_STANDALONE_APP | FEAT_STANDALONE_LIVE_PREVIEW,
        hw_encode: true,
        capture_backend: "DXGI".into(),
    };
    let legacy = PeerCapabilitiesExtInfo {
        feature_bits: FEAT_STANDALONE_APP,
        hw_encode: true,
        capture_backend: "DXGI".into(),
    };
    assert!(peer_supports_live_preview(Some(&live)));
    assert!(!peer_supports_live_preview(Some(&legacy)));
    assert!(!peer_supports_live_preview(None));
}

#[test]
fn headless_file_access_guard_protects_config_secrets_and_filters_fs_browser_listing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config_root = temp.path().join("host-root");
    let downloads = config_root.join("downloads");
    std::fs::create_dir_all(&downloads).expect("create downloads");
    let vault_path = config_root.join("vault.toml");
    let key_path = config_root.join("local_vault.key");
    let settings_path = config_root.join("settings.toml");
    let safe_file = downloads.join("readme.txt");
    std::fs::write(&vault_path, b"vault").expect("vault");
    std::fs::write(&key_path, b"key").expect("key");
    std::fs::write(&settings_path, b"settings").expect("settings");
    std::fs::write(&safe_file, b"ok").expect("safe");

    let guard = build_headless_file_access_guard(
        Some(&config_root),
        &downloads,
        false,
        AuthMethod::TrustedPeerKey,
        true,
    );
    assert!(
        guard
            .authorize(&vault_path, FileAccessOperation::ReadDownload)
            .is_err()
    );
    assert!(
        guard
            .authorize(&key_path, FileAccessOperation::ReadDownload)
            .is_err()
    );
    assert!(
        guard
            .authorize(&settings_path, FileAccessOperation::WriteUpload)
            .is_err()
    );
    assert!(
        guard
            .authorize(&safe_file, FileAccessOperation::ReadDownload)
            .is_ok()
    );

    let listing =
        list_directory_with_guard_blocking(&config_root.to_string_lossy(), Some(guard.as_ref()));
    match listing {
        FileBrowserFrame::DirListing { entries, error, .. } => {
            assert!(error.is_none());
            let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
            assert!(names.contains(&"downloads"));
            assert!(!names.contains(&"vault.toml"));
            assert!(!names.contains(&"local_vault.key"));
            assert!(!names.contains(&"settings.toml"));
        }
        other => panic!("expected DirListing, got {other:?}"),
    }
}
/// 模拟锁屏仍可宣告协议，但实时权限检查必须拒绝握手。
#[test]
fn supported_protocol_does_not_authorize_locked_desktop() {
    use nndesk_host::host_net_diag::standalone_app_authorized_with;
    assert!(!standalone_app_authorized_with(true, || false));
    assert!(standalone_app_authorized_with(true, || true));
    assert!(!standalone_app_authorized_with(false, || panic!(
        "无协议能力时不能检查桌面"
    )));
}
