//! 确定性整形链路（shaped-link）Relay 节奏、首帧 IDR 保护与参考链恢复回归测试：
//! 直接驱动生产 `VideoFrameBacklog`、`SenderRecoveryCoordinator`、`GopStreamEstimator` 与
//! 发送预算准入/排空状态转换函数，覆盖 500/1000/2000 kbps × 400/600/800 ms RTT。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, WireVideoCodec};
use nndesk_transport::{
    GopStreamEstimator, IdrNeededCallback, QueuedVideoFrame, SenderDeferredOutcome,
    SenderFrameSelection, SenderRecoveryCoordinator, VideoFrameBacklog, VideoQueueConfig,
    VideoWriteOutcome,
    video_gop_stream::{
        GopBudgetStep, GopBudgetWaitCtx, GopPacingSample, confirm_first_idr_drain_if_complete,
        evaluate_gop_budget_step, wait_for_gop_send_budget,
    },
    video_idr_demand::{RELAY_QUEUE_TARGET, compute_relay_link_pacing, relay_delta_deadline},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// 构造测试用视频帧头。
fn make_header(seq: u64, keyframe: bool, payload_len: usize) -> VideoFrameHeader {
    let flags = if keyframe {
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT)
    } else {
        FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
    };
    VideoFrameHeader::new(
        seq,
        seq.saturating_mul(16_666),
        0,
        WireVideoCodec::Hevc,
        flags,
        payload_len as u32,
    )
}

/// 构造测试用待发帧。
fn make_frame(seq: u64, keyframe: bool, payload_len: usize, at: Instant) -> QueuedVideoFrame {
    QueuedVideoFrame {
        header: make_header(seq, keyframe, payload_len),
        payload: Bytes::from(vec![0x22; payload_len]),
        enqueued_at: at,
    }
}

/// 构造真实 `IdrNeededCallback` 并返回可原子断言的调用计数器，确保回调计数来自生产状态机触发。
fn counting_callback() -> (IdrNeededCallback, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let callback: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    (callback, count)
}

/// 在 500/1000/2000 kbps × 400/600/800 ms RTT 组合下使用生产队列、恢复协调器、估算器与预算状态转换模拟：
/// 断言首帧 2×80ms 预算 IDR 完整送达、冗余 IDR 在保护期延迟并合并、增量突发期间最老待发年龄 <= 160ms、
/// 估算未排空字节 <= 80ms 预算、实际队列零丢帧且无 IDR 回调风暴。
#[test]
fn shaped_relay_links_keep_pacing_bounded_with_first_idr_and_real_queue() {
    assert_eq!(RELAY_QUEUE_TARGET, Duration::from_millis(80));
    assert_eq!(relay_delta_deadline(), Duration::from_millis(160));

    for kbps in [500_u32, 1_000, 2_000] {
        for rtt_ms in [400_u64, 600, 800] {
            let rtt = Duration::from_millis(rtt_ms);
            let pacing = compute_relay_link_pacing(TransportPathKind::Relay, rtt, None, 1, kbps);
            let expected_bps = u64::from(kbps) * 1_000 / 8;
            let expected_budget = (expected_bps * 80).div_ceil(1_000);
            assert_eq!(pacing.slot_bps, expected_bps);
            assert_eq!(pacing.budget_bytes, expected_budget);

            let t0 = Instant::now();
            let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
                VideoQueueConfig::default(),
            )));
            {
                let mut guard = backlog.lock().expect("backlog");
                guard.update_link_state(rtt, TransportPathKind::Relay);
                guard.update_target_bitrate(kbps);
            }
            let shared_skip_flag = AtomicBool::new(false);
            let (on_idr_needed, callback_count) = counting_callback();
            let mut recovery = SenderRecoveryCoordinator::new();
            let mut estimator = GopStreamEstimator::new(t0);

            // 首帧完整 IDR 设为 2 倍 80ms 预算，真实耦合速率下恰好 160ms 排空；
            // 出队、选择确认与排空保护启动全部走生产协调器，绝不手工设置抑制状态。
            let first_idr_bytes = (expected_budget * 2) as usize;
            let first_kf = make_frame(1, true, 1_024, t0);
            assert!(
                backlog
                    .lock()
                    .expect("backlog")
                    .push(first_kf, t0)
                    .is_empty()
            );
            let first_outcome = backlog.lock().expect("backlog").dequeue_for_sender(t0);
            assert!(!first_outcome.chain_broken);
            assert!(first_outcome.keyframe_repairs_chain);
            assert_eq!(first_outcome.oldest_pending_lag, Duration::ZERO);
            let (first_frame, first_keepalive) = first_outcome.frame.expect("first keyframe");
            assert_eq!(first_frame.header.frame_seq, 1);
            match recovery.handle_dequeued_frame(
                &backlog,
                first_frame,
                first_keepalive,
                t0,
                &shared_skip_flag,
                &on_idr_needed,
            ) {
                SenderFrameSelection::Ready {
                    frame,
                    keyframe_repairs_chain,
                    ..
                } => {
                    assert_eq!(frame.header.frame_seq, 1);
                    assert!(keyframe_repairs_chain);
                }
                other => panic!("首帧 IDR 必须立即进入就绪选择: {other:?}"),
            }
            estimator.record_written(first_idr_bytes, true, t0, pacing.slot_bps);
            recovery.record_frame_write_success(&backlog, true, false, true, &shared_skip_flag);
            assert!(!recovery.begin_cycle(&backlog, t0, &shared_skip_flag, &on_idr_needed));
            assert!(recovery.is_recovery_suppressed());
            assert!(!backlog.lock().expect("backlog").has_delivered_first_frame());

            let redundant_t = t0 + Duration::from_millis(50);
            {
                let mut guard = backlog.lock().expect("backlog");
                let _ = guard.push(make_frame(2, true, 1_024, redundant_t), redundant_t);
                assert!(!guard.should_preempt_in_flight(true));
                assert!(!guard.should_preempt_awaiting_ack());
            }
            assert!(!recovery.begin_cycle(
                &backlog,
                redundant_t,
                &shared_skip_flag,
                &on_idr_needed,
            ));
            let redundant_outcome = backlog
                .lock()
                .expect("backlog")
                .dequeue_for_sender(redundant_t);
            assert!(!redundant_outcome.chain_broken);
            let (redundant_frame, redundant_keepalive) =
                redundant_outcome.frame.expect("redundant keyframe");
            match recovery.handle_dequeued_frame(
                &backlog,
                redundant_frame,
                redundant_keepalive,
                redundant_t,
                &shared_skip_flag,
                &on_idr_needed,
            ) {
                SenderFrameSelection::Deferred => {}
                other => panic!("首帧排空保护期间新 IDR 必须被延迟: {other:?}"),
            }
            assert!(recovery.has_deferred_keyframe());
            assert_eq!(callback_count.load(Ordering::SeqCst), 0);

            assert!(!confirm_first_idr_drain_if_complete(
                &backlog,
                &estimator,
                t0 + Duration::from_millis(159),
                pacing.slot_bps,
            ));
            assert!(confirm_first_idr_drain_if_complete(
                &backlog,
                &estimator,
                t0 + Duration::from_millis(160),
                pacing.slot_bps,
            ));
            let drain_now = t0 + Duration::from_millis(160);
            assert!(!recovery.release_protection_if_ready(
                &backlog,
                drain_now,
                &shared_skip_flag,
                &on_idr_needed,
            ));
            assert!(!recovery.is_recovery_suppressed());
            match recovery.resolve_deferred_keyframe(&backlog, drain_now) {
                SenderDeferredOutcome::Ready {
                    frame,
                    is_keepalive,
                } => {
                    assert_eq!(frame.header.frame_seq, 2);
                    assert_eq!(frame.enqueued_at, drain_now);
                    match recovery.handle_dequeued_frame(
                        &backlog,
                        frame,
                        is_keepalive,
                        drain_now,
                        &shared_skip_flag,
                        &on_idr_needed,
                    ) {
                        SenderFrameSelection::Ready {
                            keyframe_repairs_chain,
                            ..
                        } => assert!(keyframe_repairs_chain),
                        other => panic!("首帧排空后延迟 IDR 必须进入就绪选择: {other:?}"),
                    }
                }
                other => panic!("首帧排空后延迟 IDR 必须可解析: {other:?}"),
            }
            assert!(!recovery.has_deferred_keyframe());
            assert!(backlog.lock().expect("backlog").has_delivered_first_frame());
            assert_eq!(callback_count.load(Ordering::SeqCst), 0);

            // 稳态增量突发：每 300ms 突发 4 帧、每帧为 80ms 预算的 1/2（总 2 倍预算），
            // 全部走生产 VideoFrameBacklog 出队/剪枝、SenderRecoveryCoordinator 选择恢复与 GopPacingSample 准入裁决。
            let frame_bytes = (expected_budget / 2).max((VIDEO_FRAME_HEADER_SIZE + 64) as u64);
            assert!(frame_bytes <= expected_budget);
            let payload_len = frame_bytes as usize - VIDEO_FRAME_HEADER_SIZE;
            let sample = GopPacingSample {
                slot_bps: pacing.slot_bps,
                budget_bytes: expected_budget,
                route_changed: false,
                strict_relay_pacing: true,
            };
            let mut sim_now = t0 + Duration::from_millis(200);
            let t_end = t0 + Duration::from_millis(2_200);
            let mut next_burst = sim_now;
            let mut held: Option<QueuedVideoFrame> = None;
            let mut seq = 100_u64;
            let mut sent_deltas = 0_u32;
            let mut max_unsent = 0_u64;
            let mut max_pending_age = Duration::ZERO;

            loop {
                let queue_empty = backlog.lock().expect("backlog").is_empty();
                if sim_now > t_end && held.is_none() && queue_empty {
                    break;
                }

                assert!(!recovery.begin_cycle(
                    &backlog,
                    sim_now,
                    &shared_skip_flag,
                    &on_idr_needed,
                ));
                let unsent = estimator.estimated_unsent_bytes(sim_now, pacing.slot_bps);
                max_unsent = max_unsent.max(unsent);
                assert!(
                    unsent <= expected_budget,
                    "{kbps}kbps/{rtt_ms}ms 估算未排空字节 {unsent} 超过 80ms 预算 {expected_budget}"
                );

                let queue_lag = backlog.lock().expect("backlog").oldest_pending_lag(sim_now);
                max_pending_age = max_pending_age.max(queue_lag);
                assert!(
                    queue_lag <= relay_delta_deadline(),
                    "{kbps}kbps/{rtt_ms}ms 队列最老待发年龄 {queue_lag:?} 超过 160ms"
                );

                if let Some(frame) = held.as_ref() {
                    let age = sim_now.saturating_duration_since(frame.enqueued_at);
                    max_pending_age = max_pending_age.max(age);
                    assert!(
                        age <= relay_delta_deadline(),
                        "{kbps}kbps/{rtt_ms}ms 等待中增量年龄 {age:?} 超过 160ms"
                    );
                    let remaining = relay_delta_deadline().saturating_sub(age);
                    match evaluate_gop_budget_step(&sample, unsent, frame_bytes, remaining) {
                        GopBudgetStep::Ready => {
                            let _ = held.take();
                            estimator.record_written(
                                frame_bytes as usize,
                                false,
                                sim_now,
                                pacing.slot_bps,
                            );
                            recovery.record_frame_write_success(
                                &backlog,
                                false,
                                false,
                                false,
                                &shared_skip_flag,
                            );
                            sent_deltas += 1;
                            let after = estimator.estimated_unsent_bytes(sim_now, pacing.slot_bps);
                            max_unsent = max_unsent.max(after);
                            assert!(
                                after <= expected_budget,
                                "{kbps}kbps/{rtt_ms}ms 写入后未排空 {after} 超过预算 {expected_budget}"
                            );
                        }
                        GopBudgetStep::Wait(_) => {}
                        GopBudgetStep::Drop => {
                            panic!("{kbps}kbps/{rtt_ms}ms 稳态整形链路不应触发增量丢弃");
                        }
                    }
                }

                if held.is_none() {
                    let outcome = backlog.lock().expect("backlog").dequeue_for_sender(sim_now);
                    let post_lag = outcome.oldest_pending_lag;
                    max_pending_age = max_pending_age.max(post_lag);
                    assert!(
                        post_lag <= relay_delta_deadline(),
                        "{kbps}kbps/{rtt_ms}ms 出队后最老待发年龄 {post_lag:?} 超过 160ms"
                    );
                    assert!(
                        !outcome.chain_broken,
                        "{kbps}kbps/{rtt_ms}ms 稳态整形链路不应产生断链恢复需求"
                    );
                    if let Some((frame, is_keepalive)) = outcome.frame {
                        let age = sim_now.saturating_duration_since(frame.enqueued_at);
                        max_pending_age = max_pending_age.max(age);
                        assert!(age <= relay_delta_deadline());
                        match recovery.handle_dequeued_frame(
                            &backlog,
                            frame,
                            is_keepalive,
                            sim_now,
                            &shared_skip_flag,
                            &on_idr_needed,
                        ) {
                            SenderFrameSelection::Ready {
                                frame,
                                keyframe_repairs_chain,
                                ..
                            } => {
                                assert!(!keyframe_repairs_chain);
                                held = Some(frame);
                            }
                            SenderFrameSelection::SkippedDelta => {
                                panic!("{kbps}kbps/{rtt_ms}ms 稳态整形链路不应跳过增量帧");
                            }
                            SenderFrameSelection::Deferred => {
                                panic!("{kbps}kbps/{rtt_ms}ms 稳态链路不应出现延迟关键帧");
                            }
                        }
                    }
                }

                if sim_now >= next_burst && sim_now <= t_end {
                    let mut guard = backlog.lock().expect("backlog");
                    for _ in 0..4 {
                        seq += 1;
                        let evicted =
                            guard.push(make_frame(seq, false, payload_len, sim_now), sim_now);
                        assert!(
                            evicted.is_empty(),
                            "{kbps}kbps/{rtt_ms}ms 稳态突发不应溢出生产队列：{evicted:?}"
                        );
                    }
                    drop(guard);
                    next_burst += Duration::from_millis(300);
                }
                sim_now += Duration::from_millis(1);
            }

            assert!(sent_deltas > 0);
            assert!(max_unsent <= expected_budget);
            assert!(max_pending_age <= Duration::from_millis(160));
            assert!(max_pending_age > Duration::ZERO);
            let (metrics, drop_demand, queue_empty) = {
                let mut guard = backlog.lock().expect("backlog");
                let maintenance = guard.maintain_for_sender(sim_now);
                (guard.metrics(), maintenance.chain_broken, guard.is_empty())
            };
            assert!(queue_empty);
            assert_eq!(metrics.total_send_drops(), 0);
            assert_eq!(metrics.reset_in_flight_streams, 0);
            assert!(!drop_demand);
            assert!(!recovery.idr_state().is_skipping_deltas());
            assert!(!shared_skip_flag.load(Ordering::Acquire));
            assert_eq!(callback_count.load(Ordering::SeqCst), 0);
        }
    }
}

/// 多秒级首帧 IDR 排空期间持续拒绝增量帧：验证生产 `SenderRecoveryCoordinator` 只保留一个待触发恢复需求、
/// 不触发任何回调、不产生 0ms 空转唤醒；排空确认后经生产释放步骤只补发一次回调；
/// 并验证生产等待循环可被取消令牌迅速中断。
#[tokio::test]
async fn multi_second_first_idr_suppresses_rejected_deltas_and_cancels_promptly() {
    let t0 = Instant::now();
    let rtt = Duration::from_millis(600);
    let pacing = compute_relay_link_pacing(TransportPathKind::Relay, rtt, None, 1, 350);
    assert_eq!(pacing.slot_bps, 43_750);

    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(VideoQueueConfig {
        max_pending_frames: 2,
        ..VideoQueueConfig::default()
    })));
    {
        let mut guard = backlog.lock().expect("backlog");
        guard.update_link_state(rtt, TransportPathKind::Relay);
        guard.update_target_bitrate(350);
    }
    let shared_skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();
    let mut estimator = GopStreamEstimator::new(t0);
    estimator.record_written(200_000, true, t0, pacing.slot_bps);
    recovery.record_frame_write_success(&backlog, true, false, true, &shared_skip_flag);
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining()
    );
    assert!(!recovery.idr_state().is_skipping_deltas());

    let mut callbacks = 0_u32;
    let mut seq = 100_u64;
    let mut confirmed_at = None;
    for step in 0..=50_u32 {
        let now = t0 + Duration::from_millis(u64::from(step) * 100);
        let fired_begin = recovery.begin_cycle(&backlog, now, &shared_skip_flag, &on_idr_needed);
        callbacks += u32::from(fired_begin);
        assert!(!fired_begin, "保护期抑制内绝不可触发恢复回调");
        assert!(recovery.is_recovery_suppressed());

        let any_break = {
            let mut guard = backlog.lock().expect("backlog");
            for _ in 0..2 {
                seq += 1;
                let _ = guard.push(make_frame(seq, false, 1_024, now), now);
            }
            guard.maintain_for_sender(now).chain_broken
        };
        if any_break {
            let fired =
                recovery.recover_from_queue_break(true, now, &shared_skip_flag, &on_idr_needed);
            callbacks += u32::from(fired);
            assert!(!fired, "保护期抑制内绝不可触发恢复回调");
        }
        assert!(!recovery.poll_scheduled_callback(now, &shared_skip_flag, &on_idr_needed));
        assert_eq!(
            recovery.next_wakeup_delay(now),
            None,
            "首帧排空保护期不得产生 0ms 紧循环唤醒"
        );
        assert_eq!(callbacks, 0);
        assert_eq!(callback_count.load(Ordering::SeqCst), 0);
        if confirm_first_idr_drain_if_complete(&backlog, &estimator, now, pacing.slot_bps) {
            confirmed_at = Some(now);
            let fired = recovery.release_protection_if_ready(
                &backlog,
                now,
                &shared_skip_flag,
                &on_idr_needed,
            );
            callbacks += u32::from(fired);
            break;
        }
    }
    let drain_at = confirmed_at.expect("4.57s 首帧 IDR 必须在模拟结束时排空");
    assert!(drain_at >= t0 + Duration::from_secs(4));
    assert!(backlog.lock().expect("backlog").has_delivered_first_frame());
    assert_eq!(callbacks, 1, "保护期累计的多个恢复需求只能合并触发一次");
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(!recovery.is_recovery_suppressed());
    assert!(!recovery.poll_scheduled_callback(drain_at, &shared_skip_flag, &on_idr_needed));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);

    let now2 = Instant::now();
    let wait_backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    {
        let mut guard = wait_backlog.lock().expect("backlog");
        guard.update_link_state(rtt, TransportPathKind::Relay);
    }
    let mut wait_estimator = GopStreamEstimator::new(now2);
    wait_estimator.record_written(200_000, true, now2, pacing.slot_bps);
    let preempt = Arc::new(Notify::new());
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_clone.cancel();
    });
    let mut sample_pacing = || GopPacingSample {
        slot_bps: pacing.slot_bps,
        budget_bytes: pacing.budget_bytes,
        route_changed: false,
        strict_relay_pacing: true,
    };
    let started = Instant::now();
    let result = wait_for_gop_send_budget(GopBudgetWaitCtx {
        estimator: &mut wait_estimator,
        frame_bytes: 1_024,
        enqueued_at: now2,
        budget: Duration::from_secs(6),
        backlog: &wait_backlog,
        bp_handle: None,
        preempt_notify: &preempt,
        shutdown: &cancel,
        sample_pacing: &mut sample_pacing,
    })
    .await;
    assert_eq!(result.outcome, VideoWriteOutcome::ConnectionClosed);
    assert_eq!(result.slot_bps, pacing.slot_bps);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "多秒级首帧预算等待必须在取消令牌触发后迅速结束，实际={:?}",
        started.elapsed()
    );
}

/// 验证参考链断裂需求绑定到丢失帧序号 `broken_after_seq`：
/// 保留/延迟的旧 IDR（seq <= broken_after）既不能清除队列断链，也不能取消节流中的恢复回调；
/// 节流回调在完全静止的编码器上仍按正延迟唤醒触发；只有 seq > broken_after 的新 IDR 才能修复链。
#[test]
fn reference_chain_break_requires_newer_idr_and_preserves_throttled_callback_on_idle_producer() {
    let t0 = Instant::now();
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(VideoQueueConfig {
        max_pending_frames: 2,
        ..VideoQueueConfig::default()
    })));
    let old_kf = make_frame(1, true, 1_024, t0);
    {
        let mut guard = backlog.lock().expect("backlog");
        guard.update_link_state(Duration::from_millis(600), TransportPathKind::Relay);
        assert!(guard.push(old_kf.clone(), t0).is_empty());
        assert!(guard.push(make_frame(2, false, 1_024, t0), t0).is_empty());
        // 溢出淘汰 delta #2 并连带清理尾帧 #3，断链阈值落在 #3。
        assert_eq!(guard.push(make_frame(3, false, 1_024, t0), t0), vec![2, 3]);
        assert!(guard.is_reference_chain_broken());
        assert_eq!(guard.broken_after_seq(), Some(3));
    }
    let shared_skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();

    let maintenance = backlog.lock().expect("backlog").maintain_for_sender(t0);
    assert!(maintenance.chain_broken);
    assert!(recovery.recover_from_queue_break(
        maintenance.chain_broken,
        t0,
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(shared_skip_flag.load(Ordering::Acquire));
    {
        let guard = backlog.lock().expect("backlog");
        assert!(!guard.keyframe_repairs_reference_chain(&old_kf));
    }

    // 断链之后新到达的 P 帧仍依赖丢失帧，必须持续丢弃并抬高修复阈值；
    // 此时距离上次回调仅 100ms，恢复回调进入节流待触发态。
    let t100 = t0 + Duration::from_millis(100);
    {
        let mut guard = backlog.lock().expect("backlog");
        assert_eq!(guard.push(make_frame(4, false, 1_024, t100), t100), vec![4]);
        assert_eq!(guard.broken_after_seq(), Some(4));
        assert!(guard.maintain_for_sender(t100).chain_broken);
    }
    assert!(!recovery.recover_from_queue_break(true, t100, &shared_skip_flag, &on_idr_needed,));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        recovery.next_wakeup_delay(t100),
        Some(Duration::from_millis(50))
    );

    // 旧保留 IDR 即使已在节流待触发期间出队，也必须直接拒绝丢弃：不得占用新链路带宽，
    // 也不得错误武装首帧排空保护；断链状态与后续催促回调必须继续保留。
    let t110 = t0 + Duration::from_millis(110);
    let outcome = backlog.lock().expect("backlog").dequeue_for_sender(t110);
    assert!(!outcome.chain_broken);
    assert!(!outcome.keyframe_repairs_chain);
    let (popped_old, old_keepalive) = outcome.frame.expect("retained old keyframe");
    assert_eq!(popped_old.header.frame_seq, 1);
    match recovery.handle_dequeued_frame(
        &backlog,
        popped_old,
        old_keepalive,
        t110,
        &shared_skip_flag,
        &on_idr_needed,
    ) {
        SenderFrameSelection::SkippedDelta => {}
        other => panic!("旧/非修复 IDR 必须直接拒绝丢弃，不得进入 Ready: {other:?}"),
    }
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(shared_skip_flag.load(Ordering::Acquire));
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(backlog.lock().expect("backlog").broken_after_seq(), Some(4));
    assert!(
        !backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining(),
        "被拒绝的旧 IDR 不得武装首帧排空保护"
    );
    assert_eq!(
        recovery.next_wakeup_delay(t110),
        Some(Duration::from_millis(40))
    );

    // 编码器完全静止时，节流尾沿仍由生产协调器按正延迟唤醒并只触发一次。
    assert!(!recovery.poll_scheduled_callback(
        t0 + Duration::from_millis(149),
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(recovery.poll_scheduled_callback(
        t0 + Duration::from_millis(150),
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 2);

    // 只有 seq=5 的新 IDR 在出队确认时才修复链，并恢复其后的 seq=6 增量。
    let repair_t = t0 + Duration::from_millis(160);
    let new_kf = make_frame(5, true, 1_024, repair_t);
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(guard.keyframe_repairs_reference_chain(&new_kf));
        assert!(guard.push(new_kf, repair_t).is_empty());
        assert!(
            guard
                .push(make_frame(6, false, 1_024, repair_t), repair_t)
                .is_empty()
        );
        assert_eq!(guard.len(), 2);
    }
    let repair_outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(repair_t);
    assert!(!repair_outcome.chain_broken);
    assert!(repair_outcome.keyframe_repairs_chain);
    let (popped_new, new_keepalive) = repair_outcome.frame.expect("new repair keyframe");
    assert_eq!(popped_new.header.frame_seq, 5);
    match recovery.handle_dequeued_frame(
        &backlog,
        popped_new,
        new_keepalive,
        repair_t,
        &shared_skip_flag,
        &on_idr_needed,
    ) {
        SenderFrameSelection::Ready {
            frame,
            keyframe_repairs_chain,
            ..
        } => {
            assert_eq!(frame.header.frame_seq, 5);
            assert!(keyframe_repairs_chain);
        }
        other => panic!("新修复 IDR 必须进入就绪选择: {other:?}"),
    }
    assert!(!recovery.idr_state().is_skipping_deltas());
    assert!(!shared_skip_flag.load(Ordering::Acquire));
    assert!(!backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(backlog.lock().expect("backlog").broken_after_seq(), None);
    assert_eq!(callback_count.load(Ordering::SeqCst), 2);

    // 超时清理同样发生在保留 IDR 之后：断链需求同样不得被旧 IDR 掩盖。
    let mut expired_backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    expired_backlog.update_link_state(Duration::ZERO, TransportPathKind::DirectLan);
    let retained_old_kf = make_frame(10, true, 1_024, t0);
    assert!(expired_backlog.push(retained_old_kf.clone(), t0).is_empty());
    assert!(
        expired_backlog
            .push(make_frame(11, false, 1_024, t0), t0)
            .is_empty()
    );
    let expired_maintenance = expired_backlog.maintain_for_sender(t0 + Duration::from_millis(150));
    assert!(expired_maintenance.chain_broken);
    assert_eq!(expired_backlog.metrics().dropped_expired_frames, 1);
    assert!(expired_backlog.is_reference_chain_broken());
    assert_eq!(expired_backlog.broken_after_seq(), Some(11));
    assert!(!expired_backlog.keyframe_repairs_reference_chain(&retained_old_kf));
    assert!(!expired_backlog.acknowledge_reference_chain_keyframe(&retained_old_kf));

    // 被延迟（已出队但尚未发送）的旧 IDR 之后，队列内增量过期同样会把断链阈值推到 IDR 之后；
    // 延迟 IDR 最终确认时仍不能清除该更新断链需求。
    let mut deferred_backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    deferred_backlog.update_link_state(Duration::ZERO, TransportPathKind::DirectLan);
    let deferred_kf = make_frame(5, true, 1_024, t0);
    assert!(deferred_backlog.push(deferred_kf.clone(), t0).is_empty());
    assert!(
        deferred_backlog
            .push(make_frame(6, false, 1_024, t0), t0)
            .is_empty()
    );
    assert!(
        deferred_backlog
            .push(make_frame(7, false, 1_024, t0), t0)
            .is_empty()
    );
    let deferred_outcome = deferred_backlog.dequeue_for_sender(t0);
    assert_eq!(
        deferred_outcome
            .frame
            .expect("deferred old keyframe")
            .0
            .header
            .frame_seq,
        5
    );
    let deferred_maintenance =
        deferred_backlog.maintain_for_sender(t0 + Duration::from_millis(150));
    assert!(deferred_maintenance.chain_broken);
    assert!(deferred_backlog.is_reference_chain_broken());
    assert_eq!(deferred_backlog.broken_after_seq(), Some(7));
    assert!(!deferred_backlog.keyframe_repairs_reference_chain(&deferred_kf));
    assert!(!deferred_backlog.acknowledge_reference_chain_keyframe(&deferred_kf));
}

/// 出队时过期清理的回归测试：IDR #1 与 delta #2 同时在队列中，dequeue_for_sender 在出队前
/// 过期掉 delta #2 并把断链阈值抬到 #2；此时被弹出的旧 IDR #1 不足以修复参考链，
/// 必须返回 `chain_broken = true` 并经生产协调器立即触发 on_idr_needed；随后处理旧 IDR 与空闲等待
/// 都不得丢失恢复需求。
#[test]
fn dequeue_time_expiration_behind_old_idr_preserves_recovery_demand_on_idle_producer() {
    let t0 = Instant::now();
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    {
        let mut guard = backlog.lock().expect("backlog");
        guard.update_link_state(Duration::ZERO, TransportPathKind::DirectLan);
        assert!(guard.push(make_frame(1, true, 1_024, t0), t0).is_empty());
        assert!(guard.push(make_frame(2, false, 1_024, t0), t0).is_empty());
    }
    let shared_skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();

    let pop_time = t0 + Duration::from_millis(150);
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(pop_time);
    assert!(
        outcome.chain_broken,
        "出队时过期产生的断链需求绝不能被同时弹出的旧 IDR 抑制"
    );
    assert!(!outcome.keyframe_repairs_chain);
    let (old_idr, old_keepalive) = outcome.frame.expect("旧 IDR 应被弹出");
    assert_eq!(old_idr.header.frame_seq, 1);
    assert!(old_idr.is_keyframe());
    assert_eq!(
        backlog
            .lock()
            .expect("backlog")
            .metrics()
            .dropped_expired_frames,
        1
    );
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(backlog.lock().expect("backlog").broken_after_seq(), Some(2));

    // 生产中此处会先 park_intact_active_gop 保活在途流，再通过协调器触发恢复回调。
    assert!(recovery.recover_from_queue_break(
        outcome.chain_broken,
        pop_time,
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(shared_skip_flag.load(Ordering::Acquire));

    // 随后处理旧 IDR 也必须直接拒绝丢弃：不得占用带宽或武装首帧排空保护，
    // 同时继续保留跳过态、断链标志与后续恢复催促需求。
    match recovery.handle_dequeued_frame(
        &backlog,
        old_idr,
        old_keepalive,
        pop_time,
        &shared_skip_flag,
        &on_idr_needed,
    ) {
        SenderFrameSelection::SkippedDelta => {}
        other => panic!("旧/非修复 IDR 必须直接拒绝丢弃，不得进入 Ready: {other:?}"),
    }
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(shared_skip_flag.load(Ordering::Acquire));
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(backlog.lock().expect("backlog").broken_after_seq(), Some(2));
    assert!(
        !backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining(),
        "被拒绝的旧 IDR 不得武装首帧排空保护"
    );

    // 编码器完全空闲时仍必须按正延迟安排催促回调，而不是丢失恢复需求。
    let reminder_delay = recovery
        .next_wakeup_delay(pop_time)
        .expect("空闲时仍须安排恢复催促唤醒");
    assert_eq!(reminder_delay, Duration::from_millis(500));
    assert!(!recovery.poll_scheduled_callback(
        pop_time + reminder_delay - Duration::from_millis(1),
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(recovery.poll_scheduled_callback(
        pop_time + reminder_delay,
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 2);
}
