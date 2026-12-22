//! Wireless-jitter-resistant tracker maintaining the `1s` short sliding window minimum RTT and
//! `20s` baseline minimum RTT with two monotonic queues.
//!
//! Design and trade-offs:
//! - macOS Wi-Fi AWDL goes off channel for about `90ms` every `524ms`, which only raises the
//!   instantaneous RTT of some samples, not the minimum RTT within a `1s` window;
//! - standing queue growth (Bufferbloat) caused by real link overload raises all samples once it
//!   lasts beyond the `1s` window, so `window_min_rtt - baseline_min_rtt`
//!   exposes the real standing queueing delay precisely;
//! - two monotonically increasing double-ended queues (monotonic deques) make each insertion and
//!   expiry eviction amortized $O(1)$.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Short sliding minimum RTT window (1 second) resistant to Wi-Fi AWDL (~90ms off channel every
/// 524ms).
pub const SHORT_MIN_RTT_WINDOW: Duration = Duration::from_millis(1_000);

/// Sliding window for the link's physical propagation baseline minimum RTT (20 seconds): evicts
/// stale very low values to adapt to slow route drift.
pub const BASELINE_MIN_RTT_WINDOW: Duration = Duration::from_secs(20);

/// Dual-window minimum RTT sliding filter (shared by `ConnectionStatsTracker` high-frequency
/// sampling and `AbrController`'s own sampling).
#[derive(Clone, Debug, Default)]
pub struct SlidingMinRttTracker {
    short_window: VecDeque<(Instant, f32)>,
    baseline_window: VecDeque<(Instant, f32)>,
}

impl SlidingMinRttTracker {
    /// Creates a dual-window minimum RTT tracker with small preallocated deques.
    pub fn new() -> Self {
        Self {
            short_window: VecDeque::with_capacity(16),
            baseline_window: VecDeque::with_capacity(64),
        }
    }

    /// Clears both sliding windows immediately on a QUIC `path_id` or `TransportPathKind` switch,
    /// removing the 34.5-second false congestion lock-in caused by a leftover wired sub-millisecond
    /// baseline under the same `DirectLan` (wired to Wi-Fi).
    pub fn reset(&mut self) {
        self.short_window.clear();
        self.baseline_window.clear();
    }

    /// Feeds one sample time and microsecond-precision float millisecond RTT, returning the updated
    /// `(window_min_rtt_ms, baseline_min_rtt_ms)`.
    pub fn observe(&mut self, now: Instant, rtt_ms: f32) -> (Option<f32>, Option<f32>) {
        Self::prune_expired(&mut self.short_window, now, SHORT_MIN_RTT_WINDOW);
        Self::prune_expired(&mut self.baseline_window, now, BASELINE_MIN_RTT_WINDOW);
        if rtt_ms > 0.0 && rtt_ms.is_finite() {
            Self::push_monotonic(&mut self.short_window, now, rtt_ms);
            Self::push_monotonic(&mut self.baseline_window, now, rtt_ms);
        }
        (self.window_min_rtt_ms(), self.baseline_min_rtt_ms())
    }

    /// Returns the minimum RTT observed within the latest `1s` short sliding window (milliseconds).
    pub fn window_min_rtt_ms(&self) -> Option<f32> {
        self.short_window.front().map(|&(_, rtt)| rtt)
    }

    /// Returns the minimum physical baseline RTT observed within the latest `20s` baseline sliding
    /// window (milliseconds).
    pub fn baseline_min_rtt_ms(&self) -> Option<f32> {
        self.baseline_window.front().map(|&(_, rtt)| rtt)
    }

    /// Returns the standing queueing delay with periodic wireless off-channel spikes filtered out:
    /// `max(0, window_min_rtt_ms - baseline_min_rtt_ms)`.
    pub fn standing_queue_delay_ms(&self) -> f32 {
        match (self.window_min_rtt_ms(), self.baseline_min_rtt_ms()) {
            (Some(win_min), Some(base_min)) => (win_min - base_min).max(0.0),
            _ => 0.0,
        }
    }

    /// Removes expired RTT samples beyond the sliding time window `window` from the front of the
    /// monotonic queue, so stale minimums cannot lock the minimum forever.
    fn prune_expired(queue: &mut VecDeque<(Instant, f32)>, now: Instant, window: Duration) {
        while let Some(&(ts, _)) = queue.front() {
            if now.saturating_duration_since(ts) > window {
                let _ = queue.pop_front();
            } else {
                break;
            }
        }
    }

    /// Pushes a new RTT sample to the back in monotonically increasing order: evicts every
    /// dominated worse sample with an earlier timestamp and RTT not below the current one, keeping
    /// the front always the window minimum.
    fn push_monotonic(queue: &mut VecDeque<(Instant, f32)>, now: Instant, rtt_ms: f32) {
        while let Some(&(_, back_rtt)) = queue.back() {
            if back_rtt >= rtt_ms {
                let _ = queue.pop_back();
            } else {
                break;
            }
        }
        queue.push_back((now, rtt_ms));
    }
}
