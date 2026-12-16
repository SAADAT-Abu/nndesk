//! 240ms 快照轮询与解码帧推送顺序回归测试：
//! 验证任何最新帧到达时都会先同步会话快照（阶段/代次），再推入画布帧，
//! 从而不会出现“新代次首帧先落槽、旧阶段快照随后清空新鲜帧”的竞态擦除。
//!
//! @author kongweiguang

use nndesk_application::ports::media::{DecodedFrame, PixelFormat};
use nndesk_desktop::viewer_session::{
    SNAPSHOT_POLL_INTERVAL_MS, should_sync_snapshot_before_frame,
};
use nndesk_domain::SessionPhase;
use nndesk_ui::{VideoFrameStore, session::should_clear_frame_store_for_snapshot};

fn test_frame(frame_seq: u64, fill: u8) -> DecodedFrame {
    DecodedFrame {
        frame_seq,
        capture_timestamp_us: frame_seq,
        decode_time_us: 1,
        width: 2,
        height: 2,
        stride: 8,
        pixel_format: PixelFormat::Bgra8,
        data: vec![fill; 16],
    }
}

/// 回归测试：最新帧存在时即使距上次快照不足 240ms 也必须先同步快照；
/// 按“先应用快照清理旧代残帧、再推入新代首帧”的顺序执行后新帧完整存活。
#[test]
fn snapshot_syncs_before_frame_push_even_within_poll_interval() {
    assert_eq!(SNAPSHOT_POLL_INTERVAL_MS, 240);
    assert!(should_sync_snapshot_before_frame(false, true, 0));
    assert!(should_sync_snapshot_before_frame(false, true, 239));
    assert!(!should_sync_snapshot_before_frame(false, false, 239));
    assert!(should_sync_snapshot_before_frame(false, false, 240));
    assert!(should_sync_snapshot_before_frame(true, false, 0));

    // 模拟旧代次残余帧仍在画布，首帧到达时快照尚未切换：若先推帧后清空会擦掉新帧。
    let mut store = VideoFrameStore::default();
    store
        .push_decoded_frame(&test_frame(1, 1))
        .expect("push old frame");
    assert!(store.current_image().is_some());

    // 先同步新代次 Streaming 快照：清理旧代残帧；再推入新代首帧后必须存活。
    assert!(should_clear_frame_store_for_snapshot(
        false,
        SessionPhase::NegotiatingStream,
        SessionPhase::Streaming
    ));
    store.clear();
    store
        .push_decoded_frame_owned(test_frame(2, 2))
        .expect("push fresh frame after snapshot sync");
    assert_eq!(store.last_frame_seq(), 2);
    assert!(store.current_image().is_some());
}
