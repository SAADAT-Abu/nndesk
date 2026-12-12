//! @author kongweiguang

use super::*;

/// 副屏重置必须保留另两条序列及解码门禁，未知来源则全部失效。
#[test]
fn only_unknown_resets_invalidate_all_displays() {
    let mut primary = ViewerFrameRecoveryGate::new();
    let mut secondary = HashMap::from([(2, ViewerFrameRecoveryGate::new())]);
    let mut sequences = DisplayWireSeqTracker::new();
    for display in 0..3 {
        sequences.observe(display, 42);
    }
    let now = Instant::now();
    assert!(recover_stream(
        Some(1),
        0,
        &mut primary,
        &mut secondary,
        &mut sequences,
        1,
        now
    ));
    assert!(!primary.is_awaiting_idr());
    assert!(secondary[&1].is_awaiting_idr());
    assert!(!secondary[&2].is_awaiting_idr());
    assert_eq!(sequences.last_seq(0), Some(42));
    assert_eq!(sequences.last_seq(1), None);
    assert_eq!(sequences.last_seq(2), Some(42));
    assert!(recover_stream(
        None,
        0,
        &mut primary,
        &mut secondary,
        &mut sequences,
        1,
        now
    ));
    assert!(primary.is_awaiting_idr());
    assert!(secondary[&2].is_awaiting_idr());
    assert_eq!(sequences.last_seq(0), None);
    assert_eq!(sequences.last_seq(2), None);
}
