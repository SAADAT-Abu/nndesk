//! 原生系统光标可见性状态机与进程级恢复协调器（P2-01/P2-02）：
//! - 每桥接自有声明 `NativeCursorVisibilityState`：管理本桥接是否持有活动隐藏声明、
//!   `set_local_cursor_hidden` 的隐藏重新获取作废与释放先退役声明语义；
//! - 进程级共享协调器 `SharedNativeCursorRestoreCoordinator`：持有挂起恢复标志与有界重试
//!   任务槽，生命周期独立于任何单个 `DesktopSessionBridge`——桥接销毁绝不取消仍在进行的
//!   恢复重试，直至 OS 确认光标恢复可见（或新隐藏声明接管作废）。
//!
//! 设计：仅依赖 `NativeCursorRestoreRuntime` 抽象（线程直执判断、进程持有者计数、
//! 原生同步执行与结果槽、GUI 派发与重试任务启动）。生产走真实 OS 同步与
//! `WindowCommand::SyncSystemCursorVisibility`，测试注入可控适配器与独立的共享协调器，
//! 生产与测试共用同一套状态机与协调器。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio_util::sync::CancellationToken;

/// 原生光标恢复有界重试默认最大 ticks 数。
pub const DEFAULT_MAX_NATIVE_RESTORE_RETRY_TICKS: u32 = 20;
/// 原生光标恢复默认重试间隔（每次派发 GUI 线程同步）。
pub const DEFAULT_NATIVE_RESTORE_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// 原生光标可见性执行环境适配器（P2-01）：
/// 生产走真实 OS/窗口命令，测试注入可控实现。
pub trait NativeCursorRestoreRuntime: Send + Sync {
    /// 当前线程是否可直接同步执行原生调用（GUI 主线程）。
    fn is_direct_thread(&self) -> bool;

    /// 进程级隐藏持有者计数 `+1`，返回**递增前**的值（`0` 表示本次为第一个持有者）。
    fn increment_owners(&self) -> usize;

    /// 进程级隐藏持有者计数 `-1`（饱和到 0），返回**递减前**的值（`1` 表示已归零）。
    fn decrement_owners(&self) -> usize;

    /// 进程级当前隐藏持有者计数。
    fn owner_count(&self) -> usize;

    /// 返回最近一次原生隐藏是否已确认失败。
    fn hide_failed(&self) -> bool;

    /// 在当前线程执行一次原生可见性同步并**记录结果槽**（分配新的单调序号），
    /// 返回真实成功与否。
    fn execute_sync_direct(&self) -> bool;

    /// 向 GUI 线程派发一次异步 `SyncSystemCursorVisibility` 命令；
    /// 入队成功返回 `true`（不代表 OS 已确认）。
    fn dispatch_gui_sync(&self) -> bool;

    /// 读取最近一次原生可见性执行结果 `(should_hide, succeeded, sequence)`。
    fn last_result(&self) -> Option<(bool, bool, u64)>;

    /// 分配下一个单调递增序号（每次原生执行前调用）。
    fn next_sequence(&self) -> u64;

    /// 启动有界重试任务（生产：tokio 定时循环；测试：手动驱动同一状态机）。
    fn spawn_restore_retry(
        &self,
        coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
        generation: u64,
        cancel: CancellationToken,
        min_result_seq: u64,
    );
}

/// 重试任务单步结果（P2-01）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestoreRetryStep {
    /// 已接受 `seq > min_result_seq` 的恢复成功结果并清除挂起标志，任务应退出。
    Restored,
    /// 仍挂起：已派发一次新的 GUI 同步，任务应等待下一间隔后继续。
    Dispatched,
    /// 无需继续（已清除挂起、取消、被超越、派发失败或超过最大 ticks）。
    Stop,
}

/// 进程级（或测试注入实例）共享的原生光标恢复协调器。
///
/// 生命周期独立于任何单个 `DesktopSessionBridge`：当最后一个窗口桥接释放隐藏声明并
/// 遭遇 OS 恢复失败时，挂起恢复标志与有界重试任务归本协调器所有；桥接销毁绝不取消
/// 仍在进行的重试，直至 OS 确认光标恢复可见（或新的隐藏声明作废）。
pub struct SharedNativeCursorRestoreCoordinator {
    runtime: Arc<dyn NativeCursorRestoreRuntime>,
    pending_native_cursor_restore: AtomicBool,
    retry_cancel_slot: Mutex<Option<(u64, CancellationToken)>>,
    retry_generation: AtomicU64,
    max_retry_ticks: u32,
}

impl SharedNativeCursorRestoreCoordinator {
    /// 以默认重试上限构造共享协调器。
    pub fn new(runtime: Arc<dyn NativeCursorRestoreRuntime>) -> Arc<Self> {
        Self::with_max_retry_ticks(runtime, DEFAULT_MAX_NATIVE_RESTORE_RETRY_TICKS)
    }

    /// 以指定重试上限构造共享协调器（测试可缩短上限验证耗尽路径）。
    pub fn with_max_retry_ticks(
        runtime: Arc<dyn NativeCursorRestoreRuntime>,
        max_retry_ticks: u32,
    ) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            pending_native_cursor_restore: AtomicBool::new(false),
            retry_cancel_slot: Mutex::new(None),
            retry_generation: AtomicU64::new(0),
            max_retry_ticks,
        })
    }

    /// 返回原生光标恢复是否仍有未确认的挂起标志。
    pub fn has_pending_native_cursor_restore(&self) -> bool {
        self.pending_native_cursor_restore.load(Ordering::Acquire)
    }

    /// 当前是否已安装重试任务槽位。
    pub fn has_active_retry_slot(&self) -> bool {
        self.retry_cancel_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// 返回本协调器的重试上限 ticks。
    pub fn max_retry_ticks(&self) -> u32 {
        self.max_retry_ticks
    }

    /// 当前重试槽位是否仍指向指定任务代次且未被取消。
    ///
    /// 新隐藏声明会清空槽位并取消旧令牌，使被超越的旧重试任务再也无法通过本校验。
    pub fn is_retry_generation_current(&self, generation: u64) -> bool {
        self.retry_cancel_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|(active_generation, cancel)| {
                *active_generation == generation && !cancel.is_cancelled()
            })
    }

    /// 显式作废当前挂起恢复与进行中的重试任务（任一桥接重新获取隐藏声明时调用）。
    ///
    /// 取消当前重试令牌并清空槽位，使旧代次任务被 generation 校验拒绝；
    /// 清除挂起恢复标志，避免旧重试在新隐藏声明之上意外还原光标。
    pub fn supersede_pending_restore(&self) {
        self.cancel_native_restore_retry();
        self.pending_native_cursor_restore
            .store(false, Ordering::Release);
    }

    /// 若槽位仍指向指定任务代次则清理（退役任务绝不清理更新任务的槽位）。
    pub fn clear_retry_slot_if_matches(&self, generation: u64) {
        let mut slot = self
            .retry_cancel_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if slot.as_ref().is_some_and(|(g, _)| *g == generation) {
            *slot = None;
        }
    }

    /// 取消正在进行的原生光标恢复重试任务（恢复成功或新隐藏接管时调用）。
    pub fn cancel_native_restore_retry(&self) {
        if let Some((_generation, cancel)) = self
            .retry_cancel_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            cancel.cancel();
        }
    }

    /// 挂起恢复期间再次请求恢复：直执线程先尝试一次真实同步；
    /// 仅当全局计数已归零且 OS 确认可见时才清除挂起并取消重试；
    /// 否则确保有界重试已调度，并返回 `false` 直到原生恢复真正成功。
    fn attempt_pending_restore(self: &Arc<Self>) -> bool {
        if self.runtime.is_direct_thread() {
            let confirmed = self.runtime.execute_sync_direct();
            if confirmed && self.runtime.owner_count() == 0 {
                self.pending_native_cursor_restore
                    .store(false, Ordering::Release);
                self.cancel_native_restore_retry();
                return true;
            }
        }
        self.schedule_native_restore_retry();
        false
    }

    /// 在全局计数归零后执行一次原生恢复（直执同步或非 GUI 线程派发）。
    ///
    /// 只有全局计数归零且 OS 确认显显示成功才清除挂起标志；失败则置位挂起
    /// 并调度有界重试（挂起与重试由本进程级协调器持有，不随桥接销毁取消）。
    fn execute_native_restore(self: &Arc<Self>) -> bool {
        if self.runtime.is_direct_thread() {
            let confirmed = self.runtime.execute_sync_direct();
            if confirmed && self.runtime.owner_count() == 0 {
                self.pending_native_cursor_restore
                    .store(false, Ordering::Release);
                self.cancel_native_restore_retry();
                return true;
            }
            self.pending_native_cursor_restore
                .store(true, Ordering::Release);
            self.schedule_native_restore_retry();
            return false;
        }
        // 非 GUI 线程：派发命令到 GUI 线程，入队不等于确认。
        let dispatched = self.runtime.dispatch_gui_sync();
        if dispatched {
            self.pending_native_cursor_restore
                .store(true, Ordering::Release);
            self.schedule_native_restore_retry();
            return false;
        }
        // 派发失败（通道已关闭或无通道）：直接在当前线程尝试同步恢复。
        let confirmed = self.runtime.execute_sync_direct();
        if confirmed && self.runtime.owner_count() == 0 {
            self.pending_native_cursor_restore
                .store(false, Ordering::Release);
            return true;
        }
        self.pending_native_cursor_restore
            .store(true, Ordering::Release);
        self.schedule_native_restore_retry();
        false
    }

    /// 调度有界原生恢复重试任务（P2-01 Bug B）。
    ///
    /// 关键：在失败恢复之后、派发新的 GUI 重试命令之前捕获单调基线
    /// `min_result_seq = next_sequence()`。所有上一轮遗留结果（`seq <= min_result_seq`）
    /// 都无法满足本轮完成判定，杜绝旧成功结果假阳性清空本轮挂起标志。
    pub fn schedule_native_restore_retry(self: &Arc<Self>) {
        let generation = self.retry_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let cancel = {
            let mut slot = self
                .retry_cancel_slot
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if slot.is_some() {
                return;
            }
            let cancel = CancellationToken::new();
            *slot = Some((generation, cancel.clone()));
            cancel
        };
        let min_result_seq = self.runtime.next_sequence();
        self.runtime
            .spawn_restore_retry(Arc::clone(self), generation, cancel, min_result_seq);
    }

    /// 仅当全局计数归零且 `result.sequence > min_result_seq && !result.should_hide && result.succeeded`
    /// 时才清除挂起恢复标志（P2-01 的精确完成条件）。
    pub fn poll_restore_completion(&self, min_result_seq: u64) -> bool {
        if !self.pending_native_cursor_restore.load(Ordering::Acquire) {
            return false;
        }
        // 只有全局无任何隐藏持有者时才可能确认恢复可见。
        if self.runtime.owner_count() != 0 {
            return false;
        }
        let Some((should_hide, succeeded, sequence)) = self.runtime.last_result() else {
            return false;
        };
        if sequence > min_result_seq && !should_hide && succeeded {
            self.pending_native_cursor_restore
                .store(false, Ordering::Release);
            return true;
        }
        false
    }

    /// 重试任务单步推进：先校验取消/上限/**任务代次仍有效**/挂起，
    /// 再尝试接受新完成结果，必要时派发新的 GUI 同步。
    ///
    /// 被新的隐藏声明超越的旧任务代次在此立即 Stop，
    /// 绝不允许旧重试在新隐藏建立后执行恢复并揭开光标。
    pub fn retry_step(
        &self,
        min_result_seq: u64,
        generation: u64,
        cancel: &CancellationToken,
        tick: u32,
    ) -> RestoreRetryStep {
        if cancel.is_cancelled() || tick >= self.max_retry_ticks {
            return RestoreRetryStep::Stop;
        }
        if !self.is_retry_generation_current(generation) {
            return RestoreRetryStep::Stop;
        }
        if !self.pending_native_cursor_restore.load(Ordering::Acquire) {
            return RestoreRetryStep::Stop;
        }
        if self.poll_restore_completion(min_result_seq) {
            return RestoreRetryStep::Restored;
        }
        if !self.runtime.dispatch_gui_sync() {
            return RestoreRetryStep::Stop;
        }
        RestoreRetryStep::Dispatched
    }
}

/// 单桥接层的原生光标可见性状态（P2-01/P2-02）。
///
/// 仅持有本桥接自己的活动隐藏声明；挂起恢复标志与重试任务槽率属于共享协调器，
/// 因此桥接销毁不会中断进程级恢复重试。
pub struct NativeCursorVisibilityState {
    runtime: Arc<dyn NativeCursorRestoreRuntime>,
    local_cursor_hidden: AtomicBool,
    coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
}

impl NativeCursorVisibilityState {
    /// 以默认重试上限构造单桥接状态（内部创建独立协调器，供单桥接测试）。
    pub fn new(runtime: Arc<dyn NativeCursorRestoreRuntime>) -> Arc<Self> {
        let coordinator = SharedNativeCursorRestoreCoordinator::new(Arc::clone(&runtime));
        Self::with_coordinator(runtime, coordinator)
    }

    /// 以指定的进程级/测试共享协调器构造单桥接状态。
    pub fn with_coordinator(
        runtime: Arc<dyn NativeCursorRestoreRuntime>,
        coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
    ) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            local_cursor_hidden: AtomicBool::new(false),
            coordinator,
        })
    }

    /// 返回共享恢复协调器（诊断与回归测试用）。
    pub fn coordinator(&self) -> &Arc<SharedNativeCursorRestoreCoordinator> {
        &self.coordinator
    }

    /// 返回当前是否已由本桥接隐藏本地系统光标。
    pub fn is_local_cursor_hidden(&self) -> bool {
        self.local_cursor_hidden.load(Ordering::Acquire)
    }

    /// 返回原生光标恢复是否仍有未确认的挂起标志（委托进程级协调器）。
    pub fn has_pending_native_cursor_restore(&self) -> bool {
        self.coordinator.has_pending_native_cursor_restore()
    }

    /// 返回共享协调器的重试上限 ticks。
    pub fn max_retry_ticks(&self) -> u32 {
        self.coordinator.max_retry_ticks()
    }

    /// 当前重试槽位是否仍指向指定任务代次且未被取消（委托共享协调器）。
    pub fn is_retry_generation_current(&self, generation: u64) -> bool {
        self.coordinator.is_retry_generation_current(generation)
    }

    /// 当前是否已安装重试任务槽位（供回归测试断言 RAII 清理）。
    pub fn has_active_retry_slot(&self) -> bool {
        self.coordinator.has_active_retry_slot()
    }

    /// 仅当全局计数归零且序号严格新于基线并确认可见时清除挂起（委托共享协调器）。
    pub fn poll_restore_completion(&self, min_result_seq: u64) -> bool {
        self.coordinator.poll_restore_completion(min_result_seq)
    }

    /// 重试任务单步推进（委托共享协调器）。
    pub fn retry_step(
        &self,
        min_result_seq: u64,
        generation: u64,
        cancel: &CancellationToken,
        tick: u32,
    ) -> RestoreRetryStep {
        self.coordinator
            .retry_step(min_result_seq, generation, cancel, tick)
    }

    /// 若槽位仍指向指定任务代次则清理（委托共享协调器）。
    pub fn clear_retry_slot_if_matches(&self, generation: u64) {
        self.coordinator.clear_retry_slot_if_matches(generation);
    }

    /// 取消正在进行的原生光标恢复重试任务（委托共享协调器；桥接销毁绝不调用）。
    pub fn cancel_native_restore_retry(&self) {
        self.coordinator.cancel_native_restore_retry();
    }

    /// 调度有界原生恢复重试（委托共享协调器）。
    pub fn schedule_native_restore_retry(self: &Arc<Self>) {
        self.coordinator.schedule_native_restore_retry();
    }

    /// 显式作废当前进程级挂起恢复与旧重试任务（委托共享协调器）。
    pub fn supersede_pending_restore(&self) {
        self.coordinator.supersede_pending_restore();
    }

    /// 隐藏/恢复本地系统光标并返回操作系统确认结果。
    ///
    /// 事务语义：首次 acquiring 隐藏所有权时若 OS 确认失败，立即回滚
    /// 持有者计数与本桥隐藏标记，绝不泄漏所有权。
    ///
    /// P2-01/P2-02 重叠与跨桥接根因修复：
    /// - 隐藏路径（`hidden == true`）：先作废**进程级**挂起恢复（取消旧重试代次与令牌、
    ///   清除挂起标志），再获取恰好一个本桥活动声明；否则旧重试会在新隐藏之上还原光标。
    /// - 释放路径（`hidden == false`）：先退役本桥活动声明并归还全局计数，再委托进程级
    ///   协调器检查挂起或执行恢复；全局计数归零后的挂起恢复与重试任务归协调器所有，
    ///   即使本桥随后销毁，恢复重试仍由进程级协调器继续推进。
    pub fn set_local_cursor_hidden(self: &Arc<Self>, hidden: bool) -> bool {
        if hidden {
            // 重新获取隐藏声明前，先作废进程级挂起恢复与旧重试任务。
            self.coordinator.supersede_pending_restore();
            let already_hidden = self.local_cursor_hidden.swap(true, Ordering::AcqRel);
            if already_hidden {
                return !self.runtime.hide_failed();
            }
            let first_owner = self.runtime.increment_owners() == 0;
            let confirmed = if first_owner {
                self.apply_or_dispatch_cursor_visibility()
            } else {
                // 已有其他会话持有隐藏态，OS 侧已处于隐藏，本桥直接共享确认结果。
                !self.runtime.hide_failed()
            };
            if !confirmed {
                // 事务回滚：OS 未确认隐藏，立即归还所有权计数与本桥标记。
                self.local_cursor_hidden.store(false, Ordering::Release);
                let _ = self.runtime.decrement_owners();
                return false;
            }
            true
        } else {
            // 先退役本桥活动声明（如有）并归还全局计数。
            let held_claim = self.local_cursor_hidden.swap(false, Ordering::AcqRel);
            if held_claim {
                let _ = self.runtime.decrement_owners();
            }
            if self.coordinator.has_pending_native_cursor_restore() {
                // 挂起恢复优先于 `prev == hidden` 相等 fast-path，由协调器尝试/重试。
                return self.coordinator.attempt_pending_restore();
            }
            if !held_claim {
                // 本桥未持有隐藏声明且无挂起恢复：幂等成功。
                return true;
            }
            if self.runtime.owner_count() == 0 {
                // 全局计数归零：挂起恢复与重试归进程级协调器所有。
                return self.coordinator.execute_native_restore();
            }
            // 其他会话仍持有隐藏态：本桥无需恢复，报告无挂起。
            !self.coordinator.has_pending_native_cursor_restore()
        }
    }

    /// 释放本桥持有的原生光标隐藏所有权，等价于 `set_local_cursor_hidden(false)`
    /// 的“先退役声明再交给协调器恢复”语义（兼容旧调用入口）。
    pub fn release_hidden_cursor_owner(self: &Arc<Self>) -> bool {
        self.set_local_cursor_hidden(false)
    }

    /// 销毁桥接时的清理：若本桥仍持有隐藏声明则退役并交给进程级协调器恢复。
    ///
    /// P2-02：销毁路径**绝不取消**协调器的挂起恢复重试任务——最后关闭的窗口遗留的
    /// 原生光标恢复必须继续在进程级推进直至 OS 确认恢复可见。
    pub fn release_hidden_cursor_owner_on_drop(self: &Arc<Self>) {
        if self.local_cursor_hidden.load(Ordering::Acquire) {
            let _ = self.set_local_cursor_hidden(false);
        }
    }

    /// 隐藏/恢复时的路径选择：非直执线程且可派发时仅入队（返回入队成功），
    /// 否则在当前线程直接同步执行并返回真实 OS 确认结果。
    fn apply_or_dispatch_cursor_visibility(&self) -> bool {
        if !self.runtime.is_direct_thread() && self.runtime.dispatch_gui_sync() {
            return true;
        }
        self.runtime.execute_sync_direct()
    }
}

/// 生成代次感知的 RAII 槽位守卫：任务无论以何种方式退出（成功/取消/耗尽），
/// 都会清理共享协调器的 `retry_cancel_slot`；仅当代次匹配时清理，
/// 退役任务绝不清理更新任务的槽位。
pub struct NativeRestoreRetrySlotGuard {
    coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
    generation: u64,
}

impl NativeRestoreRetrySlotGuard {
    /// 绑定指定任务代次创建守卫（从单桥接状态解析其共享协调器）。
    pub fn new(state: Arc<NativeCursorVisibilityState>, generation: u64) -> Self {
        Self {
            coordinator: Arc::clone(state.coordinator()),
            generation,
        }
    }

    /// 绑定指定任务代次创建守卫（直接持有共享协调器）。
    pub fn from_coordinator(
        coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
        generation: u64,
    ) -> Self {
        Self {
            coordinator,
            generation,
        }
    }
}

impl Drop for NativeRestoreRetrySlotGuard {
    fn drop(&mut self) {
        self.coordinator
            .clear_retry_slot_if_matches(self.generation);
    }
}

/// 生产重试任务完整异步主体（P2-01/P2-02）：由运行时适配器在 tokio 上 spawn，
/// 持有进程级协调器 `Arc`，因此桥接销毁后仍继续执行直至成功或被新隐藏声明接管。
/// 测试可零等待手动驱动同一 `retry_step` 状态机逻辑。
pub async fn run_native_restore_retry_task(
    coordinator: Arc<SharedNativeCursorRestoreCoordinator>,
    generation: u64,
    cancel: CancellationToken,
    min_result_seq: u64,
    interval: Duration,
) {
    // RAII 守卫：任务无论以何种方式退出都会清理本代次槽位。
    let _guard =
        NativeRestoreRetrySlotGuard::from_coordinator(Arc::clone(&coordinator), generation);
    let max_ticks = coordinator.max_retry_ticks();
    let mut tick = 0u32;
    loop {
        if tick >= max_ticks {
            break;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(interval) => {}
        }
        match coordinator.retry_step(min_result_seq, generation, &cancel, tick) {
            RestoreRetryStep::Restored => return,
            RestoreRetryStep::Stop => break,
            RestoreRetryStep::Dispatched => {}
        }
        tick += 1;
    }
    // 循环结束后再次检查结果槽：仅当本任务代次仍为当前有效代次且未被超越时，
    // 最后一次派发的 GUI 回报才允许清除挂起标志。
    if coordinator.is_retry_generation_current(generation) {
        let _ = coordinator.poll_restore_completion(min_result_seq);
    }
}
