//! Sender selection stage recovery coordinator: owns the IDR demand state, delayed keyframes, first
//! frame drain protection suppression and dequeue recovery verdict,
//! so the production video send loop and the deterministic shaping link regression tests share the
//! same state transitions and tests cannot bypass the real coordination logic.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    video_idr_demand::{IdrNeededCallback, SenderIdrDemandState, sync_and_fire_idr_if_needed},
    video_queue::{QueuedVideoFrame, VideoFrameBacklog},
};

/// Deterministic selection result after the coordinator handles a just-dequeued frame.
#[derive(Debug)]
pub enum SenderFrameSelection {
    /// The first complete IDR is still draining: the current keyframe has been stored in the delay
    /// slot to be merged/sent later.
    Deferred,
    /// The current frame was skipped because the reference chain is waiting for an IDR (including
    /// old/non-repairing keyframes that cannot fix the break), and the recovery callback has been
    /// polled per the throttle state.
    SkippedDelta,
    /// The frame can enter the budget wait and stream write stage, carrying whether it really
    /// repaired the reference chain.
    Ready {
        frame: QueuedVideoFrame,
        is_keepalive: bool,
        keyframe_repairs_chain: bool,
    },
}

/// Result of re-resolving the delayed keyframe before each send round.
#[derive(Debug)]
pub enum SenderDeferredOutcome {
    /// There is currently no delayed keyframe.
    Idle,
    /// The first complete IDR is still draining; the delayed keyframe stays and waits to be
    /// evaluated again.
    StillDraining,
    /// A newer IDR has appeared in the queue; the old delayed keyframe is accounted as a normal
    /// replacement and dropped.
    Superseded,
    /// The reference chain broke again while waiting; the delayed keyframe can no longer repair the
    /// current break, so it must be dropped and the IDR request kept.
    Stale,
    /// Protection has ended; the delayed keyframe has its enqueue time refreshed and enters send
    /// selection.
    Ready {
        frame: QueuedVideoFrame,
        is_keepalive: bool,
    },
}

/// Sender selection stage recovery coordinator: centrally manages `SenderIdrDemandState` and
/// delayed keyframes,
/// removing the suppression switches, callback syncing and dequeue recovery special cases scattered
/// through the send loop, so each round keeps only one pending recovery demand.
#[derive(Debug, Default)]
pub struct SenderRecoveryCoordinator {
    idr_state: SenderIdrDemandState,
    deferred_keyframe: Option<(QueuedVideoFrame, bool)>,
}

impl SenderRecoveryCoordinator {
    /// Creates a coordinator in the initial healthy state, with no recovery callback suppression
    /// and no delayed keyframe.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a read-only reference to the internal IDR demand state machine, for the send loop
    /// and regression tests to check the skip/throttle state.
    pub fn idr_state(&self) -> &SenderIdrDemandState {
        &self.idr_state
    }

    /// Returns whether recovery callbacks are currently suppressed by the first frame IDR drain
    /// protection.
    pub fn is_recovery_suppressed(&self) -> bool {
        self.idr_state.is_recovery_suppressed()
    }

    /// Returns whether there is a keyframe waiting to be evaluated once the first frame finishes
    /// draining.
    pub fn has_deferred_keyframe(&self) -> bool {
        self.deferred_keyframe.is_some()
    }

    /// Syncs the shared skip flag atomic uniformly, firing the external IDR request callback when
    /// needed.
    fn sync_and_fire(
        &self,
        shared_skip_flag: &AtomicBool,
        should_fire: bool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        sync_and_fire_idr_if_needed(
            &self.idr_state,
            shared_skip_flag,
            should_fire,
            on_idr_needed,
        );
        should_fire
    }

    /// Unified gate at the start of each send loop round: sets callback suppression by the queue's
    /// first frame drain state and delayed keyframes,
    /// polls due throttle trailing edge/nag callbacks and syncs the shared skip flag; returns
    /// whether a callback fired this time.
    pub fn begin_cycle(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        let first_idr_draining = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_first_idr_stream_draining();
        self.idr_state
            .set_recovery_suppressed(first_idr_draining || self.deferred_keyframe.is_some());
        let fire = self.idr_state.poll_scheduled_callback(now);
        self.sync_and_fire(shared_skip_flag, fire, on_idr_needed)
    }

    /// Lifts the protective suppression once the first frame drain is confirmed/the delayed
    /// keyframe is cleared, and immediately re-evaluates accumulated recovery demands;
    /// at the instant protection ends only one merged callback fires, never producing a 0ms spin.
    pub fn release_protection_if_ready(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        let first_idr_draining = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_first_idr_stream_draining();
        if first_idr_draining || !self.idr_state.is_recovery_suppressed() {
            return false;
        }
        self.idr_state.set_recovery_suppressed(false);
        let fire = self.idr_state.poll_scheduled_callback(now);
        self.sync_and_fire(shared_skip_flag, fire, on_idr_needed)
    }

    /// Polls the throttle trailing edge and the continuous wait nag callback, and syncs the shared
    /// skip flag.
    pub fn poll_scheduled_callback(
        &mut self,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        let fire = self.idr_state.poll_scheduled_callback(now);
        self.sync_and_fire(shared_skip_flag, fire, on_idr_needed)
    }

    /// Returns the positive wait until the next recovery callback or nag wakeup while the queue is
    /// idle (`None` during protective suppression).
    pub fn next_wakeup_delay(&self, now: Instant) -> Option<Duration> {
        self.idr_state.next_wakeup_delay(now)
    }

    /// Records one GoP/reference chain break event and drives the unified callback suppression and
    /// throttle state machine; returns whether a callback fired this time.
    pub fn note_gop_broken(
        &mut self,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        let fire = self.idr_state.on_gop_broken(now);
        self.sync_and_fire(shared_skip_flag, fire, on_idr_needed)
    }

    /// Consumes a break verdict produced by queue maintenance or atomic dequeue and drives the
    /// recovery callback state machine; returns whether a callback fired this time.
    pub fn recover_from_queue_break(
        &mut self,
        chain_broken: bool,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        if chain_broken {
            self.note_gop_broken(now, shared_skip_flag, on_idr_needed)
        } else {
            false
        }
    }

    /// Keeps the recovery request when refusing old/non-repairing keyframes under a continuing
    /// break:
    /// if already in the skip state it polls the throttle trailing edge, otherwise it records one
    /// break and fires the callback per the existing throttle rules, never silently losing the IDR
    /// demand.
    pub fn maintain_idr_request_for_stale_keyframe(
        &mut self,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) {
        if self.idr_state.is_skipping_deltas() {
            let _ = self.poll_scheduled_callback(now, shared_skip_flag, on_idr_needed);
        } else {
            let _ = self.note_gop_broken(now, shared_skip_flag, on_idr_needed);
        }
        shared_skip_flag.store(true, Ordering::Release);
    }

    /// Fully clears the old epoch's delayed keyframe and recovery state on a path generation
    /// switch:
    /// a first frame delayed keyframe cached on the old link must never pollute the new link's
    /// first frame, so it is dropped and a new IDR demand set immediately;
    /// the old throttle window and drain suppression are cleared too, so the next loop fires one
    /// clean IDR request immediately and the skip flag stays consistent.
    pub fn on_route_epoch_reset(&mut self, now: Instant, shared_skip_flag: &AtomicBool) {
        self.deferred_keyframe = None;
        self.idr_state.reset_for_route_epoch(now);
        shared_skip_flag.store(true, Ordering::Release);
    }

    /// On a budget pause, the delayed keyframe is cleared and replaced with a brand-new healthy IDR
    /// state machine: old throttle timers, break skipping and nag callbacks all become invalid,
    /// so even if the gate runs a round by mistake during the pause no IDR callback is produced;
    /// the shared skip flag is cleared too, so the encoder is not kept locked by the old break.
    pub(crate) fn on_budget_paused(&mut self, shared_skip_flag: &AtomicBool) {
        self.deferred_keyframe = None;
        self.idr_state = SenderIdrDemandState::new();
        shared_skip_flag.store(false, Ordering::Release);
    }

    /// On a budget resume, the break/skip delta state is entered again: reusing the clean IDR reset
    /// semantics of the route generation,
    /// the next `begin_cycle` fires only one immediate recovery request, with later ones still
    /// bound by the existing 150ms throttle and 500ms nag state machine.
    pub(crate) fn on_budget_resumed(&mut self, now: Instant, shared_skip_flag: &AtomicBool) {
        self.idr_state.reset_for_route_epoch(now);
        shared_skip_flag.store(true, Ordering::Release);
    }

    /// Updates the demand state when a keyframe's dequeue is confirmed: only a new IDR that really
    /// repairs the reference chain lifts the skip and pending demand,
    /// while old retained/delayed IDRs must keep the existing break recovery state.
    pub fn on_keyframe_dequeued(&mut self, repairs_chain: bool, shared_skip_flag: &AtomicBool) {
        if repairs_chain {
            self.idr_state.on_keyframe_dequeued();
            shared_skip_flag.store(false, Ordering::Release);
        } else {
            shared_skip_flag.store(self.idr_state.is_skipping_deltas(), Ordering::Release);
        }
    }

    /// Updates the demand state once a keyframe is fully written to the stream: only a new IDR that
    /// really repairs the reference chain clears the break wait timer.
    pub fn on_keyframe_sent(&mut self, repairs_chain: bool, shared_skip_flag: &AtomicBool) {
        if repairs_chain {
            self.idr_state.on_keyframe_sent();
            shared_skip_flag.store(false, Ordering::Release);
        } else {
            shared_skip_flag.store(self.idr_state.is_skipping_deltas(), Ordering::Release);
        }
    }

    /// Handles a just-dequeued video frame: as long as the queue is still in a continuing break and
    /// the current keyframe is not new enough (`!repairs_chain`),
    /// sending is refused directly and the IDR request kept, regardless of whether the one-shot
    /// `drop_broke_reference_chain` notification was consumed;
    /// only a keyframe that really repairs the reference chain may enter the first frame drain
    /// delay or the ordinary write path.
    pub fn handle_dequeued_frame(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        frame: QueuedVideoFrame,
        is_keepalive: bool,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> SenderFrameSelection {
        if frame.is_keyframe() {
            let (first_idr_draining, repairs_chain) = {
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let first_idr_draining = guard.is_first_idr_stream_draining();
                let repairs_chain = guard.acknowledge_reference_chain_keyframe(&frame);
                (first_idr_draining, repairs_chain)
            };
            if !repairs_chain {
                self.maintain_idr_request_for_stale_keyframe(now, shared_skip_flag, on_idr_needed);
                return SenderFrameSelection::SkippedDelta;
            }
            if first_idr_draining {
                self.deferred_keyframe = Some((frame, is_keepalive));
                return SenderFrameSelection::Deferred;
            }
            self.on_keyframe_dequeued(repairs_chain, shared_skip_flag);
            return SenderFrameSelection::Ready {
                frame,
                is_keepalive,
                keyframe_repairs_chain: repairs_chain,
            };
        }
        if self.idr_state.is_skipping_deltas() {
            let _ = self.poll_scheduled_callback(now, shared_skip_flag, on_idr_needed);
            return SenderFrameSelection::SkippedDelta;
        }
        SenderFrameSelection::Ready {
            frame,
            is_keepalive,
            keyframe_repairs_chain: false,
        }
    }

    /// Records the production state transition after a frame is fully written to the stream:
    /// keyframes trigger first frame drain protection and demand state updates,
    /// then send metrics are accumulated under the queue lock, so the send loop and tests reuse the
    /// same success path.
    pub fn record_frame_write_success(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        is_keyframe: bool,
        is_keepalive: bool,
        keyframe_repairs_chain: bool,
        shared_skip_flag: &AtomicBool,
    ) {
        if is_keyframe {
            self.on_keyframe_sent(keyframe_repairs_chain, shared_skip_flag);
        }
        let mut guard = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if is_keyframe {
            guard.begin_first_idr_stream_drain();
        }
        guard.record_sent_with_kind(is_keepalive);
    }

    /// Re-resolves the delayed keyframe before each send round: while the first frame drain is not
    /// finished it is kept for the next round;
    /// if the queue already has a newer IDR it is cleaned up as a normal replacement, otherwise its
    /// enqueue time is refreshed and it is returned as sendable.
    pub fn resolve_deferred_keyframe(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        now: Instant,
    ) -> SenderDeferredOutcome {
        let Some((frame, is_keepalive)) = self.deferred_keyframe.take() else {
            return SenderDeferredOutcome::Idle;
        };
        let mut guard = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_first_idr_stream_draining() {
            drop(guard);
            self.deferred_keyframe = Some((frame, is_keepalive));
            return SenderDeferredOutcome::StillDraining;
        }
        if guard.has_pending_keyframe() {
            guard.record_superseded_by_keyframe();
            return SenderDeferredOutcome::Superseded;
        }
        // The reference chain must be reconfirmed before publishing: if a new frame was lost while
        // waiting, the old deferred IDR may no longer be new enough.
        let repairs_chain = guard.acknowledge_reference_chain_keyframe(&frame);
        drop(guard);
        if !repairs_chain {
            return SenderDeferredOutcome::Stale;
        }
        let mut frame = frame;
        // A delay caused only by waiting for the first frame to drain should not count the waiting
        // time toward the relaxed keyframe budget and cause a wrong drop.
        frame.enqueued_at = now;
        SenderDeferredOutcome::Ready {
            frame,
            is_keepalive,
        }
    }
}
