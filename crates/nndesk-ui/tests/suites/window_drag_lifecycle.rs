//! `WindowDragRegion` 生命周期与平台门控外置回归套件：
//! - 激活态边沿（`true -> false` 才取消，`false -> false` 非激活浮窗与 `false -> true` 激活上升沿均保留按压）；
//! - 未激活按压经历 120 次渲染帧保持 `Pressed`，首次越阈值只启动一次移动；
//! - 渲染期仅幂等阻断复位、丢失 MouseUp 后控件按下不触发过期拖动；
//! - 平台显式拖动门控与 Linux 客户端 Min/Max/Close 三键动作映射派发；
//! - 真实 GPUI 激活观察者、窗口销毁与 `window.draw(cx)` 渲染帧回归。
//!
//! @author kongweiguang
use super::*;
use gpui_kit::{MouseButton, Point, point, px};
use nndesk_domain::DeviceOs;

/// 统一的拖动区按下原点（逻辑像素）。
fn origin() -> Point<Pixels> {
    point(px(10.0), px(10.0))
}

/// 以逻辑像素构造窗口内任意指针位置。
fn at(x: f32, y: f32) -> Point<Pixels> {
    point(px(x), px(y))
}

/// 构造已进入 `Pressed` 的真实状态，供丢失 MouseUp 与控件按下回归复用。
fn pressed_state() -> WindowDragState {
    let mut state = WindowDragState::default();
    assert!(state.press(origin(), false, false));
    assert_eq!(state.phase, DragPhase::Pressed { origin: origin() });
    state
}
/// 仅 macOS 与 Linux 启用显式拖动；Windows/未知平台不产生应用侧拖动或双击动作，
/// 双击动作按平台分派：macOS 走系统标题栏双击，Linux 调 `zoom_window`。
#[test]
fn platform_gates_enable_explicit_drag_for_macos_and_linux_only() {
    assert!(uses_explicit_drag(DeviceOs::MacOs));
    assert!(uses_explicit_drag(DeviceOs::Linux));
    assert!(!uses_explicit_drag(DeviceOs::Windows));
    assert!(!uses_explicit_drag(DeviceOs::Unknown));

    assert_eq!(
        titlebar_double_click_action(DeviceOs::MacOs),
        TitlebarDoubleClickAction::PlatformTitlebarDoubleClick
    );
    assert_eq!(
        titlebar_double_click_action(DeviceOs::Linux),
        TitlebarDoubleClickAction::ZoomWindow
    );
    assert_eq!(
        titlebar_double_click_action(DeviceOs::Windows),
        TitlebarDoubleClickAction::None
    );
    assert_eq!(
        titlebar_double_click_action(DeviceOs::Unknown),
        TitlebarDoubleClickAction::None
    );
}

/// Linux X11/Wayland 忽略 `on_hit_test_window_control`，客户端自绘三键必须把 `WindowControlArea`
/// 稳定映射为最小化/缩放/关闭动作；同时锁定 `Drag` 区域不产生任何窗口操作。
#[cfg(not(target_os = "macos"))]
#[gpui_kit::test]
fn linux_native_window_control_actions_map_min_max_close(cx: &mut gpui_kit::TestAppContext) {
    use crate::theme::window_controls::{
        WindowControlAction, WindowControlTarget, dispatch_window_control_action,
        window_control_action,
    };
    use gpui_kit::WindowControlArea;
    use std::cell::RefCell;

    #[derive(Default)]
    struct RecordingTarget {
        calls: RefCell<Vec<&'static str>>,
    }
    impl WindowControlTarget for RecordingTarget {
        /// 记录最小化派发，不触发测试平台未实现的系统请求。
        fn minimize_window(&self) {
            self.calls.borrow_mut().push("minimize");
        }

        /// 记录缩放派发，不触发测试平台未实现的系统请求。
        fn zoom_window(&self) {
            self.calls.borrow_mut().push("zoom");
        }

        /// 记录关闭派发，不真正移除测试窗口。
        fn close_window(&mut self, _cx: &mut gpui_kit::App) {
            self.calls.borrow_mut().push("close");
        }
    }

    cx.update(|app| {
        assert_eq!(
            window_control_action(WindowControlArea::Min),
            Some(WindowControlAction::Minimize)
        );
        assert_eq!(
            window_control_action(WindowControlArea::Max),
            Some(WindowControlAction::Zoom)
        );
        assert_eq!(
            window_control_action(WindowControlArea::Close),
            Some(WindowControlAction::Close)
        );
        assert_eq!(window_control_action(WindowControlArea::Drag), None);

        let mut target = RecordingTarget::default();
        for area in [
            WindowControlArea::Min,
            WindowControlArea::Max,
            WindowControlArea::Close,
            WindowControlArea::Drag,
        ] {
            dispatch_window_control_action(area, &mut target, app);
        }
        assert_eq!(*target.calls.borrow(), ["minimize", "zoom", "close"]);
    });
}

/// 构造带有指定初始激活态的纯状态机，直接复现 `WindowDragState::new` 从窗口读取的初值。
fn state_with_activation(last_active: bool) -> WindowDragState {
    WindowDragState {
        phase: DragPhase::Idle,
        last_active,
        _lifecycle: Vec::new(),
    }
}

/// 核心回归（#28/#30）：未激活窗口按下后在 120 次无阻断渲染中必须保持 `Pressed`，
/// 首次越过阈值只启动一次移动，随后重复移动不再触发。
#[test]
fn inactive_press_survives_120_unblocked_renders_and_moves_once() {
    let mut state = state_with_activation(false);
    assert!(state.press(origin(), false, false));

    for _ in 0..120 {
        state.cancel_if_blocked(false);
    }
    assert_eq!(state.phase, DragPhase::Pressed { origin: origin() });

    let (action, consume) =
        state.capture_move(at(30.0, 10.0), Some(MouseButton::Left), true, false);
    assert_eq!(action, DragAction::StartMove);
    assert!(consume);
    assert_eq!(state.phase, DragPhase::Moving);

    let (repeat, repeat_consume) =
        state.capture_move(at(60.0, 10.0), Some(MouseButton::Left), true, false);
    assert_eq!(repeat, DragAction::None);
    assert!(!repeat_consume);
}

/// 非激活浮窗（被控胶囊 `NonactivatingPanel`）全程 `active == false`：
/// 按下、激活态刷新、渲染复查后仍保持按压，随后移动可正常启动系统移动。
#[test]
fn nonactivating_banner_press_refresh_keeps_drag_gesture() {
    let mut state = state_with_activation(false);
    assert!(state.press(origin(), false, false));

    state.observe_window_activation(false);
    state.cancel_if_blocked(false);
    assert_eq!(state.phase, DragPhase::Pressed { origin: origin() });

    let (action, consume) =
        state.capture_move(at(40.0, 10.0), Some(MouseButton::Left), true, false);
    assert_eq!(action, DragAction::StartMove);
    assert!(consume);
}

/// 激活上升沿（`false -> true`，点击/拖动未激活大窗）必须保留在途按压；
/// 只有真实失活下降沿（`true -> false`）立即取消并禁止后续移动或过期双击。
#[test]
fn activation_edges_preserve_press_and_cancel_only_on_falling_edge() {
    let mut rising = state_with_activation(false);
    assert!(rising.press(origin(), false, false));

    rising.observe_window_activation(false);
    assert_eq!(rising.phase, DragPhase::Pressed { origin: origin() });
    rising.observe_window_activation(true);
    assert_eq!(rising.phase, DragPhase::Pressed { origin: origin() });
    assert_eq!(
        rising
            .capture_move(at(30.0, 10.0), Some(MouseButton::Left), true, false)
            .0,
        DragAction::StartMove
    );
    assert_eq!(rising.phase, DragPhase::Moving);

    // 已在 Moving 时窗口真实失活：下降沿立即复位，后续移动不得再次触发。
    rising.observe_window_activation(false);
    assert_eq!(rising.phase, DragPhase::Idle);
    assert_eq!(
        rising.capture_move(at(40.0, 10.0), Some(MouseButton::Left), true, false),
        (DragAction::None, false)
    );

    // 已进入 ReleasedForClick 时真实失活：立即清掉过期双击资格。
    let mut released = state_with_activation(true);
    assert!(released.press(origin(), false, false));
    released.capture_release(MouseButton::Left, true, false);
    assert_eq!(released.phase, DragPhase::ReleasedForClick);
    released.observe_window_activation(false);
    assert_eq!(released.phase, DragPhase::Idle);
    assert_eq!(released.double_click(false), DragAction::None);
}

/// 渲染期阻断只做幂等取消：`cancel_if_blocked(false)` 不碰激活态或按压周期，
/// `cancel_if_blocked(true)`（全屏/模态遮罩）立即清回 `Idle`。
#[test]
fn render_time_block_check_is_idempotent_and_never_reads_activation() {
    for active in [false, true] {
        let mut state = state_with_activation(active);
        assert!(state.press(origin(), false, false));
        state.cancel_if_blocked(false);
        assert_eq!(state.phase, DragPhase::Pressed { origin: origin() });

        state.cancel_if_blocked(true);
        assert_eq!(state.phase, DragPhase::Idle);
        state.cancel_if_blocked(true);
        assert_eq!(state.phase, DragPhase::Idle);
    }
}

/// 丢失 MouseUp 后下一次按下落在被 `.occlude()` 的控件上：窗口级 Capture 先清掉旧 Pressed，
/// 外层区域因控件遮挡不会建立新周期，随后即使左键移动越过阈值也不得触发过期拖动。
#[test]
fn lost_mouse_up_then_control_press_cannot_trigger_stale_drag() {
    let mut state = pressed_state();

    // 新按下落在拖动区边界内的控件上（Capture 只能看到 inside=true 与左键）。
    state.capture_press(MouseButton::Left, true);
    assert_eq!(state.phase, DragPhase::Idle);

    // 外层 Bubbling 的 press 不会执行；后续移动不得启动系统移动。
    let (action, consume) =
        state.capture_move(at(60.0, 10.0), Some(MouseButton::Left), true, false);
    assert_eq!(action, DragAction::None);
    assert!(!consume);
    assert_eq!(state.phase, DragPhase::Idle);

    // 即使控件以 default_prevented 形式把按下传给状态机，也必须清空旧周期而不是复用。
    let mut stale = pressed_state();
    assert!(!stale.press(origin(), true, false));
    assert_eq!(stale.phase, DragPhase::Idle);
    assert_eq!(
        stale.capture_move(at(60.0, 10.0), Some(MouseButton::Left), true, false),
        (DragAction::None, false)
    );
}

/// 真实 GPUI 窗口失活观察者同步复位，不依赖下一帧绘制或另一次鼠标事件。
#[gpui_kit::test]
fn real_window_deactivation_resets_drag_state(cx: &mut gpui_kit::TestAppContext) {
    struct Harness {
        state: gpui_kit::Entity<WindowDragState>,
    }
    impl gpui_kit::Render for Harness {
        /// 空视图仅用于承载实体生命周期与激活观察者。
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            _: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            gpui_kit::div()
        }
    }

    cx.update(gpui_kit::init);
    let (view, cx) = cx.add_window_view(|window, cx| Harness {
        state: cx.new(|cx| WindowDragState::new(window, cx)),
    });
    let state = view.read_with(cx, |harness, _| harness.state.clone());
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    assert!(cx.update(|window, _| window.is_window_active()));
    cx.update(|_, app| {
        state.update(app, |state, _| {
            assert!(state.press(origin(), false, false));
        });
    });
    assert_eq!(
        state.read_with(cx, |state, _| state.phase),
        DragPhase::Pressed { origin: origin() }
    );

    cx.deactivate_window();
    assert_eq!(
        state.read_with(cx, |state, _| state.phase),
        DragPhase::Idle,
        "失活返回时必须已经为 Idle，不得等待下一帧"
    );
}

/// 窗口销毁时 keyed state 及其激活观察者一起释放，不会留下悬挂回调。
#[gpui_kit::test]
fn window_destruction_releases_drag_state_and_observers(cx: &mut gpui_kit::TestAppContext) {
    struct Harness {
        state: gpui_kit::Entity<WindowDragState>,
    }
    impl gpui_kit::Render for Harness {
        /// 空视图仅用于承载待销毁实体。
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            _: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            gpui_kit::div()
        }
    }

    cx.update(gpui_kit::init);
    let (view, cx) = cx.add_window_view(|window, cx| Harness {
        state: cx.new(|cx| WindowDragState::new(window, cx)),
    });
    let state = view.read_with(cx, |harness, _| harness.state.clone());
    let weak = state.downgrade();
    drop(state);
    drop(view);
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert!(weak.upgrade().is_none());
}

/// 真实 GPUI 渲染帧下的非激活拖动回归：每次 `window.draw(cx)` 都复现 `WindowDragRegion`
/// 渲染期的幂等阻断复查，120 次真实绘制不得取消 `Pressed`，随后首次越阈值移动只启动一次。
#[gpui_kit::test]
fn inactive_press_survives_120_real_render_frames_then_moves_once(
    cx: &mut gpui_kit::TestAppContext,
) {
    struct Harness {
        state: gpui_kit::Entity<WindowDragState>,
    }
    impl gpui_kit::Render for Harness {
        /// 渲染时执行与 `WindowDragRegion::render` 相同的 `cancel_if_blocked(false)` 幂等复查。
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            self.state
                .update(cx, |state, _| state.cancel_if_blocked(false));
            gpui_kit::div().size_full()
        }
    }

    cx.update(gpui_kit::init);
    let (view, cx) = cx.add_window_view(|window, cx| Harness {
        state: cx.new(|cx| WindowDragState::new(window, cx)),
    });
    let state = view.read_with(cx, |harness, _| harness.state.clone());
    cx.deactivate_window();
    assert!(!cx.update(|window, _| window.is_window_active()));

    cx.update(|_, app| {
        state.update(app, |state, _| {
            assert!(state.press(origin(), false, false));
        });
    });
    for _ in 0..120 {
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
    }
    assert_eq!(
        state.read_with(cx, |state, _| state.phase),
        DragPhase::Pressed { origin: origin() }
    );
    cx.update(|_, app| {
        state.update(app, |state, _| {
            let (action, consume) =
                state.capture_move(at(30.0, 10.0), Some(MouseButton::Left), true, false);
            assert_eq!(action, DragAction::StartMove);
            assert!(consume);
            assert_eq!(state.phase, DragPhase::Moving);

            // 同一次按下继续移动不得重复启动窗口移动。
            let (repeat, repeat_consume) =
                state.capture_move(at(60.0, 10.0), Some(MouseButton::Left), true, false);
            assert_eq!(repeat, DragAction::None);
            assert!(!repeat_consume);
            state.native_move_taken_over();
            state.capture_release(MouseButton::Left, true, false);
        });
    });
}

/// 真实 GPUI 激活边沿验证：窗口未激活时按下并经历真实绘制帧保持 `Pressed`，
/// 激活上升沿（`false -> true`）不清拖动，真实失活下降沿（`true -> false`）立即取消。
#[gpui_kit::test]
fn real_window_activation_edges_preserve_then_cancel_drag(cx: &mut gpui_kit::TestAppContext) {
    struct Harness {
        state: gpui_kit::Entity<WindowDragState>,
    }
    impl gpui_kit::Render for Harness {
        /// 渲染期复现无阻断复查，真实窗口绘制不改变在途按压生命周期。
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            self.state
                .update(cx, |state, _| state.cancel_if_blocked(false));
            gpui_kit::div().size_full()
        }
    }

    cx.update(gpui_kit::init);
    let (view, cx) = cx.add_window_view(|window, cx| Harness {
        state: cx.new(|cx| WindowDragState::new(window, cx)),
    });
    let state = view.read_with(cx, |harness, _| harness.state.clone());

    cx.deactivate_window();
    assert!(!cx.update(|window, _| window.is_window_active()));
    cx.update(|_, app| {
        state.update(app, |state, _| {
            assert!(state.press(origin(), false, false));
        });
    });
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert_eq!(
        state.read_with(cx, |state, _| state.phase),
        DragPhase::Pressed { origin: origin() }
    );

    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    assert!(cx.update(|window, _| window.is_window_active()));
    assert_eq!(
        state.read_with(cx, |state, _| state.phase),
        DragPhase::Pressed { origin: origin() },
        "激活上升沿不得取消正在进行的按压拖动"
    );

    cx.deactivate_window();
    assert_eq!(
        state.read_with(cx, |state, _| state.phase),
        DragPhase::Idle,
        "真实失活下降沿必须立即取消拖动状态"
    );
}
