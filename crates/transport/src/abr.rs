//! AIMD / GCC-Lite adaptive bitrate (ABR) and congestion feedback controller resistant to Wi-Fi
//! AWDL jitter.
//!
//! Core mechanisms:
//! - **AWDL-resistant short-window minimum RTT queueing delay**: real standing queueing delay is
//!   measured as `1s window_min_rtt_ms - 20s baseline_min_rtt_ms`,
//!   immune to the periodic ~90ms off-channel pulse macOS Wi-Fi makes every `524ms`, while still
//!   catching real Bufferbloat lasting `> 1s`;
//! - **Baseline reset on QUIC `path_id` switch**: fixes false congestion lock-in from a leftover
//!   sub-millisecond baseline when staying on `DirectLan` (wired to Wi-Fi);
//! - **`IdleHold` idle freeze and wakeup warm-up**: blindly ramping the bitrate is forbidden when
//!   there are no regular motion frames or only `1~2fps` static keepalive pulse frames.
//!
//! @author kongweiguang

use std::time::Instant;

use iroh::endpoint::PathId;
use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::{StreamProfile, TransportPathKind};

pub use crate::abr_config::{AbrConfig, initial_bitrate_for_path};
use crate::{abr_config::path_tier, stats::SlidingMinRttTracker};

/// Sampled live link congestion level.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CongestionLevel {
    Healthy,
    Mild,
    Severe,
}

/// Main reason for a single ABR decision, for attribution in telemetry logs and the performance
/// panel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AbrAdjustmentReason {
    Initial,
    Throttled,
    PathChanged,
    SevereCongestion,
    MildCongestion,
    QueueBackpressure,
    AdditiveRecovery,
    /// Freezes additive probing when the desktop is still or only 1~2fps static keepalive pulse
    /// frames are sent, so the bitrate is not blindly pushed to the max while idle.
    IdleHold,
    Steady,
}

/// A single live network and queue observation sample fed to the ABR controller.
#[derive(Clone, Debug, PartialEq)]
pub struct AbrSample {
    pub stats: PeerConnectionStats,
    pub dropped_video_frames: u64,
    pub sampled_at: Instant,
}

/// High-precision microsecond float RTT, sliding minimum RTT window, QUIC `PathId` and media send
/// activity context fed to the ABR controller.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AbrLinkActivity {
    pub rtt_ms_f32: Option<f32>,
    pub window_min_rtt_ms: Option<f32>,
    pub baseline_min_rtt_ms: Option<f32>,
    /// Raw sampled RTT at the time `window_min_rtt_ms` / `baseline_min_rtt_ms` were produced (used
    /// to detect WebRTC P2P externally overriding `rtt_ms_f32`).
    pub windows_source_rtt_ms: Option<f32>,
    pub quic_path_id: Option<PathId>,
    pub window_sent_packets: Option<u64>,
    pub regular_video_frames_sent: u64,
    pub keepalive_frames_sent: u64,
    pub delta_stream_resets: u64,
}

impl AbrLinkActivity {
    /// Builds the sample context of a regular active motion window.
    pub const fn active_motion(
        rtt_ms_f32: f32,
        window_sent_packets: u64,
        regular_video_frames_sent: u64,
    ) -> Self {
        Self {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_min_rtt_ms: None,
            baseline_min_rtt_ms: None,
            windows_source_rtt_ms: None,
            quic_path_id: None,
            window_sent_packets: Some(window_sent_packets),
            regular_video_frames_sent,
            keepalive_frames_sent: 0,
            delta_stream_resets: 0,
        }
    }

    /// Builds the context of an idle window that is completely silent or contains only 1~2fps
    /// static keepalive pulse frames.
    pub const fn idle_or_keepalive(
        rtt_ms_f32: f32,
        window_sent_packets: u64,
        keepalive_frames_sent: u64,
    ) -> Self {
        Self {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_min_rtt_ms: None,
            baseline_min_rtt_ms: None,
            windows_source_rtt_ms: None,
            quic_path_id: None,
            window_sent_packets: Some(window_sent_packets),
            regular_video_frames_sent: 0,
            keepalive_frames_sent,
            delta_stream_resets: 0,
        }
    }

    /// Chains the current active QUIC path identifier (used to reset the RTT baseline immediately
    /// on a physical NIC switch with the same `TransportPathKind`).
    pub const fn with_quic_path_id(mut self, path_id: PathId) -> Self {
        self.quic_path_id = Some(path_id);
        self
    }

    /// Chains the `1s` short-window minimum RTT and `20s` baseline minimum RTT computed by the
    /// high-frequency sampler, anchoring the source RTT.
    pub const fn with_rtt_windows(
        mut self,
        window_min_rtt_ms: f32,
        baseline_min_rtt_ms: f32,
    ) -> Self {
        self.window_min_rtt_ms = Some(window_min_rtt_ms);
        self.baseline_min_rtt_ms = Some(baseline_min_rtt_ms);
        self.windows_source_rtt_ms = self.rtt_ms_f32;
        self
    }
}

/// Smoothed bitrate and frame rate recommendation output by the ABR controller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AbrDecision {
    pub recommended_bitrate_kbps: u32,
    pub recommended_fps: u16,
    pub congestion_level: CongestionLevel,
    pub should_request_idr: bool,
    pub reason: AbrAdjustmentReason,
}

pub(crate) struct CongestionSignals {
    pub(crate) standing_queue_delay_ms: f32,
    pub(crate) instant_loss_pct: f32,
    pub(crate) delta_dropped: u64,
    pub(crate) delta_stream_resets: u64,
    pub(crate) is_idle_window: bool,
}

pub(crate) struct BitrateEvalCtx<'a> {
    pub(crate) congestion: CongestionLevel,
    pub(crate) signals: &'a CongestionSignals,
    pub(crate) path_changed: bool,
    pub(crate) path_upgraded: bool,
    pub(crate) sampled_at: Instant,
    pub(crate) cap_kbps: f32,
    pub(crate) effective_rtt_u32: u32,
}

/// Adaptive bitrate controller based on short-window minimum RTT queueing delay, idle freeze
/// (`IdleHold`), wakeup warm-up and exponential oscillation backoff.
#[derive(Clone, Debug)]
pub struct AbrController {
    pub(crate) config: AbrConfig,
    pub(crate) current_bitrate_kbps: f32,
    pub(crate) current_fps: u16,
    pub(crate) last_path: TransportPathKind,
    /// Whether a real startup path is bound or a real link sample has been received; when unbound,
    /// hot reconfiguration only clamps to the safe floor, so an inferred path cannot raise the
    /// relay bitrate.
    pub(crate) has_known_path: bool,
    pub(crate) last_quic_path_id: Option<PathId>,
    pub(crate) rtt_window: SlidingMinRttTracker,
    pub(crate) baseline_rtt_ms: Option<f32>,
    pub(crate) smoothed_rtt_ms: Option<f32>,
    pub(crate) last_raw_rtt_ms: Option<f32>,
    pub(crate) smoothed_jitter_ms: f32,
    pub(crate) smoothed_loss_pct: f32,
    pub(crate) last_dropped_frames: u64,
    pub(crate) prev_congestion: CongestionLevel,
    pub(crate) mild_streak: u8,
    pub(crate) healthy_streak: u8,
    pub(crate) cooldown_ticks: u8,
    pub(crate) oscillation_streak: u8,
    pub(crate) in_idle_hold: bool,
    pub(crate) idle_hold_ticks: u8,
    pub(crate) bbr_warmup_ticks: u8,
    pub(crate) last_congestion_at: Option<Instant>,
    pub(crate) last_congestion_bitrate_kbps: Option<f32>,
    pub(crate) last_update_at: Option<Instant>,
}

impl AbrController {
    /// Creates an ABR controller with the given tuning parameters, clamping the initial bitrate and
    /// frame rate.
    ///
    /// The initial bitrate is only clamped to the emergency safe floor of the `Connecting` path
    /// (350 kbps or the configured minimum) and the global cap,
    /// without forcing it up to `min_bitrate_kbps`: the host can write a low initial bitrate of
    /// 2.5~3 Mbps at startup
    /// based on the real Relay/Connecting path, so high quality tiers are not pushed back to 8~10
    /// Mbps at startup and overflow the relay's first-frame buffer.
    pub fn new(config: AbrConfig) -> Self {
        let (safe_floor, _) =
            config.effective_path_bitrate_bounds(TransportPathKind::Connecting, 0);
        let initial_bitrate = config
            .initial_bitrate_kbps
            .clamp(safe_floor, config.max_bitrate_kbps);
        let initial_fps = config.max_fps.max(config.min_fps);
        Self {
            config,
            current_bitrate_kbps: initial_bitrate as f32,
            current_fps: initial_fps,
            last_path: TransportPathKind::Connecting,
            has_known_path: false,
            last_quic_path_id: None,
            rtt_window: SlidingMinRttTracker::new(),
            baseline_rtt_ms: None,
            smoothed_rtt_ms: None,
            last_raw_rtt_ms: None,
            smoothed_jitter_ms: 0.0,
            smoothed_loss_pct: 0.0,
            last_dropped_frames: 0,
            prev_congestion: CongestionLevel::Healthy,
            mild_streak: 0,
            healthy_streak: 0,
            cooldown_ticks: 0,
            oscillation_streak: 0,
            in_idle_hold: false,
            idle_hold_ticks: 0,
            bbr_warmup_ticks: 0,
            last_congestion_at: None,
            last_congestion_bitrate_kbps: None,
            last_update_at: None,
        }
    }

    /// Quickly builds an ABR controller from a domain `StreamProfile`.
    pub fn from_profile(profile: &StreamProfile) -> Self {
        Self::new(AbrConfig::from_profile(profile))
    }

    /// Builds an ABR controller with the real startup path and RTT, clamping the first frame's
    /// bitrate and frame rate to that path's effective bounds immediately.
    ///
    /// Design: the host may receive a quality hot switch before the first sample, so the startup
    /// path and RTT must be kept at construction,
    /// so `reconfigure_from_profile` does not fall back to the bare range and raise a slow relay's
    /// bitrate to `min_bitrate_kbps`.
    pub fn new_for_path(config: AbrConfig, path: TransportPathKind, rtt_ms: u32) -> Self {
        let mut controller = Self::new(config);
        controller.last_path = path;
        controller.has_known_path = true;
        controller.last_raw_rtt_ms = Some(rtt_ms as f32);
        let (floor, cap) = controller
            .config
            .effective_path_bitrate_bounds(path, rtt_ms);
        controller.current_bitrate_kbps = controller
            .current_bitrate_kbps
            .clamp(floor as f32, cap as f32);
        let (min_fps, max_fps) = controller.config.effective_path_fps_bounds(path, rtt_ms);
        controller.current_fps = controller.current_fps.clamp(min_fps, max_fps);
        controller
    }

    /// Clears all timing and congestion baselines from before a path or QUIC `PathId` switch, so
    /// the old link cannot pollute the new path's first sample.
    ///
    /// Constraint: the current bitrate/frame rate and path identifier are not cleared; the caller
    /// clamps them to the new path's bounds afterwards. Clearing `last_update_at`
    /// ensures the next real observation after a hot switch is not wrongly dropped by the old
    /// path's 250ms throttle window.
    pub(crate) fn reset_path_state(&mut self) {
        self.rtt_window.reset();
        self.baseline_rtt_ms = None;
        self.smoothed_rtt_ms = None;
        self.last_raw_rtt_ms = None;
        self.smoothed_jitter_ms = 0.0;
        self.smoothed_loss_pct = 0.0;
        self.prev_congestion = CongestionLevel::Healthy;
        self.mild_streak = 0;
        self.healthy_streak = 0;
        self.cooldown_ticks = 0;
        self.oscillation_streak = 0;
        self.in_idle_hold = false;
        self.idle_hold_ticks = 0;
        self.bbr_warmup_ticks = 0;
        self.last_congestion_at = None;
        self.last_congestion_bitrate_kbps = None;
        self.last_update_at = None;
    }

    /// Hot-updates the target `StreamProfile` bounds (e.g. switching quality tier or frame rate in
    /// the control center), taking effect immediately without disconnecting.
    ///
    /// Bitrate and frame rate bounds are always clamped to the shared path bounds of `last_path`
    /// and the latest RTT (with no sample,
    /// the conservative `Connecting`/startup path bounds are used), never falling back to the bare
    /// range before the first sample to jump the relay bitrate or keep a 600ms Relay at 60fps.
    pub fn reconfigure_from_profile(&mut self, profile: &StreamProfile) {
        let new_config = AbrConfig::from_profile(profile);
        let max_increased = new_config.max_bitrate_kbps > self.config.max_bitrate_kbps;
        let fps_increased = new_config.max_fps > self.config.max_fps;
        let last_rtt_ms = self.last_raw_rtt_ms.unwrap_or(0.0).ceil().max(0.0) as u32;
        if self.has_known_path {
            let (path_floor, path_cap) =
                new_config.effective_path_bitrate_bounds(self.last_path, last_rtt_ms);
            let path_floor = path_floor as f32;
            let path_cap_f32 = path_cap as f32;
            if self.prev_congestion == CongestionLevel::Healthy && max_increased {
                let boost = (new_config.initial_bitrate_kbps as f32).min(path_cap_f32);
                self.current_bitrate_kbps = self.current_bitrate_kbps.max(boost);
            }
            self.current_bitrate_kbps = self.current_bitrate_kbps.clamp(path_floor, path_cap_f32);
        } else {
            // A controller not yet bound to a path must not invent one: no capacity boost is
            // applied, only the conservative safe floor and tier cap.
            let (safe_floor, _) =
                new_config.effective_path_bitrate_bounds(TransportPathKind::Connecting, 0);
            self.current_bitrate_kbps = self
                .current_bitrate_kbps
                .clamp(safe_floor as f32, new_config.max_bitrate_kbps as f32);
        }

        if self.prev_congestion == CongestionLevel::Healthy
            && fps_increased
            && matches!(
                self.last_path,
                TransportPathKind::DirectLan | TransportPathKind::DirectWan
            )
        {
            self.current_fps = self.current_fps.max(new_config.max_fps);
        }
        self.config = new_config;
        let (min_fps, max_fps) = if self.has_known_path {
            self.config
                .effective_path_fps_bounds(self.last_path, last_rtt_ms)
        } else {
            (self.config.min_fps, self.config.max_fps)
        };
        self.current_fps = self.current_fps.clamp(min_fps, max_fps);
    }

    /// Hot-updates the Profile after binding the real active media path and RTT, driving
    /// bitrate/frame rate and the path congestion baseline together.
    ///
    /// Design: when the host hot-switches quality it must reuse the real WebRTC/Iroh media path
    /// sampled by the ABR pump, rather than reading
    /// connection stats and the ABR's old internal path separately and letting state diverge; when
    /// the path changes the old path's RTT/jitter/congestion baselines are cleared,
    /// so a LAN sub-millisecond baseline cannot pollute a 600ms Relay (or the reverse, inheriting a
    /// slow relay baseline), after which the same
    /// `effective_path_bitrate_bounds` and `effective_path_fps_bounds` compute this bitrate and
    /// frame rate.
    pub fn reconfigure_for_path(
        &mut self,
        profile: &StreamProfile,
        path: TransportPathKind,
        rtt_ms: u32,
    ) {
        if self.has_known_path && self.last_path != path {
            self.reset_path_state();
            self.last_quic_path_id = None;
        }
        self.last_path = path;
        self.has_known_path = true;
        self.last_raw_rtt_ms = Some(rtt_ms as f32);
        self.reconfigure_from_profile(profile);
    }

    /// Returns the current effective smoothed recommended bitrate (kbps).
    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps.round() as u32
    }

    /// Returns the current effective recommended frame rate (fps).
    pub fn current_fps(&self) -> u16 {
        self.current_fps
    }

    /// Returns whether the static desktop idle freeze (`IdleHold`) is currently active.
    pub fn is_in_idle_hold(&self) -> bool {
        self.in_idle_hold
    }

    /// Returns the minimum RTT tracked within the current `1s` short sliding window (milliseconds).
    pub fn window_min_rtt_ms(&self) -> Option<f32> {
        self.rtt_window.window_min_rtt_ms()
    }

    /// Returns the current `20s` sliding baseline minimum RTT (milliseconds).
    pub fn baseline_rtt_ms(&self) -> Option<f32> {
        self.baseline_rtt_ms
    }

    /// Returns the current smoothed RTT jitter estimate (milliseconds).
    pub fn smoothed_jitter_ms(&self) -> f32 {
        self.smoothed_jitter_ms
    }

    /// Returns the current smoothed packet loss percentage.
    pub fn smoothed_loss_pct(&self) -> f32 {
        self.smoothed_loss_pct
    }

    /// Feeds a basic link sample (assuming active regular frames in the window by default, backward
    /// compatible with existing callers).
    pub fn observe(&mut self, sample: &AbrSample) -> AbrDecision {
        self.observe_internal(sample, None)
    }

    /// Feeds a full sample carrying microsecond float RTT, sliding minimum RTT, QUIC `PathId` and
    /// keepalive frame distinction.
    pub fn observe_with_activity(
        &mut self,
        sample: &AbrSample,
        activity: AbrLinkActivity,
    ) -> AbrDecision {
        self.observe_internal(sample, Some(activity))
    }

    /// Handles a single ABR sample update uniformly: throttle gating, path switch baseline reset,
    /// congestion decision and smoothed limiting.
    ///
    /// Constraint: `IdleHold` only freezes active frame rate ramp-up; the latest path's FPS hard
    /// bounds are still clamped unconditionally after every sample,
    /// so a worsening RTT during static frames does not keep the old high frame rate.
    fn observe_internal(
        &mut self,
        sample: &AbrSample,
        activity: Option<AbrLinkActivity>,
    ) -> AbrDecision {
        // A startup path bound at construction (new_for_path) also counts as "having a previous
        // path",
        // so a path switch on the very first sample still triggers the baseline reset and direct
        // transition without inheriting the old relay RTT as artificial jitter.
        let had_prior_path = self.has_known_path || self.last_update_at.is_some();
        let path_changed = had_prior_path && sample.stats.path_kind != self.last_path;
        let incoming_path_id = activity.and_then(|act| act.quic_path_id);
        let quic_path_id_changed = match (self.last_quic_path_id, incoming_path_id) {
            (Some(prev_id), Some(cur_id)) => prev_id != cur_id,
            _ => false,
        };

        if let Some(last_at) = self.last_update_at
            && !path_changed
            && !quic_path_id_changed
            && sample.sampled_at.saturating_duration_since(last_at)
                < self.config.min_update_interval
        {
            return AbrDecision {
                recommended_bitrate_kbps: self.current_bitrate_kbps(),
                recommended_fps: self.current_fps,
                congestion_level: self.prev_congestion,
                should_request_idr: false,
                reason: AbrAdjustmentReason::Throttled,
            };
        }

        let delta_dropped = sample
            .dropped_video_frames
            .saturating_sub(self.last_dropped_frames);
        self.last_dropped_frames = sample.dropped_video_frames;
        self.has_known_path = true;
        if path_changed || quic_path_id_changed {
            self.reset_path_state();
        }
        self.last_update_at = Some(sample.sampled_at);
        if let Some(pid) = incoming_path_id {
            self.last_quic_path_id = Some(pid);
        } else if path_changed {
            self.last_quic_path_id = None;
        }

        let prev_path = self.last_path;
        let path_upgraded =
            path_changed && path_tier(sample.stats.path_kind) > path_tier(prev_path);
        self.last_path = sample.stats.path_kind;

        let standing_queue_delay_ms =
            self.update_rtt_jitter_and_loss(sample.sampled_at, &sample.stats, activity);

        let is_idle_window = activity.is_some_and(|act| {
            act.window_sent_packets == Some(0) || act.regular_video_frames_sent == 0
        });
        let delta_stream_resets = activity.map_or(0, |act| act.delta_stream_resets);

        let signals = CongestionSignals {
            standing_queue_delay_ms,
            instant_loss_pct: sample.stats.packet_loss_pct.clamp(0.0, 100.0),
            delta_dropped,
            delta_stream_resets,
            is_idle_window,
        };
        let congestion = self.classify_congestion(&signals);
        let rtt_override = activity.and_then(|act| act.rtt_ms_f32);
        let effective_rtt_u32 = rtt_override
            .map(|ms| {
                if ms <= 0.0 {
                    0
                } else {
                    ms.ceil().max(1.0) as u32
                }
            })
            .unwrap_or(sample.stats.rtt_ms);
        let (floor_kbps_u32, cap_kbps_u32) = self
            .config
            .effective_path_bitrate_bounds(sample.stats.path_kind, effective_rtt_u32);
        let cap_kbps = cap_kbps_u32 as f32;
        let floor_kbps = floor_kbps_u32 as f32;
        let relay_emergency = matches!(
            sample.stats.path_kind,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) && effective_rtt_u32 >= 500;

        let was_in_warmup = self.bbr_warmup_ticks > 0 && !is_idle_window;
        let (raw_target, reason, should_request_idr) =
            self.compute_target_bitrate(BitrateEvalCtx {
                congestion,
                signals: &signals,
                path_changed,
                path_upgraded,
                sampled_at: sample.sampled_at,
                cap_kbps,
                effective_rtt_u32,
            });

        let is_extreme = relay_emergency
            || signals.instant_loss_pct >= self.config.extreme_loss_pct
            || self.smoothed_loss_pct >= self.config.extreme_loss_pct;
        let bounded_target = if path_upgraded && congestion == CongestionLevel::Healthy {
            raw_target.clamp(floor_kbps, cap_kbps)
        } else {
            self.apply_smoothing_and_slew_limit(
                raw_target.clamp(floor_kbps, cap_kbps),
                congestion,
                path_changed,
                is_extreme,
                was_in_warmup,
            )
        };
        self.current_bitrate_kbps = bounded_target.clamp(floor_kbps, cap_kbps);
        self.prev_congestion = congestion;

        if reason != AbrAdjustmentReason::IdleHold {
            self.update_target_fps(
                congestion,
                sample.stats.path_kind,
                effective_rtt_u32,
                path_upgraded,
            );
        }
        // IdleHold only freezes active frame rate up/down changes, not the path hard bounds; when
        // RTT worsens it must converge immediately, so static frames are not sent at the old high
        // frame rate.
        let (min_fps, max_fps) = self
            .config
            .effective_path_fps_bounds(sample.stats.path_kind, effective_rtt_u32);
        self.current_fps = self.current_fps.clamp(min_fps, max_fps);

        AbrDecision {
            recommended_bitrate_kbps: self.current_bitrate_kbps(),
            recommended_fps: self.current_fps,
            congestion_level: congestion,
            should_request_idr,
            reason,
        }
    }
}
