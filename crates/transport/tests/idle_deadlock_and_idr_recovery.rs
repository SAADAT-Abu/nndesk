//! Transport layer regression tests against idle deadlock and for stream break self-healing:
//! 1. `AbrController::observe_with_activity` locks `IdleHold` when there are no regular motion
//!    frames or only `STILL_KEEPALIVE` keepalive pulses are sent,
//!    never climbing blindly to 45~120 Mbps, and warming up QUIC BBRv3 smoothly over the first few
//!    sample periods after motion resumes;
//! 2. microsecond float RTT (`duration_to_millis_f32` / `duration_to_ceil_millis_u32`) removes the
//!    budget collapse caused by LAN `<1ms` integer truncation to `0`;
//! 3. a single frame drop (`delta_dropped == 1`) or a single stream reset
//!    (`delta_stream_resets == 1`) sets `should_request_idr = true` immediately;
//! 4. `SenderIdrDemandState` fixes the hole where a keyframe write timing out halfway with a Reset
//!    failed to set `skip_deltas_until_idr`, covering the 150ms throttle merge and the 500ms nag;
//! 5. with real dual Iroh QUIC endpoints, a half-written `Reset(0x1002)` video stream is no longer
//!    silently swallowed as `Ok(None)`, but explicitly produces a `StreamReset` event and callback.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::endpoint::VarInt;
use nndesk_application::ports::transport::{PeerConnectionStats, PeerTransport, TransportEndpoint};
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use nndesk_transport::{
    AbrAdjustmentReason, AbrConfig, AbrController, AbrLinkActivity, AbrSample, EndpointConfig,
    IDR_CALLBACK_THROTTLE, IDR_STALL_REMINDER_INTERVAL, IrohTransportEndpoint, QueuedVideoFrame,
    SenderIdrDemandState, VIDEO_RESET_ERROR_CODE, VideoFrameBacklog, VideoQueueConfig,
    VideoRecvEvent, duration_to_ceil_millis_u32, duration_to_millis_f32,
};

/// Isolates the effect of path and RTT on the send budget, without simulating diagnostic text
/// unrelated to the budget.
fn make_sample(path_kind: TransportPathKind, rtt_ms: u32, sampled_at: Instant) -> AbrSample {
    AbrSample {
        stats: PeerConnectionStats {
            path_kind,
            rtt_ms,
            packet_loss_pct: 0.0,
            tx_bitrate_kbps: 0,
            rx_bitrate_kbps: 0,
            remote_addr: None,
            p2p_upgrade_phase: Default::default(),
            p2p_diagnostics: String::new(),
        },
        dropped_video_frames: 0,
        sampled_at,
    }
}

/// Verifies that when the picture is still (0 frames or only `1~2fps` `STILL_KEEPALIVE` keepalive
/// frames) ABR is in `IdleHold`,
/// never running `AdditiveRecovery` to push the bitrate up to 45~120 Mbps, and that after motion
/// resumes it starts smoothly through the BBRv3 warm-up limit.
#[test]
fn abr_idle_hold_freezes_bitrate_on_keepalive_and_warms_up_smoothly_on_motion_resume() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 1_500,
        max_bitrate_kbps: 120_000,
        initial_bitrate_kbps: 12_000,
        lan_cap_bitrate_kbps: 120_000,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    for _ in 0..8 {
        let _ = abr.observe_with_activity(
            &make_sample(TransportPathKind::DirectLan, 1, now),
            AbrLinkActivity::active_motion(0.45, 120, 18),
        );
        now += Duration::from_millis(300);
    }
    let active_peak = abr.current_bitrate_kbps();
    assert!(
        active_peak > 15_000,
        "运动期应正常增长码率，当前={active_peak}"
    );

    for tick in 0..100u32 {
        let ka_frames = u64::from(tick.is_multiple_of(3));
        let decision = abr.observe_with_activity(
            &make_sample(TransportPathKind::DirectLan, 1, now),
            AbrLinkActivity::idle_or_keepalive(0.42, ka_frames, ka_frames),
        );
        assert_eq!(
            decision.reason,
            AbrAdjustmentReason::IdleHold,
            "静止期（含保活脉冲）必须维持 IdleHold 冻结态"
        );
        assert!(
            decision.recommended_bitrate_kbps <= active_peak,
            "IdleHold 期间严禁盲目爬升码率：peak={active_peak}, got={}",
            decision.recommended_bitrate_kbps
        );
        assert!(
            decision.recommended_bitrate_kbps < 45_000,
            "绝不能把空闲链路推高到 45~120 Mbps：got={}",
            decision.recommended_bitrate_kbps
        );
        now += Duration::from_millis(300);
    }

    let resume_first = abr.observe_with_activity(
        &make_sample(TransportPathKind::DirectLan, 1, now),
        AbrLinkActivity::active_motion(0.50, 80, 12),
    );
    assert!(
        resume_first.recommended_bitrate_kbps <= active_peak,
        "长静置恢复首拍不得高于静置前峰值冲垮 BBRv3 pacing"
    );
    now += Duration::from_millis(300);
    let resume_second = abr.observe_with_activity(
        &make_sample(TransportPathKind::DirectLan, 1, now),
        AbrLinkActivity::active_motion(0.50, 90, 15),
    );
    let warmup_cap = ((resume_first.recommended_bitrate_kbps as f32) * 1.16) as u32 + 10;
    assert!(
        resume_second.recommended_bitrate_kbps <= warmup_cap,
        "预热窗口涨幅必须受 <=15% 斜率保护：first={}, second={}",
        resume_first.recommended_bitrate_kbps,
        resume_second.recommended_bitrate_kbps
    );
}

/// Verifies that a LAN sub-millisecond RTT (e.g. `350 µs`) keeps microsecond float precision and
/// non-zero ceiling rounding, so the send budget no longer falls wrongly into the `0ms -> 120ms`
/// floor.
#[test]
fn sub_millisecond_lan_rtt_preserves_microsecond_precision_and_healthy_send_budget() {
    let sub_ms = Duration::from_micros(350);
    let f32_ms = duration_to_millis_f32(sub_ms);
    assert!(
        (f32_ms - 0.35).abs() < 0.005,
        "350us 应精确换算为 0.35ms，实际={f32_ms}"
    );
    assert_eq!(
        duration_to_ceil_millis_u32(sub_ms),
        1,
        "非零亚毫秒 RTT 的整数展示值应向上取整为 1ms 而非截断为 0"
    );
    assert_eq!(duration_to_ceil_millis_u32(Duration::ZERO), 0);

    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    backlog.update_link_state(sub_ms, TransportPathKind::DirectLan);

    let now = Instant::now();
    let delta_frame = QueuedVideoFrame {
        header: VideoFrameHeader::new(
            2,
            10_000,
            0,
            WireVideoCodec::Hevc,
            FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT),
            4_096,
        ),
        payload: Bytes::from_static(&[0u8; 64]),
        enqueued_at: now,
    };
    let kf_frame = QueuedVideoFrame {
        header: VideoFrameHeader::new(
            1,
            9_000,
            0,
            WireVideoCodec::Hevc,
            FrameFlags::empty()
                .with(FrameFlags::KEY_FRAME)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            65_536,
        ),
        payload: Bytes::from_static(&[0u8; 64]),
        enqueued_at: now,
    };

    assert!(
        backlog.frame_budget(&delta_frame) >= Duration::from_millis(200),
        "真实亚毫秒 LAN RTT 下 P 帧预算不得跌落至 100ms 未连接兜底值"
    );
    assert!(
        backlog.frame_budget(&kf_frame) >= Duration::from_millis(600),
        "真实亚毫秒 LAN RTT 下关键帧预算应 >= 600ms，根治大 4K IDR 120ms 被腰斩 Reset"
    );
}

/// Verifies that a single frame drop (`delta_dropped == 1`) or a single stream Reset
/// (`delta_stream_resets == 1`) sets `should_request_idr = true` immediately,
/// and that `VideoFrameBacklog` strictly distinguishes `STILL_KEEPALIVE` keepalive frames from
/// regular motion frames.
#[test]
fn single_frame_drop_or_reset_immediately_requests_idr_and_backlog_separates_keepalive() {
    let mut abr = AbrController::new(AbrConfig::default());
    let mut now = Instant::now();

    let d1 = abr.observe_with_activity(
        &AbrSample {
            stats: PeerConnectionStats {
                path_kind: TransportPathKind::DirectWan,
                rtt_ms: 25,
                packet_loss_pct: 0.0,
                tx_bitrate_kbps: 8_000,
                rx_bitrate_kbps: 64,
                remote_addr: None,
                p2p_upgrade_phase: Default::default(),
                p2p_diagnostics: String::new(),
            },
            dropped_video_frames: 1,
            sampled_at: now,
        },
        AbrLinkActivity {
            regular_video_frames_sent: 10,
            keepalive_frames_sent: 0,
            window_sent_packets: Some(60),
            delta_stream_resets: 0,
            rtt_ms_f32: Some(25.0),
            ..AbrLinkActivity::default()
        },
    );
    assert!(
        d1.should_request_idr,
        "单帧丢弃（delta_dropped == 1）必须立即请求 IDR"
    );

    now += Duration::from_millis(300);
    let d2 = abr.observe_with_activity(
        &AbrSample {
            stats: PeerConnectionStats {
                path_kind: TransportPathKind::DirectWan,
                rtt_ms: 25,
                packet_loss_pct: 0.0,
                tx_bitrate_kbps: 8_000,
                rx_bitrate_kbps: 64,
                remote_addr: None,
                p2p_upgrade_phase: Default::default(),
                p2p_diagnostics: String::new(),
            },
            dropped_video_frames: 1,
            sampled_at: now,
        },
        AbrLinkActivity {
            regular_video_frames_sent: 10,
            keepalive_frames_sent: 0,
            window_sent_packets: Some(60),
            delta_stream_resets: 1,
            rtt_ms_f32: Some(25.0),
            ..AbrLinkActivity::default()
        },
    );
    assert!(
        d2.should_request_idr,
        "单次流 Reset（delta_stream_resets == 1）即使无队列丢帧也必须立即请求 IDR"
    );

    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig {
        max_pending_frames: 1,
        frame_timeout: Duration::from_millis(100),
        keyframe_timeout_multiplier: 2,
    });
    let keepalive_hdr = VideoFrameHeader::new(
        10,
        1_000,
        0,
        WireVideoCodec::H264,
        FrameFlags::empty()
            .with(FrameFlags::END_OF_ACCESS_UNIT)
            .with(FrameFlags::STILL_KEEPALIVE),
        128,
    );
    backlog.push(
        QueuedVideoFrame {
            header: keepalive_hdr,
            payload: Bytes::from_static(&[1, 2, 3]),
            enqueued_at: now,
        },
        now,
    );
    let (_, is_ka) = backlog.pop_next_with_kind(now).expect("keepalive frame");
    assert!(is_ka, "带 STILL_KEEPALIVE 标志的帧必须识别为保活帧");
    backlog.record_sent_with_kind(is_ka);
    assert_eq!(backlog.metrics().sent_keepalive_frames, 1);
    assert_eq!(backlog.metrics().regular_sent_frames(), 0);
}

/// Verifies that `SenderIdrDemandState` fixes the hole where a keyframe write timing out halfway
/// with a Reset failed to set `skip_deltas_until_idr`,
/// and precisely applies the 150ms throttle merge and the 500ms nag when no keyframe keeps
/// arriving.
#[test]
fn sender_idr_demand_state_handles_keyframe_mid_write_reset_throttle_and_500ms_reminder() {
    let mut state = SenderIdrDemandState::new();
    let t0 = Instant::now();

    assert!(state.on_gop_broken(t0));
    assert!(state.is_skipping_deltas());

    let t50 = t0 + Duration::from_millis(50);
    assert!(!state.on_gop_broken(t50));
    assert!(
        state.poll_scheduled_callback(t0 + IDR_CALLBACK_THROTTLE),
        "满 150ms 节流窗口后应触发合并的回调"
    );

    // Reproduces the original video_plane.rs:541 hole: a keyframe is dequeued and then its write
    // times out halfway with a Reset!
    state.on_keyframe_dequeued();
    assert!(!state.is_skipping_deltas());
    let t320 = t0 + Duration::from_millis(320);
    assert!(
        state.on_gop_broken(t320),
        "关键帧写半截超时 Reset 后必须重新置 skip_deltas_until_idr = true 并立即回调"
    );
    assert!(state.is_skipping_deltas());

    assert!(!state.poll_scheduled_callback(t320 + Duration::from_millis(400)));
    assert!(
        state.poll_scheduled_callback(t320 + IDR_STALL_REMINDER_INTERVAL),
        "skip_deltas_until_idr 持续满 500ms 未收到关键帧时必须自动再次催促 IDR"
    );

    state.on_keyframe_dequeued();
    state.on_keyframe_sent();
    assert!(!state.is_skipping_deltas());
    assert_eq!(state.next_wakeup_delay(t320 + Duration::from_secs(1)), None);
}

/// Real dual Iroh QUIC endpoint integration test: when the sender's GoP Uni-Stream runs
/// `reset(0x1002)` halfway through a write,
/// the viewer's `IrohPeerTransport` must never silently swallow it as `Ok(None)`, but must report
/// `VideoRecvEvent::StreamReset` immediately and fire the callback.
#[tokio::test]
async fn real_iroh_receiver_surfaces_stream_reset_on_truncated_gop_stream()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;

    let accept_task = tokio::spawn(async move {
        let incoming = host_ep.accept_peer().await?;
        Ok::<_, nndesk_application::AppError>((host_ep, incoming))
    });

    let connect_deadline = Instant::now() + Duration::from_secs(5);
    let viewer_conn = viewer_ep.connect_peer(host_addr, connect_deadline).await?;
    let (host_ep, host_conn) = accept_task.await??;

    let reset_cb_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&reset_cb_hits);
    viewer_conn.set_on_recv_stream_reset(Arc::new(move || {
        hits_clone.fetch_add(1, Ordering::SeqCst);
    }));

    let mut raw_uni = host_conn.connection().open_uni().await?;
    let declared_hdr = VideoFrameHeader::new(
        77,
        999_000,
        0,
        WireVideoCodec::Hevc,
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        32_768,
    )
    .with_encode_time_us(1_250);
    raw_uni.write_all(&declared_hdr.to_bytes()?).await?;
    raw_uni.write_all(&[0xAA; 1_024]).await?;
    let _ = raw_uni.reset(VarInt::from_u32(VIDEO_RESET_ERROR_CODE));

    let event = tokio::time::timeout(Duration::from_secs(3), viewer_conn.recv_video_event())
        .await?
        .expect("recv_video_event ok");
    assert!(
        matches!(event, Some(VideoRecvEvent::StreamReset { .. })),
        "半截 Reset 的 GoP 流必须明确返回 StreamReset 而非静默丢弃，实际={event:?}"
    );
    assert!(
        reset_cb_hits.load(Ordering::SeqCst) >= 1,
        "主控端 on_recv_stream_reset 回调必须立即触发以发送 RequestIdr"
    );

    let valid_payload = [0x00u8, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84];
    let recovery_hdr = VideoFrameHeader::new(
        78,
        1_002_000,
        0,
        WireVideoCodec::H264,
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        valid_payload.len() as u32,
    )
    .with_encode_time_us(980);
    host_conn
        .send_video_frame(&recovery_hdr, &valid_payload)
        .await?;

    let recovered =
        tokio::time::timeout(Duration::from_secs(3), viewer_conn.recv_video_event()).await??;
    match recovered {
        Some(VideoRecvEvent::Frame(frame)) => {
            assert_eq!(frame.header.frame_seq, 78);
            assert_eq!(frame.header.encode_time_us, 980);
            assert_eq!(frame.payload.as_slice(), &valid_payload);
        }
        other => panic!("StreamReset 后补发的完整 IDR 必须正常接收，实际={other:?}"),
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    viewer_conn.close("done", deadline).await?;
    host_conn.close("done", deadline).await?;
    viewer_ep.shutdown(deadline).await?;
    host_ep.shutdown(deadline).await?;
    Ok(())
}

/// Verifies that after the receiver hits a half-written `StreamReset`:
/// 1. even if `set_on_recv_stream_reset` is bound late after the stream reset, the first IDR
///    request is fired immediately to remove the race;
/// 2. if the host keeps not sending a `KEY_FRAME` (e.g. the first `RequestIdr` was suppressed in
///    its cooldown window), the receive queue automatically reports again after a full `500ms`
///    `VideoRecvEvent::StreamReset` and fires the callback again, stopping the nag completely only
///    once a real keyframe arrives.
#[tokio::test]
async fn receiver_stream_reset_late_bind_and_500ms_periodic_reminder_until_keyframe()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;

    let accept_task = tokio::spawn(async move {
        let incoming = host_ep.accept_peer().await?;
        Ok::<_, nndesk_application::AppError>((host_ep, incoming))
    });
    let viewer_conn = viewer_ep
        .connect_peer(host_addr, Instant::now() + Duration::from_secs(5))
        .await?;
    let (host_ep, host_conn) = accept_task.await??;

    let mut raw_uni = host_conn.connection().open_uni().await?;
    let truncated_hdr = VideoFrameHeader::new(
        1,
        10_000,
        2,
        WireVideoCodec::Hevc,
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        16_384,
    );
    raw_uni.write_all(&truncated_hdr.to_bytes()?).await?;
    raw_uni.write_all(&[0xCC; 512]).await?;
    let _ = raw_uni.reset(VarInt::from_u32(VIDEO_RESET_ERROR_CODE));

    let first_ev =
        tokio::time::timeout(Duration::from_secs(2), viewer_conn.recv_video_event()).await??;
    assert!(matches!(first_ev, Some(VideoRecvEvent::StreamReset { .. })));

    let reset_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&reset_hits);
    viewer_conn.set_on_recv_stream_reset(Arc::new(move || {
        hits_clone.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(reset_hits.load(Ordering::SeqCst), 1);

    let remind_ev =
        tokio::time::timeout(Duration::from_millis(850), viewer_conn.recv_video_event()).await??;
    assert!(matches!(
        remind_ev,
        Some(VideoRecvEvent::StreamReset { .. })
    ));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(reset_hits.load(Ordering::SeqCst) >= 2);

    let kf_payload = [0x00u8, 0x00, 0x00, 0x01, 0x65, 0x88];
    let kf_hdr = VideoFrameHeader::new(
        2,
        550_000,
        2,
        WireVideoCodec::H264,
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        kf_payload.len() as u32,
    );
    host_conn.send_video_frame(&kf_hdr, &kf_payload).await?;
    let frame_ev =
        tokio::time::timeout(Duration::from_secs(2), viewer_conn.recv_video_event()).await??;
    assert!(matches!(frame_ev, Some(VideoRecvEvent::Frame(f)) if f.header.frame_seq == 2));

    let deadline = Instant::now() + Duration::from_secs(3);
    viewer_conn.close("done", deadline).await?;
    host_conn.close("done", deadline).await?;
    viewer_ep.shutdown(deadline).await?;
    host_ep.shutdown(deadline).await?;
    Ok(())
}
