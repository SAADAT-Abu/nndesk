//! @author kongweiguang

use nndesk_desktop::host_net_diag::{build_host_peer_capabilities_ext, interactive_app_desktop};
use nndesk_protocol::{
    FEAT_APP_ICONS, FEAT_STANDALONE_APP, FEAT_STANDALONE_INPUT_EPOCH, FEAT_STANDALONE_LIVE_PREVIEW,
    PeerCapabilitiesExtInfo,
};

/// 模拟锁屏仍可宣告协议，但实时权限检查必须拒绝握手。
#[test]
fn supported_protocol_does_not_authorize_locked_desktop() {
    use nndesk_desktop::host_net_diag::standalone_app_authorized_with;
    assert!(!standalone_app_authorized_with(true, || false));
    assert!(standalone_app_authorized_with(true, || true));
    assert!(!standalone_app_authorized_with(false, || panic!(
        "无协议能力时不能检查桌面"
    )));
}

/// 图标与视频能力独立，不能因桌面被锁而禁用目录图标。
#[test]
fn desktop_capabilities_follow_desktop_availability() {
    let message = build_host_peer_capabilities_ext(false, "WGC");
    let info = PeerCapabilitiesExtInfo::from_message(&message).unwrap();
    assert!(info.supports(FEAT_APP_ICONS));
    assert_eq!(
        info.supports(FEAT_STANDALONE_APP),
        interactive_app_desktop()
    );
    assert_eq!(
        info.supports(FEAT_STANDALONE_LIVE_PREVIEW),
        interactive_app_desktop()
    );
    assert_eq!(
        info.supports(FEAT_STANDALONE_INPUT_EPOCH),
        interactive_app_desktop()
    );
}
