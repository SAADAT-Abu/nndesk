//! @author kongweiguang

use nndesk_domain::stream::{MIN_STREAM_BITRATE_KBPS, all_displays_idle, display_bitrate_kbps};

/// 扩缩容始终从连接总量重算，不能重复折半或向每屏广播全额。
#[test]
fn shared_link_budget_and_idle_consensus() {
    assert_eq!(display_bitrate_kbps(0, 2), 0);
    for count in [1, 2, 3, 5, 2, 1] {
        let rate = display_bitrate_kbps(3251, count);
        assert_eq!(rate, 3251 / count as u32);
    }
    assert_eq!(display_bitrate_kbps(512, 5), MIN_STREAM_BITRATE_KBPS);
    assert!(!all_displays_idle(true, [true, false].into_iter()));
    assert!(!all_displays_idle(false, [true].into_iter()));
    assert!(all_displays_idle(true, [true, true].into_iter()));
    assert!(all_displays_idle(true, std::iter::empty()));
}
