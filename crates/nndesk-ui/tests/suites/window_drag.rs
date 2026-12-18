//! `WindowDragRegion` 外置单元测试套件：锁死 macOS 窗口级 Capture 拖动状态机、双击门控、
//! 丢失 MouseUp 自恢复、阻断与多窗口隔离、平台门控以及被控胶囊禁用双击等关键不变量。
//!
//! @author kongweiguang

use super::*;
use gpui_kit::{MouseButton, Point, point, px};
use nndesk_domain::DeviceOs;

/// 统一的拖动区按下原点（模拟迷你窗内 `20px` 窄拖动区的一处落点）。
fn origin() -> Point<Pixels> {
    point(px(10.0), px(10.0))
}

/// 以逻辑像素构造窗口内任意指针位置。
fn at(x: f32, y: f32) -> Point<Pixels> {
    point(px(x), px(y))
}

/// 构造一个已经通过区内左键 Bubble 按下进入 `Pressed` 的真实状态。
fn pressed_state() -> WindowDragState {
    let mut state = WindowDragState::default();
    assert!(state.press(origin(), false, false));
    assert_eq!(state.phase, DragPhase::Pressed { origin: origin() });
    state
}

/// 快速移出窄拖动区后首次移动必须经窗口级 Capture 启动一次移动并拦截事件，后续重复移动不再触发。
#[test]
fn rapid_move_out_of_narrow_drag_region_starts_move_once() {
    let mut state = pressed_state();

    // 指针首帧即远离 20px 窄区并落到 bounds 之外，仍必须命中 StartMove。
    let (action, consume) =
        state.capture_move(at(220.0, 40.0), Some(MouseButton::Left), false, false);
    assert_eq!(action, DragAction::StartMove);
    assert!(consume, "启动移动的移动事件必须拦截，不得泄漏到远端画布");
    assert_eq!(state.phase, DragPhase::Moving);

    // 同一次按下周期内继续移动绝不重复启动系统移动。
    let (repeat, repeat_consume) =
        state.capture_move(at(420.0, 220.0), Some(MouseButton::Left), false, false);
    assert_eq!(repeat, DragAction::None);
    assert!(!repeat_consume);
    assert_eq!(state.phase, DragPhase::Moving);

    // 区外抬起结束移动周期，回到 Idle。
    state.capture_release(MouseButton::Left, false, false);
    assert_eq!(state.phase, DragPhase::Idle);
}

/// `<= 2px` 微抖动保持 `Pressed`（区外微抖动也只拦截事件）从而不抢占双击缩放。
#[test]
fn sub_threshold_jitter_preserves_double_click() {
    let mut state = pressed_state();

    // 区内位移 1.5px 不触发移动、不拦截事件。
    let (action, consume) =
        state.capture_move(at(11.5, 10.0), Some(MouseButton::Left), true, false);
    assert_eq!(action, DragAction::None);
    assert!(!consume);
    assert_eq!(state.phase, DragPhase::Pressed { origin: origin() });

    // 位移 1.41px 但已越出 bounds：保持 Pressed 以便双击，同时拦截事件防止泄漏。
    let (action, consume) =
        state.capture_move(at(11.0, 11.0), Some(MouseButton::Left), false, false);
    assert_eq!(action, DragAction::None);
    assert!(consume);
    assert_eq!(state.phase, DragPhase::Pressed { origin: origin() });

    // 区内抬起进入 ReleasedForClick，随后双击消费且立即回到 Idle。
    state.capture_release(MouseButton::Left, true, false);
    assert_eq!(state.phase, DragPhase::ReleasedForClick);
    assert_eq!(state.double_click(false), DragAction::TitlebarDoubleClick);
    assert_eq!(state.phase, DragPhase::Idle);
}

/// 位移严格超过 `2px` 阈值才进入 `Moving`；恰好 `2px` 边界仍不启动移动。
#[test]
fn drag_over_threshold_starts_move_and_cancels_double_click() {
    let mut boundary = pressed_state();
    let (action, consume) =
        boundary.capture_move(at(12.0, 10.0), Some(MouseButton::Left), true, false);
    assert_eq!(action, DragAction::None);
    assert!(!consume);
    assert_eq!(boundary.phase, DragPhase::Pressed { origin: origin() });

    let mut state = pressed_state();
    let (action, consume) =
        state.capture_move(at(12.5, 10.0), Some(MouseButton::Left), true, false);
    assert_eq!(action, DragAction::StartMove);
    assert!(consume);
    assert_eq!(state.phase, DragPhase::Moving);

    // 已进入 Moving 后即使收到双击事件也绝不触发系统缩放。
    assert_eq!(state.double_click(false), DragAction::None);
    assert_eq!(state.phase, DragPhase::Moving);

    // 抬起结束拖动，绝不可能再进入双击资格。
    state.capture_release(MouseButton::Left, true, false);
    assert_eq!(state.phase, DragPhase::Idle);
    assert_eq!(state.double_click(false), DragAction::None);
}

/// `Idle`、`default_prevented`、区外/非左键抬起与已消费周期均不得触发双击。
#[test]
fn idle_default_prevented_outside_release_and_repeat_never_double_click() {
    let mut idle = WindowDragState::default();
    assert_eq!(idle.double_click(false), DragAction::None);

    // `default_prevented` 不得建立 Pressed 资格，随后即使区外释放也不能进入双击态。
    let mut prevented = WindowDragState::default();
    assert!(!prevented.press(origin(), true, false));
    assert_eq!(prevented.phase, DragPhase::Idle);
    prevented.capture_release(MouseButton::Left, true, false);
    assert_eq!(prevented.phase, DragPhase::Idle);
    assert_eq!(prevented.double_click(false), DragAction::None);

    // 区外抬起与非左键抬起都直接回到 Idle。
    let mut outside = pressed_state();
    outside.capture_release(MouseButton::Left, false, false);
    assert_eq!(outside.phase, DragPhase::Idle);
    assert_eq!(outside.double_click(false), DragAction::None);

    let mut right_up = pressed_state();
    right_up.capture_release(MouseButton::Right, true, false);
    assert_eq!(right_up.phase, DragPhase::Idle);
    assert_eq!(right_up.double_click(false), DragAction::None);

    // 单次双击只消费一次，同一周期重复事件不再触发。
    let mut single = pressed_state();
    single.capture_release(MouseButton::Left, true, false);
    assert_eq!(single.double_click(false), DragAction::TitlebarDoubleClick);
    assert_eq!(single.double_click(false), DragAction::None);
}

/// 丢失 MouseUp 后，下一次无左键移动或新按下都必须自恢复，不残留旧拖动/双击资格。
#[test]
fn lost_mouse_up_recovers_on_unpressed_move_or_new_press() {
    // 丢失抬起后，下一次无左键移动清除 Pressed。
    let mut pressed = pressed_state();
    let (action, consume) = pressed.capture_move(at(13.0, 10.0), None, true, false);
    assert_eq!(action, DragAction::None);
    assert!(!consume);
    assert_eq!(pressed.phase, DragPhase::Idle);

    // 混入右键移动同样清除资格。
    let mut right_move = pressed_state();
    let (action, _) =
        right_move.capture_move(at(18.0, 10.0), Some(MouseButton::Right), true, false);
    assert_eq!(action, DragAction::None);
    assert_eq!(right_move.phase, DragPhase::Idle);

    // 已在 Moving 时丢失抬起，下一次无左键移动自恢复到 Idle。
    let mut moving = pressed_state();
    assert_eq!(
        moving
            .capture_move(at(30.0, 10.0), Some(MouseButton::Left), false, false)
            .0,
        DragAction::StartMove
    );
    assert_eq!(
        moving.capture_move(at(31.0, 10.0), None, false, false).0,
        DragAction::None
    );
    assert_eq!(moving.phase, DragPhase::Idle);

    // 残留 ReleasedForClick/Moving 后新的区内左键按下直接覆盖为全新 Pressed 周期。
    let mut stale = pressed_state();
    stale.capture_release(MouseButton::Left, true, false);
    assert!(stale.press(origin(), false, false));
    assert_eq!(stale.phase, DragPhase::Pressed { origin: origin() });
    assert_eq!(
        stale
            .capture_move(at(30.0, 10.0), Some(MouseButton::Left), true, false)
            .0,
        DragAction::StartMove
    );

    // Capture 按下阶段：非左键或区外按下立即清空旧周期。
    let mut reset_button = pressed_state();
    reset_button.capture_press(MouseButton::Right, true);
    assert_eq!(reset_button.phase, DragPhase::Idle);
    let mut reset_outside = pressed_state();
    reset_outside.capture_press(MouseButton::Left, false);
    assert_eq!(reset_outside.phase, DragPhase::Idle);
}

/// 全屏或模态阻断期间禁止建立拖动、启动移动、进入双击态或消费双击。
#[test]
fn fullscreen_or_modal_block_suppresses_drag_and_double_click() {
    let mut blocked = WindowDragState::default();
    assert!(!blocked.press(origin(), false, true));
    assert_eq!(blocked.phase, DragPhase::Idle);
    assert_eq!(
        blocked.capture_move(at(30.0, 10.0), Some(MouseButton::Left), true, true),
        (DragAction::None, false)
    );
    blocked.capture_release(MouseButton::Left, true, true);
    assert_eq!(blocked.phase, DragPhase::Idle);
    assert_eq!(blocked.double_click(true), DragAction::None);

    // 按住期间进入全屏/模态：移动立即清资格且不启动系统移动。
    let mut cancels = pressed_state();
    let (action, consume) =
        cancels.capture_move(at(30.0, 10.0), Some(MouseButton::Left), true, true);
    assert_eq!(action, DragAction::None);
    assert!(!consume);
    assert_eq!(cancels.phase, DragPhase::Idle);

    // 阻断状态下的抬起不得产生 ReleasedForClick。
    let mut blocked_release = pressed_state();
    blocked_release.capture_release(MouseButton::Left, true, true);
    assert_eq!(blocked_release.phase, DragPhase::Idle);
    assert_eq!(blocked_release.double_click(false), DragAction::None);

    // 已有 ReleasedForClick 时打开阻断层：抑制双击并立即清回 Idle，解除阻断后不得补触发过期双击。
    let mut blocked_double = pressed_state();
    blocked_double.capture_release(MouseButton::Left, true, false);
    assert_eq!(blocked_double.phase, DragPhase::ReleasedForClick);
    assert_eq!(blocked_double.double_click(true), DragAction::None);
    assert_eq!(blocked_double.phase, DragPhase::Idle);
    assert_eq!(blocked_double.double_click(false), DragAction::None);
    assert_eq!(blocked_double.phase, DragPhase::Idle);
}

/// 多窗口各自持有状态，互不消费、清除或串扰对方资格。
#[test]
fn multiple_windows_keep_drag_state_isolated() {
    let mut window_a = pressed_state();
    let mut window_b = pressed_state();

    assert_eq!(
        window_a
            .capture_move(at(30.0, 10.0), Some(MouseButton::Left), true, false)
            .0,
        DragAction::StartMove
    );
    assert_eq!(window_a.phase, DragPhase::Moving);
    assert_eq!(window_b.phase, DragPhase::Pressed { origin: origin() });

    // 窗口 A 的抬起/双击不会改变仍处于 Pressed 的窗口 B。
    window_a.capture_release(MouseButton::Left, true, false);
    assert_eq!(window_a.phase, DragPhase::Idle);
    assert_eq!(window_b.phase, DragPhase::Pressed { origin: origin() });

    // 窗口 B 独立完成微抖动、抬起与双击周期。
    assert_eq!(
        window_b
            .capture_move(at(10.5, 10.0), Some(MouseButton::Left), true, false)
            .0,
        DragAction::None
    );
    window_b.capture_release(MouseButton::Left, true, false);
    assert_eq!(window_b.phase, DragPhase::ReleasedForClick);
    assert_eq!(
        window_b.double_click(false),
        DragAction::TitlebarDoubleClick
    );
    assert_eq!(window_b.phase, DragPhase::Idle);
}

/// 仅 macOS 启用显式拖动；Windows/Linux/未知平台不产生任何应用侧拖动或双击动作。
#[test]
fn windows_and_linux_disable_explicit_drag_actions() {
    for os in [DeviceOs::Windows, DeviceOs::Linux, DeviceOs::Unknown] {
        assert!(!uses_explicit_drag(os));
    }
    assert!(uses_explicit_drag(DeviceOs::MacOs));
}

/// 被控提示胶囊关闭双击监听，但仍保留 macOS 左键拖动能力。
#[test]
fn controlled_banner_disables_double_click_but_keeps_drag() {
    let banner = WindowDragRegion::new("host-controlled-banner-drag").allow_double_click(false);
    assert!(!banner.allow_double_click);

    let normal = WindowDragRegion::new("session-topbar-drag-space");
    assert!(normal.allow_double_click);

    // 轻量 on_press 回调可被拖动区保存，用于收起非模态菜单/顶栏弹层。
    let region = WindowDragRegion::new("nndesk-terminal-topbar-drag").on_press(|_, _, _| {});
    assert!(region.on_press.is_some());

    // 禁用双击不影响左键按下后越过阈值的拖动启动。
    let mut state = pressed_state();
    assert_eq!(
        state
            .capture_move(at(30.0, 10.0), Some(MouseButton::Left), true, false)
            .0,
        DragAction::StartMove
    );
    assert_eq!(state.phase, DragPhase::Moving);
}

/// P2-02：`cancel()` 幂等复位——从 Pressed/Moving/ReleasedForClick 任意状态都能立即回到 Idle，
/// 且重复调用不产生副作用；取消后不得残留双击资格或拖动状态。
#[test]
fn cancel_resets_any_phase_to_idle_idempotently() {
    // 从 Pressed 取消。
    let mut pressed = pressed_state();
    pressed.cancel();
    assert_eq!(pressed.phase, DragPhase::Idle);
    assert_eq!(pressed.double_click(false), DragAction::None);

    // 从 Moving 取消（模拟窗口失焦/系统接管拖动）。
    let mut moving = pressed_state();
    assert_eq!(
        moving
            .capture_move(at(30.0, 10.0), Some(MouseButton::Left), false, false)
            .0,
        DragAction::StartMove
    );
    assert_eq!(moving.phase, DragPhase::Moving);
    moving.cancel();
    assert_eq!(moving.phase, DragPhase::Idle);
    // 取消后即使收到抬起也不应产生 ReleasedForClick。
    moving.capture_release(MouseButton::Left, true, false);
    assert_eq!(moving.phase, DragPhase::Idle);
    assert_eq!(moving.double_click(false), DragAction::None);

    // 从 ReleasedForClick 取消（模拟遮罩开启清除单击残留）。
    let mut released = pressed_state();
    released.capture_release(MouseButton::Left, true, false);
    assert_eq!(released.phase, DragPhase::ReleasedForClick);
    released.cancel();
    assert_eq!(released.phase, DragPhase::Idle);
    assert_eq!(released.double_click(false), DragAction::None);

    // 幂等性：重复 cancel 不产生副作用。
    let mut idle = WindowDragState::default();
    idle.cancel();
    idle.cancel();
    assert_eq!(idle.phase, DragPhase::Idle);

    // 取消后新的按下周期不受影响。
    let mut reused = pressed_state();
    reused.cancel();
    assert!(reused.press(origin(), false, false));
    assert_eq!(reused.phase, DragPhase::Pressed { origin: origin() });
}

/// 失活和遮罩 opening 直接复位所有阶段，重新活跃不会恢复过期按压或双击资格。
#[test]
fn deactivation_and_mask_opening_reset_immediately() {
    let mut deactivated = pressed_state();
    deactivated.sync_lifecycle(false, false);
    assert_eq!(deactivated.phase, DragPhase::Idle);
    deactivated.sync_lifecycle(true, false);
    assert_eq!(deactivated.phase, DragPhase::Idle);
    assert_eq!(deactivated.double_click(false), DragAction::None);

    let mut moving = pressed_state();
    assert_eq!(
        moving
            .capture_move(at(30.0, 10.0), Some(MouseButton::Left), false, false)
            .0,
        DragAction::StartMove
    );
    moving.sync_lifecycle(true, true);
    assert_eq!(moving.phase, DragPhase::Idle);

    let mut released = pressed_state();
    released.capture_release(MouseButton::Left, true, false);
    assert_eq!(released.phase, DragPhase::ReleasedForClick);
    released.sync_lifecycle(true, true);
    assert_eq!(released.phase, DragPhase::Idle);
    assert_eq!(released.double_click(false), DragAction::None);
}

/// 原生移动接管后立即失效，后续 Capture 移动和抬起不得补触发拖动或双击。
#[test]
fn native_move_takeover_resets_before_the_next_mouse_event() {
    let mut state = pressed_state();
    assert_eq!(
        state
            .capture_move(at(30.0, 10.0), Some(MouseButton::Left), false, false)
            .0,
        DragAction::StartMove
    );
    assert_eq!(state.phase, DragPhase::Moving);
    state.native_move_taken_over();
    assert_eq!(state.phase, DragPhase::Idle);
    assert_eq!(
        state.capture_move(at(40.0, 10.0), Some(MouseButton::Left), false, false),
        (DragAction::None, false)
    );
    state.capture_release(MouseButton::Left, true, false);
    assert_eq!(state.phase, DragPhase::Idle);
    assert_eq!(state.double_click(false), DragAction::None);
}

/// 真实 GPUI 窗口失活观察者同步复位，不依赖下一帧绘制或另一次鼠标事件。
#[gpui_kit::test]
fn real_window_deactivation_resets_drag_state(cx: &mut gpui_kit::TestAppContext) {
    struct Harness {
        state: gpui_kit::Entity<WindowDragState>,
    }
    impl gpui_kit::Render for Harness {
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
