//! Deterministic shaped-link regression tests of Relay pacing, first frame IDR protection and
//! reference chain recovery:
//! they drive the production `VideoFrameBacklog`, `SenderRecoveryCoordinator`, `GopStreamEstimator`
//! and
//! send budget admission/drain state transition functions directly, covering 500/1000/2000 kbps x
//! 400/600/800 ms RTT.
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

/// Builds a video frame header for tests.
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

/// Builds a pending frame for tests.
fn make_frame(seq: u64, keyframe: bool, payload_len: usize, at: Instant) -> QueuedVideoFrame {
    QueuedVideoFrame {
        header: make_header(seq, keyframe, payload_len),
        payload: Bytes::from(vec![0x22; payload_len]),
        enqueued_at: at,
    }
}

/// Builds a real `IdrNeededCallback` and returns an atomically assertable call counter, so the
/// callback count comes from production state machine triggers.
fn counting_callback() -> (IdrNeededCallback, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let callback: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    (callback, count)
}

/// Simulates with the production queue, recovery coordinator, estimator and budget state
/// transitions across 500/1000/2000 kbps x 400/600/800 ms RTT:
/// asserts the first frame IDR with a 2x80ms budget is fully delivered, redundant IDRs are delayed
/// and merged during protection, the oldest pending age stays <= 160ms during delta bursts,
/// estimated undrained bytes stay <= the 80ms budget, the actual queue has zero drops, and there is
/// no IDR callback storm.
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

            // The first complete IDR is set to 2x the 80ms budget, draining in exactly 160ms at the
            // real coupled rate;
            // dequeue, selection confirmation and drain protection startup all go through the
            // production coordinator, never setting the suppression state by hand.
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

            // Steady delta bursts: a burst of 4 frames every 300ms, each half the 80ms budget (2x
            // the budget in total),
            // all going through production VideoFrameBacklog dequeue/pruning,
            // SenderRecoveryCoordinator selection recovery and GopPacingSample admission verdicts.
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

/// Delta frames keep being refused during a first frame IDR drain lasting several seconds: verifies
/// the production `SenderRecoveryCoordinator` keeps only one pending recovery demand,
/// fires no callback and produces no 0ms spin wakeups; after the drain is confirmed only one
/// callback is sent through the production release step;
/// and verifies the production wait loop can be interrupted quickly by the cancel token.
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

/// Verifies the reference chain break demand is bound to the lost frame number `broken_after_seq`:
/// a retained/delayed old IDR (seq <= broken_after) can neither clear the queue break nor cancel a
/// throttled recovery callback;
/// the throttled callback still fires on a positive delay wakeup with a fully idle encoder; only a
/// new IDR with seq > broken_after can repair the chain.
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
        // Overflow evicts delta #2 and also cleans up tail frame #3, so the break threshold lands
        // on #3.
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

    // New P-frames arriving after the break still depend on the lost frame, so they must keep being
    // dropped and the repair threshold raised;
    // only 100ms have passed since the last callback, so the recovery callback enters the throttled
    // pending state.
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

    // Even if the old retained IDR is dequeued during the throttled pending period, it must be
    // refused and dropped directly: it may not use new link bandwidth
    // or wrongly arm the first frame drain protection; the break state and later nag callbacks must
    // stay.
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

    // With the encoder fully idle, the throttle trailing edge is still woken by the production
    // coordinator on a positive delay and fires only once.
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

    // Only the new IDR with seq=5 repairs the chain on dequeue confirmation, resuming the seq=6
    // delta after it.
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

    // Timeout cleanup also happens after the retained IDR: the break demand must likewise not be
    // hidden by the old IDR.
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

    // After a delayed (dequeued but not yet sent) old IDR, expiry of deltas in the queue likewise
    // pushes the break threshold past the IDR;
    // when the delayed IDR is finally confirmed it still cannot clear that newer break demand.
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

/// Regression test for expiry cleanup at dequeue: IDR #1 and delta #2 are both in the queue,
/// dequeue_for_sender expires
/// delta #2 before dequeueing and raises the break threshold to #2; the popped old IDR #1 is then
/// not enough to repair the reference chain,
/// so it must return `chain_broken = true` and fire on_idr_needed immediately through the
/// production coordinator; neither handling the old IDR afterwards nor idle waiting
/// may lose the recovery demand.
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

    // In production this point first keeps the in-flight stream alive with park_intact_active_gop,
    // then fires the recovery callback through the coordinator.
    assert!(recovery.recover_from_queue_break(
        outcome.chain_broken,
        pop_time,
        &shared_skip_flag,
        &on_idr_needed,
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(shared_skip_flag.load(Ordering::Acquire));

    // Handling the old IDR afterwards must also refuse and drop it directly: it may not use
    // bandwidth or arm the first frame drain protection,
    // while the skip state, break flag and later recovery nag demand all stay.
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

    // With the encoder fully idle the nag callback must still be scheduled on a positive delay
    // instead of losing the recovery demand.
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
