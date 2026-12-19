//! ScreenCaptureKit 光标配置的跨平台纯 Rust 状态机，供原生适配器与回归测试共享。
//!
//! @author kongweiguang

use nndesk_domain::CursorCaptureMode;

/// SCK 光标配置的已提交形态、句柄代次、不确定隔离状态与恢复确认 epoch。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SckCursorConfigState {
    committed_mode: CursorCaptureMode,
    indeterminate: bool,
    /// 最近分配的 Objective-C 句柄代次；创建后即使启动失败也不会回退。
    handle_generation: u64,
    /// `epoch` 所属的已确认句柄代次，避免把新句柄的 epoch 与旧句柄比较。
    confirmed_handle_generation: u64,
    handle_created: bool,
    handle_allocation_pending: bool,
    epoch: u64,
    recovery_confirmed: bool,
}

impl SckCursorConfigState {
    /// 以已确认形态、初始句柄代次 1 和原生初始 epoch 1 构造状态。
    pub const fn new(mode: CursorCaptureMode) -> Self {
        Self {
            committed_mode: mode,
            indeterminate: false,
            handle_generation: 1,
            confirmed_handle_generation: 1,
            handle_created: false,
            handle_allocation_pending: false,
            epoch: 1,
            recovery_confirmed: false,
        }
    }

    /// 返回最后确认的光标形态。
    pub const fn committed_mode(&self) -> CursorCaptureMode {
        self.committed_mode
    }

    /// 返回最近分配的 Objective-C 句柄代次。
    pub const fn handle_generation(&self) -> u64 {
        self.handle_generation
    }

    /// 返回最近确认的原生配置 epoch；其比较范围仅限 `confirmed_handle_generation`。
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// 登记一次新 Objective-C 句柄分配；首次使用代次 1，后续分配严格递增。
    /// 启动失败也消耗代次，防止下次启动复用尚未确认的 epoch 空间。
    pub fn allocate_handle_generation(&mut self) -> u64 {
        if self.handle_created {
            self.handle_generation = self.handle_generation.saturating_add(1);
        }
        self.handle_created = true;
        self.handle_allocation_pending = true;
        self.recovery_confirmed = false;
        self.handle_generation
    }

    /// 启动失败时结束待确认分配，保留已消耗代次并继续隔离旧状态。
    pub fn cancel_handle_allocation(&mut self) {
        self.handle_allocation_pending = false;
        self.recovery_confirmed = false;
    }

    /// 查询当前是否处于不确定隔离状态。
    pub const fn is_indeterminate(&self) -> bool {
        self.indeterminate
    }

    /// 兼容入口：只同步当前已确认句柄，待分配或代次不匹配时拒绝确认。
    pub fn sync_native(
        &mut self,
        mode: CursorCaptureMode,
        indeterminate: bool,
        native_epoch: u64,
    ) -> bool {
        self.sync_native_for_handle(
            self.confirmed_handle_generation,
            mode,
            indeterminate,
            native_epoch,
        )
    }

    /// 同步指定句柄的原生查询结果；陈旧或尚未确认的句柄代次不得修改当前状态。
    /// 同一句柄内恢复仍要求 `native_epoch > self.epoch`。
    pub fn sync_native_for_handle(
        &mut self,
        handle_generation: u64,
        mode: CursorCaptureMode,
        indeterminate: bool,
        native_epoch: u64,
    ) -> bool {
        if self.handle_allocation_pending
            || handle_generation != self.handle_generation
            || handle_generation != self.confirmed_handle_generation
        {
            return false;
        }
        self.sync_native_current(mode, indeterminate, native_epoch)
    }

    /// 确认新 Objective-C 句柄已启动并显式应用 `committed_mode`。
    /// 新句柄的原生 epoch 允许从 1 重新开始；首次启动不产生迁移，真实替换会设置一次性
    /// 恢复确认，供 media runner 推进全新 capture epoch 并发布 fresh boundary。
    /// 返回是否接受本次句柄转换；重复、陈旧或同句柄冒充替换均返回 `false`。
    pub fn on_handle_replaced(
        &mut self,
        new_handle_generation: u64,
        native_epoch: u64,
        committed_mode: CursorCaptureMode,
    ) -> bool {
        let initial = !self.handle_created
            && new_handle_generation == self.handle_generation
            && new_handle_generation == self.confirmed_handle_generation;
        let allocated = self.handle_allocation_pending
            && new_handle_generation == self.handle_generation
            && new_handle_generation >= self.confirmed_handle_generation;
        let direct_replacement = new_handle_generation > self.handle_generation;
        if native_epoch == 0 || !(initial || allocated || direct_replacement) {
            return false;
        }

        let replacement =
            new_handle_generation != self.confirmed_handle_generation || self.indeterminate;
        self.handle_created = true;
        self.handle_allocation_pending = false;
        self.handle_generation = new_handle_generation;
        self.confirmed_handle_generation = new_handle_generation;
        self.epoch = native_epoch;
        self.committed_mode = committed_mode;
        self.indeterminate = false;
        self.recovery_confirmed = replacement;
        true
    }

    /// 当前已确认句柄内的原生状态转换；隔离解除仍必须严格推进 epoch。
    fn sync_native_current(
        &mut self,
        mode: CursorCaptureMode,
        indeterminate: bool,
        native_epoch: u64,
    ) -> bool {
        if indeterminate {
            self.mark_indeterminate();
            return false;
        }
        let recovering = self.indeterminate;
        if recovering && native_epoch <= self.epoch {
            // 同句柄尚未提供新 epoch，不能把仍可能混模的采样重新放行。
            return false;
        }
        self.committed_mode = mode;
        self.indeterminate = false;
        self.epoch = self.epoch.max(native_epoch);
        if recovering {
            self.recovery_confirmed = true;
        }
        recovering
    }

    /// 提交超时后进入隔离，并清除可能残留的旧恢复确认。
    pub fn mark_indeterminate(&mut self) {
        self.indeterminate = true;
        self.recovery_confirmed = false;
    }

    /// 无活动原生句柄时只更新后续建流使用的形态，不伪装原生配置已经确认。
    pub fn confirm_detached(&mut self, mode: CursorCaptureMode) {
        debug_assert!(!self.indeterminate);
        self.committed_mode = mode;
        self.recovery_confirmed = false;
    }

    /// 原子取出并清除恢复或替换确认，确保 runner 只为每次确认推进一次 media epoch。
    pub fn take_recovery_confirmation(&mut self) -> bool {
        std::mem::take(&mut self.recovery_confirmed)
    }

    /// 隔离期间禁止接受任何视频采样。
    pub const fn should_accept_sample(&self) -> bool {
        !self.indeterminate
    }

    /// 只有已确认且目标与当前形态相同时才允许无操作短路。
    pub fn should_short_circuit(&self, target: CursorCaptureMode) -> bool {
        !self.indeterminate && self.committed_mode == target
    }
}
