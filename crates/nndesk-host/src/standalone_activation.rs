//! 独立应用单路有界激活控制器：每次本地显式操作只发起一次系统前台尝试并等待确认。
//!
//! 设计原因：将 Win32 调用与时钟注入隔离，既避免焦点抢占循环，也能确定性地回归成功、
//! 拒绝、超时、目标覆盖与旧代次失效边界。
//!
//! @author kongweiguang

use nndesk_application::host::standalone_app::WindowSession;
use nndesk_protocol::AppWindowPauseReason as Pause;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// 单次显式激活的确认截止时间，超时后只发软提示且保持视频流存活。
pub(crate) const ACTIVATION_CONFIRM_TIMEOUT: Duration = Duration::from_millis(500);

static NEXT_ACTIVATION_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// 进程级单调激活请求编号；共享结果/取消表按此编号隔离，跨会话不得复用。
pub(crate) fn next_request_id() -> u64 {
    NEXT_ACTIVATION_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

/// 显式窗口操作类型；Restore 需先恢复最小化窗口再尝试前台。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivationCommand {
    Focus,
    Restore,
}

/// 激活任务使用的原生窗口实例身份，HWND 重用也不能让旧请求获得执行资格。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivationWindowInstance {
    pub handle: u64,
    pub pid: u32,
    pub process_create_time_100ns: u64,
}

impl ActivationWindowInstance {
    /// 从已验证发现令牌构造任务身份，拒绝空句柄和空进程实例。
    pub(crate) fn from_token(token: &nndesk_application::WindowInstanceToken) -> Option<Self> {
        (token.handle.0 != 0 && token.pid != 0 && token.process_create_time_100ns != 0).then_some(
            Self {
                handle: token.handle.0,
                pid: token.pid,
                process_create_time_100ns: token.process_create_time_100ns,
            },
        )
    }
}

/// 一次已通过会话、代次、令牌与桌面校验的激活请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivationRequest {
    pub request_id: u64,
    pub window_id: u64,
    pub generation: u64,
    pub handle: u64,
    pub window_instance: ActivationWindowInstance,
    pub command: ActivationCommand,
}

/// 激活控制器所需的最小系统观测与动作集合，测试可完全替换。
pub(crate) struct ActivationHooks<'a> {
    pub is_foreground: Box<dyn Fn(u64) -> bool + 'a>,
    pub is_iconic: Box<dyn Fn(u64) -> bool + 'a>,
    pub show_restore: Box<dyn Fn(u64) + 'a>,
    pub set_foreground: Box<dyn Fn(ActivationRequest, Instant) -> bool + 'a>,
    pub occluded: Box<dyn Fn(u64) -> bool + 'a>,
}

/// 将激活结果落回会话目录的当前代次；最小化恢复等合法换代不得丢弃已确认效果。
pub(crate) fn current_generation(session: &WindowSession, window_id: u64) -> Option<u64> {
    session
        .catalog()
        .find(|item| item.window_id == window_id)
        .map(|item| item.generation)
}

/// 控制器向外输出的单一确认或失败结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivationEffect {
    Confirmed {
        window_id: u64,
        generation: u64,
    },
    Failed {
        window_id: u64,
        generation: u64,
        reason: Pause,
    },
}

/// worker 的异步执行结果；失败原因为 worker 所在线程采集，不回传 Session 主循环阻塞查询。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivationOutcome {
    pub succeeded: bool,
    pub reason: Pause,
}

impl ActivationOutcome {
    /// 构造成功结果，原因字段仅占位，不用于成功判定。
    pub(crate) const fn succeeded() -> Self {
        Self {
            succeeded: true,
            reason: Pause::FocusLost,
        }
    }

    /// 构造带稳定原因的失败结果。
    pub(crate) const fn failed(reason: Pause) -> Self {
        Self {
            succeeded: false,
            reason,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingActivation {
    request_id: u64,
    window_id: u64,
    generation: u64,
    handle: u64,
    window_instance: ActivationWindowInstance,
    command: ActivationCommand,
    started_at: Instant,
    foreground_issued: bool,
}

impl PendingActivation {
    /// 还原 worker 执行所需的完整请求和绝对截止时间，防止裸 HWND 旧任务迟到执行。
    fn request(&self) -> ActivationRequest {
        ActivationRequest {
            request_id: self.request_id,
            window_id: self.window_id,
            generation: self.generation,
            handle: self.handle,
            window_instance: self.window_instance,
            command: self.command,
        }
    }

    /// 该请求不可再执行的绝对截止时间。
    fn deadline(&self) -> Instant {
        self.started_at + ACTIVATION_CONFIRM_TIMEOUT
    }
}

/// 每条连接唯一待确认激活；新显式目标直接取代旧目标且不叠加重试循环。
#[derive(Default)]
pub(crate) struct ActivationController {
    pending: Option<PendingActivation>,
}

impl ActivationController {
    /// 返回待确认请求的完整身份，供主循环非阻塞取结果和取消过期 worker。
    pub(crate) fn pending_request(&self) -> Option<ActivationRequest> {
        self.pending.map(|pending| pending.request())
    }

    /// 返回当前请求的绝对截止时间，供主循环到期时立即置取消标记。
    pub(crate) fn pending_deadline(&self) -> Option<Instant> {
        self.pending.map(|pending| pending.deadline())
    }

    /// 是否仍在等待最小化还原完成；此阶段不能提前重扫或发起前台抢占。
    pub(crate) fn awaiting_restore(&self) -> bool {
        self.pending
            .is_some_and(|pending| !pending.foreground_issued)
    }

    /// 会话撤权或目标失效时静默取消，不发出误导性暂停通告。
    pub(crate) fn cancel(&mut self) {
        self.pending = None;
    }

    /// 仅为指定窗口取消待确认激活，关闭单窗不影响其他应用。
    pub(crate) fn cancel_window(&mut self, window_id: u64) {
        if self
            .pending
            .is_some_and(|pending| pending.window_id == window_id)
        {
            self.pending = None;
        }
    }

    /// 生产异步入口：只投递有界任务，绝不在 Session 线程等待 Win32 激活结果。
    pub(crate) fn begin_async(
        &mut self,
        request: ActivationRequest,
        hooks: &ActivationHooks<'_>,
        now: Instant,
    ) -> Vec<ActivationEffect> {
        if let Some(pending) = self.pending {
            if pending.window_id == request.window_id
                && pending.generation == request.generation
                && pending.handle == request.handle
            {
                return Vec::new();
            }
            self.pending = None;
        }
        if (hooks.is_foreground)(request.handle) {
            return vec![ActivationEffect::Confirmed {
                window_id: request.window_id,
                generation: request.generation,
            }];
        }
        let pending = PendingActivation {
            request_id: request.request_id,
            window_id: request.window_id,
            generation: request.generation,
            handle: request.handle,
            window_instance: request.window_instance,
            command: request.command,
            started_at: now,
            foreground_issued: false,
        };
        if request.command == ActivationCommand::Restore && (hooks.is_iconic)(request.handle) {
            (hooks.show_restore)(request.handle);
            self.pending = Some(pending);
            return Vec::new();
        }
        self.attempt_foreground_async(pending, hooks)
    }

    /// 异步提交前台请求；提交失败直接保守失败，不做主线程遮挡采样。
    fn attempt_foreground_async(
        &mut self,
        mut pending: PendingActivation,
        hooks: &ActivationHooks<'_>,
    ) -> Vec<ActivationEffect> {
        if !(hooks.set_foreground)(pending.request(), pending.deadline()) {
            self.pending = None;
            return vec![ActivationEffect::Failed {
                window_id: pending.window_id,
                generation: pending.generation,
                reason: Pause::FocusLost,
            }];
        }
        if (hooks.is_foreground)(pending.handle) {
            self.pending = None;
            return vec![ActivationEffect::Confirmed {
                window_id: pending.window_id,
                generation: pending.generation,
            }];
        }
        pending.foreground_issued = true;
        self.pending = Some(pending);
        Vec::new()
    }

    /// 非阻塞消费 worker 结果，并在绝对截止时间立即超时结算。
    pub(crate) fn poll_async(
        &mut self,
        now: Instant,
        hooks: &ActivationHooks<'_>,
        result: Option<ActivationOutcome>,
    ) -> Vec<ActivationEffect> {
        let Some(pending) = self.pending else {
            return Vec::new();
        };
        if !pending.foreground_issued {
            if (hooks.is_iconic)(pending.handle) {
                if now >= pending.deadline() {
                    self.pending = None;
                    return vec![ActivationEffect::Failed {
                        window_id: pending.window_id,
                        generation: pending.generation,
                        reason: Pause::FocusLost,
                    }];
                }
                return Vec::new();
            }
            return self.attempt_foreground_async(pending, hooks);
        }
        if (hooks.is_foreground)(pending.handle) {
            self.pending = None;
            return vec![ActivationEffect::Confirmed {
                window_id: pending.window_id,
                generation: pending.generation,
            }];
        }
        if let Some(outcome) = result
            && !outcome.succeeded
        {
            self.pending = None;
            return vec![ActivationEffect::Failed {
                window_id: pending.window_id,
                generation: pending.generation,
                reason: outcome.reason,
            }];
        }
        if now >= pending.deadline() {
            self.pending = None;
            return vec![ActivationEffect::Failed {
                window_id: pending.window_id,
                generation: pending.generation,
                reason: result.map_or(Pause::FocusLost, |outcome| outcome.reason),
            }];
        }
        Vec::new()
    }
}

/// 失败时若多采样点确认被外部窗口覆盖则报告遮挡，否则报告失焦。
fn failure_reason(handle: u64, hooks: &ActivationHooks<'_>) -> Pause {
    if (hooks.occluded)(handle) {
        Pause::Occluded
    } else {
        Pause::FocusLost
    }
}

/// 线程输入队列临时附着守卫，仅在实际附着成功时创建并在离开作用域时配对解绑。
struct ThreadInputAttach {
    current: u32,
    other: u32,
    detach: Option<Box<dyn FnOnce(u32, u32)>>,
}

impl ThreadInputAttach {
    /// 以惰性 `then` 构造守卫；附着失败时不会创建守卫，因此永不触发未配对解绑。
    fn attach_with(
        current: u32,
        other: u32,
        attach: impl FnOnce(u32, u32) -> bool,
        detach: impl FnOnce(u32, u32) + 'static,
    ) -> Option<Self> {
        attach(current, other).then(|| Self {
            current,
            other,
            detach: Some(Box::new(detach)),
        })
    }
}

impl Drop for ThreadInputAttach {
    /// 守卫析构必须释放其独占持有的线程附着关系。
    fn drop(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach(self.current, self.other);
        }
    }
}

/// 普通 Z 序顶/非置顶往返所需的可替换平台操作，测试用假后端验证提升、降级、实例校验与主动恢复。
trait ZOrderBackend {
    /// 对目标执行同步或异步置顶/降级并返回系统调用结果。
    fn set_topmost(&mut self, handle: u64, topmost: bool, async_window_pos: bool) -> bool;
    /// 查询目标当前是否仍带 `WS_EX_TOPMOST`，用于核对降级是否真正生效。
    fn is_topmost(&self, handle: u64) -> bool;
    /// 核对窗口仍存活且实例身份一致，防止 HWND 复用造成误操作。
    fn window_alive_and_same_instance(&self, instance: ActivationWindowInstance) -> bool;
    /// 同步+异步降级均失败后，将绑定完整窗口实例身份的唯一清理责任移交给后端主动恢复器。
    fn defer_cleanup(&mut self, instance: ActivationWindowInstance, original_topmost: bool);
    /// 查询指定窗口实例是否存在尚未确认清理的残留，避免将其误认为原始置顶属性。
    fn cleanup_pending(&self, instance: ActivationWindowInstance) -> bool;
    /// 延迟确认并主动尝试一次 `HWND_NOTOPMOST` 恢复；窗口已销毁或实例身份变化时直接淘汰记录。
    fn confirm_cleanup(&mut self, instance: ActivationWindowInstance) -> bool;
}

/// 残留置顶后台主动恢复的有界退避间隔；覆盖异步消息泵阻塞恢复窗口而不形成无限轮询。
const TOPMOST_RECOVERY_BACKOFFS: [Duration; 4] = [
    Duration::from_millis(25),
    Duration::from_millis(75),
    Duration::from_millis(200),
    Duration::from_millis(500),
];

/// 残留置顶后台恢复所需的可替换平台操作边界。
trait TopmostRecoveryOps: Send + Sync + 'static {
    /// 核对目标句柄仍存活且所属进程身份与登记实例一致，防止 HWND 复用误伤新窗口。
    fn is_same_alive_instance(&self, instance: ActivationWindowInstance) -> bool;
    /// 查询当前是否仍带有 `WS_EX_TOPMOST`。
    fn is_topmost(&self, handle: u64) -> bool;
    /// 主动尝试执行一次 `SetWindowPos(HWND_NOTOPMOST)`。
    fn try_clear_topmost(&self, handle: u64) -> bool;
}

/// 残留置顶的单个受追踪窗口条目，绑定完整实例身份与退避进度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TopmostResidueEntry {
    instance: ActivationWindowInstance,
    attempts: usize,
    next_retry_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TopmostCleanupStep {
    Cleared,
    StillTopmost,
    WindowGoneOrChanged,
}

struct TopmostRecoveryShared {
    entries: Mutex<BTreeMap<u64, TopmostResidueEntry>>,
    wake: Condvar,
    worker_running: AtomicBool,
    backoffs: Vec<Duration>,
    ops: Arc<dyn TopmostRecoveryOps>,
}

/// 绑定完整窗口实例身份的残留置顶主动恢复协调器：
/// 首次降级失败后立即调度有界退避后台任务主动执行 `HWND_NOTOPMOST`，
/// 并在 `confirm_cleanup` 与会话/窗口清理入口先验身份再主动恢复或淘汰失效记录。
struct TopmostRecoveryCoordinator {
    shared: Arc<TopmostRecoveryShared>,
}

impl TopmostRecoveryCoordinator {
    /// 使用默认有界退避序列构造协调器。
    fn new(ops: Arc<dyn TopmostRecoveryOps>) -> Self {
        Self::with_backoffs(ops, TOPMOST_RECOVERY_BACKOFFS.to_vec())
    }

    /// 允许测试注入短退避序列，在不引入睡眠的前提下确定性验证有界后台恢复。
    fn with_backoffs(ops: Arc<dyn TopmostRecoveryOps>, backoffs: Vec<Duration>) -> Self {
        Self {
            shared: Arc::new(TopmostRecoveryShared {
                entries: Mutex::new(BTreeMap::new()),
                wake: Condvar::new(),
                worker_running: AtomicBool::new(false),
                backoffs,
                ops,
            }),
        }
    }

    /// 登记需要清理的残留置顶实例并唤醒（或按需拉起）有界后台主动恢复任务；原本已置顶的窗口绝不入表。
    fn defer_cleanup(&self, instance: ActivationWindowInstance, original_topmost: bool) {
        if original_topmost
            || instance.handle == 0
            || instance.pid == 0
            || instance.process_create_time_100ns == 0
        {
            return;
        }
        let first_delay = self
            .shared
            .backoffs
            .first()
            .copied()
            .unwrap_or(Duration::from_millis(25));
        let next_retry_at = Instant::now() + first_delay;
        {
            let mut entries = self
                .shared
                .entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            match entries.get_mut(&instance.handle) {
                Some(existing) if existing.instance == instance => {
                    existing.attempts = 0;
                    existing.next_retry_at = next_retry_at;
                }
                _ => {
                    entries.insert(
                        instance.handle,
                        TopmostResidueEntry {
                            instance,
                            attempts: 0,
                            next_retry_at,
                        },
                    );
                }
            }
        }
        self.shared.wake.notify_all();
        if self
            .shared
            .worker_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let shared = Arc::clone(&self.shared);
            if thread::Builder::new()
                .name("topmost-recovery".into())
                .spawn(move || Self::worker_loop(shared))
                .is_err()
            {
                self.shared.worker_running.store(false, Ordering::Release);
            }
        }
    }

    /// 仅当登记表持有完全匹配该实例的残留记录时返回 `true`；HWND 被新实例复用视为无残留。
    fn cleanup_pending(&self, instance: ActivationWindowInstance) -> bool {
        self.shared
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&instance.handle)
            .is_some_and(|entry| entry.instance == instance)
    }

    /// 先验证窗口仍存活且实例身份一致，再主动执行一次 `HWND_NOTOPMOST` 并核对清除结果；
    /// 窗口已销毁或实例身份已变化时直接淘汰记录并放行。
    fn confirm_cleanup(&self, instance: ActivationWindowInstance) -> bool {
        let tracked = {
            let mut entries = self
                .shared
                .entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let Some(existing) = entries.get(&instance.handle).copied() else {
                return true;
            };
            if existing.instance != instance {
                // 旧句柄记录与当前请求实例不匹配：若原实例已失效则直接淘汰，绝不误操作新窗口。
                if !self.shared.ops.is_same_alive_instance(existing.instance) {
                    entries.remove(&instance.handle);
                    self.shared.wake.notify_all();
                }
                return true;
            }
            existing
        };
        match Self::attempt_cleanup(self.shared.ops.as_ref(), tracked.instance) {
            TopmostCleanupStep::Cleared | TopmostCleanupStep::WindowGoneOrChanged => {
                let mut entries = self
                    .shared
                    .entries
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if entries
                    .get(&tracked.instance.handle)
                    .is_some_and(|entry| entry.instance == tracked.instance)
                {
                    entries.remove(&tracked.instance.handle);
                    self.shared.wake.notify_all();
                }
                true
            }
            TopmostCleanupStep::StillTopmost => false,
        }
    }

    /// 会话/窗口清理入口：通过 `WindowInstanceToken` 验证身份并主动尝试清理或淘汰失效记录。
    fn cleanup_window_token(&self, token: &nndesk_application::WindowInstanceToken) -> bool {
        if let Some(instance) = ActivationWindowInstance::from_token(token) {
            return self.confirm_cleanup(instance);
        }
        let handle = token.handle.0;
        if handle == 0 {
            return true;
        }
        let tracked = self
            .shared
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&handle)
            .copied();
        if let Some(entry) = tracked {
            return self.confirm_cleanup(entry.instance);
        }
        true
    }

    /// 无锁执行单次身份验证与 `HWND_NOTOPMOST` 降级检查，避免持表锁调用 Win32。
    fn attempt_cleanup(
        ops: &dyn TopmostRecoveryOps,
        instance: ActivationWindowInstance,
    ) -> TopmostCleanupStep {
        if !ops.is_same_alive_instance(instance) {
            return TopmostCleanupStep::WindowGoneOrChanged;
        }
        if !ops.is_topmost(instance.handle) {
            return TopmostCleanupStep::Cleared;
        }
        let _ = ops.try_clear_topmost(instance.handle);
        if !ops.is_same_alive_instance(instance) {
            return TopmostCleanupStep::WindowGoneOrChanged;
        }
        if !ops.is_topmost(instance.handle) {
            TopmostCleanupStep::Cleared
        } else {
            TopmostCleanupStep::StillTopmost
        }
    }

    /// 有界退避后台清理线程：仅存在未超上限的条目时存活，全部清除/淘汰或达重试上限即退出。
    fn worker_loop(shared: Arc<TopmostRecoveryShared>) {
        loop {
            let due_instances: Vec<ActivationWindowInstance> = {
                let mut entries = shared
                    .entries
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                loop {
                    let now = Instant::now();
                    let next_due = entries
                        .values()
                        .filter(|entry| entry.attempts < shared.backoffs.len())
                        .map(|entry| entry.next_retry_at)
                        .min();
                    let Some(next_due) = next_due else {
                        shared.worker_running.store(false, Ordering::Release);
                        return;
                    };
                    if next_due <= now {
                        break entries
                            .values()
                            .filter(|entry| {
                                entry.attempts < shared.backoffs.len() && entry.next_retry_at <= now
                            })
                            .map(|entry| entry.instance)
                            .collect();
                    }
                    let (guard, _) = shared
                        .wake
                        .wait_timeout(entries, next_due.saturating_duration_since(now))
                        .unwrap_or_else(|poison| poison.into_inner());
                    entries = guard;
                }
            };

            let mut outcomes = Vec::with_capacity(due_instances.len());
            for instance in due_instances {
                outcomes.push((
                    instance,
                    Self::attempt_cleanup(shared.ops.as_ref(), instance),
                ));
            }

            let mut entries = shared
                .entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let now = Instant::now();
            for (instance, step) in outcomes {
                let Some(existing) = entries.get_mut(&instance.handle) else {
                    continue;
                };
                if existing.instance != instance {
                    continue;
                }
                match step {
                    TopmostCleanupStep::Cleared | TopmostCleanupStep::WindowGoneOrChanged => {
                        tracing::debug!(
                            handle = instance.handle,
                            pid = instance.pid,
                            ?step,
                            "Background proactive recovery cleaned up or evicted the topmost leftover"
                        );
                        entries.remove(&instance.handle);
                    }
                    TopmostCleanupStep::StillTopmost => {
                        existing.attempts += 1;
                        if let Some(delay) = shared.backoffs.get(existing.attempts).copied() {
                            existing.next_retry_at = now + delay;
                        } else {
                            tracing::warn!(
                                handle = instance.handle,
                                pid = instance.pid,
                                attempts = existing.attempts,
                                "The bounded background retries for the topmost leftover reached the limit; keeping it registered for confirmed cleanup"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// 普通 Z 序往返结果；已置顶目标不参与提升，回滚失败必须显式返回失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ZOrderOutcome {
    SkippedAlreadyTopmost,
    Restored,
    Failed,
    CleanupRequired,
}

/// 已提升目标的 RAII 回滚守卫，正常恢复后解除武装，异常提前离开仍尝试撤销置顶。
struct TopmostRollback<'a, B: ZOrderBackend> {
    instance: ActivationWindowInstance,
    backend: &'a mut B,
    armed: bool,
    original_topmost: bool,
}

impl<B: ZOrderBackend> TopmostRollback<'_, B> {
    /// 检查立即降级结果并核对 `WS_EX_TOPMOST`，失败时仅重试一次异步降级。
    ///
    /// P1-04 单一回滚责任：无论成功与否，调用后立即解除武装（armed=false），
    /// 确保 `Drop` 绝不再重复执行降级补偿，严格遵守"一次动作、一次确认、
    /// 一次补偿"的唯一责任边界（design.md:157），最多执行一次异步降级。
    fn restore(&mut self) -> bool {
        if !self.armed {
            return true;
        }
        // 无论结果如何都先解除武装，防止 Drop 重复补偿。
        self.armed = false;
        restore_non_topmost(self.instance, self.backend, self.original_topmost)
    }
}

impl<B: ZOrderBackend> Drop for TopmostRollback<'_, B> {
    /// 仅在从未调用过 `restore()` 的异常路径（如提前 panic）执行有界回收；
    /// 显式 `restore()` 已尝试过同步+异步降级后武装已解除，Drop 不再重复。
    fn drop(&mut self) {
        if self.armed && !restore_non_topmost(self.instance, self.backend, self.original_topmost) {
            tracing::error!(
                handle = self.instance.handle,
                pid = self.instance.pid,
                "Rolling back the window Z order failed; the target still has a topmost leftover state"
            );
        }
    }
}

/// 撤销普通置顶：先同步降级再做一次异步降级；失败时向后端移交绑定实例身份的清理责任。
fn restore_non_topmost<B: ZOrderBackend>(
    instance: ActivationWindowInstance,
    backend: &mut B,
    original_topmost: bool,
) -> bool {
    let _ = backend.set_topmost(instance.handle, false, false);
    if !backend.is_topmost(instance.handle) {
        return true;
    }
    let _ = backend.set_topmost(instance.handle, false, true);
    if !backend.is_topmost(instance.handle) {
        return true;
    }
    backend.defer_cleanup(instance, original_topmost);
    false
}

/// 仅对非置顶目标执行 `HWND_TOPMOST → HWND_NOTOPMOST` 往返，并核对每一阶段系统结果。
fn z_order_round_trip<B: ZOrderBackend>(
    instance: ActivationWindowInstance,
    backend: &mut B,
) -> ZOrderOutcome {
    if backend.cleanup_pending(instance) && !backend.confirm_cleanup(instance) {
        return ZOrderOutcome::CleanupRequired;
    }
    if !backend.window_alive_and_same_instance(instance) {
        return ZOrderOutcome::Failed;
    }
    let original_topmost = backend.is_topmost(instance.handle);
    if original_topmost {
        return ZOrderOutcome::SkippedAlreadyTopmost;
    }
    if !backend.set_topmost(instance.handle, true, false) {
        if backend.is_topmost(instance.handle) {
            let mut guard = TopmostRollback {
                instance,
                backend,
                armed: true,
                original_topmost,
            };
            if !guard.restore() {
                tracing::error!(
                    handle = instance.handle,
                    pid = instance.pid,
                    "Rolling back the topmost state after the window raise failed also failed"
                );
            }
        }
        return ZOrderOutcome::Failed;
    }
    let mut guard = TopmostRollback {
        instance,
        backend,
        armed: true,
        original_topmost,
    };
    if guard.restore() {
        ZOrderOutcome::Restored
    } else {
        ZOrderOutcome::Failed
    }
}

/// 屏幕物理像素矩形，专门服务遮挡采样的安全交集运算。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SampleRect {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

/// 将窗口 DWM 外框与虚拟桌面求交，极端坐标用宽整数避免溢出翻转。
fn intersect_sample_rect(window: SampleRect, desktop: SampleRect) -> Option<SampleRect> {
    let left = i64::from(window.left).max(i64::from(desktop.left));
    let top = i64::from(window.top).max(i64::from(desktop.top));
    let right = (i64::from(window.left) + i64::from(window.width))
        .min(i64::from(desktop.left) + i64::from(desktop.width));
    let bottom = (i64::from(window.top) + i64::from(window.height))
        .min(i64::from(desktop.top) + i64::from(desktop.height));
    if right <= left || bottom <= top {
        return None;
    }
    Some(SampleRect {
        left: left as i32,
        top: top as i32,
        width: (right - left) as i32,
        height: (bottom - top) as i32,
    })
}

/// 生成中心与四个内缩象限中心点，用多点命中降低单点被临时浮层误判的概率。
fn occlusion_sample_points(rect: SampleRect) -> [(i32, i32); 5] {
    let x0 = i64::from(rect.left) + i64::from(rect.width) / 4;
    let x1 = i64::from(rect.left) + (i64::from(rect.width) * 3) / 4;
    let y0 = i64::from(rect.top) + i64::from(rect.height) / 4;
    let y1 = i64::from(rect.top) + (i64::from(rect.height) * 3) / 4;
    let cx = i64::from(rect.left) + i64::from(rect.width) / 2;
    let cy = i64::from(rect.top) + i64::from(rect.height) / 2;
    [
        (cx as i32, cy as i32),
        (x0 as i32, y0 as i32),
        (x1 as i32, y0 as i32),
        (x0 as i32, y1 as i32),
        (x1 as i32, y1 as i32),
    ]
}

/// 单点遮挡分类：目标自身/归属瞬态浮层不构成遮挡，其它窗口为外部覆盖，缺失命中按歧义处理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OcclusionHit {
    TargetOrOwned,
    Foreign,
    Ambiguous,
}

/// 只有全部有效采样点均被外部窗口覆盖才判定遮挡；部分可见、无交叠或查询歧义回退失焦。
fn is_occluded_from_hits(hits: &[OcclusionHit]) -> bool {
    !hits.is_empty() && hits.iter().all(|hit| *hit == OcclusionHit::Foreign)
}

/// 激活遮挡采样与发现/输入共用同一关系分类器；Owner 被禁用的模态不得误判为瞬态浮层。
fn is_verified_owned_transient(
    class_name: &str,
    owner_disabled: bool,
    popup_style: bool,
    tool_or_no_activate: bool,
) -> bool {
    nndesk_application::classify_window_relation(nndesk_application::WindowRelationFacts {
        class_name,
        has_owner: true,
        owner_disabled,
        popup_style,
        tool_or_no_activate,
        visual_overlay_hint: false,
    }) == nndesk_application::WindowRelationRole::VerifiedTransient
}

/// 激活目标的最大隔离槽数；超出时拒绝新目标，绝不让卡死窗口拖垮整条 Session。
pub(crate) const MAX_ACTIVATION_TARGETS: usize = 8;
const MAX_ACTIVATION_RESULTS: usize = 256;
/// 空闲 worker 的自动回收期限；新目标满槽提交也会提前回收空闲槽位。
const ACTIVATION_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// worker 执行前复验的取消、桌面和窗口实例条件。
pub(crate) type ActivationValidator = Arc<dyn Fn() -> bool + Send + Sync>;
/// 可注入的激活执行闭包，生产接 Win32，测试接确定性假后端。
pub(crate) type ActivationExecute = Arc<dyn Fn(ActivationTask) -> ActivationOutcome + Send + Sync>;

/// 已提交的激活任务；任何阶段都可检查取消和绝对截止时间。
#[derive(Clone)]
pub(crate) struct ActivationTask {
    request: ActivationRequest,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    validate: ActivationValidator,
}

impl ActivationTask {
    /// 返回任务完整身份，执行闭包不得只依赖裸 HWND。
    pub(crate) fn request(&self) -> ActivationRequest {
        self.request
    }

    /// 查询调用方是否已撤销此请求。
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// 查询绝对截止时间是否已经到达。
    pub(crate) fn expired(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    /// 执行前统一复验取消、截止时间和当前窗口/桌面事实。
    fn valid(&self, now: Instant) -> bool {
        !self.is_cancelled() && !self.expired(now) && (self.validate)()
    }
}

#[derive(Clone, Copy)]
struct ActivationResult {
    deadline: Instant,
    outcome: ActivationOutcome,
}

struct TargetWorker {
    id: u64,
    sender: mpsc::SyncSender<ActivationTask>,
    current_cancel: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    alive: Arc<AtomicBool>,
}

struct ExecutorShared {
    execute: ActivationExecute,
    workers: Mutex<HashMap<u64, TargetWorker>>,
    cancels: Mutex<HashMap<u64, Arc<AtomicBool>>>,
    results: Mutex<BTreeMap<u64, ActivationResult>>,
    idle_timeout: Duration,
    next_worker_id: AtomicU64,
}

/// 按目标隔离的有界异步激活执行器；提交和结果消费均不等待 worker。
pub(crate) struct ActivationExecutor {
    shared: Arc<ExecutorShared>,
}

impl ActivationExecutor {
    /// 使用可注入执行闭包创建执行器，测试无需真实窗口或睡眠。
    pub(crate) fn new(execute: ActivationExecute) -> Self {
        Self::with_idle_timeout(execute, ACTIVATION_WORKER_IDLE_TIMEOUT)
    }

    /// 可配置空闲回收期限；生产使用默认值，回归测试可缩短以验证自动退出。
    pub(crate) fn with_idle_timeout(execute: ActivationExecute, idle_timeout: Duration) -> Self {
        Self {
            shared: Arc::new(ExecutorShared {
                execute,
                workers: Mutex::new(HashMap::new()),
                cancels: Mutex::new(HashMap::new()),
                results: Mutex::new(BTreeMap::new()),
                idle_timeout,
                next_worker_id: AtomicU64::new(1),
            }),
        }
    }

    /// 以有界 try_send 提交任务；满槽前先回收已退出/空闲 worker，避免永久占满目标槽位。
    pub(crate) fn submit(
        &self,
        request: ActivationRequest,
        deadline: Instant,
        validate: ActivationValidator,
    ) -> bool {
        if request.request_id == 0
            || request.handle == 0
            || request.window_instance.handle != request.handle
            || deadline <= Instant::now()
        {
            return false;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let task = ActivationTask {
            request,
            deadline,
            cancel: cancel.clone(),
            validate,
        };
        let handle = request.handle;
        let mut workers = self
            .shared
            .workers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(worker) = workers.get_mut(&handle) {
            worker.pending.fetch_add(1, Ordering::AcqRel);
            if worker.sender.try_send(task).is_err() {
                worker.pending.fetch_sub(1, Ordering::AcqRel);
                let dead = !worker.alive.load(Ordering::Acquire);
                if dead {
                    workers.remove(&handle);
                }
                return false;
            }
            let previous = std::mem::replace(&mut worker.current_cancel, cancel.clone());
            previous.store(true, Ordering::Release);
        } else {
            if workers.len() >= MAX_ACTIVATION_TARGETS {
                workers.retain(|_, worker| {
                    worker.alive.load(Ordering::Acquire)
                        && worker.pending.load(Ordering::Acquire) != 0
                });
            }
            if workers.len() >= MAX_ACTIVATION_TARGETS {
                return false;
            }
            let worker_id = self.shared.next_worker_id.fetch_add(1, Ordering::Relaxed);
            let (sender, receiver) = mpsc::sync_channel(1);
            let pending = Arc::new(AtomicUsize::new(1));
            let alive = Arc::new(AtomicBool::new(true));
            let shared = Arc::clone(&self.shared);
            let worker_pending = Arc::clone(&pending);
            let worker_alive = Arc::clone(&alive);
            if thread::Builder::new()
                .name(format!("activation-{handle}"))
                .spawn(move || {
                    Self::run_worker(
                        receiver,
                        shared,
                        handle,
                        worker_id,
                        worker_pending,
                        worker_alive,
                    )
                })
                .is_err()
            {
                return false;
            }
            if sender.try_send(task).is_err() {
                return false;
            }
            workers.insert(
                handle,
                TargetWorker {
                    id: worker_id,
                    sender,
                    current_cancel: cancel.clone(),
                    pending,
                    alive,
                },
            );
        }
        drop(workers);
        self.shared
            .cancels
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(request.request_id, cancel);
        true
    }

    /// 目标 worker 串行执行本窗口任务；退出时只清理仍属于自己的槽位。
    fn run_worker(
        receiver: mpsc::Receiver<ActivationTask>,
        shared: Arc<ExecutorShared>,
        handle: u64,
        worker_id: u64,
        pending: Arc<AtomicUsize>,
        alive: Arc<AtomicBool>,
    ) {
        Self::worker_loop(&receiver, &shared, handle, worker_id, &pending);
        alive.store(false, Ordering::Release);
        let mut workers = shared
            .workers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if workers
            .get(&handle)
            .is_some_and(|worker| worker.id == worker_id)
        {
            workers.remove(&handle);
        }
    }

    /// 空闲超时后加锁复核槽位归属与通道空状态，避免旧 worker 误删新槽位或丢任务。
    fn worker_loop(
        receiver: &mpsc::Receiver<ActivationTask>,
        shared: &ExecutorShared,
        handle: u64,
        worker_id: u64,
        pending: &AtomicUsize,
    ) {
        loop {
            let task = match receiver.recv_timeout(shared.idle_timeout) {
                Ok(task) => task,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let mut workers = shared
                        .workers
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    if !workers
                        .get(&handle)
                        .is_some_and(|worker| worker.id == worker_id)
                    {
                        return;
                    }
                    match receiver.try_recv() {
                        Ok(task) => {
                            drop(workers);
                            Self::process_task(shared, task, pending);
                            continue;
                        }
                        Err(mpsc::TryRecvError::Empty) => {
                            workers.remove(&handle);
                            return;
                        }
                        Err(mpsc::TryRecvError::Disconnected) => {
                            workers.remove(&handle);
                            return;
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            Self::process_task(shared, task, pending);
        }
    }

    /// 执行单个任务并在结果落盘前标记 worker 空闲，允许满槽提交立即回收旧槽位。
    fn process_task(shared: &ExecutorShared, task: ActivationTask, pending: &AtomicUsize) {
        let request_id = task.request.request_id;
        let deadline = task.deadline;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Self::execute_task(shared, &task)
        }))
        .unwrap_or_else(|_| ActivationOutcome::failed(Pause::CaptureError));
        pending.fetch_sub(1, Ordering::AcqRel);
        let mut results = shared
            .results
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if results.len() >= MAX_ACTIVATION_RESULTS
            && let Some(oldest) = results.keys().next().copied()
        {
            results.remove(&oldest);
        }
        results.insert(request_id, ActivationResult { deadline, outcome });
    }

    /// 执行前后都检查身份与截止时间，过期成功不得冒充当前请求结果。
    fn execute_task(shared: &ExecutorShared, task: &ActivationTask) -> ActivationOutcome {
        if !task.valid(Instant::now()) {
            return ActivationOutcome::failed(Pause::FocusLost);
        }
        let outcome = (shared.execute)(task.clone());
        if task.is_cancelled() || task.expired(Instant::now()) {
            ActivationOutcome::failed(Pause::FocusLost)
        } else {
            outcome
        }
    }

    /// 非阻塞领取指定 request_id 的结果，其他会话的结果不会被误删。
    pub(crate) fn take_result(&self, request_id: u64) -> Option<ActivationOutcome> {
        let mut results = self.shared.results.try_lock().ok()?;
        let now = Instant::now();
        let expired: Vec<u64> = results
            .iter()
            .filter(|(_, result)| {
                now.saturating_duration_since(result.deadline) > Duration::from_secs(1)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            results.remove(&id);
            self.shared
                .cancels
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&id);
        }
        let result = results.remove(&request_id).map(|result| result.outcome);
        if result.is_some() {
            self.shared
                .cancels
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&request_id);
        }
        result
    }

    /// 撤销指定请求；worker 在下一条 Win32 阶段前就会观察到该标记。
    pub(crate) fn cancel(&self, request_id: u64) {
        let flag = self
            .shared
            .cancels
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&request_id);
        if let Some(flag) = flag {
            flag.store(true, Ordering::Release);
        }
    }

    /// 撤销指定目标的当前任务，不影响其他目标 worker。
    pub(crate) fn cancel_window(&self, handle: u64) {
        let worker = self
            .shared
            .workers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&handle)
            .map(|worker| worker.current_cancel.clone());
        if let Some(worker) = worker {
            worker.store(true, Ordering::Release);
        }
    }
}

#[cfg(windows)]
mod system {
    use super::{
        ActivationExecutor, ActivationHooks, ActivationOutcome, ActivationTask,
        ActivationValidator, ActivationWindowInstance, OcclusionHit, SampleRect, ThreadInputAttach,
        TopmostRecoveryCoordinator, TopmostRecoveryOps, ZOrderBackend, ZOrderOutcome,
        failure_reason, intersect_sample_rect, is_occluded_from_hits, is_verified_owned_transient,
        occlusion_sample_points, z_order_round_trip,
    };
    use nndesk_application::{ForegroundFacts, is_owned_effective_foreground};
    use std::{
        ffi::c_void,
        mem::size_of,
        sync::{Arc, OnceLock},
        time::Instant,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME, HWND, POINT, RECT},
        System::Threading::{
            AttachThreadInput, GetCurrentThreadId, GetProcessTimes, OpenProcess,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
        UI::WindowsAndMessaging::{
            BringWindowToTop, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
            GetClassNameW, GetForegroundWindow, GetSystemMetrics, GetWindow, GetWindowLongW,
            GetWindowRect, GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsHungAppWindow,
            IsIconic, IsWindow, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
            SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_RESTORE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos, ShowWindowAsync,
            WS_EX_TOPMOST, WindowFromPoint,
        },
    };

    /// 扩展 DWM 窗口外框属性编号，避免依赖额外 feature 或手写 ABI 结构。
    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        // 读取 DWM 扩展外框，失败时退回普通窗口矩形。
        fn DwmGetWindowAttribute(hwnd: HWND, attribute: u32, value: *mut c_void, len: u32) -> i32;
    }

    /// 将已验证的原生句柄转换为 windows-sys 句柄，仅在系统钩子内部使用。
    fn hwnd(handle: u64) -> HWND {
        handle as usize as HWND
    }

    /// 原始前台观测快照，持有窗口类别字符串以构造不分配共享判定输入。
    struct RawForeground {
        owner: Option<u64>,
        pid: u32,
        visible: bool,
        minimized: bool,
        owner_disabled: bool,
        class_name: String,
        popup_style: bool,
        tool_or_no_activate: bool,
    }

    /// 读取当前前台窗口的原始归属与样式事实，供共享前台策略统一判定。
    fn foreground_facts(fg: HWND) -> Option<RawForeground> {
        if fg.is_null() {
            return None;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(fg, &mut pid);
        }
        let owner = unsafe { GetWindow(fg, GW_OWNER) };
        let style = unsafe { GetWindowLongW(fg, GWL_STYLE) } as u32;
        let extended = unsafe { GetWindowLongW(fg, GWL_EXSTYLE) } as u32;
        let mut class = [0u16; 256];
        let len = unsafe { GetClassNameW(fg, class.as_mut_ptr(), class.len() as i32) };
        let class_name = if len > 0 {
            String::from_utf16_lossy(&class[..len as usize])
        } else {
            String::new()
        };
        Some(RawForeground {
            owner: (!owner.is_null()).then_some(owner as usize as u64),
            pid,
            visible: unsafe { IsWindowVisible(fg) } != 0,
            minimized: unsafe { IsIconic(fg) } != 0,
            owner_disabled: !owner.is_null() && unsafe { IsWindowEnabled(owner) } == 0,
            class_name,
            popup_style: style & 0x8000_0000 != 0,
            tool_or_no_activate: extended & (0x0800_0000 | 0x0000_0080) != 0,
        })
    }

    /// 目标自身或其同进程可见未最小化的归属瞬态菜单浮层位于前台时，绝不抢走菜单焦点。
    fn is_foreground(handle: u64) -> bool {
        let window = hwnd(handle);
        if window.is_null() {
            return false;
        }
        let fg = unsafe { GetForegroundWindow() };
        let Some(raw) = foreground_facts(fg) else {
            return false;
        };
        let mut target_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(window, &mut target_pid);
        }
        let facts = ForegroundFacts {
            handle: fg as usize as u64,
            owner: raw.owner,
            pid: raw.pid,
            visible: raw.visible,
            minimized: raw.minimized,
            owner_disabled: raw.owner_disabled,
            class_name: &raw.class_name,
            popup_style: raw.popup_style,
            tool_or_no_activate: raw.tool_or_no_activate,
        };
        is_owned_effective_foreground(handle, target_pid, &facts)
    }

    /// 查询目标是否处于最小化状态，用于 Restore 的前置观察。
    fn is_iconic(handle: u64) -> bool {
        unsafe { IsIconic(hwnd(handle)) != 0 }
    }

    /// 只异步发出一次最小化恢复，不等待窗口消息循环或阻塞会话泵。
    fn show_restore(handle: u64) {
        unsafe {
            let _ = ShowWindowAsync(hwnd(handle), SW_RESTORE);
        }
    }

    /// 将 `WS_POPUP` 与工具/不激活样式转换为共享瞬态浮层判据所需的布尔位。
    fn transient_popup_style(style: u32, extended: u32) -> (bool, bool) {
        (
            style & 0x8000_0000 != 0,
            extended & (0x0800_0000 | 0x0000_0080) != 0,
        )
    }

    /// 判断命中窗口是否为目标的归属瞬态菜单浮层，供多点遮挡采样将其视为非遮挡。
    fn is_owned_transient_popup(window: HWND, target_pid: u32, candidate: HWND) -> bool {
        if candidate.is_null() || target_pid == 0 {
            return false;
        }
        let owner = unsafe { GetWindow(candidate, GW_OWNER) };
        if owner != window {
            return false;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(candidate, &mut pid);
        }
        if pid != target_pid
            || unsafe { IsWindowVisible(candidate) } == 0
            || unsafe { IsIconic(candidate) } != 0
        {
            return false;
        }
        let style = unsafe { GetWindowLongW(candidate, GWL_STYLE) } as u32;
        let extended = unsafe { GetWindowLongW(candidate, GWL_EXSTYLE) } as u32;
        let mut class = [0u16; 256];
        let len = unsafe { GetClassNameW(candidate, class.as_mut_ptr(), class.len() as i32) };
        let class_name = if len > 0 {
            String::from_utf16_lossy(&class[..len as usize])
        } else {
            String::new()
        };
        let (popup_style, tool_or_no_activate) = transient_popup_style(style, extended);
        let owner_disabled = unsafe { IsWindowEnabled(window) } == 0;
        is_verified_owned_transient(
            &class_name,
            owner_disabled,
            popup_style,
            tool_or_no_activate,
        )
    }

    /// 实时查询目标窗口当前所属的完整进程实例身份，窗口销毁或进程失效时返回 `None`。
    fn query_window_instance(handle: u64) -> Option<ActivationWindowInstance> {
        let window = hwnd(handle);
        if window.is_null() || unsafe { IsWindow(window) } == 0 {
            return None;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(window, &mut pid);
        }
        if pid == 0 {
            return None;
        }
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return None;
        }
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok =
            unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }
                != 0;
        unsafe {
            CloseHandle(process);
        }
        if !ok {
            return None;
        }
        let process_create_time_100ns =
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        (process_create_time_100ns != 0).then_some(ActivationWindowInstance {
            handle,
            pid,
            process_create_time_100ns,
        })
    }

    /// 残留置顶清理 `SetWindowPos` 标志：必须携带 `SWP_ASYNCWINDOWPOS`，防止无响应窗口同步阻塞调用线程。
    pub(super) const CLEAR_TOPMOST_SWP_FLAGS: u32 =
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;

    struct Win32TopmostOps;

    impl TopmostRecoveryOps for Win32TopmostOps {
        /// 仅在目标仍存在且 `(pid, process_create_time_100ns)` 完全匹配时返回 `true`。
        fn is_same_alive_instance(&self, instance: ActivationWindowInstance) -> bool {
            query_window_instance(instance.handle) == Some(instance)
        }

        /// 读取当前 `WS_EX_TOPMOST` 样式位。
        fn is_topmost(&self, handle: u64) -> bool {
            let extended = unsafe { GetWindowLongW(hwnd(handle), GWL_EXSTYLE) } as u32;
            extended & WS_EX_TOPMOST != 0
        }

        /// 主动尝试执行一次异步 `HWND_NOTOPMOST` 降级，避免无响应窗口同步卡住调用线程。
        fn try_clear_topmost(&self, handle: u64) -> bool {
            unsafe {
                SetWindowPos(
                    hwnd(handle),
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    CLEAR_TOPMOST_SWP_FLAGS,
                ) != 0
            }
        }
    }

    /// 进程级残留置顶主动恢复协调器；降级失败后自动调度有界退避后台恢复任务。
    pub(super) fn topmost_recovery() -> &'static TopmostRecoveryCoordinator {
        static RECOVERY: OnceLock<TopmostRecoveryCoordinator> = OnceLock::new();
        RECOVERY.get_or_init(|| TopmostRecoveryCoordinator::new(Arc::new(Win32TopmostOps)))
    }

    /// Windows 实际的 Z 序操作后端，统一检查 `SetWindowPos` 返回值、`WS_EX_TOPMOST` 样式与实例身份。
    struct WindowsZOrder;

    impl ZOrderBackend for WindowsZOrder {
        /// 对目标执行置顶或取消置顶，并返回系统调用是否成功。
        fn set_topmost(&mut self, handle: u64, topmost: bool, async_window_pos: bool) -> bool {
            const FLAGS: u32 = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            let flags = if async_window_pos {
                FLAGS | SWP_ASYNCWINDOWPOS
            } else {
                FLAGS
            };
            let after = if topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            unsafe { SetWindowPos(hwnd(handle), after, 0, 0, 0, 0, flags) != 0 }
        }

        /// 查询当前扩展样式是否确实置顶，供降级回滚核对而非仅信任系统返回值。
        fn is_topmost(&self, handle: u64) -> bool {
            Win32TopmostOps.is_topmost(handle)
        }

        /// 核对窗口仍存活且实例身份一致，防止 HWND 复用造成误清理。
        fn window_alive_and_same_instance(&self, instance: ActivationWindowInstance) -> bool {
            Win32TopmostOps.is_same_alive_instance(instance)
        }

        /// 降级失败后登记完整窗口实例身份，并立即调度有界退避后台主动恢复任务。
        fn defer_cleanup(&mut self, instance: ActivationWindowInstance, original_topmost: bool) {
            topmost_recovery().defer_cleanup(instance, original_topmost);
        }

        /// 查询绑定同一实例身份的残留记录，HWND 复用时不冒充旧窗口残留。
        fn cleanup_pending(&self, instance: ActivationWindowInstance) -> bool {
            topmost_recovery().cleanup_pending(instance)
        }

        /// 校验实例身份后主动尝试一次 `HWND_NOTOPMOST` 清理，窗口销毁或身份变更时直接淘汰记录。
        fn confirm_cleanup(&mut self, instance: ActivationWindowInstance) -> bool {
            topmost_recovery().confirm_cleanup(instance)
        }
    }

    /// 进程级按目标隔离执行器；Session 只调用其非阻塞 submit/take_result。
    pub(super) fn global() -> &'static ActivationExecutor {
        static EXECUTOR: OnceLock<ActivationExecutor> = OnceLock::new();
        EXECUTOR.get_or_init(|| ActivationExecutor::new(Arc::new(execute_activation)))
    }

    /// worker 内执行完整激活并在同一线程采集失败原因，主循环不做阻塞式遮挡查询。
    fn execute_activation(task: ActivationTask) -> ActivationOutcome {
        if set_foreground_inner(&task) {
            return ActivationOutcome::succeeded();
        }
        let hooks = hooks(Arc::new(|| true));
        ActivationOutcome::failed(failure_reason(task.request().handle, &hooks))
    }

    /// 常规无 TOPMOST 激活优先；每个可能阻塞的阶段前都复验实例、取消态和绝对截止时间。
    fn set_foreground_inner(task: &ActivationTask) -> bool {
        let handle = task.request().handle;
        let window = hwnd(handle);
        if window.is_null() || !task.valid(Instant::now()) {
            return false;
        }
        let mut result = unsafe {
            let _ = BringWindowToTop(window);
            SetForegroundWindow(window)
        };
        if is_foreground(handle) {
            return task.valid(Instant::now());
        }
        if !task.valid(Instant::now()) {
            return false;
        }
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_null() && unsafe { IsHungAppWindow(fg) } == 0 {
            let current = unsafe { GetCurrentThreadId() };
            let fg_tid = unsafe { GetWindowThreadProcessId(fg, std::ptr::null_mut()) };
            if fg_tid != 0 && fg_tid != current && task.valid(Instant::now()) {
                let attachment = ThreadInputAttach::attach_with(
                    current,
                    fg_tid,
                    |current, other| unsafe { AttachThreadInput(current, other, 1) } != 0,
                    |current, other| {
                        let _ = unsafe { AttachThreadInput(current, other, 0) };
                    },
                );
                if task.valid(Instant::now()) {
                    result = unsafe {
                        let _ = BringWindowToTop(window);
                        SetForegroundWindow(window)
                    };
                }
                drop(attachment);
                if is_foreground(handle) {
                    return task.valid(Instant::now());
                }
            }
        }
        if !is_foreground(handle) {
            if !task.valid(Instant::now()) {
                return false;
            }
            let mut backend = WindowsZOrder;
            match z_order_round_trip(task.request().window_instance, &mut backend) {
                ZOrderOutcome::Failed | ZOrderOutcome::CleanupRequired => return false,
                ZOrderOutcome::Restored => {
                    if !task.valid(Instant::now()) {
                        return false;
                    }
                    result = unsafe { SetForegroundWindow(window) };
                }
                ZOrderOutcome::SkippedAlreadyTopmost => {}
            }
        }
        task.valid(Instant::now()) && (is_foreground(handle) || result != 0)
    }

    /// 使用 DWM 外框与虚拟桌面交集采样中心及四个内缩象限，归属瞬态浮层不算遮挡。
    fn occluded(handle: u64) -> bool {
        let window = hwnd(handle);
        if window.is_null() {
            return false;
        }
        let mut area = RECT::default();
        let dwm_ok = unsafe {
            DwmGetWindowAttribute(
                window,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut area).cast(),
                size_of::<RECT>() as u32,
            )
        } >= 0;
        if !dwm_ok && unsafe { GetWindowRect(window, &mut area) } == 0 {
            return false;
        }
        let Some(width) = area.right.checked_sub(area.left) else {
            return false;
        };
        let Some(height) = area.bottom.checked_sub(area.top) else {
            return false;
        };
        if width <= 0 || height <= 0 {
            return false;
        }
        let window_rect = SampleRect {
            left: area.left,
            top: area.top,
            width,
            height,
        };
        let desktop = SampleRect {
            left: unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) },
            top: unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) },
            width: unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) },
            height: unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) },
        };
        let Some(clipped) = intersect_sample_rect(window_rect, desktop) else {
            return false;
        };
        let mut target_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(window, &mut target_pid);
        }
        let hits: Vec<_> = occlusion_sample_points(clipped)
            .into_iter()
            .map(|(x, y)| {
                let hit = unsafe { WindowFromPoint(POINT { x, y }) };
                if hit.is_null() {
                    return OcclusionHit::Ambiguous;
                }
                let root = unsafe { GetAncestor(hit, GA_ROOT) };
                let root = if root.is_null() { hit } else { root };
                if root == window || is_owned_transient_popup(window, target_pid, root) {
                    OcclusionHit::TargetOrOwned
                } else {
                    OcclusionHit::Foreign
                }
            })
            .collect();
        is_occluded_from_hits(&hits)
    }

    /// 组装生产回调；set_foreground 只做有界 try_send，validator 在 worker 执行前复验。
    pub(super) fn hooks(validate: ActivationValidator) -> ActivationHooks<'static> {
        ActivationHooks {
            is_foreground: Box::new(is_foreground),
            is_iconic: Box::new(is_iconic),
            show_restore: Box::new(show_restore),
            set_foreground: Box::new(move |request, deadline| {
                global().submit(request, deadline, validate.clone())
            }),
            occluded: Box::new(occluded),
        }
    }
}

///生产系统钩子；仅 Windows 独立应用会话使用。
#[cfg(windows)]
pub(crate) fn system_hooks(validate: ActivationValidator) -> ActivationHooks<'static> {
    system::hooks(validate)
}

/// 非 Windows 平台没有原生独立窗口激活能力，明确拒绝而不伪造成功。
#[cfg(not(windows))]
pub(crate) fn system_hooks(_validate: ActivationValidator) -> ActivationHooks<'static> {
    ActivationHooks {
        is_foreground: Box::new(|_| false),
        is_iconic: Box::new(|_| false),
        show_restore: Box::new(|_| {}),
        set_foreground: Box::new(|_, _| false),
        occluded: Box::new(|_| false),
    }
}

/// 非阻塞领取指定请求的 worker 结果。
#[cfg(windows)]
pub(crate) fn take_activation_result(request_id: u64) -> Option<ActivationOutcome> {
    system::global().take_result(request_id)
}

/// 非 Windows 没有 worker 结果。
#[cfg(not(windows))]
pub(crate) fn take_activation_result(_request_id: u64) -> Option<ActivationOutcome> {
    None
}

/// 撤销指定激活请求，防止过期任务继续执行后续阶段。
#[cfg(windows)]
pub(crate) fn cancel_activation(request_id: u64) {
    system::global().cancel(request_id);
}

/// 非 Windows 无需取消 worker。
#[cfg(not(windows))]
pub(crate) fn cancel_activation(_request_id: u64) {}

/// 撤销指定窗口的当前激活任务。
#[cfg(windows)]
pub(crate) fn cancel_activation_window(handle: u64) {
    system::global().cancel_window(handle);
}

/// 非 Windows 无需取消 worker。
#[cfg(not(windows))]
pub(crate) fn cancel_activation_window(_handle: u64) {}

/// 会话或窗口清理入口：先核对窗口实例身份再主动尝试清除残留置顶，失效则立即淘汰记录。
#[cfg(windows)]
pub(crate) fn cleanup_activation_window(token: &nndesk_application::WindowInstanceToken) {
    let _ = system::topmost_recovery().cleanup_window_token(token);
}

/// 非 Windows 无需清理窗口置顶残留。
#[cfg(not(windows))]
pub(crate) fn cleanup_activation_window(_token: &nndesk_application::WindowInstanceToken) {}

#[cfg(test)]
#[path = "../tests/suites/standalone_activation.rs"]
mod tests;
