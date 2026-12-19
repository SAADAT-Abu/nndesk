//! 无头被控端音频发送泵帧队列回归测试：满队列丢弃最旧帧、保留最新帧并显式计数。
//!
//! @author kongweiguang

use nndesk_application::ports::media::AudioFrame;

use super::HeadlessAudioFrameQueue;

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

/// 验证 `HeadlessAudioFrameQueue` 在容量 2 下连续推入 3 帧时丢弃最旧 seq=1，
/// 保留 seq=2/3 且 `dropped_frames` 精确累计为 1。
#[test]
fn headless_audio_frame_queue_drops_oldest_and_counts_explicitly() {
    let queue = HeadlessAudioFrameQueue::new(2);
    queue.push_drop_oldest(frame(1));
    queue.push_drop_oldest(frame(2));
    queue.push_drop_oldest(frame(3));

    assert_eq!(queue.dropped_frames(), 1);
    assert_eq!(queue.pop_frame_or_closed().0.expect("seq2").seq, 2);
    assert_eq!(queue.pop_frame_or_closed().0.expect("seq3").seq, 3);
    assert_eq!(queue.pop_frame_or_closed(), (None, false));
    assert_eq!(queue.dropped_frames(), 1);
}

/// 采集线程退出后，已缓冲帧仍可按顺序排空，之后同一锁快照必须观察到 empty + closed。
#[test]
fn headless_audio_frame_queue_close_drains_then_is_observable() {
    let queue = HeadlessAudioFrameQueue::new(2);
    queue.push_drop_oldest(frame(1));
    queue.close();

    let (frame, closed) = queue.pop_frame_or_closed();
    assert!(closed);
    assert_eq!(frame.expect("buffered frame").seq, 1);
    assert_eq!(queue.pop_frame_or_closed(), (None, true));
}
