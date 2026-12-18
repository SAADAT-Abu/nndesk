//! 独立应用有界激活控制器回归：成功、拒绝、超时、目标覆盖与单次系统调用。
//! @author kongweiguang

use super::*;
use std::cell::Cell;
use std::time::{Duration, Instant};

/// 可注入的确定性系统状态帐本。
#[derive(Default)]
struct FakeSystem {
    foreground: Cell<u64>,
    iconic: Cell<u64>,
    occluded: Cell<u64>,
    set_foreground_calls: Cell<u32>,
    show_restore_calls: Cell<u32>,
    deny_foreground: Cell<bool>,
    defer_foreground: Cell<bool>,
}

impl FakeSystem {
    /// 将假系统状态包装为控制器回调，记录调用次数并模拟拒绝或延迟切换。
    fn hooks(&self) -> ActivationHooks<'_> {
        ActivationHooks {
            is_foreground: Box::new(|handle| self.foreground.get() == handle),
            is_iconic: Box::new(|handle| self.iconic.get() == handle),
            show_restore: Box::new(|handle| {
                self.show_restore_calls
                    .set(self.show_restore_calls.get() + 1);
                if self.iconic.get() == handle {
                    self.iconic.set(0);
                }
            }),
            set_foreground: Box::new(|request, _| {
                let handle = request.handle;
                self.set_foreground_calls
                    .set(self.set_foreground_calls.get() + 1);
                if self.deny_foreground.get() {
                    return false;
                }
                if !self.defer_foreground.get() {
                    self.foreground.set(handle);
                }
                true
            }),
            occluded: Box::new(|handle| self.occluded.get() == handle),
        }
    }
}

/// 构造固定进程实例身份，HWND 重用测试也使用同一入口。
fn instance(handle: u64) -> ActivationWindowInstance {
    ActivationWindowInstance {
        handle,
        pid: 30,
        process_create_time_100ns: 20,
    }
}

/// 构造固定窗口与代次的激活请求，减少各用例重复样板。
fn request(handle: u64, command: ActivationCommand) -> ActivationRequest {
    ActivationRequest {
        request_id: 1,
        window_id: 7,
        generation: 3,
        handle,
        window_instance: instance(handle),
        command,
    }
}

/// 同步参考实现只存在于外部测试中，生产会话只使用异步入口。
impl ActivationController {
    /// 当前待确认目标三元组，供测试复核会话代次和窗口令牌仍有效。
    pub(crate) fn pending(&self) -> Option<(u64, u64, u64)> {
        self.pending
            .map(|pending| (pending.window_id, pending.generation, pending.handle))
    }

    /// 发起一次有界激活，作为异步生产入口的确定性同步参照。
    pub(crate) fn begin(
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
        let restore = request.command == ActivationCommand::Restore;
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
        if restore && (hooks.is_iconic)(request.handle) {
            (hooks.show_restore)(request.handle);
            self.pending = Some(pending);
            return Vec::new();
        }
        self.attempt_foreground(pending, hooks)
    }

    /// 尝试唯一一次前台申请；系统拒绝直接失败，不附加任何重试循环。
    fn attempt_foreground(
        &mut self,
        mut pending: PendingActivation,
        hooks: &ActivationHooks<'_>,
    ) -> Vec<ActivationEffect> {
        if (hooks.set_foreground)(pending.request(), pending.deadline()) {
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
        } else {
            self.pending = None;
            vec![ActivationEffect::Failed {
                window_id: pending.window_id,
                generation: pending.generation,
                reason: failure_reason(pending.handle, hooks),
            }]
        }
    }

    /// 由 WinEvent 或周期校准驱动观察结果：确认前台、等待恢复完成或到达截止时限。
    pub(crate) fn poll(
        &mut self,
        now: Instant,
        hooks: &ActivationHooks<'_>,
    ) -> Vec<ActivationEffect> {
        let Some(pending) = self.pending else {
            return Vec::new();
        };
        let expired =
            now.saturating_duration_since(pending.started_at) >= ACTIVATION_CONFIRM_TIMEOUT;
        if !pending.foreground_issued {
            if (hooks.is_iconic)(pending.handle) {
                if expired {
                    self.pending = None;
                    return vec![ActivationEffect::Failed {
                        window_id: pending.window_id,
                        generation: pending.generation,
                        reason: failure_reason(pending.handle, hooks),
                    }];
                }
                return Vec::new();
            }
            return self.attempt_foreground(pending, hooks);
        }
        if (hooks.is_foreground)(pending.handle) {
            self.pending = None;
            return vec![ActivationEffect::Confirmed {
                window_id: pending.window_id,
                generation: pending.generation,
            }];
        }
        if expired {
            self.pending = None;
            return vec![ActivationEffect::Failed {
                window_id: pending.window_id,
                generation: pending.generation,
                reason: failure_reason(pending.handle, hooks),
            }];
        }
        Vec::new()
    }
}

/// 已在权威前台的窗口立即确认，不再发出任何 Win32 调用。
#[test]
fn already_foreground_confirms_immediately_without_system_call() {
    let system = FakeSystem::default();
    system.foreground.set(1001);
    let hooks = system.hooks();
    let mut controller = ActivationController::default();
    let now = Instant::now();
    let effects = controller.begin(request(1001, ActivationCommand::Focus), &hooks, now);
    assert_eq!(
        effects,
        vec![ActivationEffect::Confirmed {
            window_id: 7,
            generation: 3
        }]
    );
    assert_eq!(system.set_foreground_calls.get(), 0);
    assert!(controller.pending().is_none());
}

/// 系统请求后立即已在前台时同步确认，不再等待下一次轮询。
#[test]
fn immediate_foreground_confirms_without_extra_poll() {
    let system = FakeSystem::default();
    let hooks = system.hooks();
    let mut controller = ActivationController::default();
    let now = Instant::now();
    let effects = controller.begin(request(1001, ActivationCommand::Focus), &hooks, now);
    assert_eq!(
        effects,
        vec![ActivationEffect::Confirmed {
            window_id: 7,
            generation: 3
        }]
    );
    assert_eq!(system.set_foreground_calls.get(), 1);
    assert!(controller.pending().is_none());
    assert!(
        controller
            .poll(now + Duration::from_millis(20), &hooks)
            .is_empty()
    );
}

/// 系统异步切换时保持待确认，由轮询观察实际前台状态。
#[test]
fn single_foreground_attempt_confirms_on_poll() {
    let system = FakeSystem::default();
    system.defer_foreground.set(true);
    let hooks = system.hooks();
    let mut controller = ActivationController::default();
    let now = Instant::now();
    let effects = controller.begin(request(1001, ActivationCommand::Focus), &hooks, now);
    assert!(effects.is_empty());
    assert_eq!(system.set_foreground_calls.get(), 1);
    assert_eq!(controller.pending(), Some((7, 3, 1001)));
    system.foreground.set(1001);
    let effects = controller.poll(now + Duration::from_millis(20), &hooks);
    assert_eq!(
        effects,
        vec![ActivationEffect::Confirmed {
            window_id: 7,
            generation: 3
        }]
    );
    assert!(controller.pending().is_none());
}

/// 系统拒绝前台时只失败一次并保留遮挡/失焦分类，不进入重试循环。
#[test]
fn denied_foreground_fails_once_and_classifies_occlusion() {
    let system = FakeSystem::default();
    system.deny_foreground.set(true);
    system.occluded.set(1001);
    let hooks = system.hooks();
    let mut controller = ActivationController::default();
    let now = Instant::now();
    let effects = controller.begin(request(1001, ActivationCommand::Focus), &hooks, now);
    assert_eq!(
        effects,
        vec![ActivationEffect::Failed {
            window_id: 7,
            generation: 3,
            reason: Pause::Occluded
        }]
    );
    assert_eq!(system.set_foreground_calls.get(), 1);
    assert!(
        controller
            .poll(now + Duration::from_secs(1), &hooks)
            .is_empty()
    );
}

/// 未获确认时在 500ms 截止后失败，不无限保持激活态。
#[test]
fn pending_activation_times_out_at_deadline() {
    // 接受调用但不改变前台状态，模拟系统忽略前台请求。
    let hooks = ActivationHooks {
        is_foreground: Box::new(|_| false),
        is_iconic: Box::new(|_| false),
        show_restore: Box::new(|_| {}),
        set_foreground: Box::new(|_, _| true),
        occluded: Box::new(|_| false),
    };
    let mut controller = ActivationController::default();
    let now = Instant::now();
    assert!(
        controller
            .begin(request(1001, ActivationCommand::Focus), &hooks, now)
            .is_empty()
    );
    assert!(
        controller
            .poll(now + Duration::from_millis(499), &hooks)
            .is_empty()
    );
    assert_eq!(
        controller.poll(now + Duration::from_millis(500), &hooks),
        vec![ActivationEffect::Failed {
            window_id: 7,
            generation: 3,
            reason: Pause::FocusLost
        }]
    );
}

/// Restore 先恢复最小化窗口，观察到恢复后才发一次前台申请并同步确认。
#[test]
fn restore_iconic_waits_for_restoration_before_foreground() {
    let system = FakeSystem::default();
    system.iconic.set(1001);
    let hooks = system.hooks();
    let mut controller = ActivationController::default();
    let now = Instant::now();
    let effects = controller.begin(request(1001, ActivationCommand::Restore), &hooks, now);
    assert!(effects.is_empty());
    assert_eq!(system.show_restore_calls.get(), 1);
    // FakeSystem 的 show_restore 立即清掉 iconic，下一次轮询申请前台并立即确认。
    assert_eq!(system.set_foreground_calls.get(), 0);
    let effects = controller.poll(now + Duration::from_millis(10), &hooks);
    assert_eq!(
        effects,
        vec![ActivationEffect::Confirmed {
            window_id: 7,
            generation: 3
        }]
    );
    assert_eq!(system.set_foreground_calls.get(), 1);
    assert!(controller.pending().is_none());
    assert!(
        controller
            .poll(now + Duration::from_millis(20), &hooks)
            .is_empty()
    );
}

/// 最小化恢复导致会话换代时不得取消待确认激活，确认结果应落回当前目录代次。
#[test]
fn restore_generation_bump_keeps_pending_and_resolves_current_generation() {
    let mut window = session_window();
    let mut session = WindowSession::default();
    session.reconcile([window.clone()]);
    let initial = current_generation(&session, 7).expect("初始目录代次");
    let system = FakeSystem::default();
    system.iconic.set(1001);
    let hooks = system.hooks();
    let mut controller = ActivationController::default();
    let now = Instant::now();
    let request = ActivationRequest {
        request_id: 1,
        window_id: 7,
        generation: initial,
        handle: 1001,
        window_instance: instance(1001),
        command: ActivationCommand::Restore,
    };
    assert!(controller.begin(request, &hooks, now).is_empty());
    assert_eq!(system.show_restore_calls.get(), 1);
    assert_eq!(controller.pending(), Some((7, initial, 1001)));
    window.minimized = false;
    session.reconcile([window]);
    let restored = current_generation(&session, 7).expect("恢复后的目录代次");
    assert_ne!(restored, initial);
    assert!(session.current_target(7).is_some());
    let slot = session
        .catalog()
        .find(|item| item.window_id == 7)
        .and_then(|item| item.stream_slot)
        .expect("恢复后分配流槽");
    assert!(session.bound(7, slot, restored).is_some());
    let effects = controller.poll(now + Duration::from_millis(20), &hooks);
    assert_eq!(
        effects,
        vec![ActivationEffect::Confirmed {
            window_id: 7,
            generation: initial
        }]
    );
    assert!(controller.pending().is_none());
    assert_eq!(current_generation(&session, 7), Some(restored));
}

/// 归属菜单与工具浮层视为目标在前台，普通无扩展样式的弹窗与模态框不误判。
#[test]
fn transient_owned_popup_classification_excludes_modals() {
    let transient = |class, style: u32, ex: u32| {
        nndesk_application::is_transient_popup(
            class,
            style & 0x8000_0000 != 0,
            ex & (0x0800_0000 | 0x0000_0080) != 0,
        )
    };
    assert!(transient("#32768", 0, 0));
    assert!(transient("Chrome_WidgetWin_1", 0x8000_0000, 0x0000_0080));
    assert!(transient("Dropdown", 0x8000_0000, 0x0800_0000));
    assert!(!transient("#32770", 0x8000_0000, 0));
    assert!(!transient("App", 0x8000_0000, 0));
    assert!(!transient("App", 0x10CF_0000, 0));
}

/// 激活遮挡采样必须复用共享关系分类，禁用 Owner 的模态不得被误判为瞬态浮层。
#[test]
fn activation_popup_classification_uses_shared_relation_rules() {
    assert!(is_verified_owned_transient("#32768", false, false, false));
    assert!(is_verified_owned_transient("Dropdown", false, true, true));
    assert!(!is_verified_owned_transient("#32770", false, true, true));
    assert!(!is_verified_owned_transient("Dropdown", true, true, true));
    assert!(!is_verified_owned_transient("App", false, true, false));
}

/// 附着失败时惰性守卫不得执行未配对解绑，成功后析构恰好解绑一次。
#[test]
fn thread_input_attach_only_detaches_after_successful_attach() {
    use std::rc::Rc;
    let detached = Rc::new(Cell::new(0u32));
    let failed_sink = Rc::clone(&detached);
    let failed = ThreadInputAttach::attach_with(
        7,
        9,
        |_, _| false,
        move |_, _| failed_sink.set(failed_sink.get() + 1),
    );
    assert!(failed.is_none());
    assert_eq!(detached.get(), 0, "附着失败不能触发 Drop 解绑");

    let attached_sink = Rc::clone(&detached);
    let attached = ThreadInputAttach::attach_with(
        7,
        9,
        |_, _| true,
        move |_, _| attached_sink.set(attached_sink.get() + 1),
    );
    assert!(attached.is_some());
    drop(attached);
    assert_eq!(detached.get(), 1, "成功附着后析构应解绑一次");
}

/// 可编程 Z 序假后端，记录每次调用并支持完整窗口实例身份校验与主动恢复。
struct FakeZOrder {
    topmost: bool,
    live_instance: Option<ActivationWindowInstance>,
    promote_ok: bool,
    promote_sets_topmost: bool,
    immediate_ok: bool,
    immediate_clears: bool,
    async_ok: bool,
    async_clears: bool,
    cleanup_pending: Option<(ActivationWindowInstance, bool)>,
    calls: Vec<(bool, bool)>,
}

impl FakeZOrder {
    /// 构造正常往返状态机，默认提升成功、立即降级成功并清除置顶。
    fn normal(instance: ActivationWindowInstance) -> Self {
        Self {
            topmost: false,
            live_instance: Some(instance),
            promote_ok: true,
            promote_sets_topmost: true,
            immediate_ok: true,
            immediate_clears: true,
            async_ok: true,
            async_clears: true,
            cleanup_pending: None,
            calls: Vec::new(),
        }
    }
}

impl ZOrderBackend for FakeZOrder {
    /// 记录置顶/降级调用并更新模拟样式位。
    fn set_topmost(&mut self, _: u64, topmost: bool, async_window_pos: bool) -> bool {
        self.calls.push((topmost, async_window_pos));
        if topmost {
            if self.promote_ok && self.promote_sets_topmost {
                self.topmost = true;
            }
            return self.promote_ok;
        }
        if async_window_pos {
            if self.async_clears {
                self.topmost = false;
            }
            return self.async_ok;
        }
        if self.immediate_clears {
            self.topmost = false;
        }
        self.immediate_ok
    }

    /// 直接返回当前模拟的 `WS_EX_TOPMOST` 样式位。
    fn is_topmost(&self, _: u64) -> bool {
        self.topmost
    }

    /// 核对目标实例仍存活且与登记身份一致，防止 HWND 复用造成误清理。
    fn window_alive_and_same_instance(&self, instance: ActivationWindowInstance) -> bool {
        self.live_instance == Some(instance)
    }

    /// 模拟持久清理登记，原始属性不会被残留值覆盖。
    fn defer_cleanup(&mut self, instance: ActivationWindowInstance, original_topmost: bool) {
        match self.cleanup_pending {
            Some((existing, _)) if existing == instance => {}
            _ => self.cleanup_pending = Some((instance, original_topmost)),
        }
    }

    /// 仅当残留登记绑定同一实例身份时返回 `true`。
    fn cleanup_pending(&self, instance: ActivationWindowInstance) -> bool {
        self.cleanup_pending
            .is_some_and(|(existing, _)| existing == instance)
    }

    /// 先验证实例身份（失效或变化直接淘汰记录），再主动尝试一次 `HWND_NOTOPMOST` 清理残留。
    fn confirm_cleanup(&mut self, instance: ActivationWindowInstance) -> bool {
        let Some((existing, _)) = self.cleanup_pending else {
            return true;
        };
        if existing != instance || !self.window_alive_and_same_instance(instance) {
            self.cleanup_pending = None;
            return true;
        }
        if !self.topmost {
            self.cleanup_pending = None;
            return true;
        }
        let _ = self.set_topmost(instance.handle, false, false);
        if self.topmost {
            return false;
        }
        self.cleanup_pending = None;
        true
    }
}

/// 仅非置顶目标执行往返，普通成功与异步重试降级都必须核对清除样式位。
#[test]
fn z_order_round_trip_checks_promotion_demotion_and_single_async_retry() {
    let inst = instance(1);
    let mut already = FakeZOrder::normal(inst);
    already.topmost = true;
    assert_eq!(
        z_order_round_trip(inst, &mut already),
        ZOrderOutcome::SkippedAlreadyTopmost
    );
    assert!(already.calls.is_empty(), "已置顶目标不得再次提升");

    let mut normal = FakeZOrder::normal(inst);
    assert_eq!(
        z_order_round_trip(inst, &mut normal),
        ZOrderOutcome::Restored
    );
    assert_eq!(normal.calls, vec![(true, false), (false, false)]);
    assert!(!normal.topmost);

    let mut retry = FakeZOrder::normal(inst);
    retry.immediate_ok = false;
    retry.immediate_clears = false;
    assert_eq!(
        z_order_round_trip(inst, &mut retry),
        ZOrderOutcome::Restored
    );
    assert_eq!(
        retry.calls,
        vec![(true, false), (false, false), (false, true)]
    );
    assert!(!retry.topmost);
}

/// 提升失败不得伪装成功；残留置顶登记完整实例身份后，后续确认清理会主动调用降级清除置顶，
/// 无需外力手动改写样式标志即可恢复后续激活。
#[test]
fn z_order_round_trip_rejects_failed_promotion_and_actively_recovers_stuck_topmost() {
    let inst = instance(1);
    let mut promote_failed = FakeZOrder::normal(inst);
    promote_failed.promote_ok = false;
    assert_eq!(
        z_order_round_trip(inst, &mut promote_failed),
        ZOrderOutcome::Failed
    );
    assert!(!promote_failed.topmost);
    assert_eq!(promote_failed.calls, vec![(true, false)]);

    let mut stuck = FakeZOrder::normal(inst);
    stuck.immediate_ok = false;
    stuck.immediate_clears = false;
    stuck.async_ok = false;
    stuck.async_clears = false;
    assert_eq!(z_order_round_trip(inst, &mut stuck), ZOrderOutcome::Failed);
    assert!(stuck.topmost, "系统持续拒绝降级时保持置顶供后续恢复验证");
    assert!(stuck.calls.iter().any(|(topmost, _)| !*topmost));
    let downgrade_calls = stuck.calls.iter().filter(|(topmost, _)| !*topmost).count();
    assert!(
        downgrade_calls <= 2,
        "单一回滚责任：降级补偿最多同步一次+异步一次，实际 {downgrade_calls} 次"
    );
    assert_eq!(stuck.cleanup_pending, Some((inst, false)));

    // 系统仍拒绝降级时，confirm_cleanup 会主动尝试一次 HWND_NOTOPMOST，仍置顶则返回 CleanupRequired。
    let calls_before_confirm = stuck.calls.len();
    assert_eq!(
        z_order_round_trip(inst, &mut stuck),
        ZOrderOutcome::CleanupRequired
    );
    assert_eq!(
        stuck.calls.len(),
        calls_before_confirm + 1,
        "confirm_cleanup 必须主动尝试一次降级而非只被动查询"
    );
    assert_eq!(stuck.calls.last(), Some(&(false, false)));
    assert_eq!(stuck.cleanup_pending, Some((inst, false)));

    // 一旦系统允许降级，绝不手动改写 stuck.topmost = false，confirm_cleanup 必须真实调用降级清除残留并恢复激活。
    stuck.immediate_ok = true;
    stuck.immediate_clears = true;
    stuck.async_ok = true;
    stuck.async_clears = true;
    assert_eq!(
        z_order_round_trip(inst, &mut stuck),
        ZOrderOutcome::Restored
    );
    assert!(stuck.cleanup_pending.is_none());
    assert!(!stuck.topmost);
}

/// 后台主动恢复协调器：降级失败后立即调度有界退避后台任务，自动执行 `HWND_NOTOPMOST` 清除残留；
/// 若窗口销毁或 HWND 被其他进程实例复用，立即淘汰记录绝不误操作新窗口。
#[test]
fn topmost_recovery_coordinator_clears_residue_in_background_and_evicts_reused_hwnd() {
    use std::sync::{Condvar, Mutex};

    struct SharedOpsState {
        live: Option<ActivationWindowInstance>,
        topmost: bool,
        clear_succeeds_after: usize,
        clear_calls: usize,
    }

    struct FakeRecoveryOps {
        state: Arc<(Mutex<SharedOpsState>, Condvar)>,
    }

    impl TopmostRecoveryOps for FakeRecoveryOps {
        fn is_same_alive_instance(&self, instance: ActivationWindowInstance) -> bool {
            self.state.0.lock().unwrap().live == Some(instance)
        }

        fn is_topmost(&self, _: u64) -> bool {
            self.state.0.lock().unwrap().topmost
        }

        fn try_clear_topmost(&self, _: u64) -> bool {
            let (lock, cv) = &*self.state;
            let mut guard = lock.lock().unwrap();
            guard.clear_calls += 1;
            let ok = guard.clear_calls >= guard.clear_succeeds_after;
            if ok {
                guard.topmost = false;
            }
            cv.notify_all();
            ok
        }
    }

    struct CoordinatorZOrder<'a> {
        ops: Arc<(Mutex<SharedOpsState>, Condvar)>,
        recovery: &'a TopmostRecoveryCoordinator,
    }

    impl ZOrderBackend for CoordinatorZOrder<'_> {
        fn set_topmost(&mut self, _: u64, topmost: bool, _: bool) -> bool {
            let (lock, _) = &*self.ops;
            let mut guard = lock.lock().unwrap();
            if topmost {
                guard.topmost = true;
                return true;
            }
            // 首次同步与异步回滚均拒绝降级，迫使走 defer_cleanup 后台主动恢复任务。
            false
        }

        fn is_topmost(&self, _: u64) -> bool {
            self.ops.0.lock().unwrap().topmost
        }

        fn window_alive_and_same_instance(&self, instance: ActivationWindowInstance) -> bool {
            self.ops.0.lock().unwrap().live == Some(instance)
        }

        fn defer_cleanup(&mut self, instance: ActivationWindowInstance, original_topmost: bool) {
            self.recovery.defer_cleanup(instance, original_topmost);
        }

        fn cleanup_pending(&self, instance: ActivationWindowInstance) -> bool {
            self.recovery.cleanup_pending(instance)
        }

        fn confirm_cleanup(&mut self, instance: ActivationWindowInstance) -> bool {
            self.recovery.confirm_cleanup(instance)
        }
    }

    // 1. 第 2 次后台退避尝试后系统恢复成功，后台任务自动清掉残留并清除登记。
    let inst = instance(1001);
    let shared = Arc::new((
        Mutex::new(SharedOpsState {
            live: Some(inst),
            topmost: false,
            clear_succeeds_after: 2,
            clear_calls: 0,
        }),
        Condvar::new(),
    ));
    let recovery = TopmostRecoveryCoordinator::with_backoffs(
        Arc::new(FakeRecoveryOps {
            state: Arc::clone(&shared),
        }),
        vec![
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
        ],
    );
    let mut backend = CoordinatorZOrder {
        ops: Arc::clone(&shared),
        recovery: &recovery,
    };
    assert_eq!(
        z_order_round_trip(inst, &mut backend),
        ZOrderOutcome::Failed
    );
    assert!(recovery.cleanup_pending(inst));
    // 原本已置顶的窗口绝不能进入残留清理表，防止误清用户原有置顶属性。
    let already_topmost = instance(1009);
    recovery.defer_cleanup(already_topmost, true);
    assert!(!recovery.cleanup_pending(already_topmost));

    // 等待条件变量通知：后台主动任务会自行完成两次尝试并清掉 topmost 与登记。
    let deadline = Instant::now() + Duration::from_secs(2);
    {
        let (lock, cv) = &*shared;
        let mut guard = lock.lock().unwrap();
        while guard.topmost || recovery.cleanup_pending(inst) {
            let now = Instant::now();
            assert!(now < deadline, "后台主动恢复任务超时未清除残留置顶");
            let (next, _) = cv
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap();
            guard = next;
        }
        assert_eq!(guard.clear_calls, 2);
    }

    // 2. HWND 被新实例复用（process_create_time_100ns 变化）或销毁时，必须立即淘汰旧记录且绝不操作新窗口。
    let reused_shared = Arc::new((
        Mutex::new(SharedOpsState {
            live: Some(ActivationWindowInstance {
                handle: 2002,
                pid: 99,
                process_create_time_100ns: 777,
            }),
            topmost: true,
            clear_succeeds_after: 99,
            clear_calls: 0,
        }),
        Condvar::new(),
    ));
    let reused_recovery = TopmostRecoveryCoordinator::with_backoffs(
        Arc::new(FakeRecoveryOps {
            state: Arc::clone(&reused_shared),
        }),
        vec![Duration::from_secs(60)],
    );
    let stale_inst = instance(2002);
    reused_recovery.defer_cleanup(stale_inst, false);
    assert!(reused_recovery.cleanup_pending(stale_inst));

    let new_inst = ActivationWindowInstance {
        handle: 2002,
        pid: 99,
        process_create_time_100ns: 777,
    };
    assert!(!reused_recovery.cleanup_pending(new_inst));
    assert!(reused_recovery.confirm_cleanup(new_inst));
    assert!(
        !reused_recovery.cleanup_pending(stale_inst),
        "旧实例已失效时确认清理必须淘汰陈旧记录"
    );
    assert_eq!(
        reused_shared.0.lock().unwrap().clear_calls,
        0,
        "HWND 被新实例复用时绝不能对其执行 HWND_NOTOPMOST"
    );

    // 3. 持续失败时必须遵守有界重试次数上限，不能无限重试。
    let bounded_shared = Arc::new((
        Mutex::new(SharedOpsState {
            live: Some(inst),
            topmost: true,
            clear_succeeds_after: usize::MAX,
            clear_calls: 0,
        }),
        Condvar::new(),
    ));
    let bounded_recovery = TopmostRecoveryCoordinator::with_backoffs(
        Arc::new(FakeRecoveryOps {
            state: Arc::clone(&bounded_shared),
        }),
        vec![Duration::from_millis(1), Duration::from_millis(1)],
    );
    bounded_recovery.defer_cleanup(inst, false);
    let deadline = Instant::now() + Duration::from_secs(2);
    {
        let (lock, cv) = &*bounded_shared;
        let mut guard = lock.lock().unwrap();
        while guard.clear_calls < 2
            || bounded_recovery
                .shared
                .worker_running
                .load(Ordering::Acquire)
        {
            let now = Instant::now();
            assert!(now < deadline, "有界后台重试未在期限内收敛退出");
            let (next, _) = cv.wait_timeout(guard, Duration::from_millis(10)).unwrap();
            guard = next;
        }
        assert_eq!(guard.clear_calls, 2);
    }
    assert!(bounded_recovery.cleanup_pending(inst));
}

/// 多采样点遮挡：DWM 外框先与虚拟桌面求交，任一点可见或查询歧义都回退失焦。
#[test]
fn occlusion_sampling_clips_to_desktop_and_falls_back_on_ambiguity() {
    let window = SampleRect {
        left: -200,
        top: -100,
        width: 800,
        height: 600,
    };
    let desktop = SampleRect {
        left: -50,
        top: -20,
        width: 1000,
        height: 700,
    };
    let clipped = intersect_sample_rect(window, desktop).expect("应有交集");
    assert_eq!(
        clipped,
        SampleRect {
            left: -50,
            top: -20,
            width: 650,
            height: 520,
        }
    );
    let points = occlusion_sample_points(clipped);
    assert_eq!(points.len(), 5);
    assert_eq!(points[0], (275, 240));
    for (x, y) in points {
        assert!(x >= clipped.left && x < clipped.left + clipped.width);
        assert!(y >= clipped.top && y < clipped.top + clipped.height);
    }
    assert!(
        intersect_sample_rect(
            SampleRect {
                left: 0,
                top: 0,
                width: 10,
                height: 10,
            },
            desktop
        )
        .is_some()
    );
    assert!(
        intersect_sample_rect(
            SampleRect {
                left: 5000,
                top: 0,
                width: 10,
                height: 10,
            },
            desktop
        )
        .is_none()
    );

    let foreign = [OcclusionHit::Foreign; 5];
    assert!(is_occluded_from_hits(&foreign));
    let mut owned = foreign;
    owned[2] = OcclusionHit::TargetOrOwned;
    assert!(!is_occluded_from_hits(&owned), "归属菜单不算遮挡");
    let mut ambiguous = foreign;
    ambiguous[4] = OcclusionHit::Ambiguous;
    assert!(!is_occluded_from_hits(&ambiguous), "歧义应回退失焦");
    assert!(!is_occluded_from_hits(&[]));
}

/// 构造最小会话窗口，用于验证最小化恢复及目录代次变化。
fn session_window() -> nndesk_application::DiscoveredWindow {
    let rect = nndesk_application::DiscoveredWindowRect {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    nndesk_application::DiscoveredWindow {
        window_id: 7,
        parent_window_id: None,
        token: nndesk_application::WindowInstanceToken {
            handle: nndesk_application::NativeWindowHandle(1001),
            pid: 30,
            process_create_time_100ns: 20,
            class_name: "App".into(),
        },
        app_id: "app".into(),
        title: "窗口".into(),
        kind: nndesk_application::DiscoveredWindowKind::Main,
        rect,
        client_rect: rect,
        dpi_scale_percent: 100,
        minimized: true,
        maximized: false,
        focused: true,
        z_order: 0,
    }
}

/// 新显式目标覆盖旧待确认目标，旧目标结果不再出现。
#[test]
fn newer_target_supersedes_older_pending() {
    let system = FakeSystem::default();
    system.defer_foreground.set(true);
    let hooks = system.hooks();
    let mut controller = ActivationController::default();
    let now = Instant::now();
    assert!(
        controller
            .begin(request(1001, ActivationCommand::Focus), &hooks, now)
            .is_empty()
    );
    let second = ActivationRequest {
        request_id: 2,
        window_id: 8,
        generation: 4,
        handle: 1002,
        window_instance: instance(1002),
        command: ActivationCommand::Focus,
    };
    assert!(controller.begin(second, &hooks, now).is_empty());
    assert_eq!(controller.pending(), Some((8, 4, 1002)));
    assert_eq!(system.set_foreground_calls.get(), 2);
    system.foreground.set(1002);
    let effects = controller.poll(now + Duration::from_millis(10), &hooks);
    assert_eq!(
        effects,
        vec![ActivationEffect::Confirmed {
            window_id: 8,
            generation: 4
        }]
    );
}

/// 构造独立请求身份，窗口 A/B 和请求序号均不混用。
fn activation_request(request_id: u64, handle: u64) -> ActivationRequest {
    ActivationRequest {
        request_id,
        window_id: handle,
        generation: 1,
        handle,
        window_instance: instance(handle),
        command: ActivationCommand::Focus,
    }
}

/// 以 yield 轮询代替固定 sleep，等待有界异步结果。
fn wait_activation_result(executor: &ActivationExecutor, request_id: u64) -> ActivationOutcome {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(outcome) = executor.take_result(request_id) {
            return outcome;
        }
        assert!(Instant::now() < deadline, "worker 结果等待超时");
        std::thread::yield_now();
    }
}

/// A 永久阻塞时 B 仍可提交并消费结果，Session 主循环不被 500ms 同步等待卡死。
#[test]
fn activation_executor_isolates_blocked_target_and_preserves_sibling_results() {
    let (a_started_tx, a_started_rx) = std::sync::mpsc::channel();
    let (a_release_tx, a_release_rx) = std::sync::mpsc::channel();
    let a_release = std::sync::Arc::new(std::sync::Mutex::new(a_release_rx));
    let a_late_executed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let late_sink = std::sync::Arc::clone(&a_late_executed);
    let (b_executed_tx, b_executed_rx) = std::sync::mpsc::channel();
    let executor = ActivationExecutor::new(std::sync::Arc::new(move |task| {
        match task.request().handle {
            1001 => {
                a_started_tx.send(()).unwrap();
                let _ = a_release.lock().unwrap().recv();
                late_sink.store(!task.is_cancelled(), Ordering::Release);
                ActivationOutcome::failed(Pause::FocusLost)
            }
            1002 => {
                b_executed_tx.send(()).unwrap();
                ActivationOutcome::succeeded()
            }
            _ => ActivationOutcome::failed(Pause::CaptureError),
        }
    }));
    let a = activation_request(1, 1001);
    assert!(executor.submit(
        a,
        Instant::now() + Duration::from_secs(5),
        std::sync::Arc::new(|| true),
    ));
    a_started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("A worker 必须启动");
    assert!(executor.take_result(a.request_id).is_none());

    let b = activation_request(2, 1002);
    assert!(executor.submit(
        b,
        Instant::now() + Duration::from_secs(5),
        std::sync::Arc::new(|| true),
    ));
    b_executed_rx
        .recv_timeout(Duration::from_millis(250))
        .expect("A 阻塞不得阻止 B 执行");
    assert!(wait_activation_result(&executor, b.request_id).succeeded);

    // 另一条 B 结果保留到 A 取消后，验证结果按 request_id 隔离。
    let b_later = activation_request(3, 1002);
    assert!(executor.submit(
        b_later,
        Instant::now() + Duration::from_secs(5),
        std::sync::Arc::new(|| true),
    ));
    b_executed_rx
        .recv_timeout(Duration::from_millis(250))
        .expect("B 的后续请求也不得被 A 阻塞");
    executor.cancel(a.request_id);
    a_release_tx.send(()).unwrap();
    assert!(!wait_activation_result(&executor, a.request_id).succeeded);
    assert!(!a_late_executed.load(Ordering::Acquire));
    assert!(wait_activation_result(&executor, b_later.request_id).succeeded);
}

/// 过期、取消和实例校验失败的任务在执行闭包前即可被淘汰。
#[test]
fn activation_executor_rejects_expired_cancelled_and_invalid_tasks_before_execution() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_sink = std::sync::Arc::clone(&calls);
    let executor = ActivationExecutor::new(std::sync::Arc::new(move |_| {
        calls_sink.fetch_add(1, Ordering::SeqCst);
        ActivationOutcome::succeeded()
    }));
    assert!(!executor.submit(
        activation_request(1, 1001),
        Instant::now(),
        std::sync::Arc::new(|| true),
    ));

    let expired = ActivationTask {
        request: activation_request(2, 1001),
        deadline: Instant::now() - Duration::from_millis(1),
        cancel: std::sync::Arc::new(AtomicBool::new(false)),
        validate: std::sync::Arc::new(|| true),
    };
    let cancelled = ActivationTask {
        request: activation_request(3, 1001),
        deadline: Instant::now() + Duration::from_secs(1),
        cancel: std::sync::Arc::new(AtomicBool::new(true)),
        validate: std::sync::Arc::new(|| true),
    };
    let invalid = ActivationTask {
        request: activation_request(4, 1001),
        deadline: Instant::now() + Duration::from_secs(1),
        cancel: std::sync::Arc::new(AtomicBool::new(false)),
        validate: std::sync::Arc::new(|| false),
    };
    for task in [expired, cancelled, invalid] {
        assert!(!ActivationExecutor::execute_task(&executor.shared, &task).succeeded);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// 连续激活超过目标槽数时，空闲 worker 必须可回收，不能让第 9 个目标永久失败。
#[test]
fn activation_executor_recycles_idle_workers_beyond_target_limit() {
    let executor = ActivationExecutor::new(std::sync::Arc::new(|_| ActivationOutcome::succeeded()));
    for index in 0..(MAX_ACTIVATION_TARGETS + 4) {
        let handle = 2000 + index as u64;
        let request = activation_request(index as u64 + 1, handle);
        assert!(
            executor.submit(
                request,
                Instant::now() + Duration::from_secs(5),
                std::sync::Arc::new(|| true),
            ),
            "第 {} 个不同句柄必须能够提交",
            index + 1
        );
        assert!(wait_activation_result(&executor, request.request_id).succeeded);
    }
    assert!(executor.shared.workers.lock().unwrap().len() <= MAX_ACTIVATION_TARGETS);
    executor.shared.workers.lock().unwrap().clear();
}

/// 空闲 worker 超过回收期限必须自动退出并释放目标槽位。
#[test]
fn activation_executor_retires_idle_worker_after_timeout() {
    let executor = ActivationExecutor::with_idle_timeout(
        std::sync::Arc::new(|_| ActivationOutcome::succeeded()),
        Duration::from_millis(20),
    );
    let request = activation_request(1, 1001);
    assert!(executor.submit(
        request,
        Instant::now() + Duration::from_secs(5),
        std::sync::Arc::new(|| true),
    ));
    assert!(wait_activation_result(&executor, request.request_id).succeeded);
    let deadline = Instant::now() + Duration::from_secs(1);
    while !executor.shared.workers.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "空闲 worker 必须自动退出");
        std::thread::yield_now();
    }
}

/// 激活请求序号必须进程级单调，跨会话共享结果表时不会碰撞。
#[test]
fn activation_request_ids_are_process_wide_and_monotonic() {
    let first = next_request_id();
    let second = next_request_id();
    assert!(first != 0);
    assert!(second > first);
    let ids: std::collections::HashSet<u64> = (0..32).map(|_| next_request_id()).collect();
    assert_eq!(ids.len(), 32);
}

/// 异步控制器在绝对截止时间立即失败，且不在主线程执行遮挡采样。
#[test]
fn async_controller_times_out_without_blocking_occlusion_probe() {
    let hooks = ActivationHooks {
        is_foreground: Box::new(|_| false),
        is_iconic: Box::new(|_| false),
        show_restore: Box::new(|_| {}),
        set_foreground: Box::new(|_, _| true),
        occluded: Box::new(|_| panic!("主循环不得执行阻塞式遮挡采样")),
    };
    let mut controller = ActivationController::default();
    let now = Instant::now();
    assert!(
        controller
            .begin_async(request(1001, ActivationCommand::Focus), &hooks, now)
            .is_empty()
    );
    assert!(
        controller
            .poll_async(now + Duration::from_millis(499), &hooks, None)
            .is_empty()
    );
    assert_eq!(
        controller.poll_async(now + Duration::from_millis(500), &hooks, None),
        vec![ActivationEffect::Failed {
            window_id: 7,
            generation: 3,
            reason: Pause::FocusLost,
        }]
    );
}

/// P1-07：Windows 置顶残留清理标志必须携带 `SWP_ASYNCWINDOWPOS`，防止无响应窗口同步阻塞调用线程。
#[cfg(windows)]
#[test]
fn clear_topmost_flags_include_async_window_pos() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };
    let flags = system::CLEAR_TOPMOST_SWP_FLAGS;
    assert_ne!(
        flags & SWP_ASYNCWINDOWPOS,
        0,
        "HWND_NOTOPMOST 清理必须携带 SWP_ASYNCWINDOWPOS 避免卡死"
    );
    assert_eq!(
        flags & (SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE),
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE
    );
}

/// P1-07：停流/摘窗/退出清理顺序必须先释放窗口输入持键，再执行置顶清理，
/// 即使置顶清理会等待或较慢也不得拖延按住键位与修饰键的立即释放。
#[test]
fn release_input_runs_strictly_before_topmost_cleanup() {
    let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (released_tx, released_rx) = std::sync::mpsc::channel();
    let order_release = std::sync::Arc::clone(&order);
    let order_cleanup = std::sync::Arc::clone(&order);
    super::super::release_input_then_cleanup(
        move || {
            order_release.lock().unwrap().push("release_input");
            released_tx.send(()).unwrap();
        },
        move || {
            // 若清理先于输入释放执行，此处 recv_timeout 将超时并导致断言失败。
            released_rx
                .recv_timeout(Duration::from_millis(200))
                .expect("置顶清理执行前必须已完成输入释放");
            order_cleanup.lock().unwrap().push("cleanup_topmost");
        },
    );
    assert_eq!(
        *order.lock().unwrap(),
        vec!["release_input", "cleanup_topmost"]
    );
}
