//! Plane 2 视频零积压队列与拥塞弃旧（`reset()`）集成测试：验证关键帧优先保护与零 bufferbloat。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use bytes::Bytes;
use nndesk_application::ports::transport::{PeerTransport, TransportEndpoint};
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{ControlMessage, FrameFlags, VideoFrameHeader, WireVideoCodec};
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig,
    video_plane::{
        VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write, in_flight_budget_for_link,
    },
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// 辅助函数：构造带有指定序号、关键帧标志与载荷大小的 `VideoFrameHeader`。
fn make_video_header(seq: u64, keyframe: bool, payload_len: usize) -> VideoFrameHeader {
    let flags = if keyframe {
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT)
    } else {
        FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
    };
    VideoFrameHeader::new(
        seq,
        seq * 16_666,
        0,
        WireVideoCodec::Hevc,
        flags,
        payload_len as u32,
    )
}

/// 验证待发积压超过 2 帧时优先淘汰最旧的非关键帧，严密保护关键帧不被普通 P 帧挤出。
#[test]
fn backlog_drops_oldest_delta_and_protects_keyframe() -> Result<(), Box<dyn std::error::Error>> {
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig {
        max_pending_frames: 2,
        frame_timeout: Duration::from_millis(120),
        keyframe_timeout_multiplier: 2,
    });
    let base = Instant::now();

    let push_frame = |q: &mut VideoFrameBacklog, seq: u64, kf: bool, at: Instant| {
        q.push(
            QueuedVideoFrame {
                header: make_video_header(seq, kf, 1024),
                payload: Bytes::from_static(&[0x11; 16]),
                enqueued_at: at,
            },
            at,
        )
    };

    assert!(push_frame(&mut backlog, 1, true, base).is_empty());
    assert!(push_frame(&mut backlog, 2, false, base).is_empty());
    // 第 3 帧（普通增量帧）入队后，应淘汰最旧的普通增量帧 #2；
    // 依赖 #2 的后续尾帧 #3 已不可解码，必须一并清理并置断链标记（不得被前方关键帧 #1 掩盖）。
    let evicted = push_frame(&mut backlog, 3, false, base);
    assert_eq!(evicted, vec![2, 3]);
    assert_eq!(backlog.len(), 1);
    assert!(
        backlog.take_drop_idr_demand(),
        "淘汰增量帧造成参考链断裂时，即使关键帧 #1 仍在队列前方也必须置断链标记"
    );
    // 断链后新到达的 P 帧仍依赖已丢帧，必须持续丢弃直到下一帧新 IDR 重建参考链。
    let evicted_followup = push_frame(&mut backlog, 4, false, base);
    assert_eq!(evicted_followup, vec![4]);
    assert_eq!(backlog.len(), 1);

    let first = backlog.pop_next(base).ok_or("期望弹出关键帧 #1")?;
    assert_eq!(first.header.frame_seq, 1);
    assert!(first.is_keyframe());
    assert!(backlog.pop_next(base).is_none());
    assert_eq!(backlog.metrics().dropped_backlog_frames, 3);
    // 新 IDR 重建参考链后恢复接收后续 P 帧。
    assert!(push_frame(&mut backlog, 5, true, base).is_empty());
    assert!(push_frame(&mut backlog, 6, false, base).is_empty());
    assert_eq!(backlog.len(), 2);
    Ok(())
}

/// 验证新关键帧（IDR）到达时立即清空队列中所有更旧的非关键帧，并正确处理超时帧过期清理。
#[test]
fn new_keyframe_evicts_stale_deltas_and_timeout_prunes_expired()
-> Result<(), Box<dyn std::error::Error>> {
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig {
        max_pending_frames: 2,
        frame_timeout: Duration::from_millis(100),
        keyframe_timeout_multiplier: 2,
    });
    let t0 = Instant::now();

    for seq in 1..=2 {
        let _ = backlog.push(
            QueuedVideoFrame {
                header: make_video_header(seq, false, 512),
                payload: Bytes::from_static(&[0x22; 8]),
                enqueued_at: t0,
            },
            t0,
        );
    }

    // 新 IDR #3 到来应立刻清除旧增量帧 #1 与 #2，并记为参考链正常替换（绝不伪造拥塞丢帧拉糊 ABR）。
    let evicted = backlog.push(
        QueuedVideoFrame {
            header: make_video_header(3, true, 2048),
            payload: Bytes::from_static(&[0x33; 8]),
            enqueued_at: t0,
        },
        t0,
    );
    assert_eq!(evicted, vec![1, 2]);
    assert_eq!(backlog.len(), 1);
    assert_eq!(backlog.metrics().superseded_by_keyframe_frames, 2);
    assert_eq!(backlog.metrics().total_send_drops(), 0);

    // 经过 150ms：超过普通帧 100ms，但仍在关键帧 200ms 保护期内，关键帧 #3 应保留。
    assert!(
        backlog
            .prune_expired(t0 + Duration::from_millis(150))
            .is_empty()
    );
    assert_eq!(backlog.len(), 1);

    // 经过 250ms：超过关键帧 200ms 上限，应被彻底过期淘汰，避免发送严重陈旧画面。
    let expired = backlog.prune_expired(t0 + Duration::from_millis(250));
    assert_eq!(expired, vec![3]);
    assert!(backlog.is_empty());
    assert_eq!(backlog.metrics().dropped_expired_frames, 1);
    Ok(())
}

/// 在真实双 Iroh Endpoint 环回连接上模拟突发高帧率大帧压测：
/// 验证 Plane 2 严格执行拥塞丢旧/reset 不发生无限积压，且关键帧送达后控制流仍保持畅通。
#[tokio::test]
async fn real_iroh_burst_video_triggers_congestion_drop_without_breaking_connection()
-> Result<(), Box<dyn std::error::Error>> {
    let tight_queue = VideoQueueConfig {
        max_pending_frames: 2,
        frame_timeout: Duration::from_millis(80),
        keyframe_timeout_multiplier: 2,
    };
    let host_ep =
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_video_queue(tight_queue))
            .await?;
    let viewer_ep =
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_video_queue(tight_queue))
            .await?;
    let host_addr = host_ep.local_peer_address()?;
    let deadline = Instant::now() + Duration::from_secs(10);

    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, deadline),
        host_ep.accept_peer()
    );
    let viewer = viewer_res?;
    let host = host_res?;

    // 突发连续压入 24 帧大载荷（256 KiB/帧）视频帧，其中第 1 帧和最后一帧 #24 为关键帧。
    let big_delta = vec![0x55u8; 256 * 1024];
    let big_keyframe = vec![0xAAu8; 256 * 1024];

    for seq in 1..=24u64 {
        let is_kf = seq == 1 || seq == 24;
        let payload = if is_kf { &big_keyframe } else { &big_delta };
        let header = make_video_header(seq, is_kf, payload.len());
        host.send_video_frame(&header, payload).await?;
    }

    // 故意暂缓一小段时间模拟解码端处理抖动，让发送端队列积压并淘汰/reset 旧帧。
    tokio::time::sleep(Duration::from_millis(120)).await;

    let mut received_seqs = Vec::new();
    let collect_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < collect_deadline {
        match tokio::time::timeout(Duration::from_millis(250), viewer.recv_video_frame()).await {
            Ok(Ok(Some(frame))) => {
                received_seqs.push(frame.header.frame_seq);
                if frame.header.frame_seq == 24 {
                    break;
                }
            }
            _ => break,
        }
    }

    let sender_metrics = host.video_queue_metrics();
    assert_eq!(sender_metrics.enqueued_frames, 24);
    assert!(
        sender_metrics.total_send_drops() > 0,
        "突发 24 帧大载荷应触发零积压淘汰或流 reset，实际指标：{sender_metrics:?}"
    );
    assert!(
        received_seqs.len() < 24,
        "拥塞弃旧生效后不应全量积压 24 帧全部排队送达，实际收到 {} 帧",
        received_seqs.len()
    );
    assert!(
        received_seqs.contains(&24),
        "最新关键帧 #24 必须优先送达，实际收到序号：{received_seqs:?}"
    );

    // 拥塞弃旧与 reset 后，连接和 Plane 0 控制面必须保持 100% 健康可用。
    let ping = ControlMessage::Ping {
        seq: 777,
        client_ts_us: 42_000,
    };
    viewer.send_control(&ping).await?;
    assert_eq!(host.recv_control().await?, Some(ping));

    let close_deadline = Instant::now() + Duration::from_secs(5);
    viewer.close("congestion test done", close_deadline).await?;
    host.close("congestion test done", close_deadline).await?;
    viewer_ep.shutdown(close_deadline).await?;
    host_ep.shutdown(close_deadline).await?;
    Ok(())
}

/// 回归测试：并发执行 `recv_video_frame()` 与 `close()`，连续多轮压测绝不触发 `Notify` 唤醒丢失死锁。
#[tokio::test]
async fn concurrent_recv_video_frame_and_close_never_deadlocks()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;

    for round in 0..12 {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (viewer_res, host_res) = tokio::join!(
            viewer_ep.connect_peer(host_addr.clone(), deadline),
            host_ep.accept_peer()
        );
        let viewer = viewer_res?;
        let host = host_res?;

        // 并发启动接收与关闭，精准覆盖 `IncomingVideoQueue::pop` 与 `close` 之间的竞态窗口。
        let recv_fut =
            async { tokio::time::timeout(Duration::from_secs(2), viewer.recv_video_frame()).await };
        let close_fut = async {
            if round % 2 == 1 {
                tokio::task::yield_now().await;
            }
            viewer
                .close("race close", Instant::now() + Duration::from_secs(2))
                .await
        };
        let (recv_result, close_result) = tokio::join!(recv_fut, close_fut);
        close_result?;
        let frame =
            recv_result.map_err(|_| format!("第 {round} 轮并发 pop+close 疑似死锁超时"))??;
        assert!(frame.is_none());

        host.close("peer closed", Instant::now() + Duration::from_secs(2))
            .await?;
    }

    let shutdown_deadline = Instant::now() + Duration::from_secs(5);
    viewer_ep.shutdown(shutdown_deadline).await?;
    host_ep.shutdown(shutdown_deadline).await?;
    Ok(())
}

/// 回归测试：高延迟 Relay（`rtt = 240ms`）下动态缩放超时预算、保护未送达首帧不被抢占，
/// 且真实异步慢写入超过 300ms 时首个 IDR 关键帧必须完整送达而不被旧 240ms 固定超时误杀。
#[tokio::test]
async fn high_latency_relay_protects_first_keyframe_and_completes_slow_write()
-> Result<(), Box<dyn std::error::Error>> {
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let now = Instant::now();
    let kf1 = QueuedVideoFrame {
        header: make_video_header(1, true, 128 * 1024),
        payload: Bytes::from_static(&[0xAA; 64]),
        enqueued_at: now,
    };
    let delta = QueuedVideoFrame {
        header: make_video_header(2, false, 16 * 1024),
        payload: Bytes::from_static(&[0xBB; 32]),
        enqueued_at: now,
    };
    let kf2 = QueuedVideoFrame {
        header: make_video_header(3, true, 128 * 1024),
        payload: Bytes::from_static(&[0xCC; 64]),
        enqueued_at: now,
    };

    let first_kf_budget = {
        let mut guard = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.update_link_state(Duration::from_millis(240), TransportPathKind::Relay);
        assert!(!guard.has_delivered_first_frame());

        let kf_budget = guard.frame_budget(&kf1);
        let delta_budget = guard.frame_budget(&delta);
        assert!(
            kf_budget >= Duration::from_millis(4_000),
            "首帧未送达的高延迟 Relay IDR 预算应 >= 4000ms，实际={kf_budget:?}"
        );
        assert_eq!(
            delta_budget,
            Duration::from_millis(160),
            "Relay 普通 P 帧截止时间必须严格收敛为 160ms，绝不再膨胀到 1000ms+"
        );

        // 首帧尚未送达时，即便队内已有更新关键帧等待，也不得抢占正在慢启动的首帧 IDR。
        let _ = guard.push(kf2.clone(), now);
        assert!(
            !guard.should_preempt_in_flight(true),
            "首帧未送达的高延迟 Relay 链路绝不能抢占在途首个 IDR 关键帧"
        );
        kf_budget
    };

    // 真实异步慢写入 350ms（超过旧 240ms 固定超时），并在 120ms 时注入新关键帧抢占信号：
    // 首个关键帧必须完整写完返回 Sent，绝不出现 0 fps 黑屏死循环。
    let preempt_notify = Arc::new(Notify::new());
    let shutdown = CancellationToken::new();
    let trigger_backlog = Arc::clone(&backlog);
    let trigger_notify = Arc::clone(&preempt_notify);
    let trigger = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = trigger_backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(
                QueuedVideoFrame {
                    header: make_video_header(4, true, 128 * 1024),
                    payload: Bytes::from_static(&[0xDD; 64]),
                    enqueued_at: Instant::now(),
                },
                Instant::now(),
            );
        trigger_notify.notify_waiters();
    });

    let slow_write = async {
        tokio::time::sleep(Duration::from_millis(350)).await;
        Ok::<(), ()>(())
    };
    let outcome = execute_guarded_video_write(
        slow_write,
        VideoWriteGuard {
            budget: first_kf_budget,
            is_keyframe: true,
            backlog: &backlog,
            preempt_notify: &preempt_notify,
            shutdown: &shutdown,
        },
        |_| false,
    )
    .await;
    trigger.await?;
    assert_eq!(
        outcome,
        VideoWriteOutcome::Sent,
        "超过 300ms 的首帧慢写入在高延迟 Relay 下必须完整送达"
    );

    // 标记首帧送达后：后续新 IDR 可正常恢复抢占旧 IDR，且稳态 IDR 预算仍保持 >= 2000ms。
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.record_sent();
    assert!(guard.has_delivered_first_frame());
    assert!(
        guard.frame_budget(&kf1) >= Duration::from_millis(2_000),
        "首帧送达后 240ms Relay IDR 预算仍应 >= 2000ms"
    );
    assert!(
        guard.should_preempt_in_flight(true),
        "首帧送达后，新 IDR 到达应正常抢占慢速旧 IDR"
    );
    Ok(())
}

/// 回归测试：进入 `send.stopped()` 等待对端 QUIC ACK 阶段时，普通 P 帧入队绝不误杀在途帧，
/// 仅在已送达首帧且队列出现更新 IDR 关键帧时才触发抢占。
#[test]
fn awaiting_delivery_ack_never_preempts_on_delta_frames() {
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    backlog.update_link_state(Duration::from_millis(260), TransportPathKind::Relay);
    let now = Instant::now();

    // 首帧送达前，即便队列里有新 IDR 等待，也不抢占正在等待 ACK 的首帧。
    let _ = backlog.push(
        QueuedVideoFrame {
            header: make_video_header(1, true, 100 * 1024),
            payload: Bytes::from_static(&[1; 32]),
            enqueued_at: now,
        },
        now,
    );
    assert!(!backlog.should_preempt_awaiting_ack());

    // 模拟首帧已送达并清空旧 IDR 后，仅推入多帧普通 P 帧：等待 ACK 阶段绝不能抢占。
    let _ = backlog.pop_next(now);
    backlog.record_sent();
    for seq in 2..=5 {
        let _ = backlog.push(
            QueuedVideoFrame {
                header: make_video_header(seq, false, 16 * 1024),
                payload: Bytes::from_static(&[2; 32]),
                enqueued_at: now,
            },
            now,
        );
    }
    assert!(
        !backlog.should_preempt_awaiting_ack(),
        "普通 P 帧入队绝不能在 send.stopped() 等待 ACK 期间抢占在途帧"
    );

    // 推入更新的 IDR 后，允许立即抢占废止旧在途流。
    let _ = backlog.push(
        QueuedVideoFrame {
            header: make_video_header(6, true, 120 * 1024),
            payload: Bytes::from_static(&[3; 32]),
            enqueued_at: now,
        },
        now,
    );
    assert!(backlog.should_preempt_awaiting_ack());
}

/// 回归测试：流水线在途流数与字节窗按路径和 RTT 精确缩放，
/// 低延迟国内中继（如 56ms）放行 4 路并发打破停等锁死，高延迟海外中继仍严格限流防 bufferbloat。
#[test]
fn in_flight_budget_scales_with_path_and_rtt() {
    let (lan_streams, lan_bytes) = in_flight_budget_for_link(TransportPathKind::DirectLan, 1);
    let (wan_streams, wan_bytes) = in_flight_budget_for_link(TransportPathKind::DirectWan, 35);
    let (fast_relay_s, fast_relay_b) = in_flight_budget_for_link(TransportPathKind::Relay, 56);
    let (mid_relay_s, mid_relay_b) = in_flight_budget_for_link(TransportPathKind::Relay, 220);
    let (slow_relay_s, slow_relay_b) = in_flight_budget_for_link(TransportPathKind::Relay, 450);

    assert!(lan_streams >= wan_streams && wan_streams >= fast_relay_s);
    // Relay 字节水位按默认路径码率上限的 80ms 速率窗耦合计算，彻底移除旧 192~384 KiB 固定缓冲：
    // 56ms -> 4000 kbps -> 500000 B/s * 80ms = 40000 B
    // 220ms -> 3000 kbps -> 375000 B/s * 80ms = 30000 B
    // 450ms -> 2000 kbps -> 250000 B/s * 80ms = 20000 B
    assert_eq!((fast_relay_s, fast_relay_b), (4, 40_000));
    assert_eq!((mid_relay_s, mid_relay_b), (3, 30_000));
    assert_eq!((slow_relay_s, slow_relay_b), (2, 20_000));
    assert!(lan_bytes > wan_bytes && wan_bytes > fast_relay_b);
}

/// 回归测试：30fps 1080P 连续帧（1 帧 IDR + 29 帧 P 帧）在流水线发送与接收保序门控下，
/// 必须严格按 `1..=30` 递增顺序零丢帧送达，杜绝中间 P 帧丢失或乱序触发参考链断裂。
#[tokio::test]
async fn pipelined_loopback_30fps_delivers_ordered_p_frames_without_drops()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;
    let deadline = Instant::now() + Duration::from_secs(10);

    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, deadline),
        host_ep.accept_peer()
    );
    let viewer = viewer_res?;
    let host = host_res?;

    let recv_task = tokio::spawn(async move {
        let mut seqs = Vec::with_capacity(30);
        for _ in 0..30 {
            match tokio::time::timeout(Duration::from_secs(3), viewer.recv_video_frame()).await {
                Ok(Ok(Some(frame))) => seqs.push(frame.header.frame_seq),
                _ => break,
            }
        }
        (viewer, seqs)
    });

    let idr = vec![0xA5u8; 90 * 1024];
    let delta = vec![0x5Au8; 12 * 1024];
    for seq in 1..=30u64 {
        let is_kf = seq == 1;
        let payload = if is_kf { &idr } else { &delta };
        let header = make_video_header(seq, is_kf, payload.len());
        host.send_video_frame(&header, payload).await?;
        tokio::time::sleep(Duration::from_millis(16)).await;
    }

    let (viewer, received_seqs) = recv_task.await?;
    let expected: Vec<u64> = (1..=30).collect();
    assert_eq!(
        received_seqs, expected,
        "流水线传输 30 帧连续码流必须严格有序且零丢失"
    );

    let close_deadline = Instant::now() + Duration::from_secs(5);
    viewer.close("ordered test done", close_deadline).await?;
    host.close("ordered test done", close_deadline).await?;
    viewer_ep.shutdown(close_deadline).await?;
    host_ep.shutdown(close_deadline).await?;
    Ok(())
}

/// 回归测试：GoP 保序单流下，连续发送大 P 帧（180 KiB）紧跟极小 P 帧（1 KiB）绝不会发生小帧超车乱序，
/// 且中途正常发送新 IDR 刷新参考链时，拥塞丢帧计数器 `total_send_drops()` 必须保持为 0（彻底消除 IDR->ABR 降速死循环）。
#[tokio::test]
async fn gop_ordered_stream_prevents_small_overtaking_large_and_idr_false_drops()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;
    let deadline = Instant::now() + Duration::from_secs(10);

    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, deadline),
        host_ep.accept_peer()
    );
    let viewer = viewer_res?;
    let host = host_res?;

    let (gop1_done_tx, gop1_done_rx) = tokio::sync::oneshot::channel::<()>();
    let mut gop1_done_rx = Some(gop1_done_rx);
    let recv_task = tokio::spawn(async move {
        let mut seqs = Vec::with_capacity(30);
        let mut gop1_done_tx = Some(gop1_done_tx);
        for _ in 0..30 {
            match tokio::time::timeout(Duration::from_secs(5), viewer.recv_video_frame()).await {
                Ok(Ok(Some(frame))) => {
                    seqs.push(frame.header.frame_seq);
                    if frame.header.frame_seq == 15
                        && let Some(tx) = gop1_done_tx.take()
                    {
                        let _ = tx.send(());
                    }
                }
                _ => break,
            }
        }
        (viewer, seqs)
    });

    let idr = vec![0xA1u8; 160 * 1024];
    let large_delta = vec![0xB2u8; 180 * 1024];
    let tiny_delta = vec![0xC3u8; 1024];

    for seq in 1..=30u64 {
        if seq == 16
            && let Some(rx) = gop1_done_rx.take()
        {
            // 等待首个 GoP（1..=15）全部送达接收端再发送新 IDR，避免低速 CI 虚拟机上
            // 尚未排空的大帧被新 IDR 合法 reset 顶掉而引发时序抖动。
            let _ = tokio::time::timeout(Duration::from_secs(5), rx).await;
        }
        let is_kf = seq == 1 || seq == 16;
        let payload = if is_kf {
            &idr
        } else if seq % 2 == 0 {
            &large_delta
        } else {
            &tiny_delta
        };
        let header = make_video_header(seq, is_kf, payload.len());
        host.send_video_frame(&header, payload).await?;
        // 模拟 60fps 正常推流节奏，确保大 P 帧与紧随其后的极小 P 帧交替写入同一 GoP 流。
        tokio::time::sleep(Duration::from_millis(8)).await;
    }

    let (viewer, received_seqs) = recv_task.await?;
    let expected: Vec<u64> = (1..=30).collect();
    assert_eq!(
        received_seqs, expected,
        "GoP 单流保序传输大小交替 P 帧绝不能出现小帧超车乱序或丢帧"
    );
    let metrics = host.video_queue_metrics();
    assert_eq!(
        metrics.total_send_drops(),
        0,
        "正常发送新 IDR 刷新 GoP 绝不能计入拥塞丢帧（否则诱发 ABR 正反馈糊屏）：{metrics:?}"
    );
    assert!(
        metrics.superseded_by_keyframe_frames >= 1,
        "第 16 帧新 IDR 切换 GoP 应计入 superseded_by_keyframe_frames：{metrics:?}"
    );

    let close_deadline = Instant::now() + Duration::from_secs(5);
    viewer
        .close("gop ordered test done", close_deadline)
        .await?;
    host.close("gop ordered test done", close_deadline).await?;
    viewer_ep.shutdown(close_deadline).await?;
    host_ep.shutdown(close_deadline).await?;
    Ok(())
}

/// 回归测试：当被控端热重建媒体管线且发出序号回卷的新 IDR（例如 `10 -> 11 -> 12 -> 1(IDR) -> 2 -> 3`）时，
/// 接收端 `IncomingVideoQueue` 必须在新 IDR 到来时重置已交付序号水位，绝不能把后续 `2, 3` 增量 P 帧误判为过期帧永久丢弃。
#[tokio::test]
async fn backward_idr_seq_resets_incoming_queue_cursor_for_subsequent_deltas()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;
    let deadline = Instant::now() + Duration::from_secs(10);

    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, deadline),
        host_ep.accept_peer()
    );
    let viewer = viewer_res?;
    let host = host_res?;

    let recv_task = tokio::spawn(async move {
        let mut seqs = Vec::with_capacity(6);
        for _ in 0..6 {
            match tokio::time::timeout(Duration::from_secs(3), viewer.recv_video_frame()).await {
                Ok(Ok(Some(frame))) => seqs.push(frame.header.frame_seq),
                _ => break,
            }
        }
        (viewer, seqs)
    });

    let payload = vec![0x7Au8; 4096];
    let plan = [
        (10u64, true),
        (11, false),
        (12, false),
        (1, true),
        (2, false),
        (3, false),
    ];
    for (seq, is_kf) in plan {
        let header = make_video_header(seq, is_kf, payload.len());
        host.send_video_frame(&header, &payload).await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (viewer, received_seqs) = recv_task.await?;
    assert_eq!(
        received_seqs,
        vec![10, 11, 12, 1, 2, 3],
        "回卷序号的新 IDR 后紧随的 P 帧 2, 3 必须全部完整送达，不能被误判为过期帧丢弃"
    );

    let close_deadline = Instant::now() + Duration::from_secs(5);
    viewer
        .close("backward seq test done", close_deadline)
        .await?;
    host.close("backward seq test done", close_deadline).await?;
    viewer_ep.shutdown(close_deadline).await?;
    host_ep.shutdown(close_deadline).await?;
    Ok(())
}

/// 回归测试：验证 `IrohPeerTransport::try_enqueue_video_frame_owned` 零拷贝同步入队能无损送达常规帧与保活帧，
/// 并精确计入 `sent_keepalive_frames`（不破坏 ABR 静态空闲感知）。
#[tokio::test]
async fn try_enqueue_video_frame_owned_delivers_zero_copy_and_tracks_keepalive()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;
    let deadline = Instant::now() + Duration::from_secs(10);

    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, deadline),
        host_ep.accept_peer()
    );
    let viewer = viewer_res?;
    let host = host_res?;

    let recv_task = tokio::spawn(async move {
        let mut received = Vec::with_capacity(2);
        for _ in 0..2 {
            match tokio::time::timeout(Duration::from_secs(3), viewer.recv_video_frame()).await {
                Ok(Ok(Some(frame))) => received.push(frame),
                _ => break,
            }
        }
        (viewer, received)
    });

    let idr_payload = vec![0xA5u8; 2048];
    let idr_hdr = make_video_header(1, true, idr_payload.len());
    host.try_enqueue_video_frame_owned(idr_hdr, idr_payload.clone(), false)?;

    let ka_payload = vec![0x5Au8; 256];
    let mut ka_hdr = make_video_header(2, false, ka_payload.len());
    ka_hdr.flags |= FrameFlags::STILL_KEEPALIVE;
    host.try_enqueue_video_frame_owned(ka_hdr, ka_payload.clone(), true)?;

    let (viewer, received) = recv_task.await?;
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].header.frame_seq, 1);
    assert_eq!(received[0].payload, idr_payload);
    assert_eq!(received[1].header.frame_seq, 2);
    assert_eq!(received[1].payload, ka_payload);

    let metrics = host.video_queue_metrics();
    assert_eq!(metrics.sent_frames, 2);
    assert_eq!(metrics.sent_keepalive_frames, 1);
    assert_eq!(metrics.regular_sent_frames(), 1);

    let close_deadline = Instant::now() + Duration::from_secs(5);
    viewer
        .close("owned enqueue test done", close_deadline)
        .await?;
    host.close("owned enqueue test done", close_deadline)
        .await?;
    viewer_ep.shutdown(close_deadline).await?;
    host_ep.shutdown(close_deadline).await?;
    Ok(())
}
