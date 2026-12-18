//! P0 回归测试：单连接多屏（`SubscribeDisplay` / `UnsubscribeDisplay`）Plane 2 按 `display_id`
//! 独立分槽隔离（队列淘汰、GoP 在途流、按屏 IDR 请求回调、`awaiting_idr_after_reset` 与退订清理）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use bytes::Bytes;
use nndesk_application::ports::transport::{IncomingVideoFrame, PeerTransport, TransportEndpoint};
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use nndesk_transport::{
    EndpointConfig, IncomingVideoQueue, IrohTransportEndpoint, MAX_BUFFERED_FRAMES_PER_DISPLAY,
    VideoQueueConfig, VideoRecvEvent, video_idr_demand::compute_relay_link_pacing,
};
use nndesk_transport::{QueuedVideoFrame, VideoFrameBacklog};

fn make_header(
    seq: u64,
    display_id: u16,
    is_keyframe: bool,
    payload_len: usize,
) -> VideoFrameHeader {
    let flags = if is_keyframe {
        FrameFlags::empty().with(FrameFlags::KEY_FRAME)
    } else {
        FrameFlags::empty()
    };
    VideoFrameHeader::new(
        seq,
        seq.saturating_mul(16_666),
        display_id,
        WireVideoCodec::H264,
        flags,
        payload_len as u32,
    )
}

fn make_incoming(seq: u64, display_id: u16, is_keyframe: bool, fill: u8) -> IncomingVideoFrame {
    let payload = vec![fill; 64];
    let header = make_header(seq, display_id, is_keyframe, payload.len());
    IncomingVideoFrame { header, payload }
}

/// 副屏从一开始时仍需轮流交付，不能按跨屏序号耗尽副屏才轮到主屏。
#[tokio::test]
async fn independent_sequences_take_turns() {
    let queue = IncomingVideoQueue::new();
    queue.push(make_incoming(900, 0, true, 0));
    queue.pop().await.unwrap();
    for offset in 0..3 {
        queue.push(make_incoming(1 + offset, 1, offset == 0, 0));
        queue.push(make_incoming(901 + offset, 0, false, 0));
    }
    for offset in 0..3 {
        assert_eq!(queue.pop().await.unwrap().header.frame_seq, 1 + offset);
        assert_eq!(queue.pop().await.unwrap().header.frame_seq, 901 + offset);
    }
}

/// 验证接收端分槽隔离：副屏 IDR 与副屏满队溢出绝不淘汰主屏尚未消费的 P 帧，也不把主屏置入等待 IDR 状态。
#[tokio::test]
async fn secondary_idr_and_overflow_never_evict_primary_pframes_in_incoming_queue() {
    let queue = IncomingVideoQueue::new();

    // 主屏（display 0）先入队 1 帧 IDR + 3 帧连续 P 帧。
    queue.push(make_incoming(10, 0, true, 0x10));
    queue.push(make_incoming(11, 0, false, 0x11));
    queue.push(make_incoming(12, 0, false, 0x12));
    queue.push(make_incoming(13, 0, false, 0x13));
    assert_eq!(queue.buffered_frames_for(0), 4);

    // 副屏（display 1）随后到达更高连接序号的 IDR（seq = 14）：绝不能清空主屏 seq 10..=13！
    queue.push(make_incoming(14, 1, true, 0x20));
    assert_eq!(
        queue.buffered_frames_for(0),
        4,
        "副屏 IDR 绝不能淘汰主屏待交付帧"
    );
    assert_eq!(queue.buffered_frames_for(1), 1);

    // 副屏再突发入队超过单屏上限（> 6 帧）的大量 P 帧触发满队淘汰。
    for seq in 15..=23 {
        queue.push(make_incoming(seq, 1, false, 0x21));
    }
    assert_eq!(
        queue.buffered_frames_for(0),
        4,
        "副屏满队溢出只能淘汰副屏自身旧帧，主屏 4 帧必须 100% 完好"
    );
    assert_eq!(
        queue.buffered_frames_for(1),
        MAX_BUFFERED_FRAMES_PER_DISPLAY
    );
    assert!(
        !queue.is_display_awaiting_idr(0),
        "主屏未发生任何丢帧或流重置，绝不能被标记为等待 IDR"
    );

    // 消费前 4 帧完整画面，确认主屏 10..=13 按序无损弹出。
    let mut primary_seqs = Vec::new();
    while primary_seqs.len() < 4 {
        match queue.pop_event().await.expect("队列未关闭") {
            VideoRecvEvent::Frame(frame) if frame.header.display_id == 0 => {
                primary_seqs.push(frame.header.frame_seq);
            }
            VideoRecvEvent::Frame(_) | VideoRecvEvent::StreamReset { .. } => {}
        }
    }
    assert_eq!(primary_seqs, vec![10, 11, 12, 13]);
}

/// 验证副屏关键帧绝不能清零主屏 `awaiting_idr_after_reset`，主屏只有在收到自身 IDR 后才解除等待态。
#[tokio::test]
async fn secondary_keyframe_never_clears_primary_awaiting_idr_after_reset() {
    let queue = IncomingVideoQueue::new();

    // 主屏发生入站 GoP 流重置。
    queue.record_stream_reset(Some(0));
    assert!(queue.is_display_awaiting_idr(0));
    assert!(!queue.is_display_awaiting_idr(1));
    assert_eq!(queue.take_stream_reset(), Some(Some(0)));

    // 副屏正常发来关键帧（display 1）：主屏必须继续保持 `awaiting_idr_after_reset == true`！
    queue.push(make_incoming(30, 1, true, 0x33));
    assert!(
        queue.is_display_awaiting_idr(0),
        "副屏关键帧绝不能清除主屏的 StreamReset 等待 IDR 状态"
    );
    assert!(queue.is_awaiting_idr_after_reset());

    // 直到主屏（display 0）自己的全新 IDR 到达，才精确解除主屏等待态。
    queue.push(make_incoming(31, 0, true, 0x44));
    assert!(!queue.is_display_awaiting_idr(0));
    assert!(!queue.is_awaiting_idr_after_reset());
}

/// 真实 QUIC 环回端到端验证：副屏队列拥塞丢帧仅触发副屏 `display_id = 1` 的 IDR 自愈回调并拦截副屏孤立 P 帧，
/// 主屏 `display_id = 0` 的 GoP 流、P 帧连续送达与零丢帧计数全程不受任何波及。
#[tokio::test]
async fn loopback_multi_display_send_slots_isolate_backlog_gop_and_per_display_idr_callback()
-> Result<(), Box<dyn std::error::Error>> {
    let tight_queue = VideoQueueConfig {
        max_pending_frames: 2,
        frame_timeout: Duration::from_millis(250),
        keyframe_timeout_multiplier: 2,
    };
    let host_ep =
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_video_queue(tight_queue))
            .await?;
    let viewer_ep =
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_video_queue(tight_queue))
            .await?;

    let host_addr = host_ep.local_peer_address()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let (host_res, viewer_res) = tokio::join!(
        host_ep.accept_peer(),
        viewer_ep.connect_peer(host_addr, deadline)
    );
    let host_peer = host_res?;
    let viewer_peer = viewer_res?;

    let idr_requests: Arc<StdMutex<Vec<u16>>> = Arc::new(StdMutex::new(Vec::new()));
    let idr_log = Arc::clone(&idr_requests);
    host_peer.set_on_display_idr_needed(Arc::new(move |display_id| {
        idr_log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(display_id);
    }));

    // 1. 主屏（display 0）发送 1 帧 IDR + 1 帧 P 帧（严格在容量 2 以内）；
    //    同时副屏（display 1）瞬间灌入 6 帧无关键帧的 P 帧制造溢出断链。
    let primary_payload = vec![0xA5_u8; 512];
    host_peer
        .send_video_frame(
            &make_header(1, 0, true, primary_payload.len()),
            &primary_payload,
        )
        .await?;
    host_peer
        .send_video_frame(
            &make_header(2, 0, false, primary_payload.len()),
            &primary_payload,
        )
        .await?;

    let secondary_payload = vec![0x5A_u8; 2048];
    for seq in 3..=8 {
        host_peer
            .send_video_frame(
                &make_header(seq, 1, false, secondary_payload.len()),
                &secondary_payload,
            )
            .await?;
    }

    // 再给主屏补发一帧增量 P 帧（seq = 9），验证主屏并未被副屏断链锁进 `skip_deltas_until_idr`！
    tokio::time::sleep(Duration::from_millis(25)).await;
    host_peer
        .send_video_frame(
            &make_header(9, 0, false, primary_payload.len()),
            &primary_payload,
        )
        .await?;

    // 2. 主控端必须完整收到主屏 seq = 1, 2, 9 三帧。
    let mut got_primary = Vec::new();
    let collect_deadline = Instant::now() + Duration::from_secs(3);
    while got_primary.len() < 3 && Instant::now() < collect_deadline {
        let ev = tokio::time::timeout(Duration::from_millis(400), viewer_peer.recv_video_event())
            .await??;
        if let Some(VideoRecvEvent::Frame(frame)) = ev
            && frame.header.display_id == 0
        {
            got_primary.push(frame.header.frame_seq);
        }
    }
    assert_eq!(
        got_primary,
        vec![1, 2, 9],
        "主屏 IDR 与后续两帧增量 P 帧必须零丢失按序送达"
    );

    let m0 = host_peer
        .display_video_queue_metrics(0)
        .expect("主屏槽位应存在");
    let m1 = host_peer
        .display_video_queue_metrics(1)
        .expect("副屏槽位应存在");
    assert_eq!(m0.total_send_drops(), 0, "主屏发送槽位必须零拥塞丢帧");
    assert!(
        m1.dropped_backlog_frames > 0,
        "副屏发送槽位应独立记录队列溢出丢帧"
    );

    // 等待发送循环消费副屏断链标志并触发按屏 IDR 回调。
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let recorded = idr_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        assert!(
            recorded.contains(&1),
            "副屏断链必须精确请求 display_id=1 的 IDR，实际记录: {recorded:?}"
        );
        assert!(
            !recorded.contains(&0),
            "副屏断链绝不能误请求主屏 display_id=0 的 IDR，实际记录: {recorded:?}"
        );
    }

    // 3. 副屏补发全新 IDR（seq = 20）+ P 帧（seq = 21），验证副屏独立自愈恢复出画。
    host_peer
        .send_video_frame(
            &make_header(20, 1, true, secondary_payload.len()),
            &secondary_payload,
        )
        .await?;
    host_peer
        .send_video_frame(
            &make_header(21, 1, false, secondary_payload.len()),
            &secondary_payload,
        )
        .await?;

    let mut got_secondary = Vec::new();
    let sec_deadline = Instant::now() + Duration::from_secs(3);
    while !got_secondary.contains(&21) && Instant::now() < sec_deadline {
        let ev = tokio::time::timeout(Duration::from_millis(400), viewer_peer.recv_video_event())
            .await??;
        if let Some(VideoRecvEvent::Frame(frame)) = ev
            && frame.header.display_id == 1
            && frame.header.frame_seq >= 20
        {
            got_secondary.push(frame.header.frame_seq);
        }
    }
    assert_eq!(
        got_secondary,
        vec![20, 21],
        "副屏收到新 IDR 后应立即恢复 P 帧传输"
    );

    // 4. 退订副屏 `release_display(1)`：清理活跃槽位，同时保留连接级聚合指标单调不退。
    let before_total = host_peer.video_queue_metrics();
    assert_eq!(host_peer.active_video_send_displays(), vec![0, 1]);
    host_peer.release_display(1);
    viewer_peer.release_display(1);
    assert_eq!(host_peer.active_video_send_displays(), vec![0]);
    assert!(host_peer.display_video_queue_metrics(1).is_none());
    let after_total = host_peer.video_queue_metrics();
    assert!(
        after_total.sent_frames >= before_total.sent_frames
            && after_total.dropped_backlog_frames >= before_total.dropped_backlog_frames,
        "退订回收副屏槽位后，连接级聚合指标必须保持单调不倒退以免破坏 ABR 游标"
    );

    let close_at = Instant::now() + Duration::from_secs(2);
    host_peer.close("test done", close_at).await?;
    viewer_peer.close("test done", close_at).await?;
    host_ep.shutdown(close_at).await?;
    viewer_ep.shutdown(close_at).await?;
    Ok(())
}

/// 验证 2~5 屏 Relay 聚合预算守恒（总速率只均分一次，绝不被单屏 256 kbps 地板抬高），
/// 且各屏幕队列的断链标记、首帧 IDR 排空状态完全独立，副屏退役不影响主屏状态。
#[test]
fn relay_pacing_conserves_aggregate_budget_and_isolates_display_slot_state() {
    let rtt = Duration::from_millis(600);
    let target_kbps = 2_000_u32;
    let aggregate_bps = u64::from(target_kbps) * 1_000 / 8;
    for slots in 2..=5_usize {
        let pacing =
            compute_relay_link_pacing(TransportPathKind::Relay, rtt, None, slots, target_kbps);
        let expected_slot_bps = (aggregate_bps / slots as u64).max(1);
        assert_eq!(pacing.slot_bps, expected_slot_bps);
        assert!(
            pacing.slot_bps * slots as u64 <= aggregate_bps,
            "{slots} 屏均分后总速率不得超过聚合链路预算"
        );
        assert_eq!(pacing.budget_bytes, (pacing.slot_bps * 80).div_ceil(1_000));
    }

    // 350 kbps 共享 5 屏：单屏仅 70 kbps，不得被 256 kbps 编码下限抬高破坏聚合容量。
    let low_five = compute_relay_link_pacing(TransportPathKind::Relay, rtt, None, 5, 350);
    assert_eq!(low_five.slot_bps, 8_750);

    let now = Instant::now();
    let mk = |seq: u64, kf: bool| QueuedVideoFrame {
        header: make_header(seq, 0, kf, 1_024),
        payload: Bytes::from_static(&[0x11; 32]),
        enqueued_at: now,
    };
    let tight = VideoQueueConfig {
        max_pending_frames: 2,
        ..VideoQueueConfig::default()
    };
    let mut primary = VideoFrameBacklog::new(tight);
    let mut secondary = VideoFrameBacklog::new(tight);
    for backlog in [&mut primary, &mut secondary] {
        backlog.update_link_state(rtt, TransportPathKind::Relay);
    }
    primary.record_sent();
    primary.begin_first_idr_stream_drain();
    assert!(!primary.has_delivered_first_frame());
    assert!(!secondary.has_delivered_first_frame());

    // 副屏溢出断链只置副屏自身标记，绝不影响主屏首帧 IDR 排空与队列状态。
    let _ = secondary.push(mk(1, false), now);
    let _ = secondary.push(mk(2, false), now);
    let _ = secondary.push(mk(3, false), now);
    assert!(secondary.take_drop_idr_demand());
    assert!(!primary.take_drop_idr_demand());
    assert!(primary.is_first_idr_stream_draining());

    // 首屏完成排空后独立恢复；副屏另行恢复自己的首帧确认。
    primary.mark_first_idr_stream_drained();
    assert!(primary.has_delivered_first_frame());
    assert!(!secondary.has_delivered_first_frame());
    secondary.mark_first_idr_stream_drained();
    assert!(secondary.has_delivered_first_frame());
}
