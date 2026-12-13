//! 就地改窗流程：Write-Ahead 建档 → 漂移让权 → 意图落盘 → 改矩形 → 回读落位 → 字号注入。
//!
//! @author kongweiguang

use super::{
    ViewportLedger,
    backend::WindowFitBackend,
    model::{
        PlacedWindowRecord, WindowRect, WindowState, ZOOM_STEP_MAX, ZOOM_STEP_MIN, exceeds_drift,
    },
};
use crate::error::InfraError;

/// 一次改窗请求：目标矩形与可选的字号步数（绝对值，相对原始字号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FitRequest {
    pub window_id: u64,
    pub target: WindowRect,
    /// `Some(n)` 表示期望注入后的累计字号步数；`None` 表示不处理字号。
    pub zoom_steps: Option<i32>,
}

/// 改窗结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitOutcome {
    /// 已改到目标并落盘；`settled` 是回读到的真实矩形（可能受窗口最小尺寸约束而偏离目标）。
    Fitted { settled: WindowRect },
    /// 用户手动改过该窗口，账本已让出控制权，未做任何改动。
    YieldedToUser,
    /// 窗口已不存在。
    WindowGone,
}

impl ViewportLedger {
    /// 就地改窗：首次改动前必须 Write-Ahead 落盘，落盘失败直接返回错误且不碰窗口。
    ///
    /// 设计取舍：
    /// - 建档时若窗口处于最大化/最小化，先落盘（记录最大化矩形），再恢复普通态并把原矩形刷新为普通态矩形，
    ///   这样任一阶段崩溃都能还原，且最终记录的是用户真正可见的普通态位置；
    /// - 改矩形前先把「落位意图」（目标尺寸）落盘，改失败则回滚内存并尽力回写，避免残留的错误落位尺寸被误判为漂移；
    /// - 改矩形后回读真实尺寸覆盖落位尺寸，窗口最小尺寸等约束不会被当成用户手动调整。
    pub fn fit_window(
        &mut self,
        backend: &dyn WindowFitBackend,
        request: &FitRequest,
        now_ms: u64,
    ) -> Result<FitOutcome, InfraError> {
        self.guard_mutation()?;
        let id = request.window_id;
        self.ensure_current_owner()?;
        let Some(state) = backend.window_state(id)? else {
            return Ok(FitOutcome::WindowGone);
        };

        self.grace_deadline_ms = None;
        self.app_restore = None;
        self.app_restore_exhausted = false;
        self.pending_switch.remove(&id);
        self.active_target = Some(id);

        if self.records.contains_key(&id) {
            self.detect_drift(id, &state, now_ms)?;
        } else {
            self.write_ahead_new_record(backend, id, &state, now_ms)?;
        }
        if self.records.get(&id).is_some_and(|r| r.user_overridden) {
            return Ok(FitOutcome::YieldedToUser);
        }

        let settled = self.place_geometry(backend, id, request.target, now_ms)?;
        if let Some(desired) = request.zoom_steps {
            self.apply_zoom(backend, id, desired, now_ms)?;
        }
        Ok(FitOutcome::Fitted { settled })
    }

    /// 已有记录时检测漂移：未最小化且尺寸偏离落位尺寸超阈值则置 `user_overridden` 并落盘。
    fn detect_drift(
        &mut self,
        id: u64,
        state: &WindowState,
        now_ms: u64,
    ) -> Result<(), InfraError> {
        let threshold = self.config.drift_threshold;
        let Some(record) = self.records.get_mut(&id) else {
            return Ok(());
        };
        if record.user_overridden || state.minimized || record.pid != 0 && record.pid != state.pid {
            return Ok(());
        }
        if exceeds_drift(record, state.rect, threshold) {
            record.user_overridden = true;
            record.updated_at_ms = now_ms;
            self.persist(now_ms)?;
        }
        Ok(())
    }

    /// 首次接管窗口：先落盘原窗口信息；落盘失败回滚内存并返回错误，窗口保持原样。
    fn write_ahead_new_record(
        &mut self,
        backend: &dyn WindowFitBackend,
        id: u64,
        state: &WindowState,
        now_ms: u64,
    ) -> Result<(), InfraError> {
        let record = PlacedWindowRecord {
            app_identity: self.pending_identity.clone(),
            window_id: id,
            pid: state.pid,
            original_rect: state.rect,
            was_maximized: state.maximized,
            was_minimized: state.minimized,
            applied_zoom_steps: 0,
            placed_x: state.rect.x,
            placed_y: state.rect.y,
            has_placed_position: false,
            placed_width: state.rect.width,
            placed_height: state.rect.height,
            has_placed_geometry: false,
            user_overridden: false,
            recorded_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        self.records.insert(id, record);
        if let Err(error) = self.persist(now_ms) {
            self.records.remove(&id);
            return Err(error);
        }
        if state.maximized || state.minimized {
            backend.restore_normal(id)?;
            if let Some(normal) = backend.window_state(id)?
                && !normal.maximized
                && !normal.minimized
                && normal.rect.width > 0
                && normal.rect.height > 0
                && let Some(record) = self.records.get_mut(&id)
            {
                record.original_rect = normal.rect;
                record.placed_x = normal.rect.x;
                record.placed_y = normal.rect.y;
                record.placed_width = normal.rect.width;
                record.placed_height = normal.rect.height;
                record.updated_at_ms = now_ms;
                self.persist(now_ms)?;
            }
        }
        Ok(())
    }

    /// 先落盘完整矩形，再以系统实际落位覆盖，避免边界吸附被误认为用户平移。
    fn place_geometry(
        &mut self,
        backend: &dyn WindowFitBackend,
        id: u64,
        target: WindowRect,
        now_ms: u64,
    ) -> Result<WindowRect, InfraError> {
        let previous = self.records.get(&id).cloned();
        if let Some(record) = self.records.get_mut(&id) {
            record.placed_x = target.x;
            record.placed_y = target.y;
            record.has_placed_position = true;
            record.placed_width = target.width;
            record.placed_height = target.height;
            record.has_placed_geometry = true;
            record.updated_at_ms = now_ms;
        }
        if let Err(error) = self.persist(now_ms) {
            self.rollback(id, previous, now_ms, false);
            return Err(error);
        }
        if let Err(error) = backend.set_rect(id, target) {
            self.rollback(id, previous, now_ms, true);
            return Err(error);
        }
        let settled = backend.window_state(id)?.map_or(target, |state| state.rect);
        if let Some(record) = self.records.get_mut(&id) {
            record.placed_x = settled.x;
            record.placed_y = settled.y;
            record.placed_width = settled.width;
            record.placed_height = settled.height;
            record.updated_at_ms = now_ms;
        }
        self.persist(now_ms)?;
        Ok(settled)
    }

    /// 注入字号：先把期望步数落盘再发送按键，发送失败回滚记录，保证账本步数不超前于真实状态。
    fn apply_zoom(
        &mut self,
        backend: &dyn WindowFitBackend,
        id: u64,
        desired: i32,
        now_ms: u64,
    ) -> Result<(), InfraError> {
        let desired = desired.clamp(ZOOM_STEP_MIN, ZOOM_STEP_MAX);
        let previous = self.records.get(&id).cloned();
        let Some(record) = self.records.get_mut(&id) else {
            return Ok(());
        };
        let diff = desired - record.applied_zoom_steps;
        if diff == 0 {
            return Ok(());
        }
        record.applied_zoom_steps = desired;
        record.updated_at_ms = now_ms;
        if let Err(error) = self.persist(now_ms) {
            self.rollback(id, previous, now_ms, false);
            return Err(error);
        }
        if let Err(error) = backend.send_zoom_steps(id, diff) {
            self.rollback(id, previous, now_ms, true);
            return Err(error);
        }
        Ok(())
    }

    /// 回滚内存记录到改动前；`rewrite` 为真时尽力回写磁盘（失败仅告警，因为原始记录已在盘上）。
    fn rollback(
        &mut self,
        id: u64,
        previous: Option<PlacedWindowRecord>,
        now_ms: u64,
        rewrite: bool,
    ) {
        match previous {
            Some(record) => {
                self.records.insert(id, record);
            }
            None => {
                self.records.remove(&id);
            }
        }
        if rewrite && let Err(error) = self.persist(now_ms) {
            tracing::warn!(error = %error, window_id = id, "回滚视口账本记录时回写失败");
        }
    }
}
