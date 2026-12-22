//! Connection-level ABR budget shared by the primary and secondary displays, with each encoder
//! receiving only its own share.
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::ports::media::EncoderConfig;
use nndesk_domain::stream::{DisplayBudgetAssignment, all_displays_idle, plan_display_budgets};

use super::HostMediaRunner;

pub struct StreamBudget {
    primary: Arc<Mutex<Option<HostMediaRunner>>>,
    total: Arc<Mutex<EncoderConfig>>,
    applied: Mutex<Option<EncoderConfig>>,
}

impl StreamBudget {
    /// The primary display already applied the connection's initial value at startup, so
    /// `Some(initial)` is cached to avoid a repeated reconfiguration on the first frame.
    /// After the primary display runner is replaced `invalidate_applied` must be called, so the old
    /// instance's cache cannot suppress the new instance receiving its budget.
    pub fn new(
        primary: Arc<Mutex<Option<HostMediaRunner>>>,
        total: Arc<Mutex<EncoderConfig>>,
    ) -> Self {
        let initial = total.lock().unwrap_or_else(|p| p.into_inner()).clone();
        Self {
            primary,
            total,
            applied: Mutex::new(Some(initial)),
        }
    }

    /// Only syncs bitrate and frame rate, keeping the secondary display's own resolution and codec
    /// format.
    ///
    /// Design: a secondary display starts with the secondary share from the unified
    /// `plan_display_budgets`; when there is no active share it writes
    /// 0 kbps only as a "pending pause" marker, and the `rebalance` right after the topology commit
    /// calls the runner's lock-free pause switch.
    pub fn apply_share(&self, cfg: &mut EncoderConfig, streams: usize) {
        let total = self.total.lock().unwrap_or_else(|p| p.into_inner());
        let plan = plan_display_budgets(total.bitrate_kbps, streams, total.target_fps);
        if streams <= 1 {
            cfg.bitrate_kbps = plan.primary_bitrate_kbps;
            cfg.target_fps = plan.primary_fps;
        } else if let Some((bitrate_kbps, target_fps)) = plan.secondary_display_budget() {
            cfg.bitrate_kbps = bitrate_kbps;
            cfg.target_fps = target_fps;
        } else {
            cfg.bitrate_kbps = 0;
            cfg.target_fps = total.target_fps;
        }
    }

    /// Any active secondary display should lift the idle freeze; a secondary display already paused
    /// by budget produces no keepalive frames and must not block the primary display's IdleHold.
    pub fn all_idle<'a>(&self, others: impl Iterator<Item = &'a HostMediaRunner>) -> bool {
        let idle = self
            .primary
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(HostMediaRunner::is_in_keepalive);
        all_displays_idle(
            idle,
            others
                .filter(|runner| !runner.is_budget_paused())
                .map(HostMediaRunner::is_in_keepalive),
        )
    }

    /// After the primary display runner is replaced or its config written back, the old cache is
    /// invalidated, forcing the next round to send the current share to the authoritative primary
    /// instance.
    ///
    /// Design constraint: only the "already applied" fact is cleared, without changing the
    /// connection total; even when the old and new config values match they must be delivered to
    /// the new instance again.
    pub fn invalidate_applied(&self) {
        *self.applied.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Budget reconfiguration entry for old callers, keeping the historical convention of primary
    /// display `display_id = 0`.
    pub fn rebalance<'a>(
        &self,
        others: impl ExactSizeIterator<Item = (u16, &'a HostMediaRunner, &'a mut EncoderConfig)>,
    ) {
        let _ = self.rebalance_with_primary(0, others);
    }

    /// For old callers: every secondary display is eligible for activation, behaving the same as
    /// the original authoritative primary reconfiguration.
    pub fn rebalance_with_primary<'a>(
        &self,
        primary_display_id: u16,
        others: impl ExactSizeIterator<Item = (u16, &'a HostMediaRunner, &'a mut EncoderConfig)>,
    ) -> DisplayBudgetAssignment {
        self.rebalance_with_primary_and_eligibility(
            primary_display_id,
            others.map(|(display_id, runner, current)| (display_id, runner, current, true)),
        )
    }

    /// Reconfigures by the real primary display ID and per-secondary-display eligibility, returning
    /// the authoritative allocation snapshot shared by the encode and send sides.
    ///
    /// Design constraint: secondary displays with `eligible = false` are excluded before computing
    /// the plan, paused directly without triggering a resume IDR;
    /// active slots and bitrate are only allocated to the remaining eligible secondary displays, so
    /// a stream pending rebuild cannot occupy a slot and then have its pause state rolled back at
    /// the host layer.
    pub fn rebalance_with_primary_and_eligibility<'a>(
        &self,
        primary_display_id: u16,
        others: impl ExactSizeIterator<Item = (u16, &'a HostMediaRunner, &'a mut EncoderConfig, bool)>,
    ) -> DisplayBudgetAssignment {
        let mut sorted: Vec<_> = others.collect();
        sorted.sort_by_key(|(display_id, _, _, _)| *display_id);
        let mut unique: Vec<(u16, &HostMediaRunner, &mut EncoderConfig, bool)> =
            Vec::with_capacity(sorted.len());
        for (display_id, runner, current, eligible) in sorted {
            let duplicate = display_id == primary_display_id
                || unique
                    .iter()
                    .any(|(existing_id, _, _, _)| *existing_id == display_id);
            if duplicate {
                runner.set_budget_paused(true);
                continue;
            }
            unique.push((display_id, runner, current, eligible));
        }

        let mut eligible_others: Vec<(u16, &HostMediaRunner, &mut EncoderConfig)> =
            Vec::with_capacity(unique.len());
        let mut paused_display_ids = Vec::new();
        for (display_id, runner, current, eligible) in unique {
            if eligible {
                eligible_others.push((display_id, runner, current));
            } else {
                runner.set_budget_paused(true);
                paused_display_ids.push(display_id);
            }
        }

        let total = self.total.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let plan = plan_display_budgets(
            total.bitrate_kbps,
            eligible_others.len() + 1,
            total.target_fps,
        );
        let mut assignment = DisplayBudgetAssignment {
            total_bitrate_kbps: total.bitrate_kbps,
            primary_display_id,
            active_display_ids: vec![primary_display_id],
            paused_display_ids,
            primary_bitrate_kbps: plan.primary_bitrate_kbps,
            secondary_bitrate_kbps: plan.secondary_bitrate_kbps,
        };
        let mut primary_cfg = total.clone();
        primary_cfg.bitrate_kbps = plan.primary_bitrate_kbps;
        primary_cfg.target_fps = plan.primary_fps;
        let mut applied = self.applied.lock().unwrap_or_else(|p| p.into_inner());
        if applied.as_ref() != Some(&primary_cfg)
            && let Some(primary) = self
                .primary
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
        {
            match primary.reconfigure(primary_cfg.clone()) {
                Ok(()) => *applied = Some(primary_cfg.clone()),
                Err(err) => tracing::warn!(%err, "主屏预算更新失败"),
            }
        }

        for (index, (display_id, runner, current)) in eligible_others.into_iter().enumerate() {
            let active_budget = if index < plan.active_secondary_count {
                plan.secondary_display_budget()
            } else {
                None
            };
            if let Some((bitrate_kbps, target_fps)) = active_budget {
                let mut next = (*current).clone();
                next.bitrate_kbps = bitrate_kbps;
                next.target_fps = target_fps;
                let reconfigure_failed = if next != *current {
                    match runner.reconfigure(next.clone()) {
                        Ok(()) => {
                            *current = next;
                            false
                        }
                        Err(err) => {
                            tracing::warn!(%err, display_id, "副屏预算更新失败，暂停该流等待下轮重试");
                            true
                        }
                    }
                } else {
                    false
                };
                if reconfigure_failed {
                    runner.set_budget_paused(true);
                    assignment.paused_display_ids.push(display_id);
                    continue;
                }
                runner.set_budget_paused(false);
                assignment.active_display_ids.push(display_id);
            } else {
                runner.set_budget_paused(true);
                current.bitrate_kbps = 0;
                current.target_fps = total.target_fps;
                assignment.paused_display_ids.push(display_id);
            }
        }
        assignment.paused_display_ids.sort_unstable();
        assignment.paused_display_ids.dedup();
        assignment
    }
}
