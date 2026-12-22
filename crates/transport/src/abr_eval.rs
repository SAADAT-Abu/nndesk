//! Internal implementation of `AbrController`'s AWDL-resistant short-window queueing delay signal
//! updates, congestion classification, `IdleHold` idle freeze,
//! wakeup warm-up, exponential oscillation backoff and frame rate ladder evaluation.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::TransportPathKind;

use crate::{
    abr::{
        AbrAdjustmentReason, AbrController, AbrLinkActivity, BitrateEvalCtx, CongestionLevel,
        CongestionSignals,
    },
    abr_config::{
        LAN_MIN_INSTANT_SEVERE_QUEUE_DELAY_MS, LAN_MIN_MILD_QUEUE_DELAY_MS,
        LAN_MIN_SEVERE_QUEUE_DELAY_MS, step_down_fps, step_up_fps,
    },
};

const MILD_CONFIRM_TICKS: u8 = 2;
const OSCILLATION_WINDOW: Duration = Duration::from_secs(15);
const MAX_OSCILLATION_STREAK: u8 = 3;
const OSCILLATION_RESET_HEALTHY_TICKS: u8 = 24;
const MAX_BACKOFF_COOLDOWN_TICKS: u8 = 24;
/// After this many consecutive still ticks (about 1s) the congestion window is considered idle,
/// triggering safe cap convergence and wakeup warm-up.
const BBR_IDLE_DECAY_TICKS: u8 = 4;
/// Number of ticks of the smooth warm-up window after resuming motion from still.
const BBR_WARMUP_WINDOW_TICKS: u8 = 3;

impl AbrController {
    /// Updates the smoothed loss rate, first-difference RTT jitter and `1s window_min_rtt_ms / 20s
    /// baseline_min_rtt_ms`,
    /// returning the standing queueing delay `standing_queue_delay_ms` with periodic AWDL
    /// off-channel pulses filtered out.
    pub(crate) fn update_rtt_jitter_and_loss(
        &mut self,
        sampled_at: Instant,
        stats: &PeerConnectionStats,
        activity: Option<AbrLinkActivity>,
    ) -> f32 {
        let slow_alpha = self.config.ema_alpha.clamp(0.05, 0.95);
        let fast_alpha = self.config.fast_degrade_alpha.clamp(slow_alpha, 0.95);

        let raw_loss = stats.packet_loss_pct.clamp(0.0, 100.0);
        let loss_alpha = if raw_loss > self.smoothed_loss_pct {
            fast_alpha
        } else {
            slow_alpha
        };
        self.smoothed_loss_pct = if self.smoothed_rtt_ms.is_none() {
            raw_loss
        } else {
            self.smoothed_loss_pct * (1.0 - loss_alpha) + raw_loss * loss_alpha
        };

        let rtt_override_ms = activity.and_then(|act| act.rtt_ms_f32);
        let rtt = rtt_override_ms.unwrap_or(stats.rtt_ms as f32).max(0.0);
        if let Some(prev_raw) = self.last_raw_rtt_ms {
            let delta_rtt = (rtt - prev_raw).abs();
            let jitter_alpha = if delta_rtt > self.smoothed_jitter_ms {
                fast_alpha
            } else {
                slow_alpha
            };
            self.smoothed_jitter_ms =
                self.smoothed_jitter_ms * (1.0 - jitter_alpha) + delta_rtt * jitter_alpha;
        }
        self.last_raw_rtt_ms = Some(rtt);

        let smoothed_rtt = match self.smoothed_rtt_ms {
            Some(prev) => {
                let rtt_alpha = if rtt > prev { fast_alpha } else { slow_alpha };
                prev * (1.0 - rtt_alpha) + rtt * rtt_alpha
            }
            None => rtt,
        };
        self.smoothed_rtt_ms = Some(smoothed_rtt);

        let (own_win_min, own_base_min) = self.rtt_window.observe(sampled_at, rtt);
        let source_matches = activity
            .and_then(|act| act.windows_source_rtt_ms)
            .is_some_and(|src_rtt| (src_rtt - rtt).abs() <= 0.005);
        let ext_windows =
            activity.and_then(|act| act.window_min_rtt_ms.zip(act.baseline_min_rtt_ms));
        let (win_min, base_min) = match ext_windows {
            Some((ext_win, ext_base))
                if source_matches
                    && rtt > 0.0
                    && ext_win > 0.0
                    && ext_base > 0.0
                    && ext_win <= rtt + 0.05
                    && ext_base <= ext_win + 0.05 =>
            {
                let merged_win = own_win_min.map_or(ext_win, |own| own.min(ext_win));
                let merged_base = own_base_min.map_or(ext_base, |own| own.min(ext_base));
                (merged_win, merged_base)
            }
            _ => (own_win_min.unwrap_or(rtt), own_base_min.unwrap_or(rtt)),
        };

        self.baseline_rtt_ms = if rtt > 0.0 {
            Some(base_min)
        } else {
            self.baseline_rtt_ms.or(Some(0.0))
        };

        (win_min - base_min).max(0.0)
    }

    /// Determines the current congestion level from the fast path for sudden severe loss, the
    /// standing queueing delay over the short sliding window (`window_min_rtt - baseline_min_rtt`)
    /// and real queue frame drops/stream resets.
    pub(crate) fn classify_congestion(&self, signals: &CongestionSignals) -> CongestionLevel {
        let is_lan = self.last_path == TransportPathKind::DirectLan;
        let mild_qd = if is_lan {
            self.config
                .mild_queue_delay_ms
                .max(LAN_MIN_MILD_QUEUE_DELAY_MS)
        } else {
            self.config.mild_queue_delay_ms
        };
        let severe_qd = if is_lan {
            self.config
                .severe_queue_delay_ms
                .max(LAN_MIN_SEVERE_QUEUE_DELAY_MS)
        } else {
            self.config.severe_queue_delay_ms
        };
        let instant_severe_qd = if is_lan {
            self.config
                .instant_severe_queue_delay_ms
                .max(LAN_MIN_INSTANT_SEVERE_QUEUE_DELAY_MS)
        } else {
            self.config.instant_severe_queue_delay_ms
        };

        let any_drop_or_reset = signals.delta_dropped >= 1 || signals.delta_stream_resets >= 1;
        let raw_clean = signals.instant_loss_pct < self.config.mild_loss_pct
            && signals.standing_queue_delay_ms < mild_qd
            && !any_drop_or_reset;

        if signals.instant_loss_pct >= self.config.instant_severe_loss_pct
            || signals.standing_queue_delay_ms >= instant_severe_qd
            || signals.delta_dropped >= 3
            || signals.delta_stream_resets >= 2
            || (!raw_clean
                && (self.smoothed_loss_pct >= self.config.severe_loss_pct
                    || signals.standing_queue_delay_ms >= severe_qd))
        {
            CongestionLevel::Severe
        } else if self.smoothed_loss_pct >= self.config.mild_loss_pct
            || signals.standing_queue_delay_ms >= mild_qd
            || any_drop_or_reset
        {
            CongestionLevel::Mild
        } else {
            CongestionLevel::Healthy
        }
    }

    /// Records a congestion backoff and computes the exponential cooldown ticks, so it does not
    /// keep hitting the wall near the same bandwidth cap.
    fn record_congestion_backoff(&mut self, sampled_at: Instant, base_ticks: u8) {
        let entering_new_episode = self.prev_congestion == CongestionLevel::Healthy;
        if entering_new_episode {
            let repeated_near_ceiling = self.last_congestion_at.is_some_and(|prev_at| {
                sampled_at.saturating_duration_since(prev_at) <= OSCILLATION_WINDOW
            }) && self
                .last_congestion_bitrate_kbps
                .is_some_and(|prev_kbps| self.current_bitrate_kbps <= prev_kbps * 1.35);

            if repeated_near_ceiling {
                self.oscillation_streak = self
                    .oscillation_streak
                    .saturating_add(1)
                    .min(MAX_OSCILLATION_STREAK);
            } else {
                self.oscillation_streak = 0;
            }
            self.last_congestion_bitrate_kbps = Some(self.current_bitrate_kbps);
        }
        self.last_congestion_at = Some(sampled_at);

        let multiplier = 1u16 << u16::from(self.oscillation_streak);
        let scaled = u16::from(base_ticks.max(1))
            .saturating_mul(multiplier)
            .min(u16::from(MAX_BACKOFF_COOLDOWN_TICKS)) as u8;
        self.cooldown_ticks = self.cooldown_ticks.max(scaled);
    }

    /// Computes the target bitrate by asymmetric AIMD, the `IdleHold` static frame freeze and the
    /// rule "only request IDR on severe loss or a real broken link".
    pub(crate) fn compute_target_bitrate(
        &mut self,
        ctx: BitrateEvalCtx<'_>,
    ) -> (f32, AbrAdjustmentReason, bool) {
        let BitrateEvalCtx {
            congestion,
            signals,
            path_changed,
            path_upgraded,
            sampled_at,
            cap_kbps,
            effective_rtt_u32,
        } = ctx;
        let gop_broken = signals.delta_dropped >= 1 || signals.delta_stream_resets >= 1;

        match congestion {
            CongestionLevel::Severe => {
                self.in_idle_hold = false;
                self.idle_hold_ticks = 0;
                self.bbr_warmup_ticks = 0;
                self.healthy_streak = 0;
                self.mild_streak = 0;
                self.record_congestion_backoff(sampled_at, self.config.recovery_hold_ticks);
                let reason = if signals.delta_dropped >= 3 || signals.delta_stream_resets >= 2 {
                    AbrAdjustmentReason::QueueBackpressure
                } else {
                    AbrAdjustmentReason::SevereCongestion
                };
                let is_extreme = signals.instant_loss_pct >= self.config.extreme_loss_pct
                    || self.smoothed_loss_pct >= self.config.extreme_loss_pct;
                let factor = if is_extreme {
                    self.config.extreme_decrease_factor
                } else {
                    self.config.severe_decrease_factor
                };
                let target = self.current_bitrate_kbps * factor;
                // Root-cause fix: when there is no severe loss (instant_loss_pct < severe_loss_pct)
                // and !gop_broken,
                // should_request_idr = true must never be set actively for pure queueing delay
                // congestion (eliminating self-harming large frame injection during congestion).
                let heavy_loss = signals.instant_loss_pct >= self.config.severe_loss_pct;
                let should_request_idr =
                    gop_broken || (heavy_loss && self.prev_congestion != CongestionLevel::Severe);
                (target, reason, should_request_idr)
            }
            CongestionLevel::Mild => {
                self.in_idle_hold = false;
                self.idle_hold_ticks = 0;
                self.healthy_streak = 0;
                let mild_qd = if self.last_path == TransportPathKind::DirectLan {
                    self.config
                        .mild_queue_delay_ms
                        .max(LAN_MIN_MILD_QUEUE_DELAY_MS)
                } else {
                    self.config.mild_queue_delay_ms
                };
                let ema_recovery_tail = signals.instant_loss_pct < self.config.mild_loss_pct
                    && signals.standing_queue_delay_ms < mild_qd
                    && !gop_broken;
                if ema_recovery_tail {
                    self.mild_streak = 0;
                    return (
                        self.current_bitrate_kbps.min(cap_kbps),
                        AbrAdjustmentReason::Steady,
                        false,
                    );
                }
                self.mild_streak = self.mild_streak.saturating_add(1);
                let reason = if gop_broken {
                    AbrAdjustmentReason::QueueBackpressure
                } else {
                    AbrAdjustmentReason::MildCongestion
                };
                if self.mild_streak < MILD_CONFIRM_TICKS && signals.delta_stream_resets == 0 {
                    return (
                        self.current_bitrate_kbps.min(cap_kbps),
                        if gop_broken {
                            AbrAdjustmentReason::QueueBackpressure
                        } else {
                            AbrAdjustmentReason::Steady
                        },
                        gop_broken,
                    );
                }
                self.record_congestion_backoff(sampled_at, self.config.recovery_hold_ticks.min(2));
                let target = self.current_bitrate_kbps * self.config.mild_decrease_factor;
                (target, reason, gop_broken)
            }
            CongestionLevel::Healthy => {
                self.mild_streak = 0;
                if path_changed {
                    self.in_idle_hold = false;
                    self.idle_hold_ticks = 0;
                    self.healthy_streak = 1;
                    let target = if path_upgraded {
                        let profile_midpoint = self
                            .config
                            .min_bitrate_kbps
                            .saturating_add(self.config.max_bitrate_kbps)
                            / 2;
                        let (path_floor, path_cap) = self
                            .config
                            .effective_path_bitrate_bounds(self.last_path, effective_rtt_u32);
                        let healthy_baseline =
                            self.config
                                .initial_bitrate_kbps
                                .max(profile_midpoint)
                                .clamp(path_floor, path_cap) as f32;
                        let boost_target = match self.last_path {
                            TransportPathKind::DirectLan => healthy_baseline.min(cap_kbps),
                            TransportPathKind::DirectWan => healthy_baseline
                                .min(16_000.0)
                                .max(path_floor as f32)
                                .min(cap_kbps),
                            _ => self.current_bitrate_kbps.min(cap_kbps),
                        };
                        self.current_bitrate_kbps.max(boost_target).min(cap_kbps)
                    } else {
                        self.current_bitrate_kbps.min(cap_kbps)
                    };
                    return (target, AbrAdjustmentReason::PathChanged, true);
                }

                if signals.is_idle_window {
                    self.in_idle_hold = true;
                    self.idle_hold_ticks = self.idle_hold_ticks.saturating_add(1);
                    let hold_target = if self.idle_hold_ticks >= BBR_IDLE_DECAY_TICKS {
                        self.bbr_warmup_ticks = BBR_WARMUP_WINDOW_TICKS;
                        let safe_cap = self
                            .config
                            .idle_wakeup_safe_cap(self.last_path, effective_rtt_u32);
                        self.current_bitrate_kbps.min(safe_cap).min(cap_kbps)
                    } else {
                        self.current_bitrate_kbps.min(cap_kbps)
                    };
                    return (hold_target, AbrAdjustmentReason::IdleHold, false);
                }

                if self.in_idle_hold {
                    self.in_idle_hold = false;
                    if self.idle_hold_ticks >= 2 {
                        self.bbr_warmup_ticks = self.bbr_warmup_ticks.max(BBR_WARMUP_WINDOW_TICKS);
                    }
                    self.idle_hold_ticks = 0;
                }

                if self.cooldown_ticks > 0 {
                    self.cooldown_ticks -= 1;
                    return (
                        self.current_bitrate_kbps.min(cap_kbps),
                        AbrAdjustmentReason::Steady,
                        false,
                    );
                }
                if self.smoothed_jitter_ms >= self.config.jitter_hold_threshold_ms {
                    return (
                        self.current_bitrate_kbps.min(cap_kbps),
                        AbrAdjustmentReason::Steady,
                        false,
                    );
                }
                self.healthy_streak = self.healthy_streak.saturating_add(1);
                if self.healthy_streak >= OSCILLATION_RESET_HEALTHY_TICKS {
                    self.oscillation_streak = 0;
                }
                if self.current_bitrate_kbps >= cap_kbps - 1.0 {
                    self.bbr_warmup_ticks = self.bbr_warmup_ticks.saturating_sub(1);
                    return (cap_kbps, AbrAdjustmentReason::Steady, false);
                }

                let ratio = if self.bbr_warmup_ticks > 0 {
                    self.bbr_warmup_ticks -= 1;
                    (self.config.additive_increase_ratio * 0.5).max(0.02)
                } else {
                    self.config.additive_increase_ratio
                };
                let min_step = if self.bbr_warmup_ticks > 0 {
                    250.0
                } else {
                    500.0
                };
                let additive_step = (self.current_bitrate_kbps * ratio).max(min_step);
                let target = (self.current_bitrate_kbps + additive_step).min(cap_kbps);
                (target, AbrAdjustmentReason::AdditiveRecovery, false)
            }
        }
    }

    /// Limits the maximum change ratio per step of the target bitrate: extreme loss allows a fast
    /// drop, while the warm-up period limits the rise slope.
    pub(crate) fn apply_smoothing_and_slew_limit(
        &self,
        target: f32,
        congestion: CongestionLevel,
        path_changed: bool,
        is_extreme: bool,
        in_bbr_warmup: bool,
    ) -> f32 {
        let current = self.current_bitrate_kbps;
        if current <= 0.0 {
            return target;
        }
        let max_ratio = if is_extreme {
            self.config.max_step_change_ratio.max(0.45)
        } else if matches!(congestion, CongestionLevel::Severe) || path_changed {
            self.config.max_step_change_ratio.max(0.35)
        } else if in_bbr_warmup && target > current {
            self.config.max_step_change_ratio.min(0.15)
        } else {
            self.config.max_step_change_ratio
        };
        let min_delta = if in_bbr_warmup && target > current {
            250.0
        } else {
            500.0
        };
        let max_delta = (current * max_ratio).max(min_delta);
        if target > current {
            (current + max_delta).min(target)
        } else {
            (current - max_delta).max(target)
        }
    }

    /// Adjusts the target frame rate with hysteresis gating, strictly clamping `path_max_fps` by
    /// path type and absolute RTT.
    pub(crate) fn update_target_fps(
        &mut self,
        congestion: CongestionLevel,
        path: TransportPathKind,
        rtt_ms: u32,
        path_upgraded: bool,
    ) {
        let (effective_min_fps, path_max_fps) = self.config.effective_path_fps_bounds(path, rtt_ms);

        match congestion {
            CongestionLevel::Severe => {
                self.current_fps = step_down_fps(self.current_fps, effective_min_fps);
            }
            CongestionLevel::Mild => {
                if self.mild_streak >= MILD_CONFIRM_TICKS && self.current_fps > 60 {
                    self.current_fps = step_down_fps(self.current_fps, effective_min_fps);
                }
            }
            CongestionLevel::Healthy => {
                if path_upgraded {
                    let boost_fps = match path {
                        TransportPathKind::DirectLan => path_max_fps.min(60),
                        TransportPathKind::DirectWan => path_max_fps.min(30),
                        _ => self.current_fps,
                    };
                    self.current_fps = self.current_fps.max(boost_fps);
                } else if self.current_fps < path_max_fps
                    && self.cooldown_ticks == 0
                    && self.bbr_warmup_ticks == 0
                    && self.smoothed_jitter_ms < self.config.jitter_hold_threshold_ms
                    && self.healthy_streak >= self.config.fps_recovery_ticks
                {
                    self.current_fps = step_up_fps(self.current_fps, path_max_fps);
                    self.healthy_streak = 0;
                }
            }
        }
        self.current_fps = self.current_fps.clamp(effective_min_fps, path_max_fps);
    }
}
