//! Monotonic byte drain estimator for a single Plane 2 video GoP Uni-Stream, `ActiveGopStream` and
//! the single-slot `DrainingGopSlot` state machine.
//!
//! Root-cause fix points:
//! 1. **The connection-wide `sent_bytes - lost_bytes` watermark estimate is abolished**:
//!    during wireless loss bursts the old implementation's difference went backwards to zero as
//!    `lost_bytes` surged, locking later P-frames until a timeout Reset;
//!    with multiple displays or concurrent file transfers it was also wrongly offset by other
//!    streams' bytes. It now uses a strictly isolated monotonic per-stream cumulative written byte
//!    count plus a continuous leaky bucket drain time estimate
//!    at a bounded rate based on QUIC `cwnd/srtt`, 100% immune to loss regressions and cross-stream
//!    traffic.
//! 2. **Single-slot `DrainingGopSlot` against 4K IDR avalanches**:
//!    when an unstreamed P-frame is evicted or the pre-write budget times out, the IDR boundary
//!    already written in the stream is 100% complete; it is moved into the single `draining_gop`
//!    slot, keeping the `SendStream`
//!    handle to finish sending and display, and is ruled on when a new IDR is actually dequeued
//!    (not drained: `reset(0x1002)` immediately to cut old retransmissions; drained: `finish()`),
//!    guaranteeing at most `<= 1` in-flight GoP stream per display at any time.
//!
//! @author kongweiguang

use std::{
    cell::Cell,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::{SendStream, VarInt};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub use crate::video_idr_demand::{
    DeltaAdmission, GopBudgetStep, GopPacingSample, estimate_gop_drain_rate_bps,
    evaluate_delta_admission, evaluate_gop_budget_step,
};
use crate::{
    video_display_hub::DisplaySlotBackpressureHandle,
    video_idr_demand::{BACKPRESSURE_POLL_STEP, VideoWriteOutcome},
    video_queue::VideoFrameBacklog,
};

/// Minimum positive rate allowed by the drain estimate (1 B/s): only used to prevent zero-rate or
/// division-by-zero deadlocks,
/// no longer overestimating the real per-slot rate of a 350 kbps slow Relay with the old 64 KiB/s
/// floor.
pub const MIN_GOP_DRAIN_RATE_BYTES_PER_SEC: u64 = 1;

/// Classification of the action when an old GoP stream is ruled finished (for unit tests and
/// metrics to tell a graceful `FIN` from `RESET_STREAM(0x1002)` precisely).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrainingGopAdjudication {
    /// Every complete frame in the stream has drained within budget; `finish()` is called to send a
    /// normal `FIN` EOF.
    FinishGracefully,
    /// The stream has a corrupted half-frame write, or the old stream still has undrained
    /// retransmission leftovers when a new IDR arrives; `reset(0x1002)` is called immediately to
    /// cut it.
    ResetImmediate,
}

/// Rules deterministically how a GoP stream ends, from whether it has a corrupted half frame and
/// the current remaining undrained bytes.
pub const fn decide_gop_termination(
    is_mid_frame_corrupted: bool,
    estimated_unsent_bytes: u64,
) -> DrainingGopAdjudication {
    if is_mid_frame_corrupted || estimated_unsent_bytes > 0 {
        DrainingGopAdjudication::ResetImmediate
    } else {
        DrainingGopAdjudication::FinishGracefully
    }
}

/// Pure in-memory monotonic byte and continuous rate drain estimator for a single video GoP stream
/// (no I/O dependency, supporting deterministic regression tests).
#[derive(Clone, Debug)]
pub struct GopStreamEstimator {
    total_written_bytes: u64,
    backlog_bytes_f64: Cell<f64>,
    last_accounted_at: Cell<Instant>,
    last_rate_bps: Cell<u64>,
    frames_written: u64,
    has_complete_keyframe: bool,
}

impl GopStreamEstimator {
    /// Initializes an empty estimator when the stream is created.
    pub fn new(now: Instant) -> Self {
        Self {
            total_written_bytes: 0,
            backlog_bytes_f64: Cell::new(0.0),
            last_accounted_at: Cell::new(now),
            last_rate_bps: Cell::new(0),
            frames_written: 0,
            has_complete_keyframe: false,
        }
    }

    /// Returns the total bytes fully written to this GoP stream since it was opened (strictly
    /// monotonically increasing, unaffected by other streams).
    pub fn total_written_bytes(&self) -> u64 {
        self.total_written_bytes
    }

    /// Returns the number of frames fully written to this GoP stream (used to tell whether the
    /// stream has at least one frame with complete boundaries).
    pub fn frames_written(&self) -> u64 {
        self.frames_written
    }

    /// Returns whether this GoP stream has fully written at least one IDR keyframe.
    pub fn has_complete_keyframe(&self) -> bool {
        self.has_complete_keyframe
    }

    /// Internal continuous leaky bucket advance: because the query API keeps `&self` compatibility,
    /// `Cell` holds the time/rate cursors.
    /// Elapsed intervals are settled strictly at the previous rate before switching to the new one,
    /// so raising the bitrate cannot retroactively offset past low-rate periods
    /// at the high rate and undercount in-flight bytes; the rate floor only keeps 1 B/s against
    /// zero/division by zero.
    fn advance_internal(&self, now: Instant, drain_rate_bps: u64) {
        let last_accounted_at = self.last_accounted_at.get();
        if now < last_accounted_at {
            // Out-of-order/backwards timestamps must be ignored entirely and must not rewrite
            // last_rate_bps or the time cursor.
            return;
        }
        let new_rate = drain_rate_bps.max(MIN_GOP_DRAIN_RATE_BYTES_PER_SEC);
        let elapsed_secs = now
            .saturating_duration_since(last_accounted_at)
            .as_secs_f64();
        if elapsed_secs > 0.0 {
            let last_rate = self.last_rate_bps.get();
            let prev_rate = if last_rate > 0 { last_rate } else { new_rate } as f64;
            let backlog = self.backlog_bytes_f64.get();
            self.backlog_bytes_f64
                .set((backlog - elapsed_secs * prev_rate).max(0.0));
            self.last_accounted_at.set(now);
        }
        self.last_rate_bps.set(new_rate);
    }

    /// Advances the internal continuous leaky bucket to `now`: keeps the original public
    /// `&mut self` signature for deterministic tests to drive.
    pub fn advance_to(&mut self, now: Instant, drain_rate_bps: u64) {
        self.advance_internal(now, drain_rate_bps);
    }

    /// After advancing to `now`, estimates the bytes of this stream not yet drained onto the
    /// network (strictly monotonically decreasing to `0` over time).
    pub fn estimated_unsent_bytes(&self, now: Instant, drain_rate_bps: u64) -> u64 {
        self.advance_internal(now, drain_rate_bps);
        let backlog = self.backlog_bytes_f64.get();
        if backlog < 0.5 {
            0
        } else {
            backlog.ceil() as u64
        }
    }

    /// Returns whether every complete frame written to this stream has drained at the current rate.
    pub fn is_drained(&self, now: Instant, drain_rate_bps: u64) -> bool {
        self.estimated_unsent_bytes(now, drain_rate_bps) == 0
    }

    /// Estimates the remaining time until this stream fully drains to `0` (`None` when already
    /// drained).
    pub fn remaining_drain_delay(&self, now: Instant, drain_rate_bps: u64) -> Option<Duration> {
        self.advance_internal(now, drain_rate_bps);
        let backlog = self.backlog_bytes_f64.get();
        if backlog < 0.5 {
            return None;
        }
        let rate = self
            .last_rate_bps
            .get()
            .max(MIN_GOP_DRAIN_RATE_BYTES_PER_SEC) as f64;
        let secs = (backlog / rate).clamp(0.001, 10.0);
        Some(Duration::from_secs_f64(secs))
    }

    /// Accumulates the per-stream watermark after a single
    /// `[frame header + optional epoch prefix + payload]` is fully written to `SendStream`.
    pub fn record_written(
        &mut self,
        bytes: usize,
        is_keyframe: bool,
        now: Instant,
        drain_rate_bps: u64,
    ) {
        self.advance_internal(now, drain_rate_bps);
        self.total_written_bytes = self.total_written_bytes.saturating_add(bytes as u64);
        self.backlog_bytes_f64
            .set(self.backlog_bytes_f64.get() + bytes as f64);
        self.frames_written = self.frames_written.saturating_add(1);
        if is_keyframe {
            self.has_complete_keyframe = true;
        }
    }
}

/// An active or draining video GoP stream holding a real QUIC `SendStream` handle.
pub(crate) struct ActiveGopStream {
    pub(crate) send: SendStream,
    pub(crate) estimator: GopStreamEstimator,
}

impl ActiveGopStream {
    /// Binds a newly opened QUIC Uni-Stream and starts the per-stream drain estimator.
    pub(crate) fn new(send: SendStream, now: Instant) -> Self {
        Self {
            send,
            estimator: GopStreamEstimator::new(now),
        }
    }

    /// Estimates how long until the current stream fully drains (`None` when drained).
    pub(crate) fn remaining_drain_delay(
        &mut self,
        now: Instant,
        drain_rate_bps: u64,
    ) -> Option<Duration> {
        self.estimator.remaining_drain_delay(now, drain_rate_bps)
    }

    /// Records a frame fully written to the current GoP stream.
    pub(crate) fn record_written(
        &mut self,
        bytes: usize,
        is_keyframe: bool,
        now: Instant,
        drain_rate_bps: u64,
    ) {
        self.estimator
            .record_written(bytes, is_keyframe, now, drain_rate_bps);
    }

    /// Final ruling when a new IDR is dequeued to take over this stream: `finish()` if drained,
    /// otherwise `reset(code)` immediately to cut zombie retransmissions.
    pub(crate) fn adjudicate_on_new_keyframe(
        mut self,
        now: Instant,
        drain_rate_bps: u64,
        code: VarInt,
    ) -> DrainingGopAdjudication {
        let unsent = self.estimator.estimated_unsent_bytes(now, drain_rate_bps);
        match decide_gop_termination(false, unsent) {
            DrainingGopAdjudication::FinishGracefully => {
                let _ = self.send.finish();
                DrainingGopAdjudication::FinishGracefully
            }
            DrainingGopAdjudication::ResetImmediate => {
                let _ = self.send.reset(code);
                DrainingGopAdjudication::ResetImmediate
            }
        }
    }

    /// When a frame write times out halfway or the connection closes and the stream boundary is
    /// corrupted, `reset(code)` unconditionally and immediately.
    pub(crate) fn reset_corrupted(mut self, code: VarInt) {
        let _ = self.send.reset(code);
    }
}

/// Single-slot drain keepalive container: holds the previous generation GoP stream whose frame
/// boundaries are complete but whose later P-frames broke (so the in-flight lifesaving IDR can
/// finish sending and display,
/// while keeping the `SendStream` handle to `reset(0x1002)` whenever a new IDR arrives, strictly
/// keeping in-flight GoP streams per display `<= 1`).
#[derive(Default)]
pub(crate) struct DrainingGopSlot {
    inner: Option<ActiveGopStream>,
}

impl DrainingGopSlot {
    /// Creates an empty single-slot `draining_gop` container.
    pub(crate) fn new() -> Self {
        Self { inner: None }
    }

    /// Moves an `active_gop` with complete boundaries into the single drain slot:
    /// - if the stream has not written any complete frame (an empty 0-frame stream), `reset` it
    ///   directly without keeping an empty handle;
    /// - if the slot already holds an older stream, rule on and clean up the old one first, then
    ///   put in the new one;
    /// - if this stream has already fully drained at the moment of the move, `finish()` immediately
    ///   to send `FIN` and free the peer's read task.
    pub(crate) fn park_intact(
        &mut self,
        mut active: ActiveGopStream,
        now: Instant,
        drain_rate_bps: u64,
        code: VarInt,
    ) -> (Option<DrainingGopAdjudication>, bool) {
        let prev_verdict = self.adjudicate_for_new_keyframe(now, drain_rate_bps, code);
        if active.estimator.frames_written() == 0 {
            active.reset_corrupted(code);
            return (prev_verdict, false);
        }
        let had_complete_keyframe = active.estimator.has_complete_keyframe();
        if active.estimator.is_drained(now, drain_rate_bps) {
            let _ = active.send.finish();
            return (prev_verdict, had_complete_keyframe);
        }
        self.inner = Some(active);
        (prev_verdict, false)
    }

    /// Polls whether the GoP stream kept in the slot has drained naturally: as soon as it has,
    /// `finish()` immediately to send `FIN`;
    /// the return value says whether the complete stream finished this time ever wrote a complete
    /// IDR keyframe (for first frame delivery reconciliation).
    pub(crate) fn poll_finish_if_drained(&mut self, now: Instant, drain_rate_bps: u64) -> bool {
        let should_finish = self
            .inner
            .as_mut()
            .is_some_and(|gop| gop.estimator.is_drained(now, drain_rate_bps));
        if should_finish && let Some(mut gop) = self.inner.take() {
            let had_complete_keyframe = gop.estimator.has_complete_keyframe();
            let _ = gop.send.finish();
            return had_complete_keyframe;
        }
        false
    }

    /// Returns how long until the kept stream finishes draining naturally (for timed wrap-up in the
    /// empty-queue `select!`).
    pub(crate) fn next_drain_delay(
        &mut self,
        now: Instant,
        drain_rate_bps: u64,
    ) -> Option<Duration> {
        self.inner
            .as_mut()
            .and_then(|gop| gop.estimator.remaining_drain_delay(now, drain_rate_bps))
    }

    /// Rules on and empties `draining_gop` when a new IDR is actually dequeued to open a new
    /// stream: `reset(0x1002)` immediately if not drained, `finish()` if drained.
    pub(crate) fn adjudicate_for_new_keyframe(
        &mut self,
        now: Instant,
        drain_rate_bps: u64,
        code: VarInt,
    ) -> Option<DrainingGopAdjudication> {
        self.inner
            .take()
            .map(|gop| gop.adjudicate_on_new_keyframe(now, drain_rate_bps, code))
    }

    /// Resets leftover handles immediately when the session closes and exits.
    pub(crate) fn reset_on_shutdown(&mut self, code: VarInt) {
        if let Some(gop) = self.inner.take() {
            gop.reset_corrupted(code);
        }
    }
}

/// Optional cross-layer cooperation hooks attached to a single display's send task (skip state
/// atomic, multi-subscriber backpressure slot handle, concurrent display count and shared target
/// bitrate).
pub(crate) struct SenderSlotHooks {
    pub(crate) shared_skip_flag: Arc<AtomicBool>,
    pub(crate) bp_handle: Option<Arc<DisplaySlotBackpressureHandle>>,
    pub(crate) active_slot_count: Arc<AtomicUsize>,
    pub(crate) target_bitrate_kbps: Arc<AtomicU32>,
}

/// Moves an `active_gop` with complete frame boundaries into the single `draining_gop` slot (never
/// `reset`ting directly and killing an in-flight IDR by mistake).
/// Returning `true` means the complete stream had drained at the moment of the move and was
/// `finish()`ed, usable for first frame IDR delivery reconciliation.
pub(crate) fn park_intact_active_gop(
    active_gop: &mut Option<ActiveGopStream>,
    draining_gop: &mut DrainingGopSlot,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    now: Instant,
    drain_rate_bps: u64,
    reset_code: VarInt,
) -> bool {
    let Some(intact) = active_gop.take() else {
        return false;
    };
    let (verdict, completed_complete_keyframe) =
        draining_gop.park_intact(intact, now, drain_rate_bps, reset_code);
    if let Some(DrainingGopAdjudication::ResetImmediate) = verdict {
        backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record_in_flight_reset();
    }
    completed_complete_keyframe
}

/// Moves an intact `active_gop` into `draining_gop` for keepalive; if the first frame's complete
/// IDR stream happens to drain at the moment of the move, first frame delivery is confirmed
/// synchronously.
pub(crate) fn park_active_gop(
    active_gop: &mut Option<ActiveGopStream>,
    draining_gop: &mut DrainingGopSlot,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    now: Instant,
    drain_rate_bps: u64,
    reset_code: VarInt,
) {
    let completed_first_keyframe = park_intact_active_gop(
        active_gop,
        draining_gop,
        backlog,
        now,
        drain_rate_bps,
        reset_code,
    );
    if completed_first_keyframe {
        backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_first_idr_stream_drained();
    }
}

/// Reads the lag of the oldest frame at the head of the pending queue and reports it to the display
/// slot's backpressure handle, driving an immediate refresh of the multi-subscriber backpressure
/// token.
pub(crate) fn report_backlog_lag(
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

/// Records statistics for frames dropped before writing because the budget ran out or the queue was
/// preempted (distinguishing whether a newer IDR has taken over).
pub(crate) fn mark_prewrite_drop_in_backlog(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    was_keyframe: bool,
) -> bool {
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let has_newer_kf = if was_keyframe {
        guard.has_pending_keyframe()
    } else {
        guard.should_preempt_awaiting_ack()
    };
    if has_newer_kf {
        guard.record_superseded_by_keyframe();
    } else {
        guard.record_dropped_expired();
    }
    has_newer_kf
}

/// Records statistics for `RESET_STREAM` happening halfway through a write in the stream
/// (distinguishing whether a newer IDR has taken over).
pub(crate) fn mark_mid_write_reset_in_backlog(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    in_flight_was_keyframe: bool,
) -> bool {
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let has_newer_kf = if in_flight_was_keyframe {
        guard.has_pending_keyframe()
    } else {
        guard.should_preempt_awaiting_ack()
    };
    if has_newer_kf {
        guard.record_superseded_by_keyframe();
    } else {
        guard.record_in_flight_reset();
    }
    has_newer_kf
}

/// Pre-write budget wait result: also carries the latest resampled `slot_bps`, so later persistence
/// records and evacuation keepalive do not use a stale rate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GopBudgetWaitResult {
    pub outcome: VideoWriteOutcome,
    pub slot_bps: u64,
}

/// Context needed for the pre-write wait for a single GoP stream's drain window.
pub struct GopBudgetWaitCtx<'a> {
    pub estimator: &'a mut GopStreamEstimator,
    pub frame_bytes: u64,
    pub enqueued_at: Instant,
    pub budget: Duration,
    pub backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub bp_handle: Option<&'a DisplaySlotBackpressureHandle>,
    pub preempt_notify: &'a Arc<Notify>,
    pub shutdown: &'a CancellationToken,
    pub sample_pacing: &'a mut (dyn FnMut() -> GopPacingSample + Send),
}

/// Runs the admission wait before writing the next incremental P-frame into `active_gop`: each poll
/// period resamples the current rate/budget/path,
/// returning the latest `slot_bps` directly for reuse on successful persistence or timeout
/// evacuation; the backpressure lag is refreshed while waiting,
/// and the wait can be interrupted instantly by the cancel token, a preemption notification, a path
/// generation change or the remaining deadline.
pub async fn wait_for_gop_send_budget(ctx: GopBudgetWaitCtx<'_>) -> GopBudgetWaitResult {
    loop {
        let now = Instant::now();
        let pacing = (ctx.sample_pacing)();
        let slot_bps = pacing.slot_bps;
        let remaining = ctx
            .budget
            .saturating_sub(now.saturating_duration_since(ctx.enqueued_at));
        let unsent = ctx.estimator.estimated_unsent_bytes(now, slot_bps);
        match evaluate_gop_budget_step(&pacing, unsent, ctx.frame_bytes, remaining) {
            GopBudgetStep::Ready => {
                return GopBudgetWaitResult {
                    outcome: VideoWriteOutcome::Sent,
                    slot_bps,
                };
            }
            GopBudgetStep::Drop => {
                return GopBudgetWaitResult {
                    outcome: VideoWriteOutcome::Reset,
                    slot_bps,
                };
            }
            GopBudgetStep::Wait(wait) => {
                if let Some(bp) = ctx.bp_handle {
                    let queue_lag = ctx
                        .backlog
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .oldest_pending_lag(now);
                    let current_frame_lag = now.saturating_duration_since(ctx.enqueued_at);
                    bp.report_lag(queue_lag.max(current_frame_lag));
                }
                if remaining.is_zero() {
                    return GopBudgetWaitResult {
                        outcome: VideoWriteOutcome::Reset,
                        slot_bps,
                    };
                }
                let preempted = ctx.preempt_notify.notified();
                tokio::pin!(preempted);
                preempted.as_mut().enable();
                let should_preempt = ctx
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .should_preempt_in_flight(false);
                if should_preempt {
                    return GopBudgetWaitResult {
                        outcome: VideoWriteOutcome::Reset,
                        slot_bps,
                    };
                }
                let sleep_for = wait.min(remaining).min(BACKPRESSURE_POLL_STEP);
                tokio::select! {
                    biased;
                    _ = ctx.shutdown.cancelled() => {
                        return GopBudgetWaitResult {
                            outcome: VideoWriteOutcome::ConnectionClosed,
                            slot_bps,
                        };
                    }
                    _ = preempted => {}
                    _ = tokio::time::sleep(sleep_for) => {}
                }
            }
        }
    }
}

/// Uses the real estimator to decide whether the first complete IDR stream has drained; when
/// drained it drives the queue to confirm first frame delivery.
/// The production send loop's active stream and the deterministic shaping regression tests share
/// this state transition.
pub fn confirm_first_idr_drain_if_complete(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    estimator: &GopStreamEstimator,
    now: Instant,
    slot_bps: u64,
) -> bool {
    if !estimator.has_complete_keyframe() {
        return false;
    }
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.is_first_idr_stream_draining() || !estimator.is_drained(now, slot_bps) {
        return false;
    }
    guard.mark_first_idr_stream_drained();
    true
}
