//! Per-window-binding coalescing queue for replaceable pointer move events.
//! Design: pointer moves only need the latest position, while key/click/release barriers can never
//! be dropped or merged; separating moves from the bounded reliable input channel
//! keeps fast drags from filling the 256 slots and cancelling the whole standalone app session by
//! mistake. @author kongweiguang

use crate::ControlMessage as Message;
use nndesk_protocol::AppWindowInputEvent;
use std::collections::BTreeMap;

type BindingKey = (u64, u16, u64, u64);

/// Keeps only the latest pointer move per current video binding; older positions can be safely
/// superseded by later absolute coordinates.
#[derive(Default, Debug)]
pub struct PointerCoalescer {
    pending: BTreeMap<BindingKey, Message>,
}

impl PointerCoalescer {
    /// If the message is a coalescible pointer move it replaces by binding and returns `None`;
    /// other input is returned as-is for the ordered reliable channel.
    pub fn push(&mut self, message: Message) -> Option<Message> {
        let key = match &message {
            Message::AppWindowInput {
                window_id,
                stream_slot,
                generation,
                event: AppWindowInputEvent::Pointer { .. },
            } => (*window_id, *stream_slot, *generation, 0),
            Message::AppWindowInputEpoch {
                window_id,
                stream_slot,
                generation,
                input_epoch,
                event: AppWindowInputEvent::Pointer { .. },
            } => (*window_id, *stream_slot, *generation, *input_epoch),
            _ => return Some(message),
        };
        self.pending.insert(key, message);
        None
    }

    /// Drains all pending moves in stable binding key order, keeping tests repeatable.
    pub fn take(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.pending).into_values().collect()
    }

    /// Removes only the pending moves of the given binding; sibling windows' queued pointers are
    /// untouched.
    pub fn remove_binding(&mut self, window_id: u64, stream_slot: u16, generation: u64) -> usize {
        let before = self.pending.len();
        self.pending
            .retain(|key, _| (key.0, key.1, key.2) != (window_id, stream_slot, generation));
        before - self.pending.len()
    }

    /// Number of pending coalesced moves, for diagnostics and regression assertions that nothing
    /// piles up without bound.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Whether there are no pending moves.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Returns whether an input message belongs exactly to the given video binding, so binding-level
/// queue invalidation keeps sibling window events.
pub fn input_matches_binding(
    message: &Message,
    window_id: u64,
    stream_slot: u16,
    generation: u64,
) -> bool {
    match message {
        Message::AppWindowInput {
            window_id: id,
            stream_slot: slot,
            generation: generation_id,
            ..
        }
        | Message::AppWindowInputEpoch {
            window_id: id,
            stream_slot: slot,
            generation: generation_id,
            ..
        } => *id == window_id && *slot == stream_slot && *generation_id == generation,
        _ => false,
    }
}

/// Returns whether a single message is input that a later move can supersede, so callers can skip
/// ordinary queue backpressure.
pub fn is_coalescible_pointer(message: &Message) -> bool {
    matches!(
        message,
        Message::AppWindowInput {
            event: AppWindowInputEvent::Pointer { .. },
            ..
        } | Message::AppWindowInputEpoch {
            event: AppWindowInputEvent::Pointer { .. },
            ..
        }
    )
}
