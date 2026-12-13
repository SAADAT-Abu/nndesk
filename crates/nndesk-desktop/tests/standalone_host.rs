//! @author kongweiguang

use nndesk_desktop::host_net_diag::{build_host_peer_capabilities_ext, interactive_app_desktop};
use nndesk_protocol::{FEAT_APP_ICONS, FEAT_STANDALONE_APP, PeerCapabilitiesExtInfo};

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
}
