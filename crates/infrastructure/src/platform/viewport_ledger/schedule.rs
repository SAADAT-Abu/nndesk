//! 计时类还原：切窗防抖、断网宽限、显式还原与到期轮询，全部由注入的毫秒时间驱动。
//!
//! @author kongweiguang

use super::{
    ViewportLedger,
    backend::WindowFitBackend,
    model::{IMMEDIATE_RESTORE_GRACE_MS, MAX_DISCONNECT_GRACE_MS},
    restore::{RestoreOutcome, restore_record},
};
use crate::error::InfraError;

/// 一批还原的结果清单，按窗口句柄升序。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub entries: Vec<(u64, RestoreOutcome)>,
}

impl RestoreReport {
    /// 统计某类结论的数量，便于上层打点与测试断言。
    pub fn count(&self, predicate: impl Fn(&RestoreOutcome) -> bool) -> usize {
        self.entries.iter().filter(|(_, o)| predicate(o)).count()
    }

    /// 是否没有任何窗口被处理。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 控制端断开后的处理结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectOutcome {
    /// 没有需要还原的窗口，也没有活动目标。
    Nothing,
    /// 已进入宽限期，到期后由 `poll` 整体还原；期内重连调用 `on_reconnect` 取消。
    Scheduled { deadline_ms: u64 },
    /// 宽限期不超过 50ms，已立即还原。
    RestoredNow(RestoreReport),
}

impl ViewportLedger {
    /// 更新当前目标窗口并安排旧窗口还原。
    ///
    /// 非目标窗口默认走 1.5s 防抖（已在等待的不重置，避免连续切窗把还原无限推迟）；
    /// `defer_restore` 为真（等断开再还原）时则取消它们的防抖。新目标自身的待还原一律取消。
    pub fn set_active_target(&mut self, target: Option<u64>, defer_restore: bool, now_ms: u64) {
        self.active_target = target;
        self.grace_deadline_ms = None;
        if let Some(id) = target {
            self.pending_switch.remove(&id);
        }
        let others: Vec<u64> = self
            .records
            .keys()
            .copied()
            .filter(|id| Some(*id) != target)
            .collect();
        for id in others {
            if defer_restore {
                self.pending_switch.remove(&id);
            } else {
                let deadline = now_ms.saturating_add(self.config.switch_debounce_ms);
                self.pending_switch.entry(id).or_insert(deadline);
            }
        }
    }

    /// 控制端断开：进入宽限期（`None` 用配置默认值，上限 120s）；宽限不超过 50ms 视为立即还原。
    pub fn on_disconnect(
        &mut self,
        backend: &dyn WindowFitBackend,
        now_ms: u64,
        grace_ms: Option<u64>,
    ) -> Result<DisconnectOutcome, InfraError> {
        self.guard_mutation()?;
        if self.active_target.is_none() && self.records.is_empty() {
            return Ok(DisconnectOutcome::Nothing);
        }
        let grace = grace_ms
            .unwrap_or(self.config.default_grace_ms)
            .min(MAX_DISCONNECT_GRACE_MS);
        if grace <= IMMEDIATE_RESTORE_GRACE_MS {
            self.grace_deadline_ms = None;
            return self
                .restore_all(backend, now_ms)
                .map(DisconnectOutcome::RestoredNow);
        }
        let deadline_ms = now_ms.saturating_add(grace);
        self.grace_deadline_ms = Some(deadline_ms);
        Ok(DisconnectOutcome::Scheduled { deadline_ms })
    }

    /// 控制端在宽限期内重连：取消整体还原。
    pub fn on_reconnect(&mut self) {
        self.grace_deadline_ms = None;
        self.app_restore = None;
        self.app_restore_exhausted = false;
    }

    /// 会话退出后沿用账本轮询，限制恢复期限并保留未能安全还原的记录。
    pub fn schedule_app_restore(&mut self, now_ms: u64) {
        self.active_target = None;
        self.pending_switch.clear();
        self.grace_deadline_ms = None;
        self.app_restore = Some((now_ms, now_ms.saturating_add(MAX_DISCONNECT_GRACE_MS)));
        self.app_restore_exhausted = false;
    }

    /// 宽限期到期时刻（若有）。
    pub fn grace_deadline_ms(&self) -> Option<u64> {
        self.grace_deadline_ms
    }

    /// 驱动到期计时：先处理宽限整体还原，再处理到期的切窗防抖还原。
    ///
    /// 防抖到期时若该窗口重新成为目标则放弃还原；交接冻结期不做任何事，防止与接手方抢还原。
    pub fn poll(
        &mut self,
        backend: &dyn WindowFitBackend,
        now_ms: u64,
    ) -> Result<RestoreReport, InfraError> {
        if self.handoff.is_some() {
            return Ok(RestoreReport::default());
        }
        if let Some((next, deadline)) = self.app_restore {
            if now_ms >= deadline {
                self.app_restore = None;
                self.app_restore_exhausted = true;
                return Ok(RestoreReport::default());
            }
            if now_ms >= next {
                let report = self.restore_all(backend, now_ms)?;
                self.app_restore = (!self.is_empty())
                    .then_some((now_ms.saturating_add(300).min(deadline), deadline));
                return Ok(report);
            }
            return Ok(RestoreReport::default());
        }
        if self.grace_deadline_ms.is_some_and(|d| now_ms >= d) {
            self.grace_deadline_ms = None;
            return self.restore_all(backend, now_ms);
        }
        let due: Vec<u64> = self
            .pending_switch
            .iter()
            .filter(|(_, deadline)| now_ms >= **deadline)
            .map(|(id, _)| *id)
            .collect();
        let mut report = RestoreReport::default();
        for id in due {
            self.pending_switch.remove(&id);
            if self.active_target == Some(id) {
                continue;
            }
            if let Some(outcome) = self.restore_window(backend, id, now_ms)? {
                report.entries.push((id, outcome));
            }
        }
        Ok(report)
    }

    /// 立即还原单个窗口（如目标窗口即将关闭）；窗口无记录返回 `None`。
    ///
    /// 先还原再删记录：中途崩溃时记录仍在盘上，冷启动会重试；失败结论保留记录供稍后重试。
    pub fn restore_window(
        &mut self,
        backend: &dyn WindowFitBackend,
        window_id: u64,
        now_ms: u64,
    ) -> Result<Option<RestoreOutcome>, InfraError> {
        self.guard_mutation()?;
        self.ensure_current_owner()?;
        self.pending_switch.remove(&window_id);
        let Some(mut record) = self.records.get(&window_id).cloned() else {
            return Ok(None);
        };
        let outcome = restore_record(backend, &mut record, self.config.drift_threshold);
        if outcome.is_settled() {
            self.records.remove(&window_id);
        } else {
            self.records.insert(window_id, record);
        }
        self.persist(now_ms)?;
        Ok(Some(outcome))
    }

    /// 还原全部窗口并清空目标与计时器（会话结束/强制还原/宽限到期）。
    pub fn restore_all(
        &mut self,
        backend: &dyn WindowFitBackend,
        now_ms: u64,
    ) -> Result<RestoreReport, InfraError> {
        self.guard_mutation()?;
        self.ensure_current_owner()?;
        self.active_target = None;
        self.grace_deadline_ms = None;
        self.pending_switch.clear();
        let ids: Vec<u64> = self.records.keys().copied().collect();
        let mut report = RestoreReport::default();
        for id in ids {
            let Some(mut record) = self.records.get(&id).cloned() else {
                continue;
            };
            let outcome = restore_record(backend, &mut record, self.config.drift_threshold);
            if outcome.is_settled() {
                self.records.remove(&id);
            } else {
                self.records.insert(id, record);
            }
            report.entries.push((id, outcome));
        }
        self.persist(now_ms)?;
        Ok(report)
    }
}
