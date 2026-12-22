//! ABR tuning parameter config, path bitrate caps and frame rate ladder helper module.
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_domain::{StreamProfile, TransportPathKind};

/// Emergency keepalive bitrate floor (kbps) under extreme Relay / Connecting latency (>= 500ms),
/// allowing slow overseas relays to go below the regular `min_bitrate_kbps` (e.g. 2 Mbps) to drain
/// seconds of bufferbloat and avoid starving QNT hole punching signalling.
pub(crate) const RELAY_EMERGENCY_MIN_BITRATE_KBPS: u32 = 350;
/// Emergency keepalive frame rate floor (fps) under extreme Relay latency.
pub(crate) const RELAY_EMERGENCY_MIN_FPS: u16 = 15;
/// Wi-Fi beacon micro-jitter protection threshold for direct LAN (baseline RTT usually 0~2ms), so
/// occasional 20~45ms jitter does not trigger a bitrate drop and blurry picture.
pub(crate) const LAN_MIN_MILD_QUEUE_DELAY_MS: f32 = 50.0;
pub(crate) const LAN_MIN_SEVERE_QUEUE_DELAY_MS: f32 = 100.0;
pub(crate) const LAN_MIN_INSTANT_SEVERE_QUEUE_DELAY_MS: f32 = 160.0;

/// ABR controller tuning parameters, strictly bounding the bitrate and frame rate ranges,
/// asymmetric filter coefficients and hysteresis pacing.
#[derive(Clone, Debug, PartialEq)]
pub struct AbrConfig {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_bitrate_kbps: u32,
    pub min_fps: u16,
    pub max_fps: u16,
    pub lan_cap_bitrate_kbps: u32,
    pub wan_cap_bitrate_kbps: u32,
    pub relay_cap_bitrate_kbps: u32,
    pub mild_queue_delay_ms: f32,
    pub severe_queue_delay_ms: f32,
    pub instant_severe_queue_delay_ms: f32,
    pub mild_loss_pct: f32,
    pub severe_loss_pct: f32,
    pub instant_severe_loss_pct: f32,
    pub extreme_loss_pct: f32,
    pub jitter_hold_threshold_ms: f32,
    pub additive_increase_ratio: f32,
    pub mild_decrease_factor: f32,
    pub severe_decrease_factor: f32,
    pub extreme_decrease_factor: f32,
    pub max_step_change_ratio: f32,
    pub ema_alpha: f32,
    pub fast_degrade_alpha: f32,
    pub min_update_interval: Duration,
    pub fps_recovery_ticks: u8,
    pub recovery_hold_ticks: u8,
}

impl Default for AbrConfig {
    /// Returns the default ABR config for 1080p/4K real-time remote control (drop fast to stop the
    /// bleeding, rise slowly to avoid oscillation).
    fn default() -> Self {
        Self {
            min_bitrate_kbps: 1_500,
            max_bitrate_kbps: 150_000,
            initial_bitrate_kbps: 12_000,
            min_fps: 30,
            max_fps: 120,
            lan_cap_bitrate_kbps: 500_000,
            wan_cap_bitrate_kbps: 50_000,
            relay_cap_bitrate_kbps: 4_000,
            mild_queue_delay_ms: 35.0,
            severe_queue_delay_ms: 80.0,
            instant_severe_queue_delay_ms: 120.0,
            mild_loss_pct: 2.0,
            severe_loss_pct: 5.0,
            instant_severe_loss_pct: 8.0,
            extreme_loss_pct: 10.0,
            jitter_hold_threshold_ms: 25.0,
            additive_increase_ratio: 0.08,
            mild_decrease_factor: 0.90,
            severe_decrease_factor: 0.70,
            extreme_decrease_factor: 0.55,
            max_step_change_ratio: 0.30,
            ema_alpha: 0.30,
            fast_degrade_alpha: 0.65,
            min_update_interval: Duration::from_millis(250),
            fps_recovery_ticks: 4,
            recovery_hold_ticks: 3,
        }
    }
}

impl AbrConfig {
    /// Produces an ABR config strictly clamped to the bounds of the domain layer `StreamProfile`.
    pub fn from_profile(profile: &StreamProfile) -> Self {
        let mut config = Self::default();
        let min_kbps = profile.min_bitrate_kbps.max(256);
        let max_kbps = profile.max_bitrate_kbps.max(min_kbps);
        config.min_bitrate_kbps = min_kbps;
        config.max_bitrate_kbps = max_kbps;
        config.lan_cap_bitrate_kbps = config.lan_cap_bitrate_kbps.max(max_kbps);
        config.wan_cap_bitrate_kbps = config.wan_cap_bitrate_kbps.max(min_kbps);
        config.initial_bitrate_kbps = ((min_kbps + max_kbps) / 2).clamp(min_kbps, max_kbps);
        config.max_fps = profile.target_fps.clamp(15, 240);
        config.min_fps = config.max_fps.clamp(15, 30);
        config
    }

    /// Computes the nominal bitrate cap of a transport path (capped only by `max_bitrate_kbps`, not
    /// raised by `min_bitrate_kbps`).
    ///
    /// Design: under high bitrate quality tiers (e.g. 4K/gaming tier `min_bitrate_kbps = 8~10
    /// Mbps`), Relay/Connecting
    /// must still respect the relay's nominal 4 Mbps / 2.5 Mbps caps; the real bitrate floor is
    /// given uniformly by `effective_path_bitrate_bounds`
    /// from the path and RTT, so two methods clamping separately cannot let the floor raise the
    /// cap.
    pub fn path_bitrate_cap(&self, path: TransportPathKind) -> u32 {
        let raw_cap = match path {
            TransportPathKind::DirectLan => self.lan_cap_bitrate_kbps,
            TransportPathKind::DirectWan => self.wan_cap_bitrate_kbps,
            TransportPathKind::Relay => self.relay_cap_bitrate_kbps,
            TransportPathKind::Connecting => self.relay_cap_bitrate_kbps.min(2_500),
        };
        raw_cap.min(self.max_bitrate_kbps)
    }

    /// Computes the effective bitrate bounds `(floor_kbps, cap_kbps)` for the given path and RTT
    /// uniformly.
    ///
    /// Trade-offs:
    /// - Relay / Connecting use the 350 kbps emergency keepalive floor across the whole RTT range,
    ///   so 4K/gaming tiers can also go below
    ///   `min_bitrate_kbps` on slow relays to drain buffers; the cap follows the nominal RTT ladder
    ///   strictly and is clamped to `[floor, max]`,
    ///   never raised by `min_bitrate_kbps` (fixing the root cause of relay caps being raised to
    ///   8~10 Mbps on high quality tiers);
    /// - DirectLan / DirectWan keep the `min_bitrate_kbps` floor and the existing cap policy
    ///   (DirectWan >= 250ms capped at 8 Mbps).
    /// - `floor <= cap <= max_bitrate_kbps` always holds, so callers can use it directly for the
    ///   initial bitrate, ABR output and hot reconfiguration clamping.
    pub fn effective_path_bitrate_bounds(
        &self,
        path: TransportPathKind,
        rtt_ms: u32,
    ) -> (u32, u32) {
        let max_kbps = self.max_bitrate_kbps;
        match path {
            TransportPathKind::Relay | TransportPathKind::Connecting => {
                let floor_kbps = self
                    .min_bitrate_kbps
                    .min(RELAY_EMERGENCY_MIN_BITRATE_KBPS)
                    .min(max_kbps);
                let nominal = self.relay_cap_bitrate_kbps.min(max_kbps);
                let raw_cap = match path {
                    TransportPathKind::Relay => {
                        if rtt_ms >= 1_000 {
                            nominal.min(500)
                        } else if rtt_ms >= 500 {
                            nominal.min(1_000)
                        } else if rtt_ms >= 250 {
                            nominal.min(2_000)
                        } else if rtt_ms >= 150 {
                            nominal.min(3_000)
                        } else {
                            nominal
                        }
                    }
                    TransportPathKind::Connecting => {
                        let connecting_nominal = nominal.min(2_500);
                        if rtt_ms >= 1_000 {
                            connecting_nominal.min(500)
                        } else if rtt_ms >= 500 {
                            connecting_nominal.min(1_000)
                        } else if rtt_ms >= 250 {
                            connecting_nominal.min(2_000)
                        } else {
                            connecting_nominal
                        }
                    }
                    _ => unreachable!(),
                };
                (floor_kbps, raw_cap.max(floor_kbps).min(max_kbps))
            }
            TransportPathKind::DirectWan => {
                let floor_kbps = self.min_bitrate_kbps.min(max_kbps);
                let base = self.path_bitrate_cap(TransportPathKind::DirectWan);
                let raw_cap = if rtt_ms >= 250 { base.min(8_000) } else { base };
                (floor_kbps, raw_cap.clamp(floor_kbps, max_kbps))
            }
            TransportPathKind::DirectLan => {
                let floor_kbps = self.min_bitrate_kbps.min(max_kbps);
                let base = self.path_bitrate_cap(TransportPathKind::DirectLan);
                (floor_kbps, base.clamp(floor_kbps, max_kbps))
            }
        }
    }

    /// Computes the effective bitrate cap from the transport path and absolute RTT: fixes blindly
    /// raising the bitrate on Relay with steady high RTT when `queue_delay == 0`,
    /// and slow overseas relays with RTT >= 500ms/1000ms being locked by `min_bitrate_kbps = 2000`,
    /// causing seconds of bufferbloat.
    pub fn effective_path_bitrate_cap(&self, path: TransportPathKind, rtt_ms: u32) -> u32 {
        self.effective_path_bitrate_bounds(path, rtt_ms).1
    }

    /// Computes the effective frame rate bounds `(min_fps, max_fps)` for the given path and RTT
    /// uniformly.
    ///
    /// Design: ordinary ABR samples, Profile hot reconfiguration and active media path switches
    /// must share the same ladder,
    /// so evaluation cannot limit to 20fps while hot reconfiguration keeps 60/144fps; Relay >=500ms
    /// uses a 15fps emergency floor,
    /// RTTs of at least 500ms / 1000ms are capped at 20/15fps respectively, and
    /// `min_fps <= max_fps` always holds.
    pub fn effective_path_fps_bounds(&self, path: TransportPathKind, rtt_ms: u32) -> (u16, u16) {
        let min_fps = if matches!(
            path,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) && rtt_ms >= 500
        {
            self.min_fps.min(RELAY_EMERGENCY_MIN_FPS)
        } else {
            self.min_fps
        };
        let max_fps = match path {
            TransportPathKind::Relay | TransportPathKind::Connecting => {
                if rtt_ms >= 1_000 {
                    self.max_fps.min(15)
                } else if rtt_ms >= 500 {
                    self.max_fps.min(20)
                } else if rtt_ms >= 250 || self.relay_cap_bitrate_kbps < 8_000 {
                    self.max_fps.min(30)
                } else if rtt_ms >= 150 {
                    self.max_fps.min(45)
                } else {
                    self.max_fps.min(60)
                }
            }
            TransportPathKind::DirectLan | TransportPathKind::DirectWan => self.max_fps,
        }
        .max(min_fps);
        (min_fps, max_fps)
    }

    /// Computes the QUIC BBRv3 safe slow-start cap (kbps) when motion resumes after a long still
    /// period,
    /// so the first 45~120 Mbps burst after the congestion window decays while idle (Idle Restart)
    /// does not overflow the send queue.
    pub(crate) fn idle_wakeup_safe_cap(&self, path: TransportPathKind, rtt_ms: u32) -> f32 {
        let (floor_kbps, cap_kbps) = self.effective_path_bitrate_bounds(path, rtt_ms);
        let path_cap = cap_kbps as f32;
        let baseline = match path {
            TransportPathKind::DirectLan => self.initial_bitrate_kbps.clamp(12_000, 24_000) as f32,
            TransportPathKind::DirectWan => self.initial_bitrate_kbps.min(12_000) as f32,
            TransportPathKind::Relay | TransportPathKind::Connecting => path_cap,
        };
        baseline
            .clamp(floor_kbps as f32, self.max_bitrate_kbps as f32)
            .min(path_cap)
    }
}

/// Computes the host's initial first-frame encoding bitrate (kbps) from the quality tier, initial
/// connection path and live RTT.
///
/// On Relay / Connecting paths, the initial bitrate converges to the `2_500–3_000 kbps` range
/// (narrowed further to `2_000 kbps` at high RTT)
/// and is strictly clamped to the `profile` bounds, so an oversized cross-network first IDR frame
/// cannot overflow the relay buffer.
pub fn initial_bitrate_for_path(
    profile: &StreamProfile,
    path: TransportPathKind,
    rtt_ms: u32,
) -> u32 {
    let config = AbrConfig::from_profile(profile);
    let (floor, cap) = config.effective_path_bitrate_bounds(path, rtt_ms);
    let preferred = match path {
        TransportPathKind::Relay => {
            if rtt_ms >= 150 {
                2_500
            } else {
                3_000
            }
        }
        TransportPathKind::Connecting => 2_500,
        TransportPathKind::DirectLan | TransportPathKind::DirectWan => config.initial_bitrate_kbps,
    };
    preferred.clamp(floor, cap)
}

/// Maps transport path bandwidth tiers, to tell a path upgrade (e.g. Connecting/Relay -> DirectLan)
/// from a downgrade.
pub(crate) fn path_tier(path: TransportPathKind) -> u8 {
    match path {
        TransportPathKind::Connecting => 0,
        TransportPathKind::Relay => 1,
        TransportPathKind::DirectWan => 2,
        TransportPathKind::DirectLan => 3,
    }
}

/// Smoothly lowers the frame rate by one standard refresh step, so odd frame rates do not make the
/// encoder rebuild GOPs often.
pub(crate) fn step_down_fps(current: u16, min_fps: u16) -> u16 {
    let next = if current > 120 {
        120
    } else if current > 90 {
        90
    } else if current > 60 {
        60
    } else if current > 45 {
        45
    } else {
        30
    };
    next.max(min_fps)
}

/// Smoothly raises the frame rate by one standard refresh step, so recovery has no visible abrupt
/// jumps.
pub(crate) fn step_up_fps(current: u16, max_fps: u16) -> u16 {
    let next = if current < 45 {
        45
    } else if current < 60 {
        60
    } else if current < 90 {
        90
    } else if current < 120 {
        120
    } else {
        max_fps
    };
    next.min(max_fps)
}
