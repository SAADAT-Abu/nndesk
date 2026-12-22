//! Plane 2 video zero-backlog scheduling queue: evicts old frames immediately when pending frames
//! overflow or time out, protects keyframes (IDR),
//! distinguishes static keepalive pulse frames from regular motion frames, and tracks queue-side
//! drop break signals to prevent bufferbloat and deadlock.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use bytes::Bytes;
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader};

use crate::video_idr_demand::relay_delta_deadline;

/// Default video pending queue cap: keep at most 4 frames (tolerating about 130ms of momentary
/// jitter at 30fps, so P-frames are not dropped wrongly and the reference chain broken).
pub const DEFAULT_MAX_PENDING_VIDEO_FRAMES: usize = 4;
/// Default per-frame video send timeout budget (milliseconds); a timeout triggers a stream
/// `reset()` so stale frames cannot block new ones.
pub const DEFAULT_VIDEO_FRAME_TIMEOUT: Duration = Duration::from_millis(120);

const MAX_DELTA_BUDGET: Duration = Duration::from_millis(2_500);
const RELAY_MIN_KEYFRAME_BUDGET: Duration = Duration::from_millis(2_500);
const FIRST_FRAME_SLOW_LINK_MIN_BUDGET: Duration = Duration::from_millis(6_000);
const MAX_KEYFRAME_BUDGET: Duration = Duration::from_secs(8);
const SLOW_LINK_RTT_THRESHOLD: Duration = Duration::from_millis(40);
/// Large keyframe threshold (64 KiB) that triggers dynamically relaxing the transport budget by
/// frame byte size, so 4K / high-texture IDRs are not cut in half by a narrow budget.
const LARGE_KEYFRAME_THRESHOLD_BYTES: usize = 64 * 1024;
const LAN_CONSERVATIVE_IDR_KBPS: u64 = 8_000;
const WAN_CONSERVATIVE_IDR_KBPS: u64 = 4_000;
const RELAY_CONSERVATIVE_IDR_KBPS: u64 = 1_500;
const LAN_AWDL_KEYFRAME_MARGIN: Duration = Duration::from_millis(180);

/// Plane 2 video zero-backlog queue config.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoQueueConfig {
    pub max_pending_frames: usize,
    pub frame_timeout: Duration,
    pub keyframe_timeout_multiplier: u32,
}

impl Default for VideoQueueConfig {
    /// Returns the default config for low-latency desktop streaming (depth of 4 frames, 120ms
    /// timeout, 2x protection budget for keyframes).
    fn default() -> Self {
        Self {
            max_pending_frames: DEFAULT_MAX_PENDING_VIDEO_FRAMES,
            frame_timeout: DEFAULT_VIDEO_FRAME_TIMEOUT,
            keyframe_timeout_multiplier: 2,
        }
    }
}

/// Plane 2 video queue runtime observable metrics, for ABR feedback and precise assertions in
/// congestion tests.
///
/// Strictly distinguishes real congestion drops (backlog overflow, timeout expiry, slow stream
/// aborts), normal cleanup when a new IDR actively replaces the old reference chain
/// (`superseded_by_keyframe_frames`) and 1~2fps static keepalive pulse frames
/// (`sent_keepalive_frames`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VideoQueueMetrics {
    pub enqueued_frames: u64,
    pub sent_frames: u64,
    pub sent_keepalive_frames: u64,
    pub dropped_backlog_frames: u64,
    pub dropped_expired_frames: u64,
    pub reset_in_flight_streams: u64,
    pub superseded_by_keyframe_frames: u64,
    pub received_reset_streams: u64,
}

impl VideoQueueMetrics {
    /// Returns the total video frames the send side dropped due to real congestion (queue overflow,
    /// timeout expiry or slow stream interruption), for ABR to sense congestion backpressure;
    /// it deliberately excludes the normal reference chain refresh count of a new IDR evicting old
    /// P-frames.
    pub fn total_send_drops(&self) -> u64 {
        self.dropped_backlog_frames
            .saturating_add(self.dropped_expired_frames)
            .saturating_add(self.reset_in_flight_streams)
    }

    /// Returns the cumulative regular motion video frames sent successfully (total frames sent
    /// minus static keepalive pulse frames).
    pub fn regular_sent_frames(&self) -> u64 {
        self.sent_frames.saturating_sub(self.sent_keepalive_frames)
    }

    /// Saturating add of another set of metrics: with multi-display slotted sending, per-display
    /// counts (including retired displays) are aggregated into connection-level monotonic metrics,
    /// so ABR cursor deltas never go backwards because of slot reclamation.
    pub fn accumulate(&mut self, other: &VideoQueueMetrics) {
        self.enqueued_frames = self.enqueued_frames.saturating_add(other.enqueued_frames);
        self.sent_frames = self.sent_frames.saturating_add(other.sent_frames);
        self.sent_keepalive_frames = self
            .sent_keepalive_frames
            .saturating_add(other.sent_keepalive_frames);
        self.dropped_backlog_frames = self
            .dropped_backlog_frames
            .saturating_add(other.dropped_backlog_frames);
        self.dropped_expired_frames = self
            .dropped_expired_frames
            .saturating_add(other.dropped_expired_frames);
        self.reset_in_flight_streams = self
            .reset_in_flight_streams
            .saturating_add(other.reset_in_flight_streams);
        self.superseded_by_keyframe_frames = self
            .superseded_by_keyframe_frames
            .saturating_add(other.superseded_by_keyframe_frames);
        self.received_reset_streams = self
            .received_reset_streams
            .saturating_add(other.received_reset_streams);
    }
}

/// Result of the send loop's periodic maintenance: expiry pruning, break demand consumption and
/// scheduling snapshot collection within a single queue lock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SenderQueueMaintenance {
    /// Whether, after this maintenance, there is a reference chain break demand that needs to drive
    /// the recovery callback.
    pub chain_broken: bool,
    pub is_empty: bool,
    pub oldest_pending_lag: Duration,
    pub first_idr_stream_draining: bool,
}

/// Result of one atomic dequeue on the send side: gives the frame, the break recovery verdict and
/// the latest queue lag snapshot together.
#[derive(Clone, Debug)]
pub struct SenderDequeueOutcome {
    /// The pending frame popped this time (`None` when the queue is empty or everything expired).
    pub frame: Option<(QueuedVideoFrame, bool)>,
    /// `true` when this dequeue or expiry pruning produced a new break demand and the popped
    /// keyframe is not enough to repair the chain;
    /// the caller must evacuate the in-flight GoP and report the break to the sender IDR demand
    /// state machine.
    pub chain_broken: bool,
    /// Whether the popped keyframe really meets the repair threshold and has been confirmed to
    /// clear the queue break state.
    pub keyframe_repairs_chain: bool,
    /// Current lag of the oldest pending frame at the queue head after the dequeue.
    pub oldest_pending_lag: Duration,
}

/// A single encoded video frame waiting in the queue to be sent.
#[derive(Clone, Debug)]
pub struct QueuedVideoFrame {
    pub header: VideoFrameHeader,
    pub payload: Bytes,
    pub enqueued_at: Instant,
}

impl QueuedVideoFrame {
    /// Returns whether this pending frame is an IDR keyframe that needs priority protection.
    pub fn is_keyframe(&self) -> bool {
        (self.header.flags & FrameFlags::KEY_FRAME) != 0
    }

    /// Returns whether this pending frame carries the protocol layer's
    /// `FrameFlags::STILL_KEEPALIVE` static keepalive repeated P-frame flag.
    pub fn is_still_keepalive(&self) -> bool {
        (self.header.flags & FrameFlags::STILL_KEEPALIVE) != 0
    }
}

#[derive(Clone, Debug)]
struct PendingVideoEntry {
    frame: QueuedVideoFrame,
    is_keepalive: bool,
    /// Route generation at enqueue time, used to evict pending frames of the old epoch precisely on
    /// route switches.
    route_epoch: u64,
}

/// Strictly zero-backlog video frame scheduling queue (a pure in-memory state machine,
/// deterministically verifiable in unit and integration tests).
#[derive(Debug)]
pub struct VideoFrameBacklog {
    config: VideoQueueConfig,
    pending: VecDeque<PendingVideoEntry>,
    metrics: VideoQueueMetrics,
    current_rtt: Duration,
    current_path: TransportPathKind,
    target_bitrate_kbps: Option<u32>,
    /// Set to `true` when the queue actively dropped frames because it was full or timed out,
    /// driving the send loop to request an IDR immediately.
    drop_broke_reference_chain: bool,
    /// The reference chain is broken and no new enough repairing IDR has arrived yet: later
    /// incremental P-frames still depend on lost frames.
    reference_chain_broken: bool,
    /// The lost frame number a repairing IDR after a break must strictly exceed
    /// (`frame_seq > broken_after_seq`).
    broken_after_seq: Option<u64>,
    /// Whether the send side has taken over first frame delivery tracking (once on,
    /// `sent_frames > 0` no longer wrongly implies the first frame was delivered).
    first_idr_armed: bool,
    /// The first complete IDR has been written to the GoP stream but that stream is still draining
    /// onto the network (new IDRs may not preempt/reset the first frame stream meanwhile).
    first_idr_stream_draining: bool,
    /// The first complete IDR stream has fully drained (or delivery was confirmed).
    first_idr_confirmed: bool,
    /// Route generation the queue currently belongs to; starts at 0 and increases monotonically
    /// with route switches.
    route_epoch: u64,
    /// The largest `frame_seq` the queue has ever received, so a repairing IDR after a route switch
    /// must strictly exceed numbers already seen in the old generation.
    max_seen_seq: Option<u64>,
    /// The historical maximum sequence number locked at the pause boundary; frames arriving after
    /// resume may not raise it before the resume is armed.
    paused_watermark_seq: Option<u64>,
    /// Budget generation the queue currently belongs to, advanced monotonically by the cleanup
    /// target of the hub or a direct sender.
    budget_generation: u64,
    /// Recovery cleanup generation waiting for the send task to process; it can only be consumed on
    /// an exact match, so an old generation cleanup cannot clear new generation state.
    resume_cleanup_generation: Option<u64>,
}

impl VideoFrameBacklog {
    /// Creates an empty video pending queue with the given config, forcing the cap to be at least 1
    /// so the queue never becomes useless.
    /// The pause watermark and resume cleanup marker start unarmed, so an empty queue never
    /// inherits any historical pause state.
    pub fn new(mut config: VideoQueueConfig) -> Self {
        config.max_pending_frames = config.max_pending_frames.max(1);
        config.keyframe_timeout_multiplier = config.keyframe_timeout_multiplier.max(1);
        Self {
            config,
            pending: VecDeque::with_capacity(config.max_pending_frames + 1),
            metrics: VideoQueueMetrics::default(),
            current_rtt: Duration::ZERO,
            current_path: TransportPathKind::DirectLan,
            target_bitrate_kbps: None,
            drop_broke_reference_chain: false,
            reference_chain_broken: false,
            broken_after_seq: None,
            first_idr_armed: false,
            first_idr_stream_draining: false,
            first_idr_confirmed: false,
            route_epoch: 0,
            max_seen_seq: None,
            paused_watermark_seq: None,
            budget_generation: 0,
            resume_cleanup_generation: None,
        }
    }

    /// Returns the route generation the queue currently belongs to, so display slots can tag a
    /// frame's epoch when enqueueing.
    pub fn route_epoch(&self) -> u64 {
        self.route_epoch
    }

    /// Refreshes the current transport link's live microsecond RTT and path type, driving adaptive
    /// scaling of the per-frame send budget.
    pub fn update_link_state(&mut self, rtt: Duration, path: TransportPathKind) {
        self.current_rtt = rtt;
        self.current_path = path;
    }

    /// Refreshes the current target encoding bitrate (kbps), used to relax the transport budget
    /// dynamically by real serialization time when a large 4K IDR meets a low bitrate link.
    pub fn update_target_bitrate(&mut self, bitrate_kbps: u32) {
        self.target_bitrate_kbps = (bitrate_kbps > 0).then_some(bitrate_kbps);
    }

    /// Returns the current queue lag of the oldest pending frame at the head (`Duration::ZERO` when
    /// empty), for multi-subscriber encode backpressure aggregation sampling.
    pub fn oldest_pending_lag(&self, now: Instant) -> Duration {
        self.pending.front().map_or(Duration::ZERO, |entry| {
            now.saturating_duration_since(entry.frame.enqueued_at)
        })
    }

    /// Returns whether at least one video frame has been delivered successfully (used for first
    /// frame IDR slow-start protection).
    /// Once the send side takes over tracking, first frame delivery is no longer inferred from
    /// `sent_frames > 0` alone;
    /// it returns `true` only after the first complete IDR stream has drained/been confirmed.
    pub fn has_delivered_first_frame(&self) -> bool {
        if self.first_idr_armed {
            self.first_idr_confirmed
        } else {
            self.metrics.sent_frames > 0
        }
    }

    /// Marks that the first complete IDR has been written to the GoP stream and entered the drain
    /// period (later new IDRs must be delayed/merged without resetting that stream).
    pub fn begin_first_idr_stream_drain(&mut self) {
        if !self.first_idr_confirmed {
            self.first_idr_armed = true;
            self.first_idr_stream_draining = true;
        }
    }

    /// Marks that the first complete IDR stream has fully drained, formally confirming first frame
    /// delivery.
    pub fn mark_first_idr_stream_drained(&mut self) {
        if !self.first_idr_confirmed {
            self.first_idr_armed = true;
            self.first_idr_confirmed = true;
        }
        self.first_idr_stream_draining = false;
    }

    /// Called when the stream holding the first complete IDR is corrupted by a reset before
    /// delivery is confirmed: lifts the drain wait but stays unconfirmed.
    pub fn abort_first_idr_stream_drain(&mut self) {
        if !self.first_idr_confirmed {
            self.first_idr_armed = true;
            self.first_idr_stream_draining = false;
        }
    }

    /// Returns whether the first complete IDR stream is still draining awaiting delivery (used to
    /// delay redundant new IDRs).
    pub fn is_first_idr_stream_draining(&self) -> bool {
        self.first_idr_armed && !self.first_idr_confirmed && self.first_idr_stream_draining
    }

    /// Returns whether the queue currently has a pending IDR keyframe.
    pub fn has_pending_keyframe(&self) -> bool {
        self.pending.iter().any(|entry| entry.frame.is_keyframe())
    }

    /// Returns whether the reference chain is still broken awaiting repair.
    pub fn is_reference_chain_broken(&self) -> bool {
        self.reference_chain_broken
    }

    /// Returns the lost frame number a repairing IDR must strictly exceed; `None` when not broken.
    pub fn broken_after_seq(&self) -> Option<u64> {
        self.broken_after_seq
    }

    /// Returns whether a given keyframe is enough to repair the current break: no break, or
    /// `frame_seq > broken_after_seq`.
    pub fn keyframe_repairs_reference_chain(&self, frame: &QueuedVideoFrame) -> bool {
        !self.reference_chain_broken
            || self
                .broken_after_seq
                .is_none_or(|after| frame.header.frame_seq > after)
    }

    /// Confirms the repair when the keyframe is formally dequeued by the send side: clears the
    /// break demand and returns `true` only when the keyframe is new enough.
    /// Old retained/delayed IDRs must not clear new break demands produced by later drops.
    pub fn acknowledge_reference_chain_keyframe(&mut self, frame: &QueuedVideoFrame) -> bool {
        if !self.keyframe_repairs_reference_chain(frame) {
            return false;
        }
        self.reference_chain_broken = false;
        self.broken_after_seq = None;
        self.drop_broke_reference_chain = false;
        true
    }

    /// Marks the reference chain broken because a given frame number was lost, recording the repair
    /// threshold and setting an immediate IDR demand.
    fn mark_reference_chain_broken(&mut self, dropped_seq: u64) {
        self.reference_chain_broken = true;
        self.broken_after_seq = Some(
            self.broken_after_seq
                .map_or(dropped_seq, |after| after.max(dropped_seq)),
        );
        self.drop_broke_reference_chain = true;
    }

    /// Returns whether the queue already holds a keyframe enough to repair the current break
    /// (allowing the deltas after it to enqueue normally).
    fn has_pending_repair_keyframe(&self) -> bool {
        self.reference_chain_broken
            && self.pending.iter().any(|entry| {
                entry.frame.is_keyframe() && self.keyframe_repairs_reference_chain(&entry.frame)
            })
    }

    /// Atomically consumes one reference chain break marker caused by queue overflow or timeout
    /// drops.
    pub fn take_drop_idr_demand(&mut self) -> bool {
        std::mem::replace(&mut self.drop_broke_reference_chain, false)
    }

    /// Returns a snapshot of the current queue config.
    pub fn config(&self) -> VideoQueueConfig {
        self.config
    }

    /// Returns the current number of pending frames.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Returns whether there are currently no pending frames.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Returns a snapshot of the cumulative scheduling and drop metrics.
    pub fn metrics(&self) -> VideoQueueMetrics {
        self.metrics
    }

    /// Records one regular video frame sent successfully over a QUIC Uni-Stream.
    pub fn record_sent(&mut self) {
        self.record_sent_with_kind(false);
    }

    /// Records one video frame sent successfully over a QUIC Uni-Stream (distinguishing static
    /// keepalive pulse frames).
    pub fn record_sent_with_kind(&mut self, is_keepalive: bool) {
        self.metrics.sent_frames = self.metrics.sent_frames.saturating_add(1);
        if is_keepalive {
            self.metrics.sent_keepalive_frames =
                self.metrics.sent_keepalive_frames.saturating_add(1);
        }
    }

    /// Records one frame that was dequeued but not yet written to the stream being dropped for
    /// exceeding its timeliness budget (not miscounted as an in-flight stream `RESET_STREAM`).
    pub fn record_dropped_expired(&mut self) {
        self.metrics.dropped_expired_frames = self.metrics.dropped_expired_frames.saturating_add(1);
    }

    /// Records one in-flight slow stream forcibly aborted with `reset()` due to a congestion
    /// timeout (counted in ABR congestion feedback).
    pub fn record_in_flight_reset(&mut self) {
        self.metrics.reset_in_flight_streams =
            self.metrics.reset_in_flight_streams.saturating_add(1);
    }

    /// Records one normal replacement where a new IDR arriving actively ended an old GoP stream/old
    /// delta frames (not counted as ABR congestion drops).
    pub fn record_superseded_by_keyframe(&mut self) {
        self.metrics.superseded_by_keyframe_frames =
            self.metrics.superseded_by_keyframe_frames.saturating_add(1);
    }

    /// Records one event where the receiver observed the peer `reset()` and drop an old video
    /// stream.
    pub fn record_received_reset(&mut self) {
        self.metrics.received_reset_streams = self.metrics.received_reset_streams.saturating_add(1);
    }

    /// Pushes a regular video frame and runs zero-backlog pruning immediately, returning the frame
    /// numbers of old frames evicted by this enqueue.
    pub fn push(&mut self, frame: QueuedVideoFrame, now: Instant) -> Vec<u64> {
        self.push_with_kind(frame, false, now)
    }

    /// Pushes a video frame (optionally marked explicitly as a static keepalive repeated pulse
    /// P-frame) and runs zero-backlog pruning.
    pub fn push_with_kind(
        &mut self,
        frame: QueuedVideoFrame,
        is_keepalive: bool,
        now: Instant,
    ) -> Vec<u64> {
        let epoch = self.route_epoch;
        self.push_for_epoch(frame, is_keepalive, epoch, now)
    }

    /// Pushes a video frame with the given route generation and runs zero-backlog pruning:
    /// late old frames earlier than the queue's current generation are returned as evicted
    /// directly, so old link frames cannot pollute the new link again after a generation switch.
    pub fn push_for_epoch(
        &mut self,
        frame: QueuedVideoFrame,
        is_keepalive: bool,
        epoch: u64,
        now: Instant,
    ) -> Vec<u64> {
        let frame_seq = frame.header.frame_seq;
        if epoch < self.route_epoch {
            self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);
            return vec![frame_seq];
        }
        self.max_seen_seq = Some(
            self.max_seen_seq
                .map_or(frame_seq, |seen| seen.max(frame_seq)),
        );
        let mut evicted = self.prune_expired(now);
        self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);

        // A new IDR arrives: older pending keyframes are also superseded by the newer IDR and
        // cleaned up together with the old reference chain deltas after them,
        // so multiple redundant IDRs cannot pile up into an avalanche while a slow first frame
        // drains.
        if frame.is_keyframe() {
            if self.keyframe_repairs_reference_chain(&frame) {
                self.drop_broke_reference_chain = false;
            }
            while let Some(existing) = self.pending.pop_front() {
                evicted.push(existing.frame.header.frame_seq);
                self.metrics.superseded_by_keyframe_frames =
                    self.metrics.superseded_by_keyframe_frames.saturating_add(1);
            }
        } else if self.reference_chain_broken {
            let frame_after_break = self
                .broken_after_seq
                .is_none_or(|after| frame.header.frame_seq > after);
            if !(frame_after_break && self.has_pending_repair_keyframe()) {
                // A lost reference frame never comes back by itself: apart from deltas after a new
                // enough repairing IDR, every later P-frame is dropped directly.
                evicted.push(frame.header.frame_seq);
                self.metrics.dropped_backlog_frames =
                    self.metrics.dropped_backlog_frames.saturating_add(1);
                self.mark_reference_chain_broken(frame.header.frame_seq);
                return evicted;
            }
        }

        let effective_keepalive =
            (is_keepalive || frame.is_still_keepalive()) && !frame.is_keyframe();
        self.pending.push_back(PendingVideoEntry {
            frame,
            is_keepalive: effective_keepalive,
            route_epoch: epoch,
        });

        let mut dropped_overflow = false;
        while self.pending.len() > self.config.max_pending_frames {
            if let Some(pos) = self
                .pending
                .iter()
                .position(|item| !item.frame.is_keyframe())
            {
                if let Some(removed) = self.pending.remove(pos) {
                    let removed_seq = removed.frame.header.frame_seq;
                    evicted.push(removed_seq);
                    self.metrics.dropped_backlog_frames =
                        self.metrics.dropped_backlog_frames.saturating_add(1);
                    dropped_overflow = true;
                    self.mark_reference_chain_broken(removed_seq);
                }
                // The P-frames of the same chain after an evicted P-frame have all lost their
                // reference and must be dropped too until the next keyframe;
                // the break marker is never hidden because an IDR still sits further forward in the
                // queue.
                while pos < self.pending.len() && !self.pending[pos].frame.is_keyframe() {
                    if let Some(removed) = self.pending.remove(pos) {
                        let removed_seq = removed.frame.header.frame_seq;
                        evicted.push(removed_seq);
                        self.metrics.dropped_backlog_frames =
                            self.metrics.dropped_backlog_frames.saturating_add(1);
                        self.mark_reference_chain_broken(removed_seq);
                    }
                }
            } else if let Some(removed) = self.pending.pop_front() {
                evicted.push(removed.frame.header.frame_seq);
                self.metrics.dropped_backlog_frames =
                    self.metrics.dropped_backlog_frames.saturating_add(1);
                dropped_overflow = true;
            }
        }
        if dropped_overflow && !self.has_pending_keyframe() {
            self.drop_broke_reference_chain = true;
        }

        evicted
    }

    /// Locks the historical watermark at the pause boundary, shared by full cleanup and hub pause,
    /// so the two watermark algorithms cannot drift.
    fn lock_pause_watermark(&mut self) {
        let watermark = self
            .paused_watermark_seq
            .into_iter()
            .chain(self.max_seen_seq)
            .max()
            .unwrap_or(0);
        self.paused_watermark_seq = Some(watermark);
    }

    /// Fully clears the budget pause backlog and lifts the first frame drain protection, while
    /// invalidating old delayed cleanup markers.
    ///
    /// Design constraint: the historical watermark is locked before any recovery frame is cleared;
    /// an empty queue uses sequence 0, keeping the first positive-sequence IDR able to repair.
    pub fn clear_for_budget_pause(&mut self) {
        self.lock_pause_watermark();
        self.resume_cleanup_generation = None;
        self.pending.clear();
        self.abort_first_idr_stream_drain();
        self.drop_broke_reference_chain = false;
    }

    /// When the hub enters a pause it advances the queue generation, locks the watermark and clears
    /// the old backlog.
    ///
    /// Design constraint: only recovery markers strictly earlier than this generation are cleared;
    /// same or newer markers must not be deleted by an old pause.
    pub fn on_hub_budget_pause(&mut self, generation: u64) {
        self.budget_generation = self.budget_generation.max(generation);
        self.lock_pause_watermark();
        if self
            .resume_cleanup_generation
            .is_some_and(|pending| pending < generation)
        {
            self.resume_cleanup_generation = None;
        }
        self.pending.clear();
        self.abort_first_idr_stream_drain();
        self.drop_broke_reference_chain = false;
    }

    /// When the hub resumes, the reference chain is armed with the pause boundary and the delayed
    /// cleanup marker is bound to this generation.
    pub fn on_hub_budget_resume(&mut self, generation: u64) {
        self.budget_generation = self.budget_generation.max(generation);
        self.arm_resume_reference_chain();
        self.resume_cleanup_generation = Some(generation);
    }

    /// Pins the reference chain watermark at the pause boundary and arms the resume, so an early
    /// recovery IDR cannot raise its own repair threshold.
    ///
    /// Design constraint: the watermark is consumed only once; an existing stricter break threshold
    /// still wins by maximum, and the first frame drain protection must be lifted.
    /// Ownership of delayed cleanup is bound explicitly by `on_hub_budget_resume`, not modified
    /// implicitly in general arming.
    pub fn arm_resume_reference_chain(&mut self) {
        let watermark = self
            .paused_watermark_seq
            .take()
            .or(self.max_seen_seq)
            .unwrap_or(0);
        self.broken_after_seq = Some(
            self.broken_after_seq
                .map_or(watermark, |prev| prev.max(watermark)),
        );
        self.reference_chain_broken = true;
        self.drop_broke_reference_chain = true;
        self.abort_first_idr_stream_drain();
    }

    /// Records the active stream reset caused by a budget interruption, so a repairing IDR just
    /// dequeued but not fully sent does not lose its recovery demand.
    ///
    /// Design constraint: this only records a one-shot demand and does not change the reference
    /// chain enqueue gate early; the threshold is armed uniformly in the prepare stage,
    /// and an existing hub-pinned threshold must be kept as-is, so new frames after resume cannot
    /// raise their own repair threshold.
    pub(crate) fn mark_budget_pause_reset(&mut self) {
        self.drop_broke_reference_chain = true;
    }

    /// Arms the reset demand as a reference chain break while strictly keeping the existing repair
    /// threshold.
    ///
    /// A different trade-off from ordinary resume arming: this path does not read new frames to
    /// raise the existing threshold; only when the threshold is entirely missing does it use
    /// the pause watermark or the current maximum sequence, so an early pending repairing IDR is
    /// not killed by a second arming.
    pub(crate) fn arm_budget_reset_reference_chain(&mut self) {
        if self.broken_after_seq.is_none() {
            self.broken_after_seq =
                Some(self.paused_watermark_seq.or(self.max_seen_seq).unwrap_or(0));
        }
        self.reference_chain_broken = true;
        self.drop_broke_reference_chain = true;
    }

    /// Returns whether the pause watermark has not yet been consumed by hub or sender arming, used
    /// to avoid repeated arming raising an already pinned repair threshold.
    pub(crate) fn has_paused_watermark(&self) -> bool {
        self.paused_watermark_seq.is_some()
    }

    /// Returns whether, after resuming, the queue still lacks a pending IDR able to repair the
    /// reference chain, so the sender avoids repeated requests.
    pub(crate) fn needs_resume_keyframe(&self) -> bool {
        self.reference_chain_broken && !self.has_pending_repair_keyframe()
    }

    /// Dequeues only when the queue generation exactly matches what the send loop expects, so an
    /// old loop cannot consume a new generation's repair frames.
    ///
    /// Design constraint: the generation check and `dequeue_for_sender` are in the same backlog
    /// critical section; on failure no frame may be popped,
    /// expired frames pruned, or reference chain recovery confirmed early.
    pub fn dequeue_for_sender_if_generation(
        &mut self,
        now: Instant,
        expected_generation: u64,
    ) -> Option<SenderDequeueOutcome> {
        if self.budget_generation != expected_generation {
            return None;
        }
        Some(self.dequeue_for_sender(now))
    }

    /// Runs delayed cleanup for the target generation, refusing a stale sender consuming recovery
    /// markers or frames of a newer generation.
    ///
    /// Trade-off: when the queue has already advanced to a newer generation it is a no-op; when the
    /// recovery marker matches exactly, only old frames up to the pinned threshold
    /// are deleted and the reference chain threshold kept, and anything else falls back to full
    /// cleanup. A direct sender can advance the queue generation through this entry.
    pub fn cleanup_budget_pause_for_generation(&mut self, generation: u64) {
        if self.budget_generation > generation {
            return;
        }
        self.budget_generation = self.budget_generation.max(generation);
        if self.resume_cleanup_generation == Some(generation) {
            // arm_resume_reference_chain has already turned the pause watermark into a pinned
            // reference chain threshold, which is used here.
            let watermark = self
                .broken_after_seq
                .or(self.paused_watermark_seq)
                .unwrap_or(0);
            self.pending
                .retain(|entry| entry.frame.header.frame_seq > watermark);
            self.abort_first_idr_stream_drain();
            self.resume_cleanup_generation = None;
        } else {
            self.clear_for_budget_pause();
        }
    }

    /// Isolates the queue on a route generation switch: updates the current generation
    /// monotonically, precisely evicts pending frames of the old epoch and lifts the old first
    /// frame drain protection.
    /// If the kept frames of the new epoch contain no keyframe, the reference chain is marked
    /// broken and the repair threshold raised, so the new link never lets through old frames
    /// without a reference chain constraint;
    /// the existing strict `frame_seq >` check on `broken_after_seq` is kept too, recovering when a
    /// new epoch keyframe is enqueued/dequeued.
    pub fn reset_for_route_epoch(&mut self, new_epoch: u64) {
        if new_epoch <= self.route_epoch {
            return;
        }
        self.route_epoch = new_epoch;
        let old_pending = std::mem::take(&mut self.pending);
        let mut retained = VecDeque::with_capacity(old_pending.len());
        let mut evicted_max_seq: Option<u64> = None;
        for entry in old_pending {
            if entry.route_epoch >= new_epoch {
                retained.push_back(entry);
            } else {
                let seq = entry.frame.header.frame_seq;
                evicted_max_seq = Some(evicted_max_seq.map_or(seq, |seen| seen.max(seq)));
            }
        }
        self.pending = retained;
        self.abort_first_idr_stream_drain();
        let retained_has_keyframe = self.pending.iter().any(|entry| entry.frame.is_keyframe());
        if !retained_has_keyframe {
            let mut repair_threshold = self.broken_after_seq;
            for candidate in [evicted_max_seq, self.max_seen_seq].into_iter().flatten() {
                repair_threshold =
                    Some(repair_threshold.map_or(candidate, |prev| prev.max(candidate)));
            }
            self.reference_chain_broken = true;
            self.broken_after_seq = repair_threshold;
            self.drop_broke_reference_chain = true;
        }
    }

    /// Removes every stale frame beyond the send timeliness budget, returning the set of removed
    /// frame numbers.
    /// Once any keyframe or P-frame is evicted, the following P-frames of the same chain cannot be
    /// decoded either and must be cleared continuously until the next keyframe.
    pub fn prune_expired(&mut self, now: Instant) -> Vec<u64> {
        let mut expired_seqs = Vec::new();
        let mut retained = VecDeque::with_capacity(self.pending.len());
        let mut chain_broken = false;
        let mut old = std::mem::take(&mut self.pending);
        while let Some(entry) = old.pop_front() {
            if chain_broken && !entry.frame.is_keyframe() {
                let dropped_seq = entry.frame.header.frame_seq;
                expired_seqs.push(dropped_seq);
                self.metrics.dropped_expired_frames =
                    self.metrics.dropped_expired_frames.saturating_add(1);
                self.mark_reference_chain_broken(dropped_seq);
                continue;
            }
            let budget = self.frame_budget(&entry.frame);
            if now.saturating_duration_since(entry.frame.enqueued_at) > budget {
                let dropped_seq = entry.frame.header.frame_seq;
                expired_seqs.push(dropped_seq);
                self.metrics.dropped_expired_frames =
                    self.metrics.dropped_expired_frames.saturating_add(1);
                self.mark_reference_chain_broken(dropped_seq);
                chain_broken = true;
            } else {
                chain_broken = false;
                retained.push_back(entry);
            }
        }
        self.pending = retained;
        expired_seqs
    }

    /// Pops the next valid video frame that should be sent (expired frames are cleaned up
    /// automatically before popping).
    pub fn pop_next(&mut self, now: Instant) -> Option<QueuedVideoFrame> {
        self.pop_next_with_kind(now).map(|(frame, _)| frame)
    }

    /// Pops the next valid video frame together with its `is_keepalive` marker.
    pub fn pop_next_with_kind(&mut self, now: Instant) -> Option<(QueuedVideoFrame, bool)> {
        let _ = self.prune_expired(now);
        self.pending
            .pop_front()
            .map(|entry| (entry.frame, entry.is_keepalive))
    }

    /// Entry for the send loop's periodic maintenance: expiry pruning, break demand consumption and
    /// queue snapshot collection in a single critical section.
    pub fn maintain_for_sender(&mut self, now: Instant) -> SenderQueueMaintenance {
        let _ = self.prune_expired(now);
        SenderQueueMaintenance {
            chain_broken: self.take_drop_idr_demand(),
            is_empty: self.is_empty(),
            oldest_pending_lag: self.oldest_pending_lag(now),
            first_idr_stream_draining: self.is_first_idr_stream_draining(),
        }
    }

    /// Atomic send-side dequeue and recovery verdict: expiry cleanup, frame retrieval and break
    /// demand ownership are decided within **the same queue lock**.
    ///
    /// Only when the popped keyframe really satisfies `frame_seq > broken_after_seq` and repairs
    /// the reference chain is the pending break demand suppressed and cleared;
    /// otherwise `take_drop_idr_demand()` must be kept/consumed and `chain_broken = true` reported
    /// in the result,
    /// so trailing deltas that expire right at dequeue time never lose their recovery demand
    /// permanently just because an old IDR happens to be ahead of them.
    pub fn dequeue_for_sender(&mut self, now: Instant) -> SenderDequeueOutcome {
        let frame = self.pop_next_with_kind(now);
        let popped_keyframe_repairs = frame.as_ref().is_some_and(|(popped, _)| {
            popped.is_keyframe() && self.keyframe_repairs_reference_chain(popped)
        });
        let keyframe_repairs_chain = if popped_keyframe_repairs {
            let (popped, _) = frame.as_ref().expect("已确认弹出关键帧存在");
            self.acknowledge_reference_chain_keyframe(popped)
        } else {
            false
        };
        let chain_broken = if keyframe_repairs_chain {
            false
        } else {
            self.take_drop_idr_demand()
        };
        let oldest_pending_lag = self.oldest_pending_lag(now);
        SenderDequeueOutcome {
            frame,
            chain_broken,
            keyframe_repairs_chain,
            oldest_pending_lag,
        }
    }

    /// Returns whether the pending queue is already saturated (needing to preempt and `reset()` the
    /// old stream being sent slowly).
    /// While the first complete IDR stream drains on a slow link, no enqueued delta or new IDR may
    /// preempt that first frame stream.
    pub fn should_preempt_in_flight(&self, in_flight_is_keyframe: bool) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
            return false;
        }
        if !in_flight_is_keyframe {
            return self.has_pending_keyframe()
                || self.pending.len() >= self.config.max_pending_frames;
        }
        self.has_pending_keyframe()
    }

    /// Returns whether a newer IDR keyframe appeared during the send window or ACK wait that may
    /// legitimately take over the current stream.
    pub fn should_preempt_awaiting_ack(&self) -> bool {
        if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
            return false;
        }
        self.has_pending_keyframe()
    }

    /// Computes the maximum lag and transmission time budget allowed per frame (scaled dynamically
    /// by live microsecond RTT, path type, frame byte size and first frame protection).
    pub fn frame_budget(&self, frame: &QueuedVideoFrame) -> Duration {
        let base_delta = self.config.frame_timeout;
        let base_kf = self
            .config
            .frame_timeout
            .saturating_mul(self.config.keyframe_timeout_multiplier);
        let size_kf_budget = if frame.is_keyframe() {
            self.large_keyframe_size_budget(frame)
        } else {
            Duration::ZERO
        };

        if self.current_rtt.is_zero() && self.current_path == TransportPathKind::DirectLan {
            return if frame.is_keyframe() {
                base_kf.max(size_kf_budget).min(MAX_KEYFRAME_BUDGET)
            } else {
                base_delta
            };
        }

        let is_relay_like = matches!(
            self.current_path,
            TransportPathKind::Relay | TransportPathKind::Connecting
        );

        if frame.is_keyframe() {
            let rtt_budget = self
                .current_rtt
                .saturating_mul(6)
                .saturating_add(Duration::from_millis(600));
            let mut budget = base_kf.max(rtt_budget).max(size_kf_budget);
            if is_relay_like {
                budget = budget.max(RELAY_MIN_KEYFRAME_BUDGET);
            }
            if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
                budget = budget.max(FIRST_FRAME_SLOW_LINK_MIN_BUDGET);
            }
            budget.min(MAX_KEYFRAME_BUDGET)
        } else if is_relay_like {
            // Relay / Connecting delta frames strictly use the 160ms coupled deadline, never
            // inflating to 1~2.5 seconds with high RTT.
            relay_delta_deadline()
        } else {
            let rtt_budget = self
                .current_rtt
                .saturating_mul(3)
                .saturating_add(Duration::from_millis(200));
            base_delta.max(rtt_budget).min(MAX_DELTA_BUDGET)
        }
    }

    /// Estimates the serialization + Wi-Fi AWDL retransmission grace budget from the large
    /// keyframe's byte size and a conservative link throughput floor,
    /// so 4K / Retina high-detail IDRs (hundreds of KiB to several MiB) are not cut in half by a
    /// fixed short budget during the first wireless off-channel period;
    /// the effective bitrate floor matches `MIN_ENCODER_BITRATE_KBPS`, so splitting a low bitrate
    /// across displays does not overestimate throughput and underestimate serialization time.
    fn large_keyframe_size_budget(&self, frame: &QueuedVideoFrame) -> Duration {
        let frame_bytes = (frame.header.payload_len as usize).max(frame.payload.len());
        if frame_bytes < LARGE_KEYFRAME_THRESHOLD_BYTES {
            return Duration::ZERO;
        }
        let (conservative_kbps, margin) = match self.current_path {
            TransportPathKind::DirectLan => (LAN_CONSERVATIVE_IDR_KBPS, LAN_AWDL_KEYFRAME_MARGIN),
            TransportPathKind::DirectWan => (
                WAN_CONSERVATIVE_IDR_KBPS,
                self.current_rtt
                    .saturating_mul(4)
                    .saturating_add(Duration::from_millis(300)),
            ),
            TransportPathKind::Relay | TransportPathKind::Connecting => (
                RELAY_CONSERVATIVE_IDR_KBPS,
                self.current_rtt
                    .saturating_mul(6)
                    .saturating_add(Duration::from_millis(600)),
            ),
        };
        let effective_kbps = self
            .target_bitrate_kbps
            .map_or(conservative_kbps, |kbps| {
                u64::from(kbps).min(conservative_kbps)
            })
            .max(u64::from(nndesk_domain::stream::MIN_ENCODER_BITRATE_KBPS));
        let serialization_ms = ((frame_bytes as u64).saturating_mul(8)) / effective_kbps;
        Duration::from_millis(serialization_ms).saturating_add(margin)
    }

    /// Returns whether the current link is relayed, still connecting, or has a high cross-network
    /// RTT (`>= 40ms`).
    fn is_slow_or_relay_link(&self) -> bool {
        matches!(
            self.current_path,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) || self.current_rtt >= SLOW_LINK_RTT_THRESHOLD
    }
}
