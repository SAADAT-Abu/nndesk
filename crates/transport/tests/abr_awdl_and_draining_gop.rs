//! Wave 1 传输流控（单流排空、`draining_gop` 防 IDR 雪崩、多订阅者编码背压）与抗 Wi-Fi AWDL 抖动 ABR 回归测试集。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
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
    decide_gop_termination, estimate_gop_drain_rate_bps, salvage_partial_header_attribution,
};

/// 构造测试用 `VideoFrameHeader`。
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

/// 构造测试用 `AbrSample`。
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
    /// 建立一对环回 `IrohTransportEndpoint` 与已连接的 `(viewer, host)` 对端句柄。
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

    /// 有界优雅关闭环回连接与双端点。
    async fn close(self) -> Result<(), Box<dyn std::error::Error>> {
        let at = Instant::now() + Duration::from_secs(3);
        self.viewer.close("done", at).await?;
        self.host.close("done", at).await?;
        self.viewer_ep.shutdown(at).await?;
        self.host_ep.shutdown(at).await?;
        Ok(())
    }
}

/// 验证单流 `GopStreamEstimator` 累计字节严格单调递增、亚毫秒高频轮询零截断死锁、
/// 链路降速下未发字节仍严格单调递减归零，且 `decide_gop_termination` 精确区分半帧损坏与排空状态。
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

/// 真实双 Iroh QUIC 环回测试：发送大体积 4K IDR（512 KiB）后瞬间涌入 8 帧高刷 P 帧挤满队列淘汰未入流 P 帧，
/// 在途首帧 4K IDR 必须通过 `draining_gop` 完整送达出画面（严禁被 `reset(0x1002)` 误杀成黑屏），并在新 IDR 后恢复。
/// 仅主屏回调满足恢复条件；单个观察者可直接消费回调提前留下的许可。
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

/// 验证大体积 4K IDR 动态预算及 `IrohPeerTransport::set_video_target_bitrate_kbps` 在生产发送槽位（含已有与新建槽位）全链路生效。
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
    // 通过生产公开入口将目标码率压低至 1.5 Mbps：既有主屏槽位与后续新建副屏槽位均必须实时放宽 4K IDR 预算！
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

/// 验证接收端丢弃 `draining_gop` 旧流迟到帧、过滤陈旧 `StreamReset`，并在半截 22B 帧头或预注册 0B Reset 下精确归因屏幕。
/// 先用同屏关键帧解除截断后的周期性 IDR 催促，使下一次事件只可能来自零字节流。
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
    // 写入 22 字节半截帧头后以 finish() 正常截断流：QUIC 保证前 22 字节可靠有序送达后再以 EOF 触发
    // `HeaderReadResult::ResetOrTruncated`，避免 `sleep(15ms) + reset()` 在高负载 CI 上因 RFC 9000 允许
    // `RESET_STREAM` 丢弃未确认前缀而偶发丢失 `display_id` 归因。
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

/// 验证多订阅者按 `display_id` 聚合编码背压：**仅当该屏幕全部活跃订阅槽位均滞留 > 25ms** 时才置位背压。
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

/// 验证非混叠 `290ms` 采样步长下（真实覆盖 `>= 8` 次 AWDL 90ms 离信道脉冲）全程保持 `Healthy` 0 次误砍码率，
/// 且持续 `> 1s` 的真实 Bufferbloat 精准降码率且不发自残式 IDR。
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

/// 回归测试：还原组合根 `WebRtcSessionSlot::sample_abr_inputs` 先取空闲 Iroh 连接 `ext_windows(20ms)`、
/// 再仅覆写 `activity.rtt_ms_f32 = Some(150.0)` 的场景，验证 `windows_source_rtt_ms` 校验生效、绝不致盲 P2P Bufferbloat。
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
        // 模拟 host_ext_handlers：保留空闲 Iroh 的 ext_windows=(20,20) 与 windows_source_rtt_ms=Some(20)，仅覆写 P2P rtt=150ms。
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

/// 验证同为 `DirectLan` 的有线网卡（`PathId(0)`，`0.4ms`）热切换至 Wi-Fi（`PathId(1)`，`58.0ms`）时立即重置基线。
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
