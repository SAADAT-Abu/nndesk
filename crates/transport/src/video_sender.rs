//! Plane 2 video GoP order-preserving Uni-Stream send main loop, single-slot `draining_gop` against
//! IDR avalanches, and cross-layer backpressure reporting.
//!
//! Root-cause guarantees:
//! - **Strictly distinguishes a half-written corrupted stream from eviction of P-frames not yet in
//!   the stream**:
//!   - when `execute_guarded_video_write` times out/is preempted mid-write (the stream has a
//!     corrupted half frame) -> `reset(0x1002)` immediately;
//!   - when a P-frame not yet in the stream overflows the queue, expires or times out in the
//!     pre-write budget wait (the IDR frame boundaries already in the stream are complete) -> an
//!     immediate `reset` killing the in-flight 4K IDR is forbidden;
//!     it is moved into the single `draining_gop` slot to finish sending and display, while
//!     `skip_deltas_until_idr = true` is set to request an IDR for the next frame;
//!   - when a new IDR is actually dequeued, `draining_gop` is ruled on (not drained:
//!     `reset(0x1002)` immediately to cut old retransmissions; drained: `finish()`), keeping
//!     in-flight streams per display `<= 1`.
//! - **First complete IDR drain protection**: after the first IDR is written, delivery is confirmed
//!   only once its GoP stream has fully drained;
//!   redundant new IDRs arriving meanwhile are delayed/merged, never resetting early the lifesaving
//!   first frame stream still crossing a slow Relay.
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
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    multiplexer_sidecar::{MediaRoute, RouteEpochOutcome, run_until_route_epoch},
    video_display_hub::DisplaySlotBackpressureHandle,
    video_gop_stream::{
        ActiveGopStream, DrainingGopAdjudication, DrainingGopSlot, GopBudgetWaitCtx,
        GopPacingSample, SenderSlotHooks as LegacySenderSlotHooks,
        confirm_first_idr_drain_if_complete, mark_mid_write_reset_in_backlog,
        mark_prewrite_drop_in_backlog, park_active_gop, report_backlog_lag,
        wait_for_gop_send_budget,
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

/// Monotonic budget pause state: entering a pause increments the generation, and resuming only
/// clears paused while keeping the generation.
///
/// Design: watch coalesces rapid consecutive changes, so a lone bool could make `true -> false`
/// completely invisible;
/// a monotonic generation ensures that even if the send task only observes the final resumed value,
/// it can recognize and clean up a pause that happened in between.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BudgetPauseState {
    pub generation: u64,
    pub paused: bool,
}

impl BudgetPauseState {
    /// Computes the next state by the pause boundary rule: entering a pause increments the
    /// generation, resuming keeps it unchanged.
    pub(crate) fn transition(self, next_paused: bool) -> Self {
        if self.paused == next_paused {
            return self;
        }
        Self {
            generation: if next_paused {
                self.generation.saturating_add(1)
            } else {
                self.generation
            },
            paused: next_paused,
        }
    }
}

/// Single-display send task hooks: adds a budget pause watch receiver on top of the existing shared
/// backpressure/bitrate state,
/// so display budget changes can fully interrupt blocked stream opens, budget waits and frame
/// writes.
pub(crate) struct SenderSlotHooks {
    pub(crate) shared_skip_flag: Arc<AtomicBool>,
    pub(crate) bp_handle: Option<Arc<DisplaySlotBackpressureHandle>>,
    pub(crate) active_slot_count: Arc<AtomicUsize>,
    pub(crate) target_bitrate_kbps: Arc<AtomicU32>,
    pub(crate) budget_pause_rx: watch::Receiver<BudgetPauseState>,
}

impl SenderSlotHooks {
    /// Adapts the budget pause receiver from the legacy hooks in the GoP stream module, keeping the
    /// old `run_video_sender` composition root entry;
    /// the caller must keep the watch sender alive too, and cases that do not care about pausing
    /// can use an always-closed channel with generation=0.
    fn from_legacy(
        legacy: LegacySenderSlotHooks,
        budget_pause_rx: watch::Receiver<BudgetPauseState>,
    ) -> Self {
        Self {
            shared_skip_flag: legacy.shared_skip_flag,
            bp_handle: legacy.bp_handle,
            active_slot_count: legacy.active_slot_count,
            target_bitrate_kbps: legacy.target_bitrate_kbps,
            budget_pause_rx,
        }
    }
}

/// Background Plane 2 video frame GoP order-preserving send loop (supporting an externally injected
/// decoupled `on_idr_needed` self-healing callback).
/// The internal pause channel uses an always-closed state with generation=0, keeping the behaviour
/// of old calls without a hub unchanged.
pub async fn run_video_sender(
    conn: Connection,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    on_idr_needed: IdrNeededCallback,
    shutdown: CancellationToken,
) {
    let legacy_hooks = LegacySenderSlotHooks {
        shared_skip_flag: Arc::new(AtomicBool::new(false)),
        bp_handle: None,
        active_slot_count: Arc::new(AtomicUsize::new(1)),
        target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
    };
    let (_budget_pause_tx, budget_pause_rx) = watch::channel(BudgetPauseState::default());
    let hooks = SenderSlotHooks::from_legacy(legacy_hooks, budget_pause_rx);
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

/// Unified result when a send operation is interrupted by the route generation or a budget pause,
/// keeping the original operation's completion value for the existing send state machine to
/// continue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SenderOperationOutcome<T> {
    Completed(T),
    RouteChanged,
    BudgetPaused,
}

/// Waits for a budget pause or a generation advance: an always-closed channel whose generation has
/// not changed must stay Pending,
/// so old unit tests using the default state do not spin because the sender was dropped.
async fn wait_for_budget_pause(
    budget_pause_rx: &mut watch::Receiver<BudgetPauseState>,
    last_pause_generation: u64,
) {
    loop {
        let state = *budget_pause_rx.borrow_and_update();
        if state.paused || state.generation != last_pause_generation {
            return;
        }
        if budget_pause_rx.is_closed() {
            std::future::pending::<()>().await;
        }
        let _ = budget_pause_rx.changed().await;
    }
}

/// After pause cleanup, waits for the resume: returns the latest resume state; returns `None` on
/// cancellation or channel close.
/// The caller must compare generations; if another pause happened while waiting, it should first
/// return to the top of the main loop to clean up the latest generation.
async fn wait_for_budget_resume(
    budget_pause_rx: &mut watch::Receiver<BudgetPauseState>,
    shutdown: &CancellationToken,
) -> Option<BudgetPauseState> {
    loop {
        let state = *budget_pause_rx.borrow_and_update();
        if !state.paused {
            return Some(state);
        }
        tokio::select! {
            _ = shutdown.cancelled() => return None,
            result = budget_pause_rx.changed() => {
                if result.is_err() {
                    return None;
                }
            }
        }
    }
}

/// Races the route generation change and budget pause uniformly; whichever happens first, the
/// blocked operation is dropped immediately and handled at the top of the main loop.
/// The generation comparison covers `pause -> resume` coalesced by watch, so a final paused=false
/// does not skip the cleanup.
async fn run_until_sender_interrupt<T, F>(
    route: &MediaRoute,
    known_epoch: u64,
    budget_pause_rx: &mut watch::Receiver<BudgetPauseState>,
    last_pause_generation: u64,
    fut: F,
) -> SenderOperationOutcome<T>
where
    F: std::future::Future<Output = T>,
{
    let operation = run_until_route_epoch(route, known_epoch, fut);
    tokio::pin!(operation);
    tokio::select! {
        biased;
        _ = wait_for_budget_pause(budget_pause_rx, last_pause_generation) => SenderOperationOutcome::BudgetPaused,
        outcome = &mut operation => match outcome {
            RouteEpochOutcome::Completed(value) => SenderOperationOutcome::Completed(value),
            RouteEpochOutcome::RouteChanged => SenderOperationOutcome::RouteChanged,
        },
    }
}

/// On a budget interruption the current active GOP is reset immediately, and the recovery demand of
/// an already dequeued keyframe is kept.
///
/// Design constraint: even if `open_uni` has not created `active_gop` yet, a reset demand must be
/// recorded when the current frame is a keyframe;
/// "repairing IDR not yet written" must not be mistaken for needing no recovery in the resume
/// preparation stage.
fn reset_active_gop_for_budget_pause(
    active_gop: &mut Option<ActiveGopStream>,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    reset_code: VarInt,
    frame_is_keyframe: bool,
) {
    let had_active_gop = if let Some(old) = active_gop.take() {
        old.reset_corrupted(reset_code);
        true
    } else {
        false
    };
    if had_active_gop || frame_is_keyframe {
        backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_budget_pause_reset();
    }
}

/// Mutable references grouping the active/draining GOPs, so the budget cleanup entry does not swell
/// with generation parameters to the point of being hard to call.
type BudgetPauseGops<'a> = (&'a mut Option<ActiveGopStream>, &'a mut DrainingGopSlot);

/// Unified budget pause cleanup: resets old active/draining GOPs, clears old generation queues and
/// deferred/IDR state, and zeroes the backpressure lag.
/// When the hub has already armed the resume, new frames after the watermark are kept; the direct
/// sender path clears everything and locks the pause watermark.
fn cleanup_budget_pause(
    gops: BudgetPauseGops<'_>,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    recovery: &mut SenderRecoveryCoordinator,
    shared_skip_flag: &AtomicBool,
    bp_handle: Option<&Arc<DisplaySlotBackpressureHandle>>,
    reset_code: VarInt,
    target_generation: u64,
) {
    let (active_gop, draining_gop) = gops;
    reset_active_gop_for_budget_pause(active_gop, backlog, reset_code, false);
    draining_gop.reset_on_shutdown(reset_code);
    backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .cleanup_budget_pause_for_generation(target_generation);
    recovery.on_budget_paused(shared_skip_flag);
    if let Some(bp) = bp_handle {
        bp.report_lag(Duration::ZERO);
    }
}

/// Unified rebuild on budget resume: only a pause watermark not yet consumed is armed here, so a
/// historical threshold already pinned by the hub is not overwritten.
///
/// Design constraint: the demand state is not reset when a repairing IDR already exists or the
/// reference chain has recovered; only when recovery is still needed and the skip state not yet
/// entered
/// is it reset and one IDR demand woken, so repeated resume notifications do not cause a callback
/// storm. The hub's recovery frame protection marker is left for the top of the main loop
/// to check against the latest generation; a direct sender that armed itself need not modify the
/// hub's generation binding marker.
fn prepare_budget_resume(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    recovery: &mut SenderRecoveryCoordinator,
    shared_skip_flag: &AtomicBool,
    now: Instant,
) {
    let recovery_needed = {
        let mut guard = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let had_paused_watermark = guard.has_paused_watermark();
        let reset_demand = guard.take_drop_idr_demand();
        if had_paused_watermark {
            guard.arm_resume_reference_chain();
        } else if reset_demand {
            // After a reset, the break is added without raising the existing threshold, so an early
            // repairing IDR is not killed by its own raised max_seen.
            guard.arm_budget_reset_reference_chain();
        }
        let needed = guard.needs_resume_keyframe();
        let _ = guard.take_drop_idr_demand();
        needed
    };
    if recovery_needed {
        if recovery.idr_state().is_skipping_deltas() {
            shared_skip_flag.store(true, Ordering::Release);
        } else {
            recovery.on_budget_resumed(now, shared_skip_flag);
        }
    }
}

/// Internal send main loop with display slot backpressure reporting and single-slot `draining_gop`
/// keepalive.
/// The connection total is split evenly by active slot count, and Relay / Connecting no longer keep
/// a fixed 16 KiB floor on the per-slot byte budget.
///
/// Design constraint: the pause watch uses a monotonic generation to see through value coalescing;
/// whenever a blocking operation is interrupted by the budget generation, the active old stream is
/// reset immediately first, then the top of the main loop uniformly cleans up old deferred
/// items/queues and arms the resume reference chain.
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
        mut budget_pause_rx,
    } = hooks;
    // The callback exit reads the latest pause value once more: even if the pause publication races
    // with begin_cycle, "zero IDR callbacks during a pause" is tightened
    // from "cleaned up next round" to a hard gate at callback time, so the race window cannot send
    // recovery requests.
    let callback_pause_rx = budget_pause_rx.clone();
    let on_idr_needed: IdrNeededCallback = {
        let inner = on_idr_needed.clone();
        Arc::new(move || {
            if callback_pause_rx.borrow().paused {
                return;
            }
            inner();
        })
    };
    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    let mut active_gop: Option<ActiveGopStream> = None;
    let mut draining_gop = DrainingGopSlot::new();
    let mut recovery = SenderRecoveryCoordinator::new();
    let mut last_epoch = 0;
    let mut last_pause_generation = 0;

    loop {
        let pause_state = *budget_pause_rx.borrow_and_update();
        let pause_changed = pause_state.paused || pause_state.generation != last_pause_generation;
        if pause_changed {
            cleanup_budget_pause(
                (&mut active_gop, &mut draining_gop),
                &backlog,
                &mut recovery,
                &shared_skip_flag,
                bp_handle.as_ref(),
                reset_code,
                pause_state.generation,
            );
            // If the hub advanced to a newer generation during cleanup, prepare must not run with
            // the old target nor advance last_generation.
            if budget_pause_rx.borrow().generation != pause_state.generation {
                continue;
            }
            last_pause_generation = pause_state.generation;
            if pause_state.paused {
                let Some(resume_state) =
                    wait_for_budget_resume(&mut budget_pause_rx, &shutdown).await
                else {
                    return;
                };
                if resume_state.generation != pause_state.generation {
                    // Another pause happened while waiting: the hub's resume arming marker is kept,
                    // and the latest generation is handled at the top first.
                    continue;
                }
            }
            // Even if watch coalesced `pause -> resume` into false, the generation still guarantees
            // the full cleanup and resume arming run here.
            prepare_budget_resume(&backlog, &mut recovery, &shared_skip_flag, Instant::now());
            continue;
        }

        let wake = video_notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();

        let now = Instant::now();
        let (epoch, conn) = route.snapshot();
        if epoch != last_epoch {
            if let Some(old) = active_gop.take() {
                old.reset_corrupted(reset_code);
            }
            draining_gop.reset_on_shutdown(reset_code);
            {
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // Shares the same monotonic reset with both calls in SidecarMux::switch; this is
                // one more fallback so unit route publishing also isolates the old epoch.
                guard.reset_for_route_epoch(epoch);
                // The generation switch itself already triggered one new IDR request via
                // on_route_epoch_reset, so the queue-side duplicate break demand is consumed to
                // avoid a second immediate callback.
                let _ = guard.take_drop_idr_demand();
            }
            recovery.on_route_epoch_reset(now, &shared_skip_flag);
            last_epoch = epoch;
        }
        // The generation switch cleanup is finished before entering the loop gate, so old epoch
        // suppression and old delayed keyframes cannot skip the new link's recovery callback.
        recovery.begin_cycle(&backlog, now, &shared_skip_flag, &on_idr_needed);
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
                SenderDeferredOutcome::Stale => {
                    // resolve already confirmed under the queue lock that this deferred IDR cannot
                    // repair the current break; only the recovery request is kept here.
                    recovery.maintain_idr_request_for_stale_keyframe(
                        Instant::now(),
                        &shared_skip_flag,
                        &on_idr_needed,
                    );
                    continue;
                }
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
                        _ = route.wait_epoch_change(epoch) => continue,
                        _ = wait_for_budget_pause(&mut budget_pause_rx, last_pause_generation) => continue,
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
                    // The first frame stream may have just drained between the decision and
                    // scheduling: a short poll back to the top confirms delivery and releases the
                    // pending recovery demand.
                    wakeup_delay = Some(Duration::from_millis(1));
                }
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = route.wait_epoch_change(epoch) => continue,
                    _ = wait_for_budget_pause(&mut budget_pause_rx, last_pause_generation) => continue,
                    _ = wake => continue,
                    _ = wait_optional_delay(wakeup_delay), if wakeup_delay.is_some() => continue,
                }
            }

            let pop_now = Instant::now();
            let Some(outcome) = ({
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.dequeue_for_sender_if_generation(pop_now, last_pause_generation)
            }) else {
                // A budget generation switch happened before taking the lock: pop no frame and go
                // straight back to the top to handle the new generation.
                continue;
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
            let wait_result = match run_until_sender_interrupt(
                &route,
                epoch,
                &mut budget_pause_rx,
                last_pause_generation,
                wait_for_gop_send_budget(GopBudgetWaitCtx {
                    estimator: &mut gop.estimator,
                    frame_bytes: delta_wire_bytes as u64,
                    enqueued_at: frame.enqueued_at,
                    budget,
                    backlog: &backlog,
                    bp_handle: bp_handle.as_deref(),
                    preempt_notify: &preempt_notify,
                    shutdown: &shutdown,
                    sample_pacing: &mut sample_pacing,
                }),
            )
            .await
            {
                SenderOperationOutcome::BudgetPaused => {
                    // The budget wait may also be scheduled only after a fast resume, so the active
                    // old stream must be reset here immediately rather than waiting for the top.
                    reset_active_gop_for_budget_pause(
                        &mut active_gop,
                        &backlog,
                        reset_code,
                        is_keyframe,
                    );
                    continue;
                }
                SenderOperationOutcome::RouteChanged => continue,
                SenderOperationOutcome::Completed(result) => result,
            };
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
                outcome = run_until_sender_interrupt(
                    &route,
                    epoch,
                    &mut budget_pause_rx,
                    last_pause_generation,
                    tokio::time::timeout(open_budget, conn.open_uni()),
                ) => match outcome {
                    SenderOperationOutcome::BudgetPaused => {
                        reset_active_gop_for_budget_pause(&mut active_gop, &backlog, reset_code, is_keyframe);
                        continue;
                    }
                    SenderOperationOutcome::RouteChanged => continue,
                    SenderOperationOutcome::Completed(res) => res,
                },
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
        let write_branch = {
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
            let send = &mut gop.send;
            let write_fut = async {
                if needs_epoch_prefix {
                    send.write_all(&crate::video_epoch::prefix(epoch)).await?;
                }
                send.write_all(&header_bytes).await?;
                send.write_all(&frame.payload).await?;
                Ok::<(), iroh::endpoint::WriteError>(())
            };
            run_until_sender_interrupt(
                &route,
                epoch,
                &mut budget_pause_rx,
                last_pause_generation,
                execute_guarded_video_write(write_fut, ctx, |err| {
                    matches!(err, iroh::endpoint::WriteError::ConnectionLost(_))
                }),
            )
            .await
        };
        let write_outcome = match write_branch {
            SenderOperationOutcome::BudgetPaused => {
                // The write future may have a half frame in flight; even if paused has coalesced
                // into resumed, the old stream must be reset immediately.
                reset_active_gop_for_budget_pause(
                    &mut active_gop,
                    &backlog,
                    reset_code,
                    is_keyframe,
                );
                continue;
            }
            SenderOperationOutcome::RouteChanged => {
                // On a generation change the write future may have a half frame in flight: reset
                // the old stream immediately and return to the top of the loop to reset epoch state
                // and request a new IDR.
                if let Some(corrupted) = active_gop.take() {
                    corrupted.reset_corrupted(reset_code);
                }
                continue;
            }
            SenderOperationOutcome::Completed(outcome) => outcome,
        };

        let finish_now = Instant::now();
        match write_outcome {
            VideoWriteOutcome::Sent => {
                if let Some(gop) = active_gop.as_mut() {
                    gop.record_written(wire_frame_bytes, is_keyframe, finish_now, latest_slot_bps);
                }
                recovery.record_frame_write_success(
                    &backlog,
                    is_keyframe,
                    is_keepalive,
                    keyframe_repairs_chain,
                    &shared_skip_flag,
                );
            }
            VideoWriteOutcome::Reset => {
                // A frame write in the stream timed out/was preempted halfway (the stream has a
                // corrupted half frame): `reset(0x1002)` immediately, never moving it into
                // draining_gop.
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

#[cfg(test)]
#[path = "../tests/unit/video_route_epoch.rs"]
mod tests;
