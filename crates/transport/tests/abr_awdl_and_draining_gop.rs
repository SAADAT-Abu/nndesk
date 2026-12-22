//! Wave 1 transport flow control (single stream drain, `draining_gop` against IDR avalanches,
//! multi-subscriber encode backpressure) and Wi-Fi AWDL jitter-resistant ABR regression tests.
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::endpoint::{PathId, VarInt};
use nndesk_application::ports::transport::{
    IncomingVideoFrame, PeerConnectionStats, PeerTransport, TransportEndpoint,
};
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use nndesk_transport::{
    AbrConfig, AbrController, AbrLinkActivity, AbrSample, CongestionLevel, DrainingGopAdjudication,
    EndpointConfig, GopStreamEstimator, IncomingVideoQueue, IrohPeerTransport,
    IrohTransportEndpoint, QueuedVideoFrame, SlidingMinRttTracker, VIDEO_RESET_ERROR_CODE,
    VideoDisplayBackpressureHub, VideoFrameBacklog, VideoQueueConfig, VideoRecvEvent,
    VideoWriteOutcome, decide_gop_termination, estimate_gop_drain_rate_bps,
    in_flight_budget_for_link, salvage_partial_header_attribution,
    video_gop_stream::{
        DeltaAdmission, GopBudgetStep, GopBudgetWaitCtx, GopBudgetWaitResult, GopPacingSample,
        evaluate_delta_admission, evaluate_gop_budget_step, wait_for_gop_send_budget,
    },
    video_idr_demand::{RELAY_QUEUE_TARGET, compute_relay_link_pacing, relay_delta_deadline},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Builds a `VideoFrameHeader` for tests.
fn make_header(seq: u64, display_id: u16, keyframe: bool, payload_len: usize) -> VideoFrameHeader {
    let flags = if keyframe {
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT)
    } else {
        FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
    };
    VideoFrameHeader::new(
        seq,
        seq.saturating_mul(8_333),
        display_id,
        WireVideoCodec::Hevc,
        flags,
        payload_len as u32,
    )
}

/// Builds an `AbrSample` for tests.
fn make_abr_sample(
    path_kind: TransportPathKind,
    rtt_ms: u32,
    loss_pct: f32,
    sampled_at: Instant,
) -> AbrSample {
    AbrSample {
        stats: PeerConnectionStats {
            path_kind,
            rtt_ms,
            packet_loss_pct: loss_pct,
            ..PeerConnectionStats::default()
        },
        dropped_video_frames: 0,
        sampled_at,
    }
}

struct LoopbackPair {
    viewer_ep: IrohTransportEndpoint,
    host_ep: IrohTransportEndpoint,
    viewer: IrohPeerTransport,
    host: IrohPeerTransport,
}

impl LoopbackPair {
    /// Sets up a pair of loopback `IrohTransportEndpoint`s and connected `(viewer, host)` peer
    /// handles.
    async fn connect(cfg: VideoQueueConfig) -> Result<Self, Box<dyn std::error::Error>> {
        let host_ep =
            IrohTransportEndpoint::bind(EndpointConfig::loopback().with_video_queue(cfg)).await?;
        let viewer_ep =
            IrohTransportEndpoint::bind(EndpointConfig::loopback().with_video_queue(cfg)).await?;
        let addr = host_ep.local_peer_address()?;
        let deadline = Instant::now() + Duration::from_secs(8);
        let (v, h) = tokio::join!(
            viewer_ep.connect_peer(addr, deadline),
            host_ep.accept_peer()
        );
        Ok(Self {
            viewer_ep,
            host_ep,
            viewer: v?,
            host: h?,
        })
    }

    /// Gracefully closes the loopback connection and both endpoints within a bound.
    async fn close(self) -> Result<(), Box<dyn std::error::Error>> {
        let at = Instant::now() + Duration::from_secs(3);
        self.viewer.close("done", at).await?;
        self.host.close("done", at).await?;
        self.viewer_ep.shutdown(at).await?;
        self.host_ep.shutdown(at).await?;
        Ok(())
    }
}

/// Verifies the unified Relay rate coupling policy: 350/500/1000/2000 kbps produce exactly the 80ms
/// byte budget,
/// the multi-display aggregate budget is split only once (not raised by the 256 kbps per-display
/// encode floor), `cwnd/srtt` takes part in the minimum,
/// and `GopStreamEstimator` is no longer overestimated by the old 64 KiB/s floor when draining
/// slowly at 350 kbps.
#[test]
fn relay_rate_coupled_pacing_and_slow_drain_use_real_slot_bps() {
    let rtt = Duration::from_millis(600);
    for (kbps, expected_bps, expected_budget) in [
        (350_u32, 43_750_u64, 3_500_u64),
        (500, 62_500, 5_000),
        (1_000, 125_000, 10_000),
        (2_000, 250_000, 20_000),
    ] {
        let pacing = compute_relay_link_pacing(TransportPathKind::Relay, rtt, None, 1, kbps);
        assert_eq!(pacing.slot_bps, expected_bps);
        assert_eq!(pacing.budget_bytes, expected_budget);
        let quad = compute_relay_link_pacing(TransportPathKind::Relay, rtt, None, 4, kbps);
        assert_eq!(quad.slot_bps, (expected_bps / 4).max(1));
        assert_eq!(quad.budget_bytes, (quad.slot_bps * 80).div_ceil(1_000));
    }

    // With 5 displays sharing 350 kbps each display really gets 70 kbps (8750 B/s), never raised to
    // 32 KiB/s by the 256 kbps per-display encode floor.
    let five_display = compute_relay_link_pacing(
        TransportPathKind::Relay,
        Duration::from_millis(600),
        None,
        5,
        350,
    );
    assert_eq!(five_display.slot_bps, 8_750);
    assert!(five_display.slot_bps < 32_000);

    // cwnd/srtt = 37500 / 0.4s = 93750 B/s, which is lower than the 2000 kbps target (250000 B/s),
    // so the minimum must be taken.
    let cwnd_bound = compute_relay_link_pacing(
        TransportPathKind::Relay,
        Duration::from_millis(400),
        Some(37_500),
        1,
        2_000,
    );
    assert_eq!(cwnd_bound.slot_bps, 93_750);
    assert_eq!(RELAY_QUEUE_TARGET, Duration::from_millis(80));
    assert_eq!(relay_delta_deadline(), Duration::from_millis(160));

    let t0 = Instant::now();
    let mut gop = GopStreamEstimator::new(t0);
    gop.record_written(100_000, true, t0, 43_750);
    let unsent = gop.estimated_unsent_bytes(t0 + Duration::from_secs(1), 43_750);
    assert_eq!(
        unsent, 56_250,
        "350 kbps 1s 仅能排空 43750B，不得按旧 64 KiB/s 地板高估"
    );
}

/// Verifies that when the rate jumps midway, elapsed time must be settled at the previous rate,
/// never retroactively at the higher rate undercounting in-flight bytes.
#[test]
fn gop_estimator_rate_change_never_retroactively_reaccounts_past_interval() {
    let t0 = Instant::now();
    let low_rate = 43_750;
    let high_rate = 250_000;
    let mut gop = GopStreamEstimator::new(t0);
    gop.record_written(100_000, true, t0, low_rate);

    let t1 = t0 + Duration::from_secs(1);
    assert_eq!(
        gop.estimated_unsent_bytes(t1, high_rate),
        56_250,
        "t0..t1 区间只能按旧低速 43750 B/s 扣除，不能在 t1 跃升后追溯按 250000 B/s 扣空"
    );
    assert_eq!(
        gop.estimated_unsent_bytes(t1 + Duration::from_millis(100), high_rate),
        31_250,
        "t1 之后 100ms 才按新高速 250000 B/s 扣除 25000B"
    );
}

/// Verifies that delta admission strictly enforces `unsent + frame <= budget`, with the wait
/// computed directly from excess bytes/rate and bound by the deadline,
/// while keeping the one-off exception letting a single oversized P-frame through within the
/// remaining deadline when the GoP has fully drained.
#[test]
fn delta_admission_enforces_80ms_budget_with_single_oversized_exception() {
    let budget = 5_000;
    let slot_bps = 62_500;
    let deadline = Duration::from_millis(160);
    assert_eq!(
        evaluate_delta_admission(3_000, 1_000, budget, slot_bps, deadline),
        DeltaAdmission::Admit
    );
    assert_eq!(
        evaluate_delta_admission(4_000, 2_000, budget, slot_bps, deadline),
        DeltaAdmission::Wait(Duration::from_millis(16))
    );
    assert_eq!(
        evaluate_delta_admission(14_000, 2_000, budget, slot_bps, Duration::from_millis(100)),
        DeltaAdmission::Wait(Duration::from_millis(100)),
        "等待时长必须被剩余截止时间封顶"
    );
    // A single 10000B frame at 62500 B/s needs 160ms: exactly equal to the remaining deadline it
    // passes, and 1ms less it must be dropped.
    assert_eq!(
        evaluate_delta_admission(0, 10_000, budget, slot_bps, deadline),
        DeltaAdmission::Admit
    );
    assert_eq!(
        evaluate_delta_admission(0, 10_000, budget, slot_bps, Duration::from_millis(159)),
        DeltaAdmission::Drop
    );
    assert_eq!(
        evaluate_delta_admission(1_000, 10_000, budget, slot_bps, deadline),
        DeltaAdmission::Drop,
        "流未完全排空时超大单帧必须立即丢弃并触发干净 GoP 恢复"
    );
}

/// Verifies that while the first complete IDR stream is still draining, `sent_frames > 0` no longer
/// wrongly implies the first frame was delivered:
/// new IDRs cannot preempt/preempt during the ACK wait, the first keyframe budget keeps its 6000ms
/// protection, and normal preemption resumes only after the drain is confirmed.
#[test]
fn first_intact_idr_drain_blocks_redundant_idr_preemption_and_preserves_keyframe_budget() {
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    backlog.update_link_state(Duration::from_millis(600), TransportPathKind::Relay);
    backlog.update_target_bitrate(1_000);
    let now = Instant::now();
    let mk_kf = |seq: u64| QueuedVideoFrame {
        header: make_header(seq, 0, true, 4 * 1024),
        payload: Bytes::from_static(&[0xAA; 64]),
        enqueued_at: now,
    };
    let mk_delta = |seq: u64| QueuedVideoFrame {
        header: make_header(seq, 0, false, 1_024),
        payload: Bytes::from_static(&[0xBB; 64]),
        enqueued_at: now,
    };

    let first_kf = mk_kf(1);
    assert_eq!(
        backlog.frame_budget(&first_kf),
        Duration::from_millis(6_000),
        "首位慢速 Relay 关键帧必须保留 6000ms 首帧保护预算"
    );
    backlog.record_sent();
    backlog.begin_first_idr_stream_drain();
    assert!(!backlog.has_delivered_first_frame());
    assert!(backlog.is_first_idr_stream_draining());

    let _ = backlog.push(mk_kf(2), now);
    assert!(!backlog.should_preempt_in_flight(true));
    assert!(!backlog.should_preempt_awaiting_ack());
    assert_eq!(
        backlog.frame_budget(&mk_kf(2)),
        Duration::from_millis(6_000),
        "首帧流排空期间后续关键帧仍享首帧慢链路预算"
    );
    assert_eq!(
        backlog.frame_budget(&mk_delta(3)),
        Duration::from_millis(160),
        "Relay 增量 P 帧预算严格 160ms"
    );

    backlog.abort_first_idr_stream_drain();
    assert!(!backlog.is_first_idr_stream_draining());
    assert!(
        !backlog.has_delivered_first_frame(),
        "首帧流异常中止后仍须保持未交付态，直到下一完整 IDR 流确认"
    );
    backlog.begin_first_idr_stream_drain();
    backlog.mark_first_idr_stream_drained();
    assert!(backlog.has_delivered_first_frame());
    assert!(!backlog.is_first_idr_stream_draining());
    assert!(backlog.should_preempt_in_flight(true));
    assert!(backlog.should_preempt_awaiting_ack());
}

/// Verifies that a single stream's `GopStreamEstimator` cumulative bytes increase strictly
/// monotonically, sub-millisecond high-frequency polling has zero truncation deadlock,
/// unsent bytes still decrease strictly monotonically to zero when the link slows, and
/// `decide_gop_termination` precisely tells a corrupted half frame from the drain state.
#[test]
fn gop_estimator_monotonic_drain_immune_to_loss_regression_and_crosstalk() {
    let t0 = Instant::now();
    let mut gop_a = GopStreamEstimator::new(t0);
    let mut gop_b = GopStreamEstimator::new(t0);

    let (lan, rtt2) = (TransportPathKind::DirectLan, Duration::from_millis(2));
    let fast = estimate_gop_drain_rate_bps(lan, rtt2, Some(256 * 1024), 1);
    let dual = estimate_gop_drain_rate_bps(lan, rtt2, Some(256 * 1024), 2);
    assert!(dual < fast, "多屏并发应自动均分单流排空速率");

    gop_a.record_written(300 * 1024, true, t0, 1_000_000);
    gop_b.record_written(2 * 1024 * 1024, true, t0, 1_000_000);
    assert!(gop_a.has_complete_keyframe());
    assert_eq!(gop_a.total_written_bytes(), 300 * 1024);
    assert_eq!(gop_a.estimated_unsent_bytes(t0, 1_000_000), 300 * 1024);

    let degraded_rate = 500 * 1024;
    let mut now = t0;
    let mut prev_unsent = gop_a.estimated_unsent_bytes(now, degraded_rate);
    for _ in 0..500 {
        now += Duration::from_micros(200);
        gop_a.advance_to(now, degraded_rate);
        let cur = gop_a.estimated_unsent_bytes(now, degraded_rate);
        assert!(cur <= prev_unsent);
        prev_unsent = cur;
    }
    assert!(prev_unsent < 300 * 1024);
    assert_eq!(
        decide_gop_termination(false, prev_unsent),
        DrainingGopAdjudication::ResetImmediate
    );
    let drained_at = now + Duration::from_secs(2);
    assert!(gop_a.is_drained(drained_at, degraded_rate));
    assert_eq!(
        (
            decide_gop_termination(false, 0),
            decide_gop_termination(true, 0)
        ),
        (
            DrainingGopAdjudication::FinishGracefully,
            DrainingGopAdjudication::ResetImmediate,
        )
    );
}

/// Real dual Iroh QUIC loopback test: after sending a large 4K IDR (512 KiB), 8 high refresh
/// P-frames flood in at once, filling the queue and evicting P-frames not yet in the stream;
/// the in-flight first frame 4K IDR must be fully delivered and displayed through `draining_gop`
/// (never killed into a black screen by `reset(0x1002)`), recovering after a new IDR.
/// Only the primary display callback meets the recovery condition; a single observer can consume
/// the permit the callback left earlier directly.
#[tokio::test]
async fn loopback_unwritten_delta_overflow_preserves_inflight_4k_idr_in_draining_gop()
-> Result<(), Box<dyn std::error::Error>> {
    let tight_cfg = VideoQueueConfig {
        max_pending_frames: 2,
        frame_timeout: Duration::from_millis(120),
        keyframe_timeout_multiplier: 2,
    };
    let pair = LoopbackPair::connect(tight_cfg).await?;
    let (viewer, host) = (&pair.viewer, &pair.host);

    let idr_notify = Arc::new(tokio::sync::Notify::new());
    let idr_notify_cb = Arc::clone(&idr_notify);
    host.set_on_display_idr_needed(Arc::new(move |display_id| {
        if display_id == 0 {
            idr_notify_cb.notify_one();
        }
    }));

    let big_4k_idr = vec![0xA7_u8; 512 * 1024];
    host.send_video_frame(&make_header(1, 0, true, big_4k_idr.len()), &big_4k_idr)
        .await?;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !host
            .display_video_queue_metrics(0)
            .is_some_and(|metrics| metrics.sent_frames > 0)
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    let delta = vec![0x3C_u8; 16 * 1024];
    for seq in 2..=9 {
        host.send_video_frame(&make_header(seq, 0, false, delta.len()), &delta)
            .await?;
    }
    assert!(host.video_queue_metrics().dropped_backlog_frames > 0);

    let first_frame = tokio::time::timeout(Duration::from_secs(3), viewer.recv_video_frame())
        .await??
        .ok_or("期望收到由 draining_gop 保护的完整首帧 4K IDR #1")?;
    assert_eq!(
        (first_frame.header.frame_seq, first_frame.payload.len()),
        (1, big_4k_idr.len())
    );

    tokio::time::timeout(Duration::from_secs(2), idr_notify.notified()).await?;

    let recovery_idr = vec![0xB8_u8; 64 * 1024];
    host.send_video_frame(&make_header(20, 0, true, recovery_idr.len()), &recovery_idr)
        .await?;
    host.send_video_frame(&make_header(21, 0, false, delta.len()), &delta)
        .await?;

    let mut recovered = Vec::new();
    let until = Instant::now() + Duration::from_secs(3);
    while !recovered.contains(&21) && Instant::now() < until {
        if let Ok(Ok(Some(f))) =
            tokio::time::timeout(Duration::from_millis(400), viewer.recv_video_frame()).await
            && f.header.frame_seq >= 20
        {
            recovered.push(f.header.frame_seq);
        }
    }
    assert_eq!(recovered, vec![20, 21]);
    pair.close().await
}

/// Verifies the large 4K IDR dynamic budget and `IrohPeerTransport::set_video_target_bitrate_kbps`
/// take effect across the whole chain of production send slots (both existing and new slots).
#[tokio::test]
async fn large_4k_keyframe_dynamically_extends_budget_and_syncs_through_peer_slots()
-> Result<(), Box<dyn std::error::Error>> {
    let backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    let now = Instant::now();
    let mk_q = |seq: u64, len: usize| QueuedVideoFrame {
        header: make_header(seq, 0, true, len),
        payload: Bytes::from_static(&[0xAA; 64]),
        enqueued_at: now,
    };
    let (small_idr, large_4k_idr) = (mk_q(1, 4 * 1024), mk_q(2, 1_200 * 1024));
    assert_eq!(backlog.frame_budget(&small_idr), Duration::from_millis(240));
    assert!(backlog.frame_budget(&large_4k_idr) >= Duration::from_millis(900));

    let pair = LoopbackPair::connect(VideoQueueConfig::default()).await?;
    let (viewer, host) = (&pair.viewer, &pair.host);
    host.send_video_frame(&make_header(1, 0, true, 32), &[0x11; 32])
        .await?;
    let _ = tokio::time::timeout(Duration::from_secs(2), viewer.recv_video_frame()).await??;

    let before_sync = host
        .display_video_frame_budget(0, &large_4k_idr)
        .ok_or("主屏槽位应已激活")?;
    // Press the target bitrate down to 1.5 Mbps through the production public entry: both the
    // existing primary slot and a secondary slot created later must relax the 4K IDR budget live!
    host.set_video_target_bitrate_kbps(1_500);
    assert_eq!(host.video_target_bitrate_kbps(), 1_500);
    let after_sync_d0 = host
        .display_video_frame_budget(0, &large_4k_idr)
        .ok_or("主屏槽位应存在")?;
    assert!(
        after_sync_d0 > before_sync && after_sync_d0 >= Duration::from_secs(4),
        "既有槽位目标码率同步后 4K IDR 预算必须动态放宽：before={before_sync:?}, after={after_sync_d0:?}"
    );

    host.send_video_frame(&make_header(2, 1, true, 32), &[0x22; 32])
        .await?;
    let d1_budget = host
        .display_video_frame_budget(1, &large_4k_idr)
        .ok_or("新建副屏槽位应存在")?;
    assert_eq!(d1_budget, Duration::from_secs(8));
    assert_eq!(
        host.display_video_frame_budget(0, &large_4k_idr),
        Some(d1_budget)
    );
    host.release_display(1);
    assert_eq!(
        host.display_video_frame_budget(0, &large_4k_idr),
        Some(after_sync_d0)
    );
    pair.close().await
}

/// Verifies that the receiver drops late frames of old `draining_gop` streams, filters stale
/// `StreamReset`s, and attributes the display precisely for a 22B half frame header or a
/// pre-registered 0B Reset.
/// First lift the periodic IDR nag after truncation with a keyframe of the same display, so the
/// next event can only come from the zero-byte stream.
#[tokio::test]
async fn receiver_drops_late_draining_gop_frames_and_salvages_partial_header_display_id()
-> Result<(), Box<dyn std::error::Error>> {
    let queue = IncomingVideoQueue::new();
    let mk = |seq: u64, kf: bool| IncomingVideoFrame {
        header: make_header(seq, 0, kf, 32),
        payload: vec![seq as u8; 32],
    };
    queue.push_from_stream(Some(6), mk(10, true));
    queue.push_from_stream(Some(6), mk(11, false));
    queue.push_from_stream(Some(2), mk(1, true));
    queue.push_from_stream(Some(2), mk(2, false));
    assert!(!queue.record_stream_reset_from_stream(Some(2), Some(0), Some(1)));
    assert!(!queue.is_display_awaiting_idr(0));

    let f1 = queue.pop().await.ok_or("期望弹出新 IDR #10")?;
    let f2 = queue.pop().await.ok_or("期望弹出新 P #11")?;
    assert_eq!((f1.header.frame_seq, f2.header.frame_seq), (10, 11));

    let full_hdr = make_header(42, 3, true, 65_536).to_bytes()?;
    assert_eq!(
        salvage_partial_header_attribution(&full_hdr[..22]),
        (Some(3), Some(42))
    );

    let pair = LoopbackPair::connect(VideoQueueConfig::default()).await?;
    let (viewer, host) = (&pair.viewer, &pair.host);
    // After writing a 22-byte half frame header, truncate the stream normally with finish(): QUIC
    // guarantees the first 22 bytes arrive reliably in order before EOF triggers
    // `HeaderReadResult::ResetOrTruncated`, avoiding `sleep(15ms) + reset()` occasionally losing
    // the `display_id` attribution on heavily loaded CI because RFC 9000 allows
    // `RESET_STREAM` to drop the unacknowledged prefix.
    let mut raw_uni = host.connection().open_uni().await?;
    raw_uni.write_all(&full_hdr[..22]).await?;
    raw_uni.finish()?;
    let ev = tokio::time::timeout(Duration::from_secs(2), viewer.recv_video_event()).await??;
    assert!(matches!(
        ev,
        Some(VideoRecvEvent::StreamReset {
            display_id: Some(3)
        })
    ));

    host.send_video_frame(&make_header(43, 3, true, 16), &[0xAA; 16])
        .await?;
    let restored = tokio::time::timeout(Duration::from_secs(2), viewer.recv_video_frame())
        .await??
        .ok_or("expected display 3 recovery frame")?;
    assert_eq!(
        (restored.header.display_id, restored.header.frame_seq),
        (3, 43)
    );
    viewer.register_expected_video_display(5);
    let mut zero_uni = host.connection().open_uni().await?;
    zero_uni.reset(VarInt::from_u32(VIDEO_RESET_ERROR_CODE))?;
    let ev_zero = tokio::time::timeout(Duration::from_secs(2), viewer.recv_video_event()).await??;
    assert!(matches!(
        ev_zero,
        Some(VideoRecvEvent::StreamReset {
            display_id: Some(5)
        })
    ));
    pair.close().await
}

/// Verifies that multi-subscriber encode backpressure is aggregated per `display_id`: backpressure
/// is set **only when every active subscription slot of the display lags > 25ms**.
#[test]
fn multi_subscriber_backpressure_triggers_only_when_all_active_slots_lag_over_25ms() {
    let hub = VideoDisplayBackpressureHub::new();
    let token_d0 = hub.token_for_display(0);
    let token_d1 = hub.token_for_display(1);
    let sub_lan = hub.register_subscriber(0);
    let sub_relay = hub.register_subscriber(0);

    sub_lan.report_lag(Duration::from_millis(3));
    sub_relay.report_lag(Duration::from_millis(160));
    assert!(!token_d0.is_backpressured());

    sub_lan.report_lag(Duration::from_millis(38));
    assert!(token_d0.is_backpressured());
    assert_eq!(token_d0.oldest_pending_lag(), Duration::from_millis(38));
    assert!(!token_d1.is_backpressured());

    sub_lan.report_lag(Duration::from_millis(4));
    assert!(!token_d0.is_backpressured());

    drop(sub_lan);
    assert!(token_d0.is_backpressured());
    drop(sub_relay);
    assert!(!token_d0.is_backpressured());
}

/// Verifies that at a non-aliasing `290ms` sample step (really covering `>= 8` AWDL 90ms
/// off-channel pulses) it stays `Healthy` throughout with 0 wrong bitrate cuts,
/// and that real Bufferbloat lasting `> 1s` lowers the bitrate precisely without sending
/// self-harming IDRs.
#[test]
fn awdl_524ms_90ms_pulses_keep_healthy_while_standing_bufferbloat_cuts_without_idr() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 80_000,
        initial_bitrate_kbps: 30_000,
        min_fps: 30,
        max_fps: 60,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();
    let step = Duration::from_millis(290);

    for _ in 0..4 {
        let d = abr.observe(&make_abr_sample(TransportPathKind::DirectWan, 18, 0.0, now));
        assert_eq!(d.congestion_level, CongestionLevel::Healthy);
        now += step;
    }
    let steady_before_awdl = abr.current_bitrate_kbps();
    let awdl_anchor = now;
    let mut off_hits = 0usize;
    for _ in 0..48 {
        let off = (now.saturating_duration_since(awdl_anchor).as_millis() % 524) < 90;
        if off {
            off_hits += 1;
        }
        let (rtt_ms, loss_pct) = if off { (145, 1.2) } else { (18, 0.0) };
        let decision = abr.observe(&make_abr_sample(
            TransportPathKind::DirectWan,
            rtt_ms,
            loss_pct,
            now,
        ));
        assert_eq!(decision.congestion_level, CongestionLevel::Healthy);
        assert!(!decision.should_request_idr);
        assert!(decision.recommended_bitrate_kbps >= steady_before_awdl);
        now += step;
    }
    assert!(
        off_hits >= 8,
        "非混叠步长必须真实命中多轮 AWDL 90ms 离信道脉冲，实际命中={off_hits}"
    );

    let before_bloat = abr.current_bitrate_kbps();
    let mut saw_delay_backoff = false;
    for _ in 0..8 {
        let decision = abr.observe(&make_abr_sample(
            TransportPathKind::DirectWan,
            150,
            0.0,
            now,
        ));
        if decision.congestion_level != CongestionLevel::Healthy {
            saw_delay_backoff = true;
            assert!(!decision.should_request_idr);
        }
        now += step;
    }
    assert!(saw_delay_backoff && abr.current_bitrate_kbps() < before_bloat);
}

/// Regression test: reproduces the composition root case where
/// `WebRtcSessionSlot::sample_abr_inputs` first takes the idle Iroh connection's
/// `ext_windows(20ms)`,
/// then only overwrites `activity.rtt_ms_f32 = Some(150.0)`, verifying the `windows_source_rtt_ms`
/// check works and P2P Bufferbloat is never blinded.
#[test]
fn webrtc_p2p_rtt_override_ignores_stale_iroh_ext_windows_and_detects_bufferbloat() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 60_000,
        initial_bitrate_kbps: 30_000,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();
    let base_iroh_act = AbrLinkActivity::active_motion(20.0, 120, 15).with_rtt_windows(20.0, 20.0);
    let _ = abr.observe_with_activity(
        &make_abr_sample(TransportPathKind::DirectWan, 20, 0.0, now),
        base_iroh_act,
    );
    let initial_kbps = abr.current_bitrate_kbps();

    let mut detected_bloat = false;
    for _ in 0..6 {
        now += Duration::from_millis(290);
        // Simulates host_ext_handlers: keeps the idle Iroh's ext_windows=(20,20) and
        // windows_source_rtt_ms=Some(20), only overwriting the P2P rtt=150ms.
        let mut p2p_overridden = base_iroh_act;
        p2p_overridden.rtt_ms_f32 = Some(150.0);
        let d = abr.observe_with_activity(
            &make_abr_sample(TransportPathKind::DirectWan, 150, 0.0, now),
            p2p_overridden,
        );
        if d.congestion_level == CongestionLevel::Severe {
            detected_bloat = true;
            assert!(!d.should_request_idr);
        }
    }
    assert!(
        detected_bloat && abr.current_bitrate_kbps() < initial_kbps,
        "WebRTC P2P 覆写 rtt_ms_f32 后必须忽略空闲 Iroh 的 20ms ext_windows 并检出 150ms Bufferbloat"
    );
}

/// Verifies that a hot switch from a wired NIC (`PathId(0)`, `0.4ms`) to Wi-Fi (`PathId(1)`,
/// `58.0ms`), both `DirectLan`, resets the baseline immediately.
#[test]
fn wired_to_wifi_same_direct_lan_path_id_change_resets_rtt_baseline_immediately() {
    let mut tracker = SlidingMinRttTracker::new();
    let t0 = Instant::now();
    let _ = tracker.observe(t0, 0.4);
    tracker.reset();
    let (win, base) = tracker.observe(t0 + Duration::from_millis(80), 58.0);
    assert_eq!(
        (win, base, tracker.standing_queue_delay_ms()),
        (Some(58.0), Some(58.0), 0.0)
    );

    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 100_000,
        initial_bitrate_kbps: 50_000,
        ..AbrConfig::default()
    });
    let mut now = t0;
    for _ in 0..4 {
        let act =
            AbrLinkActivity::active_motion(0.4, 150, 16).with_quic_path_id(PathId::from(0u32));
        let d = abr.observe_with_activity(
            &make_abr_sample(TransportPathKind::DirectLan, 1, 0.0, now),
            act,
        );
        assert_eq!(d.congestion_level, CongestionLevel::Healthy);
        now += Duration::from_millis(260);
    }
    let wired_bitrate = abr.current_bitrate_kbps();

    now += Duration::from_millis(80);
    for _ in 0..6 {
        let act =
            AbrLinkActivity::active_motion(58.0, 120, 15).with_quic_path_id(PathId::from(1u32));
        let d = abr.observe_with_activity(
            &make_abr_sample(TransportPathKind::DirectLan, 58, 0.0, now),
            act,
        );
        assert_eq!(d.congestion_level, CongestionLevel::Healthy);
        assert!(d.recommended_bitrate_kbps >= wired_bitrate);
        now += Duration::from_millis(260);
    }
    assert!((abr.baseline_rtt_ms().unwrap_or(0.0) - 58.0).abs() < 0.05);
}

/// Verifies that DirectLan / DirectWan keep the original relaxed delta admission: judged only by
/// `unsent <= max_bytes`,
/// never wrongly triggering strict Relay admission and IDR recovery because a single 400 KiB frame
/// exceeds the budget or the remaining deadline is 0;
/// also verifies that the multi-display Direct byte budget and strict Relay behaviour do not bleed
/// into each other.
#[test]
fn direct_paths_keep_large_delta_admission_and_multi_display_budgets() {
    let rtt = Duration::from_millis(100);
    let cwnd = Some(50_000);
    let drain_two = estimate_gop_drain_rate_bps(TransportPathKind::DirectWan, rtt, cwnd, 2);
    assert_eq!(drain_two, 262_144);
    let (_, wan_bytes) = in_flight_budget_for_link(TransportPathKind::DirectWan, 100);
    assert_eq!(wan_bytes, 768 * 1024);
    let budget_two = (wan_bytes as u64 / 2).max(16 * 1024);
    let sample = GopPacingSample {
        slot_bps: drain_two,
        budget_bytes: budget_two,
        route_changed: false,
        strict_relay_pacing: false,
    };
    let large_delta = 400 * 1024_u64;
    assert!(large_delta > budget_two);
    assert_eq!(
        evaluate_gop_budget_step(&sample, 0, large_delta, Duration::ZERO),
        GopBudgetStep::Ready,
        "DirectWan 两屏空流上 400 KiB 大 P 帧必须放行，不能因帧体积或截止时间为 0 丢弃"
    );
    assert_eq!(
        evaluate_gop_budget_step(&sample, budget_two, large_delta, Duration::ZERO),
        GopBudgetStep::Ready
    );
    let wait = evaluate_gop_budget_step(
        &sample,
        budget_two + 1,
        large_delta,
        Duration::from_millis(160),
    );
    assert!(
        matches!(wait, GopBudgetStep::Wait(delay) if delay > Duration::ZERO && delay <= Duration::from_millis(5))
    );
    assert_eq!(
        evaluate_gop_budget_step(&sample, budget_two + 1, large_delta, Duration::ZERO),
        GopBudgetStep::Drop
    );

    let (_, lan_bytes) = in_flight_budget_for_link(TransportPathKind::DirectLan, 1);
    for slots in 2..=5_usize {
        let rate = estimate_gop_drain_rate_bps(
            TransportPathKind::DirectLan,
            Duration::from_millis(1),
            Some(256 * 1024),
            slots,
        );
        let budget = (lan_bytes as u64 / slots as u64).max(16 * 1024);
        let direct_sample = GopPacingSample {
            slot_bps: rate,
            budget_bytes: budget,
            route_changed: false,
            strict_relay_pacing: false,
        };
        assert_eq!(
            evaluate_gop_budget_step(&direct_sample, 0, 1024 * 1024, Duration::from_millis(160)),
            GopBudgetStep::Ready
        );
        assert_eq!(
            evaluate_gop_budget_step(
                &direct_sample,
                budget,
                1024 * 1024,
                Duration::from_millis(160)
            ),
            GopBudgetStep::Ready
        );
    }

    let relay = compute_relay_link_pacing(
        TransportPathKind::Relay,
        Duration::from_millis(600),
        None,
        1,
        2_000,
    );
    let relay_sample = GopPacingSample {
        slot_bps: relay.slot_bps,
        budget_bytes: relay.budget_bytes,
        route_changed: false,
        strict_relay_pacing: true,
    };
    assert_eq!(
        evaluate_gop_budget_step(&relay_sample, 0, large_delta, Duration::from_millis(160)),
        GopBudgetStep::Drop,
        "Relay 严格准入仍必须拒绝超出预算且超出截止时间的超大单帧"
    );
}

/// Verifies that the estimator settles by segment when the rate drops, and fully ignores backwards
/// out-of-order timestamps (must not rewrite last_rate_bps).
#[test]
fn gop_estimator_handles_rate_decrease_and_ignores_out_of_order_timestamps() {
    let t0 = Instant::now();
    let mut gop = GopStreamEstimator::new(t0);
    gop.record_written(200_000, true, t0, 50_000);
    let t1 = t0 + Duration::from_secs(1);
    assert_eq!(gop.estimated_unsent_bytes(t1, 50_000), 150_000);

    assert_eq!(
        gop.estimated_unsent_bytes(t0, 250_000),
        150_000,
        "乱序倒退时间戳必须被完全忽略，不得回退欠账或改写速率游标"
    );
    let t2 = t1 + Duration::from_secs(1);
    assert_eq!(
        gop.estimated_unsent_bytes(t2, 50_000),
        100_000,
        "被忽略的乱序高速率不得污染后续按 50 kB/s 的排空结算"
    );

    let mut dec = GopStreamEstimator::new(t0);
    dec.record_written(300_000, true, t0, 250_000);
    assert_eq!(
        dec.estimated_unsent_bytes(t1, 50_000),
        50_000,
        "t0..t1 已流逝区间仍按旧高速 250 kB/s 结算"
    );
    assert_eq!(
        dec.estimated_unsent_bytes(t1 + Duration::from_secs(1), 50_000),
        0,
        "t1 之后 1s 才按新低速 50 kB/s 排空剩余字节"
    );
}

/// Verifies that the budget wait returns the latest resampled rate: during multi-display shrinking,
/// rate changes or path generation changes the old `slot_bps`
/// is not carried back into later write/evacuation records, and the wait can be interrupted
/// instantly by preemption and the cancel token.
#[tokio::test]
async fn wait_result_carries_latest_rate_across_slot_and_rate_changes() {
    let now = Instant::now();
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let preempt = Arc::new(Notify::new());
    let shutdown = CancellationToken::new();

    let four_slots = compute_relay_link_pacing(
        TransportPathKind::Relay,
        Duration::from_millis(600),
        None,
        4,
        400,
    );
    let one_slot = compute_relay_link_pacing(
        TransportPathKind::Relay,
        Duration::from_millis(600),
        None,
        1,
        400,
    );
    assert_eq!(
        (four_slots.slot_bps, four_slots.budget_bytes),
        (12_500, 1_000)
    );
    assert_eq!((one_slot.slot_bps, one_slot.budget_bytes), (50_000, 4_000));
    let mut estimator = GopStreamEstimator::new(now);
    estimator.record_written(800, true, now, four_slots.slot_bps);
    let mut calls = 0_u32;
    let mut sample_pacing = || -> GopPacingSample {
        calls += 1;
        let pacing = if calls == 1 { four_slots } else { one_slot };
        GopPacingSample {
            slot_bps: pacing.slot_bps,
            budget_bytes: pacing.budget_bytes,
            route_changed: false,
            strict_relay_pacing: true,
        }
    };
    let result = wait_for_gop_send_budget(GopBudgetWaitCtx {
        estimator: &mut estimator,
        frame_bytes: 500,
        enqueued_at: now,
        budget: Duration::from_secs(1),
        backlog: &backlog,
        bp_handle: None,
        preempt_notify: &preempt,
        shutdown: &shutdown,
        sample_pacing: &mut sample_pacing,
    })
    .await;
    assert_eq!(
        result,
        GopBudgetWaitResult {
            outcome: VideoWriteOutcome::Sent,
            slot_bps: 50_000,
        },
        "4 屏缩为 1 屏后必须返回最新 50 kB/s，而不是等待前旧 12.5 kB/s"
    );
    assert!(calls >= 2);

    let mut estimator2 = GopStreamEstimator::new(now);
    estimator2.record_written(100_000, true, now, one_slot.slot_bps);
    let mut calls2 = 0_u32;
    let mut sample_pacing2 = || -> GopPacingSample {
        calls2 += 1;
        let (pacing, route_changed) = if calls2 == 1 {
            (one_slot, false)
        } else {
            (four_slots, true)
        };
        GopPacingSample {
            slot_bps: pacing.slot_bps,
            budget_bytes: pacing.budget_bytes,
            route_changed,
            strict_relay_pacing: true,
        }
    };
    let result2 = wait_for_gop_send_budget(GopBudgetWaitCtx {
        estimator: &mut estimator2,
        frame_bytes: 1_000,
        enqueued_at: now,
        budget: Duration::from_secs(1),
        backlog: &backlog,
        bp_handle: None,
        preempt_notify: &preempt,
        shutdown: &shutdown,
        sample_pacing: &mut sample_pacing2,
    })
    .await;
    assert_eq!(
        result2,
        GopBudgetWaitResult {
            outcome: VideoWriteOutcome::Reset,
            slot_bps: four_slots.slot_bps,
        },
        "路径换代/降速中断等待时必须把最新低速率带回疏散流程"
    );

    let mut estimator3 = GopStreamEstimator::new(now);
    estimator3.record_written(200_000, true, now, 43_750);
    let cancel_token = CancellationToken::new();
    let cancel_clone = cancel_token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_clone.cancel();
    });
    let mut sample_pacing3 = || GopPacingSample {
        slot_bps: 43_750,
        budget_bytes: 3_500,
        route_changed: false,
        strict_relay_pacing: true,
    };
    let started = Instant::now();
    let cancelled = wait_for_gop_send_budget(GopBudgetWaitCtx {
        estimator: &mut estimator3,
        frame_bytes: 1_000,
        enqueued_at: now,
        budget: Duration::from_secs(6),
        backlog: &backlog,
        bp_handle: None,
        preempt_notify: &preempt,
        shutdown: &cancel_token,
        sample_pacing: &mut sample_pacing3,
    })
    .await;
    assert_eq!(cancelled.outcome, VideoWriteOutcome::ConnectionClosed);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "多秒级首帧预算等待必须在取消令牌触发后迅速退出，实际={:?}",
        started.elapsed()
    );
}
