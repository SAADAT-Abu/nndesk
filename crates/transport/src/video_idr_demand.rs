//! Plane 2 video sender-side GoP reference chain break interception, IDR state machine with 150ms
//! throttled coalescing + 500ms empty-queue nagging,
//! and a controlled per-frame timeliness write guard.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_domain::TransportPathKind;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    abr_config::AbrConfig,
    stats::{ConnectionPathSnapshot, duration_to_ceil_millis_u32},
    video_queue::VideoFrameBacklog,
};

/// Minimum throttled coalescing window for sender-side breaks triggering the `on_idr_needed`
/// callback (150ms), so sudden consecutive losses cannot flood the encoder with millisecond storms.
pub const IDR_CALLBACK_THROTTLE: Duration = Duration::from_millis(150);

/// Auto-nag interval when `skip_deltas_until_idr` keeps waiting for a keyframe (500ms), so a single
/// request swallowed by a rebuild/busy state cannot deadlock.
pub const IDR_STALL_REMINDER_INTERVAL: Duration = Duration::from_millis(500);

/// Decoupled IDR request callback signature (keeping `nndesk-transport` and `nndesk-media` strictly
/// free of lateral dependencies).
pub type IdrNeededCallback = Arc<dyn Fn() + Send + Sync>;

/// Target queue lag for Relay / Connecting paths (80ms): converted into an in-flight byte budget at
/// the coupled per-slot rate,
/// replacing the old fixed 192~384 KiB byte watermark, so slow relays do not get seconds of
/// bufferbloat.
pub const RELAY_QUEUE_TARGET: Duration = Duration::from_millis(80);
const RELAY_DELTA_DEADLINE_MIN: Duration = Duration::from_millis(120);
const RELAY_DELTA_DEADLINE_MAX: Duration = Duration::from_millis(250);

/// Computes the latest delivery budget of incremental P-frames on Relay / Connecting:
/// `clamp(2 * queue_target, 120ms, 250ms)` = 160ms.
pub fn relay_delta_deadline() -> Duration {
    RELAY_QUEUE_TARGET
        .saturating_mul(2)
        .clamp(RELAY_DELTA_DEADLINE_MIN, RELAY_DELTA_DEADLINE_MAX)
}

/// Snapshot of the video send coupling policy computed from the link byte rate:
/// `slot_bps` is used both for GoP stream drain estimates and incremental budget waits, and
/// `budget_bytes` is the in-flight byte cap for the 80ms queue target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoLinkPacing {
    pub slot_bps: u64,
    pub budget_bytes: u64,
}

/// Computes the unified Relay / Connecting rate coupling policy (bytes/second) without an
/// unconditional 64 KiB/s rate floor.
///
/// Design: the old implementation returned fixed byte budgets by fixed RTT tiers with a 64 KiB/s
/// drain floor, which on 350~500 kbps slow relays
/// overestimated the real rate several times, making the budget wait ineffective and P-frames lag
/// 1~2.5 seconds. Here the aggregate link rate is computed uniformly as
/// `min(target bitrate, cwnd/srtt)`,
/// split evenly once by the number of active displays to get the per-slot rate, from which the 80ms
/// byte budget is derived.
pub fn compute_relay_link_pacing(
    path: TransportPathKind,
    rtt: Duration,
    cwnd_bytes: Option<u64>,
    active_display_slots: usize,
    configured_target_kbps: u32,
) -> VideoLinkPacing {
    let rtt_ms = duration_to_ceil_millis_u32(rtt);
    let default_config = AbrConfig::default();
    let target_kbps = if configured_target_kbps > 0 {
        configured_target_kbps
    } else {
        default_config
            .effective_path_bitrate_cap(path, rtt_ms)
            .max(1)
    };
    let target_bps = u64::from(target_kbps).saturating_mul(1_000) / 8;
    let cwnd_bps = cwnd_bytes
        .filter(|cwnd| *cwnd > 0 && !rtt.is_zero())
        .map(|cwnd| {
            let srtt_secs = rtt.as_secs_f64().max(0.000_5);
            ((cwnd as f64) / srtt_secs).max(1.0) as u64
        });
    let link_bps = match (target_bps > 0, cwnd_bps) {
        (true, Some(cwnd_bps)) => target_bps.min(cwnd_bps),
        (true, None) => target_bps,
        (false, Some(cwnd_bps)) => cwnd_bps,
        (false, None) => {
            let (floor_kbps, _) = default_config.effective_path_bitrate_bounds(path, rtt_ms);
            u64::from(floor_kbps.max(1)).saturating_mul(1_000) / 8
        }
    };
    let slots = u64::try_from(active_display_slots.max(1)).unwrap_or(u64::MAX);
    let slot_bps = (link_bps / slots).max(1);
    // ceil(slot_bps * 80ms) = ceil(slot_bps * 80 / 1000)
    let budget_bytes = slot_bps.saturating_mul(80).saturating_add(999) / 1_000;
    VideoLinkPacing {
        slot_bps,
        budget_bytes: budget_bytes.max(1),
    }
}

pub(crate) const BACKPRESSURE_POLL_STEP: Duration = Duration::from_millis(5);

/// Per-frame admission verdict for incremental P-frames: allow the write, wait on byte overrun, or
/// drop on over-budget/timeout and trigger GoP recovery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeltaAdmission {
    Admit,
    Wait(Duration),
    Drop,
}

/// Applies strict Relay incremental admission by "undrained bytes + this frame's bytes <= 80ms
/// budget bytes",
/// keeping the exception that a single oversized P-frame may pass at once within the deadline when
/// fully drained, so normal large P-frames on slow relays are not stuck forever.
pub fn evaluate_delta_admission(
    estimated_unsent_bytes: u64,
    frame_bytes: u64,
    budget_bytes: u64,
    slot_bps: u64,
    remaining_deadline: Duration,
) -> DeltaAdmission {
    let rate = slot_bps.max(1);
    if frame_bytes > budget_bytes {
        let frame_nanos = (frame_bytes as u128).saturating_mul(1_000_000_000);
        let available_nanos = remaining_deadline.as_nanos().saturating_mul(rate as u128);
        return if estimated_unsent_bytes == 0 && frame_nanos <= available_nanos {
            DeltaAdmission::Admit
        } else {
            DeltaAdmission::Drop
        };
    }
    if estimated_unsent_bytes.saturating_add(frame_bytes) <= budget_bytes {
        return DeltaAdmission::Admit;
    }
    if remaining_deadline.is_zero() {
        return DeltaAdmission::Drop;
    }
    let excess_bytes = estimated_unsent_bytes
        .saturating_add(frame_bytes)
        .saturating_sub(budget_bytes);
    let wait_nanos = (excess_bytes as u128)
        .saturating_mul(1_000_000_000)
        .div_ceil(rate as u128)
        .max(1);
    let wait =
        Duration::from_nanos(wait_nanos.min(u64::MAX as u128) as u64).min(remaining_deadline);
    if wait.is_zero() {
        DeltaAdmission::Drop
    } else {
        DeltaAdmission::Wait(wait)
    }
}

/// Same-source rate coupling policy and path generation change signal resampled during the budget
/// wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GopPacingSample {
    pub slot_bps: u64,
    pub budget_bytes: u64,
    pub route_changed: bool,
    /// Only Relay / Connecting enable strict frame inclusion admission and the oversized single
    /// frame deadline exception; Direct keeps the existing relaxed semantics.
    pub strict_relay_pacing: bool,
}

/// Single-step budget admission verdict: the production send wait loop and deterministic tests
/// share the same state transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GopBudgetStep {
    /// Allow writing the current frame.
    Ready,
    /// Keep waiting, sleeping up to the given cap before re-evaluating.
    Wait(Duration),
    /// Drop the current frame and trigger a clean GoP recovery (or a path generation reset).
    Drop,
}

/// Rules on single-frame incremental budget admission by the currently injected link policy:
/// - Relay / Connecting apply strict frame inclusion admission
///   `unsent + frame_bytes <= budget_bytes` with the oversized single frame exception;
/// - DirectLan / DirectWan keep the original relaxed semantics of only checking
///   `unsent <= max_bytes`, never letting frame size or the remaining deadline trigger IDR recovery
///   by mistake.
pub fn evaluate_gop_budget_step(
    sample: &GopPacingSample,
    estimated_unsent_bytes: u64,
    frame_bytes: u64,
    remaining_deadline: Duration,
) -> GopBudgetStep {
    if sample.route_changed {
        return GopBudgetStep::Drop;
    }
    if sample.strict_relay_pacing {
        return match evaluate_delta_admission(
            estimated_unsent_bytes,
            frame_bytes,
            sample.budget_bytes,
            sample.slot_bps,
            remaining_deadline,
        ) {
            DeltaAdmission::Admit => GopBudgetStep::Ready,
            DeltaAdmission::Wait(wait) => GopBudgetStep::Wait(wait),
            DeltaAdmission::Drop => GopBudgetStep::Drop,
        };
    }
    if estimated_unsent_bytes <= sample.budget_bytes {
        GopBudgetStep::Ready
    } else if remaining_deadline.is_zero() {
        GopBudgetStep::Drop
    } else {
        GopBudgetStep::Wait(remaining_deadline.min(BACKPRESSURE_POLL_STEP))
    }
}

const LAN_MIN_DRAIN_BPS: u64 = 4 * 1024 * 1024;
const LAN_MAX_DRAIN_BPS: u64 = 256 * 1024 * 1024;
const WAN_MIN_DRAIN_BPS: u64 = 512 * 1024;
const WAN_MAX_DRAIN_BPS: u64 = 32 * 1024 * 1024;
const DIRECT_MIN_DRAIN_BPS: u64 = 64 * 1024;
const DIRECT_MIN_IN_FLIGHT_BYTES: u64 = 16 * 1024;

/// Computes the effective drain rate (bytes/second) of a single video GoP stream from the current
/// active path type, microsecond-precision RTT, QUIC `cwnd` and the number of concurrently active
/// displays.
///
/// Design and constraints:
/// - DirectLan / DirectWan keep the existing `cwnd / srtt` with tier bound tuning;
/// - Relay / Connecting delegate uniformly to the rate coupling policy, computing
///   `min(target cap, cwnd/srtt) / displays`,
///   fully removing the `lost_bytes` subtraction regression, the old tier's fixed 64 KiB/s floor
///   overestimate and repeated multi-display splitting.
pub fn estimate_gop_drain_rate_bps(
    path: TransportPathKind,
    rtt: Duration,
    cwnd_bytes: Option<u64>,
    active_display_slots: usize,
) -> u64 {
    if matches!(
        path,
        TransportPathKind::Relay | TransportPathKind::Connecting
    ) {
        return compute_relay_link_pacing(path, rtt, cwnd_bytes, active_display_slots, 0).slot_bps;
    }
    let (floor_bps, ceiling_bps) = match path {
        TransportPathKind::DirectLan => (LAN_MIN_DRAIN_BPS, LAN_MAX_DRAIN_BPS),
        TransportPathKind::DirectWan => (WAN_MIN_DRAIN_BPS, WAN_MAX_DRAIN_BPS),
        TransportPathKind::Relay | TransportPathKind::Connecting => unreachable!(),
    };

    let raw_link_bps = match cwnd_bytes {
        Some(cwnd) if cwnd > 0 && !rtt.is_zero() => {
            let srtt_secs = rtt.as_secs_f64().max(0.000_5);
            let bdp_bps = (cwnd as f64) / srtt_secs;
            if bdp_bps >= ceiling_bps as f64 {
                ceiling_bps
            } else {
                (bdp_bps as u64).clamp(floor_bps, ceiling_bps)
            }
        }
        _ => floor_bps.saturating_mul(2).min(ceiling_bps),
    };

    let divisor = u64::try_from(active_display_slots.max(1)).unwrap_or(1);
    (raw_link_bps / divisor).max(DIRECT_MIN_DRAIN_BPS)
}

/// Full rate coupling resolution needed to persist a single frame: the drain rate and the budget
/// wait threshold must share a source, avoiding two mismatched rates.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResolvedVideoPacing {
    pub(crate) slot_bps: u64,
    pub(crate) budget_bytes: u64,
    pub(crate) effective_kbps: u32,
    pub(crate) strict_relay_pacing: bool,
}

/// Resolves the unified send policy from the current link snapshot and target bitrate:
/// Relay / Connecting use the rate-coupled 80ms byte budget without a 16 KiB floor; DirectLan /
/// DirectWan keep the existing byte window and drain tuning.
pub(crate) fn resolve_video_pacing(
    link_snap: &ConnectionPathSnapshot,
    active_display_slots: usize,
    configured_target_kbps: u32,
) -> ResolvedVideoPacing {
    let slots = active_display_slots.max(1);
    let slots_u64 = u64::try_from(slots).unwrap_or(u64::MAX);
    let cwnd_bytes = link_snap.path_stats.as_ref().map(|stats| stats.cwnd);
    let is_relay_like = matches!(
        link_snap.path_kind,
        TransportPathKind::Relay | TransportPathKind::Connecting
    );
    let (slot_bps, budget_bytes) = if is_relay_like {
        let pacing = compute_relay_link_pacing(
            link_snap.path_kind,
            link_snap.rtt,
            cwnd_bytes,
            slots,
            configured_target_kbps,
        );
        (pacing.slot_bps, pacing.budget_bytes)
    } else {
        let slot_bps =
            estimate_gop_drain_rate_bps(link_snap.path_kind, link_snap.rtt, cwnd_bytes, slots);
        let (_, max_bytes) = in_flight_budget_for_link(link_snap.path_kind, link_snap.rtt_ms);
        let budget_bytes = ((max_bytes as u64) / slots_u64).max(DIRECT_MIN_IN_FLIGHT_BYTES);
        (slot_bps, budget_bytes)
    };
    let slot_kbps = ((slot_bps.saturating_mul(8)) / 1_000).clamp(1, u64::from(u32::MAX)) as u32;
    let effective_kbps = if configured_target_kbps > 0 {
        nndesk_domain::stream::display_bitrate_kbps(configured_target_kbps, slots).min(slot_kbps)
    } else if is_relay_like || link_snap.path_stats.is_some() {
        slot_kbps
    } else {
        0
    };
    ResolvedVideoPacing {
        slot_bps,
        budget_bytes,
        effective_kbps,
        strict_relay_pacing: is_relay_like,
    }
}

/// Computes the maximum concurrent in-flight streams and maximum unsent byte watermark Plane 2
/// allows from the current active link path and live RTT.
///
/// DirectLan / DirectWan keep the existing byte watermark; the Relay / Connecting byte watermark is
/// derived from the default ABR path cap
/// fed into the unified rate coupling policy's 80ms window, fully removing the old fixed 192~384
/// KiB byte tiers.
pub fn in_flight_budget_for_link(path: TransportPathKind, rtt_ms: u32) -> (usize, usize) {
    match path {
        TransportPathKind::DirectLan => (6, 2_048 * 1024),
        TransportPathKind::DirectWan => (5, 768 * 1024),
        TransportPathKind::Relay | TransportPathKind::Connecting => {
            let streams = if rtt_ms >= 400 {
                2
            } else if rtt_ms >= 150 {
                3
            } else {
                4
            };
            let pacing = compute_relay_link_pacing(
                path,
                Duration::from_millis(u64::from(rtt_ms)),
                None,
                1,
                0,
            );
            let budget_bytes = usize::try_from(pacing.budget_bytes).unwrap_or(usize::MAX);
            (streams, budget_bytes)
        }
    }
}

/// Pure deterministic state machine for sender-side GoP reference chain break interception and
/// `150ms throttle + 500ms nag`.
#[derive(Clone, Debug, Default)]
pub struct SenderIdrDemandState {
    skip_deltas_until_idr: bool,
    skip_since: Option<Instant>,
    last_callback_at: Option<Instant>,
    pending_throttled_fire: bool,
    /// Recovery callbacks are suppressed while the first complete IDR drain protection is active,
    /// keeping at most one pending recovery demand.
    recovery_suppressed: bool,
}

impl SenderIdrDemandState {
    /// Creates a sender IDR demand tracker in the initial healthy state (not skipping P-frames).
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns whether orphan P-frames are currently being intercepted and dropped while waiting
    /// for a brand-new IDR because the previous GoP broke.
    pub fn is_skipping_deltas(&self) -> bool {
        self.skip_deltas_until_idr
    }

    /// Switches recovery callback suppression during the first complete IDR drain protection
    /// uniformly:
    /// while protected, `on_gop_broken` only merges at most one pending recovery demand without
    /// calling back,
    /// and neither `poll_scheduled_callback` nor `next_wakeup_delay` produces a 0ms tight loop.
    pub fn set_recovery_suppressed(&mut self, suppressed: bool) {
        self.recovery_suppressed = suppressed;
    }

    /// Returns whether the callback suppression of the first complete IDR drain protection is
    /// currently active.
    pub fn is_recovery_suppressed(&self) -> bool {
        self.recovery_suppressed
    }

    /// Records one GoP reference chain break (P-frame or keyframe timeout Reset, stream open
    /// timeout, or pending queue overflow/expiry drop):
    /// sets `skip_deltas_until_idr = true` immediately; during protective suppression it only keeps
    /// one pending demand and returns `false`;
    /// outside suppression it returns `true` to run the callback immediately if `150ms` have passed
    /// since the last callback, otherwise it merges into the throttle trailing edge.
    pub fn on_gop_broken(&mut self, now: Instant) -> bool {
        self.skip_deltas_until_idr = true;
        if self.skip_since.is_none() {
            self.skip_since = Some(now);
        }
        if self.recovery_suppressed {
            self.pending_throttled_fire = true;
            return false;
        }
        let throttle_ready = self
            .last_callback_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= IDR_CALLBACK_THROTTLE);
        if throttle_ready {
            self.last_callback_at = Some(now);
            self.pending_throttled_fire = false;
            true
        } else {
            self.pending_throttled_fire = true;
            false
        }
    }

    /// On a path generation switch, fully resets the old epoch's recovery timing and callback
    /// throttling:
    /// immediately requires the new link to send a clean IDR again and makes the pending callback
    /// runnable at once,
    /// so the old epoch's `last_callback_at` throttle window or first-frame drain suppression
    /// cannot swallow the new link's recovery request.
    pub fn reset_for_route_epoch(&mut self, now: Instant) {
        self.skip_deltas_until_idr = true;
        self.skip_since = Some(now);
        self.last_callback_at = None;
        self.pending_throttled_fire = true;
        self.recovery_suppressed = false;
    }

    /// Called when a new IDR keyframe is dequeued to be sent: lifts the P-frame interception for
    /// now,
    /// but if that keyframe then fails to write/times out with a Reset, the send loop calls
    /// `on_gop_broken` again to lock the interception back on.
    pub fn on_keyframe_dequeued(&mut self) {
        self.skip_deltas_until_idr = false;
        self.pending_throttled_fire = false;
    }

    /// Called once the IDR keyframe has really been fully written to the QUIC GoP stream: fully
    /// clears the break wait timer.
    pub fn on_keyframe_sent(&mut self) {
        self.skip_deltas_until_idr = false;
        self.skip_since = None;
        self.pending_throttled_fire = false;
    }

    /// Polls whether the `150ms` throttle coalescing trailing edge or the `500ms` nag time for
    /// still not receiving a keyframe has been reached.
    /// Returns `false` without rewriting timers during first-frame drain protective suppression;
    /// once protection lifts it re-evaluates uniformly and fires the pending demand.
    pub fn poll_scheduled_callback(&mut self, now: Instant) -> bool {
        if !self.skip_deltas_until_idr || self.recovery_suppressed {
            return false;
        }
        if self.pending_throttled_fire
            && self
                .last_callback_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= IDR_CALLBACK_THROTTLE)
        {
            self.pending_throttled_fire = false;
            self.last_callback_at = Some(now);
            return true;
        }
        let anchor = self.last_callback_at.or(self.skip_since);
        if anchor
            .is_some_and(|prev| now.saturating_duration_since(prev) >= IDR_STALL_REMINDER_INTERVAL)
        {
            self.last_callback_at = Some(now);
            return true;
        }
        false
    }

    /// Computes how long to wait, while the queue is idle, until the next wakeup to run the
    /// throttle trailing edge or the `500ms` nag.
    /// Returns `None` during first-frame drain protective suppression, so the send loop does not
    /// spin on a 0ms delay.
    pub fn next_wakeup_delay(&self, now: Instant) -> Option<Duration> {
        if !self.skip_deltas_until_idr || self.recovery_suppressed {
            return None;
        }
        if self.pending_throttled_fire {
            let elapsed = self
                .last_callback_at
                .map_or(Duration::ZERO, |prev| now.saturating_duration_since(prev));
            return Some(IDR_CALLBACK_THROTTLE.saturating_sub(elapsed));
        }
        let anchor = self.last_callback_at.or(self.skip_since)?;
        let elapsed = now.saturating_duration_since(anchor);
        Some(IDR_STALL_REMINDER_INTERVAL.saturating_sub(elapsed))
    }
}

/// Classifies a `read_exact` error precisely as a normal stream end (`false`) or a stream
/// reset/half truncation (`true`).
pub fn is_read_exact_stream_reset(
    err: &iroh::endpoint::ReadExactError,
    at_frame_boundary: bool,
) -> bool {
    use iroh::endpoint::{ReadError, ReadExactError};
    match err {
        ReadExactError::FinishedEarly(0) if at_frame_boundary => false,
        ReadExactError::FinishedEarly(_) => true,
        ReadExactError::ReadError(ReadError::Reset(_)) => true,
        ReadExactError::ReadError(ReadError::ConnectionLost(_)) => false,
        ReadExactError::ReadError(_) => true,
    }
}

/// Waits for an optional delay: pends when `None`, so `tokio::select!` conditional branches can
/// reuse it safely.
pub(crate) async fn wait_optional_delay(delay: Option<Duration>) {
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// Atomically syncs the sender's GoP reference chain skip flag to a shared bit to support callbacks
/// attached later, firing `on_idr_needed` once past the throttle threshold.
pub(crate) fn sync_and_fire_idr_if_needed(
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

/// Context needed for the send stage of a single video frame, bundling the preemption notification,
/// timeliness budget and cancel token to avoid a long parameter list.
pub struct VideoWriteGuard<'a> {
    pub budget: Duration,
    pub is_keyframe: bool,
    pub backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub preempt_notify: &'a Arc<Notify>,
    pub shutdown: &'a CancellationToken,
}

/// Result of a controlled single video frame write: drives the send loop to record success,
/// `reset()` to drop the old, or exit the connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoWriteOutcome {
    Sent,
    Reset,
    ConnectionClosed,
}

/// Runs an arbitrary async video write future under the per-frame dynamic budget, queue preemption
/// signal and cancel token.
pub async fn execute_guarded_video_write<F, E>(
    write_fut: F,
    guard: VideoWriteGuard<'_>,
    is_connection_lost: impl Fn(&E) -> bool,
) -> VideoWriteOutcome
where
    F: std::future::Future<Output = Result<(), E>>,
{
    let deadline = tokio::time::sleep(guard.budget);
    tokio::pin!(deadline);
    tokio::pin!(write_fut);

    loop {
        let preempted = guard.preempt_notify.notified();
        tokio::pin!(preempted);
        preempted.as_mut().enable();

        let already_preempted = guard
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_preempt_in_flight(guard.is_keyframe);
        if already_preempted {
            return VideoWriteOutcome::Reset;
        }

        tokio::select! {
            biased;
            _ = guard.shutdown.cancelled() => return VideoWriteOutcome::ConnectionClosed,
            res = &mut write_fut => {
                return match res {
                    Ok(()) => VideoWriteOutcome::Sent,
                    Err(ref err) if is_connection_lost(err) => {
                        VideoWriteOutcome::ConnectionClosed
                    }
                    Err(_) => VideoWriteOutcome::Reset,
                };
            }
            _ = &mut deadline => return VideoWriteOutcome::Reset,
            _ = preempted => {
                let should_preempt = guard
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .should_preempt_in_flight(guard.is_keyframe);
                if should_preempt {
                    return VideoWriteOutcome::Reset;
                }
            }
        }
    }
}
