//! 使用真实视频派发与解码线程验证窗口隔离。
//! @author kongweiguang

use super::*;
use nndesk_application::ports::{
    media::{PixelFormat, VideoDecoder},
    transport::IncomingVideoFrame,
};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{VideoFrameHeader, WireVideoCodec};
use std::sync::mpsc as standard_channel;

struct RecordingDecoder(standard_channel::Sender<u64>);

impl VideoDecoder for RecordingDecoder {
    /// 路由测试固定编码种类，避免依赖本机硬件解码器。
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }
    /// 替身仅验证派发和帧生命周期，不声明硬件能力。
    fn is_hardware(&self) -> bool {
        false
    }
    /// 用通道记录真实解码线程收到的帧，供测试同步等待而非轮询。
    fn decode(&mut self, frame: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        self.0
            .send(frame.header.frame_seq)
            .expect("测试接收器必须存活");
        Ok(Some(DecodedFrame {
            frame_seq: frame.header.frame_seq,
            capture_timestamp_us: 0,
            decode_time_us: 0,
            width: 2,
            height: 2,
            stride: 8,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0; 16],
        }))
    }
    /// 清空操作不改变计数，便于核对重置后的第一帧。
    fn flush(&mut self) {}
}

/// 与被控端一致：每个槽从零递增，关键帧标记携带在原始 28 字节帧头。
fn frame(slot: u16, sequence: u64, key: bool) -> VideoRecvEvent {
    let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
    if key {
        flags = flags.with(FrameFlags::KEY_FRAME);
    }
    let header = VideoFrameHeader::new(sequence, 0, slot, WireVideoCodec::H264, flags, 5);
    let bytes = header.to_bytes().expect("帧头编码");
    VideoRecvEvent::Frame(IncomingVideoFrame {
        header: VideoFrameHeader::decode(&bytes).expect("帧头解码"),
        payload: vec![0, 0, 0, 1, 0x65],
    })
}

/// 每个绑定持有真实 ViewerMediaRunner，验证的是生产派发而非平行的路由模型。
fn add_decoder(
    state: &mut State,
    window_id: u64,
    slot: u16,
    generation: u64,
) -> standard_channel::Receiver<u64> {
    let (sender, receiver) = standard_channel::channel();
    let runner = ViewerMediaRunner::spawn(Box::new(RecordingDecoder(sender)), 8, None)
        .expect("启动解码线程");
    let mut gate = ViewerFrameRecoveryGate::new();
    gate.reset_awaiting_idr();
    state.used_slots.insert(slot);
    state.decoders.insert(
        slot,
        Decoder {
            binding: Binding {
                window_id,
                stream_slot: slot,
                generation,
            },
            runner,
            gate,
        },
    );
    receiver
}

/// 单窗口换代不能让旧槽帧进入新解码器，另一槽的参考链不受影响。
#[test]
fn dispatch_isolates_slots_and_discards_retired_generation() {
    let mut state = State::default();
    let first = add_decoder(&mut state, 10, 1, 1);
    let second = add_decoder(&mut state, 20, 2, 2);
    let idr = IdrQueue::default();
    let cancel = CancellationToken::new();
    state.dispatch(frame(99, 0, true), 1, &idr, &cancel);
    state.dispatch(frame(1, 0, true), 1, &idr, &cancel);
    state.dispatch(frame(2, 0, true), 1, &idr, &cancel);
    assert_eq!(first.recv_timeout(Duration::from_secs(3)).unwrap(), 0);
    assert_eq!(second.recv_timeout(Duration::from_secs(3)).unwrap(), 0);
    drop(state.decoders.remove(&1));
    let replacement = add_decoder(&mut state, 10, 3, 3);
    state.dispatch(frame(1, 1, true), 1, &idr, &cancel);
    state.dispatch(frame(3, 0, true), 1, &idr, &cancel);
    state.dispatch(frame(2, 1, false), 1, &idr, &cancel);
    assert_eq!(replacement.recv_timeout(Duration::from_secs(3)).unwrap(), 0);
    assert_eq!(second.recv_timeout(Duration::from_secs(3)).unwrap(), 1);
    assert!(first.recv_timeout(Duration::from_millis(50)).is_err());
    assert!(replacement.recv_timeout(Duration::from_millis(50)).is_err());
}

/// 线缆序号缺口只冻结本槽，恢复必须等待该槽的新关键帧。
#[test]
fn loss_and_reset_keep_each_decoder_independent() {
    let mut state = State::default();
    let first = add_decoder(&mut state, 10, 1, 1);
    let second = add_decoder(&mut state, 20, 2, 2);
    let idr = IdrQueue::default();
    let cancel = CancellationToken::new();
    state.dispatch(frame(1, 0, true), 1, &idr, &cancel);
    state.dispatch(frame(2, 0, true), 1, &idr, &cancel);
    assert_eq!(first.recv_timeout(Duration::from_secs(3)).unwrap(), 0);
    assert_eq!(second.recv_timeout(Duration::from_secs(3)).unwrap(), 0);
    state.dispatch(frame(1, 2, false), 1, &idr, &cancel);
    state.dispatch(frame(2, 1, false), 1, &idr, &cancel);
    assert_eq!(idr.pending.lock().unwrap().get(&1).unwrap().window_id, 10);
    assert_eq!(second.recv_timeout(Duration::from_secs(3)).unwrap(), 1);
    state.dispatch(
        VideoRecvEvent::StreamReset {
            display_id: Some(1),
        },
        1,
        &idr,
        &cancel,
    );
    state.dispatch(frame(1, 3, true), 1, &idr, &cancel);
    assert_eq!(first.recv_timeout(Duration::from_secs(3)).unwrap(), 3);
    assert!(first.recv_timeout(Duration::from_millis(50)).is_err());
}

/// 关键帧请求突发只按槽位覆盖最新绑定，绝不因旧 64 槽队列填满而取消共享会话。
#[test]
fn idr_burst_coalesces_per_binding_without_cancelling_session() {
    let queue = IdrQueue::default();
    let cancel = CancellationToken::new();
    for generation in 1..=2000u64 {
        request_idr(
            &queue,
            Binding {
                window_id: 1,
                stream_slot: 1,
                generation,
            },
        );
        request_idr(
            &queue,
            Binding {
                window_id: 2,
                stream_slot: 2,
                generation,
            },
        );
    }
    assert!(!cancel.is_cancelled());
    let pending = queue.pending.lock().unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending.get(&1).unwrap().generation, 2000);
    assert_eq!(pending.get(&2).unwrap().window_id, 2);
}

/// 流重置仍可恢复；流结束或接收失败必须唤醒持有共享令牌的会话管理器。
#[test]
fn video_termination_cancels_shared_session() {
    let session = CancellationToken::new();
    let receiver = session.clone();
    assert!(
        received_event(
            Ok(Some(VideoRecvEvent::StreamReset {
                display_id: Some(1)
            })),
            &receiver,
        )
        .is_some()
    );
    assert!(!session.is_cancelled());
    assert!(received_event(Ok(None), &receiver).is_none());
    assert!(session.is_cancelled());

    let session = CancellationToken::new();
    let receiver = session.clone();
    assert!(received_event(Err(AppError::Internal("接收失败".into())), &receiver).is_none());
    assert!(session.is_cancelled());
}
