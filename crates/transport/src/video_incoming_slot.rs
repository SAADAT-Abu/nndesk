//! Internal buffer container of the Plane 2 receiver slotted per display, and the helper structure
//! for deciding `draining_gop` old stream eviction.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    time::Instant,
};

use nndesk_application::ports::transport::IncomingVideoFrame;
use nndesk_protocol::FrameFlags;

use crate::{
    video_idr_demand::IDR_STALL_REMINDER_INTERVAL, video_incoming_queue::MAX_TRACKED_DISPLAYS,
};

/// A single video packet buffered in the inbound reorder window, with its arrival time.
pub(crate) struct BufferedIncomingFrame {
    pub(crate) frame: IncomingVideoFrame,
    pub(crate) arrived_at: Instant,
}

/// Separate receive state slot of a single display: maintains its delivery watermark, latest
/// keyframe stream sequence and `StreamReset` nag timer.
#[derive(Default)]
pub(crate) struct DisplayRecvSlot {
    pub(crate) last_delivered_seq: Option<u64>,
    pub(crate) latest_keyframe_seq: Option<u64>,
    pub(crate) latest_keyframe_stream_id: Option<u64>,
    pub(crate) awaiting_idr_after_reset: bool,
    pub(crate) next_reset_reminder_at: Option<Instant>,
    pub(crate) last_frame_at: Option<Instant>,
}

impl DisplayRecvSlot {
    /// Returns whether a given optional QUIC stream sequence or reference frame number has been
    /// superseded by this display's newer GoP keyframe.
    pub(crate) fn is_superseded(&self, stream_id: Option<u64>, ref_seq: Option<u64>) -> bool {
        if let (Some(sid), Some(kf_sid)) = (stream_id, self.latest_keyframe_stream_id) {
            return sid < kf_sid;
        }
        stream_id.is_none()
            && matches!((ref_seq, self.latest_keyframe_seq), (Some(s), Some(kf)) if s < kf)
    }
}

/// Aggregates contiguous ranges per display; sequence numbers are only compared within the same
/// display.
pub(crate) type FrameKey = (u16, u64);

/// Full internal state of `IncomingVideoQueue` protected by the mutex.
#[derive(Default)]
pub(crate) struct IncomingVideoState {
    pub(crate) frames: BTreeMap<FrameKey, BufferedIncomingFrame>,
    pub(crate) next_display: u16,
    pub(crate) slots: HashMap<u16, DisplayRecvSlot>,
    pub(crate) unattributed_awaiting_idr: bool,
    pub(crate) unattributed_next_reminder_at: Option<Instant>,
    pub(crate) pending_resets: VecDeque<Option<u16>>,
    pub(crate) closed: bool,
}

impl IncomingVideoState {
    /// Returns whether a display currently has a buffered keyframe that can resume decoding
    /// immediately.
    pub(crate) fn has_keyframe(&self, display_id: u16) -> bool {
        self.frames
            .iter()
            .any(|((d, _), e)| *d == display_id && is_incoming_keyframe(&e.frame))
    }

    /// Counts the frames a display currently occupies in the buffer (the total never exceeds
    /// `16 x 6`, so the linear scan cost is negligible).
    pub(crate) fn buffered_count(&self, display_id: u16) -> usize {
        self.frames.keys().filter(|(d, _)| *d == display_id).count()
    }

    /// Appends a pending `StreamReset` signal with dedup, so each display has at most one pending
    /// and the queue is naturally bounded.
    pub(crate) fn push_pending_reset(&mut self, display_id: Option<u16>) {
        if !self.pending_resets.contains(&display_id) {
            self.pending_resets.push_back(display_id);
        }
    }

    /// Removes all of a display's buffered frames, pending signals and state slot (called on
    /// unsubscribe or slot eviction).
    pub(crate) fn purge_display(&mut self, display_id: u16) {
        self.frames.retain(|(d, _), _| *d != display_id);
        self.slots.remove(&display_id);
        self.pending_resets.retain(|p| *p != Some(display_id));
    }

    /// Gets (creating if needed) a display state slot: beyond the cap the other display that has
    /// gone longest without frames is evicted, keeping memory strictly bounded.
    pub(crate) fn slot_mut(&mut self, display_id: u16) -> &mut DisplayRecvSlot {
        if !self.slots.contains_key(&display_id)
            && self.slots.len() >= MAX_TRACKED_DISPLAYS
            && let Some(victim) = self
                .slots
                .iter()
                .min_by_key(|(_, s)| s.last_frame_at)
                .map(|(id, _)| *id)
        {
            self.purge_display(victim);
        }
        self.slots.entry(display_id).or_default()
    }

    /// Marks a display as waiting for a brand-new IDR, attaching a `StreamReset` and a `500ms` nag
    /// timer.
    pub(crate) fn mark_awaiting(&mut self, display_id: u16, now: Instant) {
        let slot = self.slot_mut(display_id);
        slot.awaiting_idr_after_reset = true;
        slot.next_reset_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
        self.push_pending_reset(Some(display_id));
    }
}

/// Returns whether an inbound video frame carries the protocol layer's `FrameFlags::KEY_FRAME`
/// keyframe flag.
pub(crate) fn is_incoming_keyframe(frame: &IncomingVideoFrame) -> bool {
    (frame.header.flags & FrameFlags::KEY_FRAME) != 0
}
