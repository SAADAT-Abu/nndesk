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
    assert!(is_transient_owned_popup("#32768", 0, 0));
    assert!(is_transient_owned_popup(
        "Chrome_WidgetWin_1",
        0x8000_0000,
        0x0000_0080
    ));
    assert!(is_transient_owned_popup(
        "Dropdown",
        0x8000_0000,
        0x0800_0000
    ));
    assert!(!is_transient_owned_popup("#32770", 0x8000_0000, 0));
    assert!(!is_transient_owned_popup("App", 0x8000_0000, 0));
    assert!(!is_transient_owned_popup("App", 0x10CF_0000, 0));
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
