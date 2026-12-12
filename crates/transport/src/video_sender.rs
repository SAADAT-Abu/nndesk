//! Plane 2 视频 GoP 保序 Uni-Stream 发送主循环、单槽 `draining_gop` 防 IDR 雪崩与跨层背压上报。
//!
//! 根因级保证：
//! - **严格区分流内写半截损坏与未入流 P 帧淘汰**：
//!   - `execute_guarded_video_write` 在帧写出中途超时/抢占（流已半帧损坏）→ 立即 `reset(0x1002)`；
//!   - 未入流 P 帧在队列满溢、过期或写前预算等待超时（流内既有 IDR 帧边界完整）→ 严禁立即 `reset` 误杀在途 4K IDR，
//!     将其迁入单槽 `draining_gop` 保活继续传完出画，同时置 `skip_deltas_until_idr = true` 请求下一帧 IDR；
//!   - 新 IDR 真正出队时裁决 `draining_gop`（未排空立即 `reset(0x1002)` 斩断旧重传，已排空 `finish()`），确保单屏在途流 `<= 1`。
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
    video_display_hub::DisplaySlotBackpressureHandle,
    video_gop_stream::{
        ActiveGopStream, DrainingGopAdjudication, DrainingGopSlot, GopBudgetWaitCtx,
        SenderSlotHooks, estimate_gop_drain_rate_bps, mark_mid_write_reset_in_backlog,
        mark_prewrite_drop_in_backlog, park_intact_active_gop, wait_for_gop_send_budget,
    },
    video_idr_demand::wait_optional_delay,
    video_queue::VideoFrameBacklog,
};

pub use crate::video_idr_demand::{
    IDR_CALLBACK_THROTTLE, IDR_STALL_REMINDER_INTERVAL, IdrNeededCallback, SenderIdrDemandState,
    VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write, in_flight_budget_for_link,
};

pub(crate) const VIDEO_KEYFRAME_PRIORITY: i32 = 50;
pub(crate) const VIDEO_DELTA_PRIORITY: i32 = 30;
pub const VIDEO_RESET_ERROR_CODE: u32 = 0x1002;

/// 将发送端 GoP 参考链跳过标志原子同步至共享位以支持后置回调挂载，并在越过节流门限时触发 `on_idr_needed`。
fn sync_and_fire_idr_if_needed(
    idr_state: &SenderIdrDemandState,
    shared_skip_flag: &AtomicBool,
    should_fire: bool,
    on_idr_needed: &IdrNeededCallback,
) {
    shared_skip_flag.store(idr_state.is_skipping_deltas(), Ordering::Release);
    if should_fire {
        on_idr_needed();
    }
}

/// 读取当前待发队列队首最旧滞留时长并上报至屏幕槽位背压句柄，驱动多订阅者背压令牌即时刷新。
fn report_backlog_lag(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    bp_handle: Option<&Arc<DisplaySlotBackpressureHandle>>,
    now: Instant,
) {
    if let Some(bp) = bp_handle {
        let lag = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .oldest_pending_lag(now);
        bp.report_lag(lag);
    }
}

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
/// 连接总量按活跃槽数平分，保留最小在途窗口以免慢中继完全停流。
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
    let mut idr_state = SenderIdrDemandState::new();
    let mut last_epoch = 0;

    loop {
        let wake = video_notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();

        let now = Instant::now();
        let scheduled_fire = idr_state.poll_scheduled_callback(now);
        sync_and_fire_idr_if_needed(
            &idr_state,
            &shared_skip_flag,
            scheduled_fire,
            &on_idr_needed,
        );

        let (epoch, conn) = route.snapshot();
        if epoch != last_epoch {
            if let Some(old) = active_gop.take() {
                old.reset_corrupted(reset_code);
            }
            draining_gop.reset_on_shutdown(reset_code);
            idr_state.on_gop_broken(now);
            last_epoch = epoch;
        }
        let link_snap = crate::stats::inspect_route(&conn, epoch);
        let (_, max_bytes) = in_flight_budget_for_link(link_snap.path_kind, link_snap.rtt_ms);
        let cwnd_bytes = link_snap.path_stats.as_ref().map(|s| s.cwnd);
        let slots_now = active_slot_count.load(Ordering::Acquire).max(1);
        let max_bytes = (max_bytes / slots_now).max(16 * 1024);
        let drain_rate_bps =
            estimate_gop_drain_rate_bps(link_snap.path_kind, link_snap.rtt, cwnd_bytes, slots_now);
        let drain_kbps =
            ((drain_rate_bps.saturating_mul(8)) / 1_000).clamp(350, u64::from(u32::MAX)) as u32;
        let configured_kbps = nndesk_domain::stream::display_bitrate_kbps(
            target_bitrate_kbps.load(Ordering::Acquire),
            slots_now,
        );
        let effective_kbps = if configured_kbps > 0 {
            configured_kbps.min(drain_kbps)
        } else if link_snap.path_stats.is_some() {
            drain_kbps
        } else {
            0
        };
        draining_gop.poll_finish_if_drained(now, drain_rate_bps);

        let (is_empty, queue_drop_broke_gop, oldest_lag) = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.update_link_state(link_snap.rtt, link_snap.path_kind);
            if effective_kbps > 0 {
                guard.update_target_bitrate(effective_kbps);
            }
            let _ = guard.prune_expired(now);
            let broke = guard.take_drop_idr_demand();
            (guard.is_empty(), broke, guard.oldest_pending_lag(now))
        };
        if let Some(ref bp) = bp_handle {
            bp.report_lag(oldest_lag);
        }

        if queue_drop_broke_gop {
            park_intact_active_gop(
                &mut active_gop,
                &mut draining_gop,
                &backlog,
                drain_rate_bps,
                reset_code,
            );
            let fire = idr_state.on_gop_broken(Instant::now());
            sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, fire, &on_idr_needed);
        }

        if is_empty {
            let now_wait = Instant::now();
            let remind_delay = idr_state.next_wakeup_delay(now_wait);
            let drain_delay = draining_gop.next_drain_delay(now_wait, drain_rate_bps);
            let wakeup_delay = match (remind_delay, drain_delay) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = wake => continue,
                _ = wait_optional_delay(wakeup_delay), if wakeup_delay.is_some() => continue,
            }
        }

        let pop_now = Instant::now();
        let (next_entry, drop_after_pop, post_pop_lag) = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = guard.pop_next_with_kind(pop_now);
            let broke = guard.take_drop_idr_demand();
            (entry, broke, guard.oldest_pending_lag(pop_now))
        };
        if let Some(ref bp) = bp_handle {
            bp.report_lag(post_pop_lag);
        }
        if drop_after_pop {
            let has_kf_now = next_entry.as_ref().is_some_and(|(f, _)| f.is_keyframe());
            if !has_kf_now {
                park_intact_active_gop(
                    &mut active_gop,
                    &mut draining_gop,
                    &backlog,
                    drain_rate_bps,
                    reset_code,
                );
                let fire = idr_state.on_gop_broken(Instant::now());
                sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, fire, &on_idr_needed);
            }
        }
        let Some((frame, is_keepalive)) = next_entry else {
            continue;
        };

        let is_keyframe = frame.is_keyframe();
        if is_keyframe {
            idr_state.on_keyframe_dequeued();
            shared_skip_flag.store(false, Ordering::Release);
        } else if idr_state.is_skipping_deltas() {
            let remind = idr_state.poll_scheduled_callback(Instant::now());
            sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, remind, &on_idr_needed);
            continue;
        }

        let frame_bytes = VIDEO_FRAME_HEADER_SIZE.saturating_add(frame.payload.len());
        let budget = {
            let guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.frame_budget(&frame)
        };
        if budget.saturating_sub(frame.enqueued_at.elapsed()).is_zero() {
            park_intact_active_gop(
                &mut active_gop,
                &mut draining_gop,
                &backlog,
                drain_rate_bps,
                reset_code,
            );
            let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, is_keyframe);
            if !superseded_by_idr {
                let fire = idr_state.on_gop_broken(Instant::now());
                sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, fire, &on_idr_needed);
            }
            continue;
        }

        let header_bytes = match frame.header.to_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(error = %err, "视频帧头编码失败，已跳过并请求新 IDR");
                let fire = idr_state.on_gop_broken(Instant::now());
                sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, fire, &on_idr_needed);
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
        } else if let Some(ref gop) = active_gop {
            let drain_outcome = wait_for_gop_send_budget(GopBudgetWaitCtx {
                gop,
                drain_rate_bps,
                max_unsent_bytes: max_bytes as u64,
                enqueued_at: frame.enqueued_at,
                budget,
                backlog: &backlog,
                bp_handle: bp_handle.as_deref(),
                preempt_notify: &preempt_notify,
                shutdown: &shutdown,
            })
            .await;
            match drain_outcome {
                VideoWriteOutcome::Sent => {}
                VideoWriteOutcome::Reset => {
                    park_intact_active_gop(
                        &mut active_gop,
                        &mut draining_gop,
                        &backlog,
                        drain_rate_bps,
                        reset_code,
                    );
                    let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, false);
                    if !superseded_by_idr {
                        let fire = idr_state.on_gop_broken(Instant::now());
                        sync_and_fire_idr_if_needed(
                            &idr_state,
                            &shared_skip_flag,
                            fire,
                            &on_idr_needed,
                        );
                    }
                    report_backlog_lag(&backlog, bp_handle.as_ref(), Instant::now());
                    continue;
                }
                VideoWriteOutcome::ConnectionClosed => break,
            }
        }

        let open_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
        if open_budget.is_zero() {
            park_intact_active_gop(
                &mut active_gop,
                &mut draining_gop,
                &backlog,
                drain_rate_bps,
                reset_code,
            );
            let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, is_keyframe);
            if !superseded_by_idr {
                let fire = idr_state.on_gop_broken(Instant::now());
                sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, fire, &on_idr_needed);
            }
            report_backlog_lag(&backlog, bp_handle.as_ref(), Instant::now());
            continue;
        }

        let needs_epoch_prefix = active_gop.is_none() && epoch != 0;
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
                        let fire = idr_state.on_gop_broken(Instant::now());
                        sync_and_fire_idr_if_needed(
                            &idr_state,
                            &shared_skip_flag,
                            fire,
                            &on_idr_needed,
                        );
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
                gop.record_written(frame_bytes, is_keyframe, finish_now, drain_rate_bps);
                if is_keyframe {
                    idr_state.on_keyframe_sent();
                    shared_skip_flag.store(false, Ordering::Release);
                }
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_sent_with_kind(is_keepalive);
            }
            VideoWriteOutcome::Reset => {
                // 流内帧写半截超时/抢占（流已半帧损坏）：必须立即 reset(0x1002)，绝不迁入 draining_gop。
                if let Some(corrupted) = active_gop.take() {
                    corrupted.reset_corrupted(reset_code);
                }
                let superseded_by_idr = mark_mid_write_reset_in_backlog(&backlog, is_keyframe);
                if !superseded_by_idr {
                    let fire = idr_state.on_gop_broken(finish_now);
                    sync_and_fire_idr_if_needed(
                        &idr_state,
                        &shared_skip_flag,
                        fire,
                        &on_idr_needed,
                    );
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
