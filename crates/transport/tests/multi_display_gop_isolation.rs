//! P0 regression tests: single connection multi-display (`SubscribeDisplay` / `UnsubscribeDisplay`)
//! Plane 2 per-`display_id`
//! separate slot isolation (queue eviction, GoP in-flight streams, per-display IDR request
//! callbacks, `awaiting_idr_after_reset` and unsubscribe cleanup).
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

/// A secondary display still needs round-robin delivery from the start; it must not exhaust the
/// secondary display by cross-display sequence numbers before the primary gets a turn.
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

/// Verifies receiver slot isolation: a secondary display's IDR and secondary queue overflow never
/// evict P-frames the primary has not yet consumed, nor put the primary into the waiting-for-IDR
/// state.
#[tokio::test]
async fn secondary_idr_and_overflow_never_evict_primary_pframes_in_incoming_queue() {
    let queue = IncomingVideoQueue::new();

    // The primary display (display 0) first enqueues 1 IDR + 3 consecutive P-frames.
    queue.push(make_incoming(10, 0, true, 0x10));
    queue.push(make_incoming(11, 0, false, 0x11));
    queue.push(make_incoming(12, 0, false, 0x12));
    queue.push(make_incoming(13, 0, false, 0x13));
    assert_eq!(queue.buffered_frames_for(0), 4);

    // The secondary display (display 1) then receives an IDR with a higher connection sequence (seq
    // = 14): it must never clear the primary's seq 10..=13!
    queue.push(make_incoming(14, 1, true, 0x20));
    assert_eq!(
        queue.buffered_frames_for(0),
        4,
        "副屏 IDR 绝不能淘汰主屏待交付帧"
    );
    assert_eq!(queue.buffered_frames_for(1), 1);

    // The secondary display then bursts in many P-frames beyond the per-display cap (> 6 frames),
    // triggering full queue eviction.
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

    // Consume the first 4 complete pictures, confirming the primary's 10..=13 pop out in order
    // without loss.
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

/// Verifies that a secondary display's keyframe can never clear the primary's
/// `awaiting_idr_after_reset`; the primary only leaves the waiting state after receiving its own
/// IDR.
#[tokio::test]
async fn secondary_keyframe_never_clears_primary_awaiting_idr_after_reset() {
    let queue = IncomingVideoQueue::new();

    // The primary display has an inbound GoP stream reset.
    queue.record_stream_reset(Some(0));
    assert!(queue.is_display_awaiting_idr(0));
    assert!(!queue.is_display_awaiting_idr(1));
    assert_eq!(queue.take_stream_reset(), Some(Some(0)));

    // The secondary display sends a keyframe normally (display 1): the primary must keep
    // `awaiting_idr_after_reset == true`!
    queue.push(make_incoming(30, 1, true, 0x33));
    assert!(
        queue.is_display_awaiting_idr(0),
        "副屏关键帧绝不能清除主屏的 StreamReset 等待 IDR 状态"
    );
    assert!(queue.is_awaiting_idr_after_reset());

    // Only when the primary's (display 0) own brand-new IDR arrives is the primary's waiting state
    // lifted precisely.
    queue.push(make_incoming(31, 0, true, 0x44));
    assert!(!queue.is_display_awaiting_idr(0));
    assert!(!queue.is_awaiting_idr_after_reset());
}

/// Real QUIC loopback end-to-end check: secondary queue congestion drops only trigger the IDR
/// self-healing callback of the secondary `display_id = 1` and block the secondary's orphan
/// P-frames,
/// while the GoP stream, continuous P-frame delivery and zero drop count of the primary
/// `display_id = 0` are untouched throughout.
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

    // 1. The primary display (display 0) sends 1 IDR + 1 P-frame (strictly within capacity 2);
    //    at the same time the secondary display (display 1) floods in 6 P-frames without a
    //    keyframe, creating an overflow break.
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

    // Send one more delta P-frame to the primary (seq = 9), verifying the primary was not locked
    // into `skip_deltas_until_idr` by the secondary's break!
    tokio::time::sleep(Duration::from_millis(25)).await;
    host_peer
        .send_video_frame(
            &make_header(9, 0, false, primary_payload.len()),
            &primary_payload,
        )
        .await?;

    // 2. The viewer must receive all three primary frames seq = 1, 2, 9.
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

    // Wait for the send loop to consume the secondary break flag and fire the per-display IDR
    // callback.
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

    // 3. The secondary display sends a brand-new IDR (seq = 20) + P-frame (seq = 21), verifying the
    //    secondary heals independently and displays again.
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

    // 4. Unsubscribe the secondary display with `release_display(1)`: the active slot is cleared,
    //    while the connection-level aggregate metrics stay monotonic.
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

/// Verifies that the 2~5 display Relay aggregate budget is conserved (the total rate is split only
/// once, never raised by the 256 kbps per-display floor),
/// and that each display queue's break marker and first frame IDR drain state are fully
/// independent, with a secondary display retiring not affecting the primary.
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

    // 5 displays sharing 350 kbps: each gets only 70 kbps and must not be raised by the 256 kbps
    // encode floor, which would break the aggregate capacity.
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

    // A secondary display overflow break only sets the secondary's own marker, never affecting the
    // primary's first frame IDR drain and queue state.
    let _ = secondary.push(mk(1, false), now);
    let _ = secondary.push(mk(2, false), now);
    let _ = secondary.push(mk(3, false), now);
    assert!(secondary.take_drop_idr_demand());
    assert!(!primary.take_drop_idr_demand());
    assert!(primary.is_first_idr_stream_draining());

    // The first display recovers independently after finishing its drain; the secondary display
    // confirms its own first frame separately.
    primary.mark_first_idr_stream_drained();
    assert!(primary.has_delivered_first_frame());
    assert!(!secondary.has_delivered_first_frame());
    secondary.mark_first_idr_stream_drained();
    assert!(secondary.has_delivered_first_frame());
}
