//! Plane 2 receiver-side bounded order-preserving video frame queue with separate slots per
//! `display_id`, and the `StreamReset` 500ms periodic nag self-healing state machine.
//!
//! Each `display_id` has its own delivery watermark, buffer quota, waiting-for-IDR flag, latest
//! keyframe stream sequence and nag timer,
//! fully isolating multi-display eviction and nag state, and strictly dropping expired old frames
//! from a `draining_gop` that arrive after the new generation's IDR.
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use nndesk_application::ports::transport::IncomingVideoFrame;
use tokio::sync::Notify;
use tracing::trace;

use crate::{
    video_idr_demand::IDR_STALL_REMINDER_INTERVAL,
    video_incoming_slot::{BufferedIncomingFrame, IncomingVideoState, is_incoming_keyframe},
};

/// Maximum inbound frames a single display may buffer (matching the old single-display window).
pub const MAX_BUFFERED_FRAMES_PER_DISPLAY: usize = 6;
/// Maximum display slots a single connection tracks at once, so abnormal `display_id`s cannot grow
/// without bound.
pub const MAX_TRACKED_DISPLAYS: usize = 16;
/// When a display keeps producing no frames while other displays keep producing for longer than
/// this, it is considered abandoned and periodic nagging for it stops.
const ABANDONED_DISPLAY_TIMEOUT: Duration = Duration::from_secs(8);
/// Maximum reorder grace for slightly out-of-order arrivals across streams (8ms).
const INCOMING_REORDER_GRACE: Duration = Duration::from_millis(8);

/// Strongly typed receive event the viewer consumes from the Plane 2 video queue, explicitly
/// exposing the `StreamReset` break signal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VideoRecvEvent {
    /// A complete video packet that passed the reorder check.
    Frame(IncomingVideoFrame),
    /// An inbound GoP video stream was `reset()` by the peer, truncated halfway, or nagged after
    /// waiting too long for an IDR (carrying the affected display).
    StreamReset { display_id: Option<u16> },
}

/// Receiver-side bounded order-preserving video frame and `StreamReset` self-healing event queue
/// slotted per display.
pub struct IncomingVideoQueue {
    state: StdMutex<IncomingVideoState>,
    notify: Notify,
}

impl IncomingVideoQueue {
    /// Creates an empty slotted inbound video frame queue.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(IncomingVideoState::default()),
            notify: Notify::new(),
        })
    }

    /// Acquires the internal state mutex (tolerating poison recovery to prevent cascading crashes).
    fn lock(&self) -> std::sync::MutexGuard<'_, IncomingVideoState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Pushes a complete decode input frame (shortcut entry without a stream sequence, keeping
    /// existing unit tests compatible).
    pub fn push(&self, frame: IncomingVideoFrame) {
        self.push_from_stream(None, frame);
    }

    /// Pushes a complete video frame with an optional QUIC monotonic stream sequence: within the
    /// same display it strictly drops late frames of an old `draining_gop` stream,
    /// clears old frames on a new IDR and evicts on a full queue, never touching other displays'
    /// buffered frames, delivery watermark or waiting-for-IDR state.
    pub fn push_from_stream(&self, stream_id: Option<u64>, frame: IncomingVideoFrame) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        let now = Instant::now();
        let seq = frame.header.frame_seq;
        let display_id = frame.header.display_id;
        let keyframe = is_incoming_keyframe(&frame);

        let slot = state.slot_mut(display_id);
        if matches!((stream_id, slot.latest_keyframe_stream_id), (Some(sid), Some(kf)) if sid < kf)
        {
            trace!(frame_seq = seq, display_id, "丢弃 draining_gop 旧流迟到帧");
            return;
        }
        slot.last_frame_at = Some(now);
        let slot_last = slot.last_delivered_seq;
        let slot_kf_seq = slot.latest_keyframe_seq;
        if keyframe {
            slot.awaiting_idr_after_reset = false;
            slot.next_reset_reminder_at = None;
            slot.latest_keyframe_seq = Some(seq);
            if let Some(sid) = stream_id {
                slot.latest_keyframe_stream_id = Some(sid);
            }
            state.unattributed_awaiting_idr = false;
            state.unattributed_next_reminder_at = None;
            state
                .pending_resets
                .retain(|p| *p != Some(display_id) && p.is_some());
            if slot_last.is_some_and(|last| seq <= last) {
                state.frames.retain(|(d, _), _| *d != display_id);
                state.slot_mut(display_id).last_delivered_seq = None;
            } else {
                state
                    .frames
                    .retain(|(d, s), _| *d != display_id || *s >= seq);
            }
        } else if slot_last.is_some_and(|last| seq <= last)
            || slot_kf_seq.is_some_and(|kf_seq| seq < kf_seq)
        {
            trace!(frame_seq = seq, display_id, "丢弃本屏迟到乱序旧视频帧");
            return;
        }

        state.frames.insert(
            (display_id, seq),
            BufferedIncomingFrame {
                frame,
                arrived_at: now,
            },
        );

        let mut evicted = false;
        while state.buffered_count(display_id) > MAX_BUFFERED_FRAMES_PER_DISPLAY {
            let Some(victim) = state
                .frames
                .iter()
                .find(|((d, _), e)| *d == display_id && !is_incoming_keyframe(&e.frame))
                .map(|(k, _)| *k)
                .or_else(|| state.frames.keys().find(|(d, _)| *d == display_id).copied())
            else {
                break;
            };
            state.frames.remove(&victim);
            evicted = true;
        }
        if evicted && !state.has_keyframe(display_id) {
            state.mark_awaiting(display_id, now);
        }
        drop(state);
        self.notify.notify_waiters();
    }

    /// Records one inbound video GoP stream being `reset()` or cut off halfway (keeping the
    /// existing call signature compatible).
    pub fn record_stream_reset(&self, display_id: Option<u16>) {
        let _ = self.record_stream_reset_from_stream(None, display_id, None);
    }

    /// Records `StreamReset` with an optional QUIC stream sequence and last frame number: if the
    /// stream has already been taken over by a new IDR with a higher stream sequence, it is
    /// silently ignored and `false` returned,
    /// so a `draining_gop` cut by a new IDR does not trigger a storm of redundant `RequestIdr`s in
    /// reverse.
    pub fn record_stream_reset_from_stream(
        &self,
        stream_id: Option<u64>,
        display_id: Option<u16>,
        ref_frame_seq: Option<u64>,
    ) -> bool {
        let mut state = self.lock();
        if state.closed {
            return false;
        }
        let target = display_id.or_else(|| {
            if state.slots.len() == 1 {
                return state.slots.keys().next().copied();
            }
            let mut fresh_pending = state
                .slots
                .iter()
                .filter(|(_, s)| s.last_frame_at.is_none() && !s.awaiting_idr_after_reset)
                .map(|(id, _)| *id);
            let candidate = fresh_pending.next()?;
            fresh_pending.next().is_none().then_some(candidate)
        });
        let now = Instant::now();
        match target {
            Some(d) => {
                if state
                    .slots
                    .get(&d)
                    .is_some_and(|slot| slot.is_superseded(stream_id, ref_frame_seq))
                    || state.has_keyframe(d)
                {
                    return false;
                }
                state.mark_awaiting(d, now);
            }
            None => {
                state.unattributed_awaiting_idr = true;
                state.unattributed_next_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
                state.push_pending_reset(None);
            }
        }
        drop(state);
        self.notify.notify_waiters();
        true
    }

    /// Returns whether any display is waiting for a brand-new IDR recovery because of `StreamReset`
    /// or queue overflow.
    pub fn is_awaiting_idr_after_reset(&self) -> bool {
        let state = self.lock();
        !state.closed
            && (state.unattributed_awaiting_idr
                || state.slots.values().any(|s| s.awaiting_idr_after_reset))
    }

    /// Returns whether a given display is waiting for a brand-new IDR recovery.
    pub fn is_display_awaiting_idr(&self, display_id: u16) -> bool {
        let state = self.lock();
        !state.closed
            && state
                .slots
                .get(&display_id)
                .is_some_and(|s| s.awaiting_idr_after_reset)
    }

    /// Returns the number of frames a display currently has buffered for delivery (for precise
    /// assertions in multi-display isolation regression tests).
    pub fn buffered_frames_for(&self, display_id: u16) -> usize {
        self.lock().buffered_count(display_id)
    }

    /// Pre-registers a subscribed display slot about to receive its first frame: if that display's
    /// first frame is hit by `RESET_STREAM` before 0 bytes arrive,
    /// the receive queue can attribute it precisely to the display awaiting its first frame instead
    /// of degrading to an unowned broadcast or hurting the primary already on screen.
    pub fn register_display(&self, display_id: u16) {
        let mut state = self.lock();
        if !state.closed {
            let _ = state.slot_mut(display_id);
        }
    }

    /// Clears all of a display's buffered frames, pending signals and state slot when it is
    /// unsubscribed (idempotent), so an unsubscribed secondary display does not keep nagging for
    /// IDR.
    pub fn release_display(&self, display_id: u16) {
        let mut state = self.lock();
        state.purge_display(display_id);
        drop(state);
        self.notify.notify_waiters();
    }

    /// Exposes the internal wakeup notifier, so `run_video_receiver` can recompute the `500ms` nag
    /// countdown immediately when a new stream reset is attached.
    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    /// Non-blockingly and atomically takes the earliest pending `StreamReset` signal.
    pub fn take_stream_reset(&self) -> Option<Option<u16>> {
        self.lock().pending_resets.pop_front()
    }

    /// Computes the shortest wait until the next `500ms` no-IDR periodic nag of any display.
    pub(crate) fn next_reset_reminder_delay(&self, now: Instant) -> Option<Duration> {
        let state = self.lock();
        if state.closed {
            return None;
        }
        let unattributed_due = state
            .unattributed_awaiting_idr
            .then_some(state.unattributed_next_reminder_at)
            .flatten();
        state
            .slots
            .values()
            .filter(|s| s.awaiting_idr_after_reset)
            .filter_map(|s| s.next_reset_reminder_at)
            .chain(unattributed_due)
            .min()
            .map(|due| due.saturating_duration_since(now))
    }

    /// Advances each display's own `500ms` nag timer: an expired display re-attaches `StreamReset`
    /// and returns `true`;
    /// displays with a buffered keyframe stop waiting automatically; abandoned displays (8 seconds
    /// without frames while others keep producing) stop nagging.
    pub(crate) fn poll_reset_reminder(&self, now: Instant) -> bool {
        let mut state = self.lock();
        if state.closed {
            return false;
        }
        let newest_frame_at = state.slots.values().filter_map(|s| s.last_frame_at).max();
        let awaiting: Vec<u16> = state
            .slots
            .iter()
            .filter(|(_, s)| s.awaiting_idr_after_reset)
            .map(|(id, _)| *id)
            .collect();
        let mut fired = false;
        if state.unattributed_awaiting_idr
            && state
                .unattributed_next_reminder_at
                .is_some_and(|due| now >= due)
        {
            state.unattributed_next_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
            state.push_pending_reset(None);
            fired = true;
        }
        for display_id in awaiting {
            let has_kf = state.has_keyframe(display_id);
            let Some(slot) = state.slots.get_mut(&display_id) else {
                continue;
            };
            let abandoned = newest_frame_at
                .zip(slot.last_frame_at)
                .is_some_and(|(newest, own)| {
                    newest.saturating_duration_since(own) >= ABANDONED_DISPLAY_TIMEOUT
                });
            if has_kf || abandoned {
                slot.awaiting_idr_after_reset = false;
                slot.next_reset_reminder_at = None;
                continue;
            }
            if slot.next_reset_reminder_at.is_some_and(|due| now >= due) {
                slot.next_reset_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
                state.push_pending_reset(Some(display_id));
                fired = true;
            }
        }
        drop(state);
        if fired {
            self.notify.notify_waiters();
        }
        fired
    }

    /// Marks the inbound queue closed and wakes every registered waiter.
    pub fn close(&self) {
        self.lock().closed = true;
        self.notify.notify_waiters();
    }

    /// Waits for and pops the next strongly typed receive event (a complete video frame or a
    /// `StreamReset` signal).
    pub async fn pop_event(&self) -> Option<VideoRecvEvent> {
        self.pop_internal(true).await
    }

    /// Waits for and pops the next complete video packet in order (keeping the compatible semantics
    /// of `PeerTransport::recv_video_frame`).
    pub async fn pop(&self) -> Option<IncomingVideoFrame> {
        match self.pop_internal(false).await {
            Some(VideoRecvEvent::Frame(frame)) => Some(frame),
            Some(VideoRecvEvent::StreamReset { .. }) | None => None,
        }
    }

    /// Resets come first; only the wait times of each display's queue head are compared, and ready
    /// displays rotate starting from the one after the last delivered.
    async fn pop_internal(&self, emit_reset_events: bool) -> Option<VideoRecvEvent> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let wait_for: Option<Duration> = {
                let now = Instant::now();
                let mut state = self.lock();

                if emit_reset_events {
                    while let Some(pending) = state.pending_resets.pop_front() {
                        if pending.is_some_and(|d| state.has_keyframe(d)) {
                            continue;
                        }
                        return Some(VideoRecvEvent::StreamReset {
                            display_id: pending,
                        });
                    }
                }

                let decision = state
                    .slots
                    .iter()
                    .filter_map(|(&display_id, slot)| {
                        let (&key, entry) = state
                            .frames
                            .range((display_id, 0)..=(display_id, u64::MAX))
                            .next()?;
                        let in_order = slot
                            .last_delivered_seq
                            .is_none_or(|last| key.1 <= last.saturating_add(1));
                        let buffer_full =
                            state.buffered_count(display_id) >= MAX_BUFFERED_FRAMES_PER_DISPLAY;
                        let elapsed = now.saturating_duration_since(entry.arrived_at);
                        let ready = is_incoming_keyframe(&entry.frame)
                            || in_order
                            || buffer_full
                            || elapsed >= INCOMING_REORDER_GRACE
                            || state.closed;
                        let delay =
                            (!ready).then(|| INCOMING_REORDER_GRACE.saturating_sub(elapsed));
                        Some((key, delay))
                    })
                    .min_by_key(|((display_id, _), delay)| {
                        (*delay, display_id.wrapping_sub(state.next_display))
                    });

                match decision {
                    Some((key, None)) => {
                        if let Some(entry) = state.frames.remove(&key) {
                            let (display_id, seq) = key;
                            state.slot_mut(display_id).last_delivered_seq = Some(seq);
                            state.next_display = display_id.wrapping_add(1);
                            return Some(VideoRecvEvent::Frame(entry.frame));
                        }
                        None
                    }
                    Some((_, Some(delay))) => Some(delay),
                    None if state.closed => return None,
                    None => None,
                }
            };

            if let Some(delay) = wait_for {
                tokio::select! {
                    biased;
                    _ = notified => {}
                    _ = tokio::time::sleep(delay) => {}
                }
            } else {
                notified.await;
            }
        }
    }
}
