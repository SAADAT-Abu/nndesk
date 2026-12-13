//! 传输层防静置死锁与断流自愈回归测试：
//! 1. `AbrController::observe_with_activity` 在无常规运动帧或仅发送 `STILL_KEEPALIVE` 保活脉冲时锁定 `IdleHold`，
//!    严禁盲目爬升至 45~120 Mbps，并在恢复运动后前几个采样周期平滑预热 QUIC BBRv3；
//! 2. 微秒级浮点 RTT（`duration_to_millis_f32` / `duration_to_ceil_millis_u32`）消除局域网 `<1ms` 整数截断成 `0` 导致预算塌缩；
//! 3. 单帧丢弃（`delta_dropped == 1`）或单次流重置（`delta_stream_resets == 1`）立即置 `should_request_idr = true`；
//! 4. `SenderIdrDemandState` 修复关键帧写半截超时 Reset 漏置 `skip_deltas_until_idr` 的漏洞，覆盖 150ms 节流合并与 500ms 催促；
//! 5. 真实双 Iroh QUIC 端点下，半截 `Reset(0x1002)` 视频流不再静默吞没为 `Ok(None)`，而是明确产出 `StreamReset` 事件与回调。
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

/// 隔离路径与 RTT 对发送预算的影响，不模拟与预算无关的诊断文案。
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

/// 验证画面静止（0 帧或仅 `1~2fps` `STILL_KEEPALIVE` 保活帧）时 ABR 处于 `IdleHold`，
/// 绝不执行 `AdditiveRecovery` 将码率推高到 45~120 Mbps，且恢复运动后通过 BBRv3 预热限幅平滑起步。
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

/// 验证局域网亚毫秒 RTT（如 `350 µs`）保留微秒浮点精度且非零向上取整，发送预算不再误落入 `0ms -> 120ms` 地板。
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

/// 验证单帧丢弃（`delta_dropped == 1`）或单次流 Reset（`delta_stream_resets == 1`）立即置 `should_request_idr = true`，
/// 且 `VideoFrameBacklog` 严格区分 `STILL_KEEPALIVE` 保活帧与常规运动帧。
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

/// 验证 `SenderIdrDemandState` 修复关键帧写半截超时 Reset 漏置 `skip_deltas_until_idr` 的漏洞，
/// 并精确执行 150ms 节流合并与 500ms 持续未收到关键帧催促。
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

    // 复现原 video_plane.rs:541 漏洞：出队关键帧后写半截超时 Reset！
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

/// 真实双 Iroh QUIC 端点集成测试：当发送端 GoP Uni-Stream 写半截执行 `reset(0x1002)` 时，
/// 主控端 `IrohPeerTransport` 严禁静默吞没为 `Ok(None)`，必须立即上报 `VideoRecvEvent::StreamReset` 并触发回调。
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

/// 验证接收端遭遇半截 `StreamReset` 后：
/// 1. 即使 `set_on_recv_stream_reset` 在流重置之后才晚绑定，也会立即补触发首轮 IDR 请求消除竞态；
/// 2. 若被控端迟迟未发来 `KEY_FRAME`（如首条 `RequestIdr` 处于冷却窗口被抑制），接收队列满 `500ms` 自动再次上报
///    `VideoRecvEvent::StreamReset` 并再次触发回调，直至收到真正的关键帧后彻底停止催促。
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
