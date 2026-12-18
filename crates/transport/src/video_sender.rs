//! Plane 2 视频 GoP 保序 Uni-Stream 发送主循环、单槽 `draining_gop` 防 IDR 雪崩与跨层背压上报。
//!
//! 根因级保证：
//! - **严格区分流内写半截损坏与未入流 P 帧淘汰**：
//!   - `execute_guarded_video_write` 在帧写出中途超时/抢占（流已半帧损坏）→ 立即 `reset(0x1002)`；
//!   - 未入流 P 帧在队列满溢、过期或写前预算等待超时（流内既有 IDR 帧边界完整）→ 严禁立即 `reset` 误杀在途 4K IDR，
//!     将其迁入单槽 `draining_gop` 保活继续传完出画，同时置 `skip_deltas_until_idr = true` 请求下一帧 IDR；
//!   - 新 IDR 真正出队时裁决 `draining_gop`（未排空立即 `reset(0x1002)` 斩断旧重传，已排空 `finish()`），确保单屏在途流 `<= 1`。
//! - **首帧完整 IDR 排空保护**：首帧 IDR 写入后必须等其所在 GoP 流完全排空才确认交付；
//!   期间到达的冗余新 IDR 延迟/合并，绝不提前重置仍在慢速 Relay 上传输的首帧救命流。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::{Connection, VarInt};
use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    multiplexer_sidecar::MediaRoute,
    video_gop_stream::{
        ActiveGopStream, DrainingGopAdjudication, DrainingGopSlot, GopBudgetWaitCtx,
        GopPacingSample, SenderSlotHooks, confirm_first_idr_drain_if_complete,
        mark_mid_write_reset_in_backlog, mark_prewrite_drop_in_backlog, park_active_gop,
        report_backlog_lag, wait_for_gop_send_budget,
    },
    video_idr_demand::{resolve_video_pacing, wait_optional_delay},
    video_queue::{QueuedVideoFrame, VideoFrameBacklog},
    video_sender_recovery::{
        SenderDeferredOutcome, SenderFrameSelection, SenderRecoveryCoordinator,
    },
};

pub use crate::video_idr_demand::{
    IDR_CALLBACK_THROTTLE, IDR_STALL_REMINDER_INTERVAL, IdrNeededCallback, SenderIdrDemandState,
    VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write, in_flight_budget_for_link,
};

pub(crate) const VIDEO_KEYFRAME_PRIORITY: i32 = 50;
pub(crate) const VIDEO_DELTA_PRIORITY: i32 = 30;
pub const VIDEO_RESET_ERROR_CODE: u32 = 0x1002;
const FIRST_IDR_WAIT_POLL: Duration = Duration::from_millis(5);

/// 后台 Plane 2 视频帧 GoP 保序发送循环（支持外部注入无耦合 `on_idr_needed` 自愈回调）。
pub async fn run_video_sender(
    conn: Connection,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    on_idr_needed: IdrNeededCallback,
    shutdown: CancellationToken,
) {
    let hooks = SenderSlotHooks {
        shared_skip_flag: Arc::new(AtomicBool::new(false)),
        bp_handle: None,
        active_slot_count: Arc::new(AtomicUsize::new(1)),
        target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
    };
    run_video_sender_with_slot(
        MediaRoute::new(conn),
        backlog,
        video_notify,
        preempt_notify,
        on_idr_needed,
        hooks,
        shutdown,
    )
    .await;
}

/// 内部带屏幕槽位背压上报与单槽 `draining_gop` 保活的发送主循环。
/// 连接总量按活跃槽数平分，Relay / Connecting 不再对单槽字节预算保留 16 KiB 固定地板。
pub(crate) async fn run_video_sender_with_slot(
    route: MediaRoute,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    on_idr_needed: IdrNeededCallback,
    hooks: SenderSlotHooks,
    shutdown: CancellationToken,
) {
    let SenderSlotHooks {
        shared_skip_flag,
        bp_handle,
        active_slot_count,
        target_bitrate_kbps,
    } = hooks;
    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    let mut active_gop: Option<ActiveGopStream> = None;
    let mut draining_gop = DrainingGopSlot::new();
    let mut recovery = SenderRecoveryCoordinator::new();
    let mut last_epoch = 0;

    loop {
        let wake = video_notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();

        let now = Instant::now();
        recovery.begin_cycle(&backlog, now, &shared_skip_flag, &on_idr_needed);

        let (epoch, conn) = route.snapshot();
        if epoch != last_epoch {
            if let Some(old) = active_gop.take() {
                old.reset_corrupted(reset_code);
            }
            draining_gop.reset_on_shutdown(reset_code);
            backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .abort_first_idr_stream_drain();
            recovery.on_route_epoch_reset(now, &shared_skip_flag);
            last_epoch = epoch;
        }
        let link_snap = crate::stats::inspect_route(&conn, epoch);
        let slots_now = active_slot_count.load(Ordering::Acquire).max(1);
        let configured_raw = target_bitrate_kbps.load(Ordering::Acquire);
        let resolved = resolve_video_pacing(&link_snap, slots_now, configured_raw);
        let drain_rate_bps = resolved.slot_bps;
        let budget_bytes = resolved.budget_bytes;
        let effective_kbps = resolved.effective_kbps;
        let draining_finished_keyframe = draining_gop.poll_finish_if_drained(now, drain_rate_bps);
        let active_first_drained = active_gop.as_ref().is_some_and(|gop| {
            confirm_first_idr_drain_if_complete(&backlog, &gop.estimator, now, drain_rate_bps)
        });

        let (is_empty, queue_drop_broke_gop, oldest_lag, first_idr_draining_now) = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.update_link_state(link_snap.rtt, link_snap.path_kind);
            if effective_kbps > 0 {
                guard.update_target_bitrate(effective_kbps);
            }
            if draining_finished_keyframe || active_first_drained {
                guard.mark_first_idr_stream_drained();
            }
            let maintenance = guard.maintain_for_sender(now);
            (
                maintenance.is_empty,
                maintenance.chain_broken,
                maintenance.oldest_pending_lag,
                maintenance.first_idr_stream_draining,
            )
        };
        if let Some(ref bp) = bp_handle {
            bp.report_lag(oldest_lag);
        }
        recovery.release_protection_if_ready(&backlog, now, &shared_skip_flag, &on_idr_needed);

        if queue_drop_broke_gop {
            park_active_gop(
                &mut active_gop,
                &mut draining_gop,
                &backlog,
                Instant::now(),
                drain_rate_bps,
                reset_code,
            );
            recovery.recover_from_queue_break(
                true,
                Instant::now(),
                &shared_skip_flag,
                &on_idr_needed,
            );
        }

        let mut next_entry: Option<(QueuedVideoFrame, bool)> = None;
        if recovery.has_deferred_keyframe() {
            match recovery.resolve_deferred_keyframe(&backlog, Instant::now()) {
                SenderDeferredOutcome::Idle | SenderDeferredOutcome::Superseded => {}
                SenderDeferredOutcome::StillDraining => {
                    let wait_now = Instant::now();
                    let active_delay = active_gop
                        .as_mut()
                        .and_then(|gop| gop.remaining_drain_delay(wait_now, drain_rate_bps));
                    let draining_delay = draining_gop.next_drain_delay(wait_now, drain_rate_bps);
                    let wakeup_delay = match (active_delay, draining_delay) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                    let sleep_for = wakeup_delay
                        .map_or(FIRST_IDR_WAIT_POLL, |delay| delay.min(FIRST_IDR_WAIT_POLL))
                        .max(Duration::from_millis(1));
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        _ = wake => continue,
                        _ = tokio::time::sleep(sleep_for) => continue,
                    }
                }
                SenderDeferredOutcome::Ready {
                    frame,
                    is_keepalive,
                } => next_entry = Some((frame, is_keepalive)),
            }
        }

        if next_entry.is_none() {
            if is_empty {
                let now_wait = Instant::now();
                let remind_delay = recovery.next_wakeup_delay(now_wait);
                let active_drain_delay = if first_idr_draining_now {
                    active_gop
                        .as_mut()
                        .and_then(|gop| gop.remaining_drain_delay(now_wait, drain_rate_bps))
                } else {
                    None
                };
                let draining_delay = draining_gop.next_drain_delay(now_wait, drain_rate_bps);
                let drain_delay = match (active_drain_delay, draining_delay) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let mut wakeup_delay = match (remind_delay, drain_delay) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if first_idr_draining_now && wakeup_delay.is_none() {
                    // 首帧流可能在判定与调度之间刚排空：短轮询回顶确认交付并释放待触发恢复需求。
                    wakeup_delay = Some(Duration::from_millis(1));
                }
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = wake => continue,
                    _ = wait_optional_delay(wakeup_delay), if wakeup_delay.is_some() => continue,
                }
            }

            let pop_now = Instant::now();
            let outcome = {
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.dequeue_for_sender(pop_now)
            };
            if let Some(ref bp) = bp_handle {
                bp.report_lag(outcome.oldest_pending_lag);
            }
            if outcome.chain_broken {
                park_active_gop(
                    &mut active_gop,
                    &mut draining_gop,
                    &backlog,
                    Instant::now(),
                    drain_rate_bps,
                    reset_code,
                );
                recovery.recover_from_queue_break(
                    true,
                    Instant::now(),
                    &shared_skip_flag,
                    &on_idr_needed,
                );
            }
            let Some((frame, is_keepalive)) = outcome.frame else {
                continue;
            };
            next_entry = Some((frame, is_keepalive));
        }

        let Some((frame, is_keepalive)) = next_entry else {
            continue;
        };
        let (frame, is_keepalive, keyframe_repairs_chain) = match recovery.handle_dequeued_frame(
            &backlog,
            frame,
            is_keepalive,
            Instant::now(),
            &shared_skip_flag,
            &on_idr_needed,
        ) {
            SenderFrameSelection::Ready {
                frame,
                is_keepalive,
                keyframe_repairs_chain,
            } => (frame, is_keepalive, keyframe_repairs_chain),
            SenderFrameSelection::Deferred | SenderFrameSelection::SkippedDelta => continue,
        };
        let mut latest_slot_bps = drain_rate_bps;
        let is_keyframe = frame.is_keyframe();

        let base_frame_bytes = VIDEO_FRAME_HEADER_SIZE.saturating_add(frame.payload.len());
        let delta_needs_prefix = active_gop.is_none() && epoch != 0;
        let delta_wire_bytes = base_frame_bytes.saturating_add(if delta_needs_prefix {
            VIDEO_FRAME_HEADER_SIZE
        } else {
            0
        });
        let budget = {
            let guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.frame_budget(&frame)
        };
        if budget.saturating_sub(frame.enqueued_at.elapsed()).is_zero() {
            park_active_gop(
                &mut active_gop,
                &mut draining_gop,
                &backlog,
                Instant::now(),
                drain_rate_bps,
                reset_code,
            );
            let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, is_keyframe);
            if !superseded_by_idr {
                recovery.note_gop_broken(Instant::now(), &shared_skip_flag, &on_idr_needed);
            }
            continue;
        }

        let header_bytes = match frame.header.to_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(error = %err, "视频帧头编码失败，已跳过并请求新 IDR");
                park_active_gop(
                    &mut active_gop,
                    &mut draining_gop,
                    &backlog,
                    Instant::now(),
                    drain_rate_bps,
                    reset_code,
                );
                recovery.note_gop_broken(Instant::now(), &shared_skip_flag, &on_idr_needed);
                continue;
            }
        };

        if is_keyframe {
            let kf_now = Instant::now();
            if let Some(verdict) =
                draining_gop.adjudicate_for_new_keyframe(kf_now, drain_rate_bps, reset_code)
            {
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match verdict {
                    DrainingGopAdjudication::ResetImmediate => guard.record_in_flight_reset(),
                    DrainingGopAdjudication::FinishGracefully => {
                        guard.record_superseded_by_keyframe();
                    }
                }
            }
            if let Some(old_gop) = active_gop.take() {
                let _ = old_gop.adjudicate_on_new_keyframe(kf_now, drain_rate_bps, reset_code);
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_superseded_by_keyframe();
            }
        } else if active_gop.is_some() {
            let gop = active_gop.as_mut().expect("已检查 active_gop 存在");
            let strict_relay_pacing = resolved.strict_relay_pacing;
            let mut sample_pacing = || -> GopPacingSample {
                let (current_epoch, current_conn) = route.snapshot();
                if current_epoch != epoch {
                    return GopPacingSample {
                        slot_bps: drain_rate_bps,
                        budget_bytes,
                        route_changed: true,
                        strict_relay_pacing,
                    };
                }
                let snap = crate::stats::inspect_route(&current_conn, current_epoch);
                let slots = active_slot_count.load(Ordering::Acquire).max(1);
                let configured = target_bitrate_kbps.load(Ordering::Acquire);
                let pacing = resolve_video_pacing(&snap, slots, configured);
                GopPacingSample {
                    slot_bps: pacing.slot_bps,
                    budget_bytes: pacing.budget_bytes,
                    route_changed: false,
                    strict_relay_pacing: pacing.strict_relay_pacing,
                }
            };
            let wait_result = wait_for_gop_send_budget(GopBudgetWaitCtx {
                estimator: &mut gop.estimator,
                frame_bytes: delta_wire_bytes as u64,
                enqueued_at: frame.enqueued_at,
                budget,
                backlog: &backlog,
                bp_handle: bp_handle.as_deref(),
                preempt_notify: &preempt_notify,
                shutdown: &shutdown,
                sample_pacing: &mut sample_pacing,
            })
            .await;
            latest_slot_bps = wait_result.slot_bps;
            match wait_result.outcome {
                VideoWriteOutcome::Sent => {}
                VideoWriteOutcome::Reset => {
                    park_active_gop(
                        &mut active_gop,
                        &mut draining_gop,
                        &backlog,
                        Instant::now(),
                        latest_slot_bps,
                        reset_code,
                    );
                    let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, false);
                    if !superseded_by_idr {
                        recovery.note_gop_broken(Instant::now(), &shared_skip_flag, &on_idr_needed);
                    }
                    report_backlog_lag(&backlog, bp_handle.as_ref(), Instant::now());
                    continue;
                }
                VideoWriteOutcome::ConnectionClosed => break,
            }
        }

        let open_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
        if open_budget.is_zero() {
            park_active_gop(
                &mut active_gop,
                &mut draining_gop,
                &backlog,
                Instant::now(),
                latest_slot_bps,
                reset_code,
            );
            let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, is_keyframe);
            if !superseded_by_idr {
                recovery.note_gop_broken(Instant::now(), &shared_skip_flag, &on_idr_needed);
            }
            report_backlog_lag(&backlog, bp_handle.as_ref(), Instant::now());
            continue;
        }

        let needs_epoch_prefix = active_gop.is_none() && epoch != 0;
        let wire_frame_bytes = base_frame_bytes.saturating_add(if needs_epoch_prefix {
            VIDEO_FRAME_HEADER_SIZE
        } else {
            0
        });
        if active_gop.is_none() {
            let open_res = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                res = tokio::time::timeout(open_budget, conn.open_uni()) => res,
            };
            let send = match open_res {
                Ok(Ok(stream)) => stream.into_inner(),
                Ok(Err(err)) => {
                    if matches!(conn, crate::quic_adapter::QuicConn::Noq(_)) {
                        continue;
                    }
                    debug!(error = %err, "打开 Plane 2 视频 GoP Uni-Stream 失败，退出发送循环");
                    break;
                }
                Err(_) => {
                    let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, is_keyframe);
                    if !superseded_by_idr {
                        recovery.note_gop_broken(Instant::now(), &shared_skip_flag, &on_idr_needed);
                    }
                    report_backlog_lag(&backlog, bp_handle.as_ref(), Instant::now());
                    continue;
                }
            };
            let priority = if is_keyframe {
                VIDEO_KEYFRAME_PRIORITY
            } else {
                VIDEO_DELTA_PRIORITY
            };
            let _ = send.set_priority(priority);
            active_gop = Some(ActiveGopStream::new(send, Instant::now()));
        }

        let write_budget = budget
            .saturating_sub(frame.enqueued_at.elapsed())
            .max(Duration::from_millis(1));
        let Some(gop) = active_gop.as_mut() else {
            continue;
        };

        let ctx = VideoWriteGuard {
            budget: write_budget,
            is_keyframe,
            backlog: &backlog,
            preempt_notify: &preempt_notify,
            shutdown: &shutdown,
        };
        let write_outcome = {
            let send = &mut gop.send;
            let write_fut = async {
                if needs_epoch_prefix {
                    send.write_all(&crate::video_epoch::prefix(epoch)).await?;
                }
                send.write_all(&header_bytes).await?;
                send.write_all(&frame.payload).await?;
                Ok::<(), iroh::endpoint::WriteError>(())
            };
            execute_guarded_video_write(write_fut, ctx, |err| {
                matches!(err, iroh::endpoint::WriteError::ConnectionLost(_))
            })
            .await
        };

        let finish_now = Instant::now();
        match write_outcome {
            VideoWriteOutcome::Sent => {
                gop.record_written(wire_frame_bytes, is_keyframe, finish_now, latest_slot_bps);
                recovery.record_frame_write_success(
                    &backlog,
                    is_keyframe,
                    is_keepalive,
                    keyframe_repairs_chain,
                    &shared_skip_flag,
                );
            }
            VideoWriteOutcome::Reset => {
                // 流内帧写半截超时/抢占（流已半帧损坏）：必须立即 reset(0x1002)，绝不迁入 draining_gop。
                if let Some(corrupted) = active_gop.take() {
                    corrupted.reset_corrupted(reset_code);
                }
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .abort_first_idr_stream_drain();
                let superseded_by_idr = mark_mid_write_reset_in_backlog(&backlog, is_keyframe);
                if !superseded_by_idr {
                    recovery.note_gop_broken(finish_now, &shared_skip_flag, &on_idr_needed);
                }
            }
            VideoWriteOutcome::ConnectionClosed => {
                if let Some(old) = active_gop.take() {
                    old.reset_corrupted(reset_code);
                }
                if matches!(conn, crate::quic_adapter::QuicConn::Noq(_)) {
                    continue;
                }
                break;
            }
        }
        report_backlog_lag(&backlog, bp_handle.as_ref(), finish_now);
    }

    if let Some(old) = active_gop.take() {
        old.reset_corrupted(reset_code);
    }
    draining_gop.reset_on_shutdown(reset_code);
    if let Some(ref bp) = bp_handle {
        bp.report_lag(Duration::ZERO);
    }
}
