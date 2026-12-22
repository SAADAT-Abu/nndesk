//! Shared coordinator aggregating the encode backpressure state of multiple concurrent subscribed
//! sessions (or send slots) per `display_id` for Plane 2.
//!
//! Aggregation invariant: for any `display_id`, `token_for_display(display_id).is_backpressured()`
//! is `true` if and only if at least one active subscription slot exists and the pending lag of
//! **every active slot** is strictly greater than
//! `threshold` (default `25ms`),
//! so a single slow Relay cannot stall a same-host LAN 144fps session.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex, RwLock as StdRwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_application::ports::transport::{
    DEFAULT_VIDEO_BACKPRESSURE_LAG_THRESHOLD, VideoSendBackpressureToken,
};

#[derive(Default)]
struct DisplayBackpressureEntry {
    token: VideoSendBackpressureToken,
    active_slots: HashMap<u64, Duration>,
}

/// Encode backpressure hub aggregating the lag watermarks of multiple active send slots per
/// `display_id`.
pub struct VideoDisplayBackpressureHub {
    threshold: Duration,
    next_slot_id: AtomicU64,
    displays: StdMutex<HashMap<u16, DisplayBackpressureEntry>>,
}

impl Default for VideoDisplayBackpressureHub {
    /// Creates an empty backpressure aggregation hub with the default `25ms` lag threshold.
    fn default() -> Self {
        Self {
            threshold: DEFAULT_VIDEO_BACKPRESSURE_LAG_THRESHOLD,
            next_slot_id: AtomicU64::new(1),
            displays: StdMutex::new(HashMap::new()),
        }
    }
}

impl VideoDisplayBackpressureHub {
    /// Creates a shared multi-subscriber backpressure aggregation hub with the default `25ms`
    /// threshold.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Creates a backpressure aggregation hub with a custom lag threshold (injected by boundary and
    /// sensitivity tests).
    pub fn with_threshold(threshold: Duration) -> Arc<Self> {
        Arc::new(Self {
            threshold,
            next_slot_id: AtomicU64::new(1),
            displays: StdMutex::new(HashMap::new()),
        })
    }

    /// Gets the cross-layer lock-free backpressure sampling token of a given display `display_id`
    /// (can be handed to the capture/encode pipeline for high-frequency cross-thread sampling).
    pub fn token_for_display(&self, display_id: u16) -> VideoSendBackpressureToken {
        let mut map = self
            .displays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.entry(display_id).or_default().token.clone()
    }

    /// Returns the number of active send subscription slots currently registered for a display.
    pub fn active_subscriber_count(&self, display_id: u16) -> usize {
        self.displays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&display_id)
            .map_or(0, |entry| entry.active_slots.len())
    }

    /// Registers an active subscription send slot for a display (initial lag `0ms`), returning a
    /// slot handle that unregisters automatically on `Drop`.
    pub fn register_subscriber(self: &Arc<Self>, display_id: u16) -> DisplaySlotBackpressureHandle {
        let slot_id = self.next_slot_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = self
                .displays
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = map.entry(display_id).or_default();
            entry.active_slots.insert(slot_id, Duration::ZERO);
            Self::recompute_entry(entry, self.threshold);
        }
        DisplaySlotBackpressureHandle {
            hub: StdRwLock::new(Arc::clone(self)),
            display_id,
            slot_id: AtomicU64::new(slot_id),
            last_lag_us: AtomicU64::new(0),
        }
    }

    /// Updates the live pending lag of an active send slot of a display, and immediately recomputes
    /// that display's multi-subscriber aggregated backpressure state.
    pub(crate) fn update_slot_lag(&self, display_id: u16, slot_id: u64, lag: Duration) {
        let mut map = self
            .displays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = map.get_mut(&display_id) else {
            return;
        };
        if let Some(slot_lag) = entry.active_slots.get_mut(&slot_id) {
            *slot_lag = lag;
            Self::recompute_entry(entry, self.threshold);
        }
    }

    /// Unregisters the subscription slot when it retires, unsubscribes or the session closes,
    /// recomputing the backpressure token immediately from the remaining active subscribers.
    pub(crate) fn unregister_slot(&self, display_id: u16, slot_id: u64) {
        let mut map = self
            .displays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = map.get_mut(&display_id) else {
            return;
        };
        entry.active_slots.remove(&slot_id);
        Self::recompute_entry(entry, self.threshold);
    }

    /// Recomputes the aggregated token by the rule "set only when every active subscription slot
    /// exceeds the threshold": compares the minimum lag across active slots to the threshold, and
    /// clears it when there are no slots.
    fn recompute_entry(entry: &DisplayBackpressureEntry, threshold: Duration) {
        if entry.active_slots.is_empty() {
            entry.token.clear();
            return;
        }
        let min_lag = entry
            .active_slots
            .values()
            .copied()
            .min()
            .unwrap_or(Duration::ZERO);
        entry.token.update_lag(min_lag, threshold);
    }
}

/// Backpressure reporting handle of a single active display send slot (unregisters from the
/// aggregation hub automatically on `Drop` and immediately recomputes the other subscribers'
/// state).
pub struct DisplaySlotBackpressureHandle {
    hub: StdRwLock<Arc<VideoDisplayBackpressureHub>>,
    display_id: u16,
    slot_id: AtomicU64,
    last_lag_us: AtomicU64,
}

impl DisplaySlotBackpressureHandle {
    /// Reports this send slot's latest pending lag, driving an immediate recomputation of the
    /// multi-subscriber aggregated token of its `display_id`.
    pub fn report_lag(&self, lag: Duration) {
        let lag_us = u64::try_from(lag.as_micros()).unwrap_or(u64::MAX);
        self.last_lag_us.store(lag_us, Ordering::Release);
        let hub = self
            .hub
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let slot_id = self.slot_id.load(Ordering::Acquire);
        hub.update_slot_lag(self.display_id, slot_id, lag);
    }

    /// Moves this slot dynamically to a new shared `VideoDisplayBackpressureHub` (keeping the
    /// current lag watermark and unregistering from the old hub automatically).
    pub(crate) fn rebind_hub(&self, new_hub: Arc<VideoDisplayBackpressureHub>) {
        let mut guard = self
            .hub
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if Arc::ptr_eq(&*guard, &new_hub) {
            return;
        }
        let old_id = self.slot_id.load(Ordering::Acquire);
        guard.unregister_slot(self.display_id, old_id);
        let new_id = new_hub.next_slot_id.fetch_add(1, Ordering::Relaxed);
        let lag = Duration::from_micros(self.last_lag_us.load(Ordering::Acquire));
        {
            let mut map = new_hub
                .displays
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = map.entry(self.display_id).or_default();
            entry.active_slots.insert(new_id, lag);
            VideoDisplayBackpressureHub::recompute_entry(entry, new_hub.threshold);
        }
        self.slot_id.store(new_id, Ordering::Release);
        *guard = new_hub;
    }
}

impl Drop for DisplaySlotBackpressureHandle {
    /// Unregisters automatically when the slot retires or the session disconnects, so a leftover
    /// dead slot cannot lock the aggregated backpressure forever.
    fn drop(&mut self) {
        let hub = self
            .hub
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let slot_id = self.slot_id.load(Ordering::Acquire);
        hub.unregister_slot(self.display_id, slot_id);
    }
}
