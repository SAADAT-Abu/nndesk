//! 桌面被控端音频采集→发送帧队列回归测试：满队列丢弃最旧帧、保留最新帧并显式计数。
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_channel::bounded;
use nndesk_application::ports::media::AudioFrame;
use tokio::sync::Notify;

use super::push_frame_drop_oldest;

fn frame(seq: u32) -> AudioFrame {
    AudioFrame {
        seq,
        timestamp_us: 0,
        sample_rate: 48_000,
        channels: 2,
        frame_ms: 10,
        payload: vec![seq as u8],
    }
}

/// 验证 `push_frame_drop_oldest` 在容量 2 下连续推入 3 帧时丢弃最旧 seq=1，
/// 保留 seq=2/3 并累计 1 次丢弃。
#[test]
fn desktop_host_audio_queue_drops_oldest_and_counts_explicitly() {
    let (tx, rx) = bounded::<AudioFrame>(2);
    let rx_for_drop = rx.clone();
    let dropped = AtomicU64::new(0);
    let notify = Notify::new();

    assert!(push_frame_drop_oldest(
        &tx,
        &rx_for_drop,
        frame(1),
        &dropped,
        &notify
    ));
    assert!(push_frame_drop_oldest(
        &tx,
        &rx_for_drop,
        frame(2),
        &dropped,
        &notify
    ));
    assert!(push_frame_drop_oldest(
        &tx,
        &rx_for_drop,
        frame(3),
        &dropped,
        &notify
    ));

    assert_eq!(dropped.load(Ordering::Relaxed), 1);
    assert_eq!(rx.try_recv().expect("seq2").seq, 2);
    assert_eq!(rx.try_recv().expect("seq3").seq, 3);
    assert!(rx.try_recv().is_err());
}
