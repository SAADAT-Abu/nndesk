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
            set_foreground: Box::new(|handle| {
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

/// 构造固定窗口与代次的激活请求，减少各用例重复样板。
fn request(handle: u64, command: ActivationCommand) -> ActivationRequest {
    ActivationRequest {
        window_id: 7,
        generation: 3,
        handle,
        command,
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
        set_foreground: Box::new(|_| true),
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
        window_id: 7,
        generation: initial,
        handle: 1001,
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

/// 可编程 Z 序假后端，记录每次调用并可按调用次序模拟失败或异步重试。
struct FakeZOrder {
    topmost: bool,
    promote_ok: bool,
    promote_sets_topmost: bool,
    immediate_ok: bool,
    immediate_clears: bool,
    async_ok: bool,
    async_clears: bool,
    calls: Vec<(bool, bool)>,
}

impl FakeZOrder {
    /// 构造正常往返状态机，默认提升成功、立即降级成功并清除置顶。
    fn normal() -> Self {
        Self {
            topmost: false,
            promote_ok: true,
            promote_sets_topmost: true,
            immediate_ok: true,
            immediate_clears: true,
            async_ok: true,
            async_clears: true,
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
}

/// 仅非置顶目标执行往返，普通成功与异步重试降级都必须核对清除样式位。
#[test]
fn z_order_round_trip_checks_promotion_demotion_and_single_async_retry() {
    let mut already = FakeZOrder::normal();
    already.topmost = true;
    assert_eq!(
        z_order_round_trip(1, &mut already),
        ZOrderOutcome::SkippedAlreadyTopmost
    );
    assert!(already.calls.is_empty(), "已置顶目标不得再次提升");

    let mut normal = FakeZOrder::normal();
    assert_eq!(z_order_round_trip(1, &mut normal), ZOrderOutcome::Restored);
    assert_eq!(normal.calls, vec![(true, false), (false, false)]);
    assert!(!normal.topmost);

    let mut retry = FakeZOrder::normal();
    retry.immediate_ok = false;
    retry.immediate_clears = false;
    assert_eq!(z_order_round_trip(1, &mut retry), ZOrderOutcome::Restored);
    assert_eq!(
        retry.calls,
        vec![(true, false), (false, false), (false, true)]
    );
    assert!(!retry.topmost);
}

/// 提升失败不得伪装成功；若系统意外残留置顶或降级失败，必须显式失败并触发回滚。
#[test]
fn z_order_round_trip_rejects_failed_promotion_and_stuck_topmost() {
    let mut promote_failed = FakeZOrder::normal();
    promote_failed.promote_ok = false;
    assert_eq!(
        z_order_round_trip(1, &mut promote_failed),
        ZOrderOutcome::Failed
    );
    assert!(!promote_failed.topmost);
    assert_eq!(promote_failed.calls, vec![(true, false)]);

    let mut stuck = FakeZOrder::normal();
    stuck.immediate_ok = false;
    stuck.immediate_clears = false;
    stuck.async_ok = false;
    stuck.async_clears = false;
    assert_eq!(z_order_round_trip(1, &mut stuck), ZOrderOutcome::Failed);
    assert!(stuck.topmost, "假后端持续拒绝降级时保持置顶供断言");
    assert!(stuck.calls.iter().any(|(topmost, _)| !*topmost));
    assert!(
        stuck.calls.len() >= 4,
        "立即降级、一次异步重试与守卫回滚都应尝试"
    );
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
        window_id: 8,
        generation: 4,
        handle: 1002,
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
