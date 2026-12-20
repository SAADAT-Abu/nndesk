//! macOS CGEvent 鼠标生命周期、事件标志与修饰键状态的跨平台回归测试。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::time::{Duration, Instant};

use nndesk_media::input::mac_cgevent::{
    CG_EVENT_FLAG_COMMAND, CG_EVENT_FLAG_CONTROL, CG_EVENT_FLAG_NON_COALESCED, CG_EVENT_FLAG_SHIFT,
    MAC_MOUSE_MOVE_EPSILON_PT, MOUSE_BUTTON_PRIORITY, MacModifierTracker, MacMouseLifecycle,
    MouseEventKind, MouseEventPlan, build_authoritative_cg_flags, compose_cg_flags,
    mouse_button_number,
};
use nndesk_protocol::{ModifierFlags, MouseButton, hid::usage};

const FLAGS: u64 = CG_EVENT_FLAG_SHIFT;

/// 以“真实光标已到目标点”的方式按下，隔离按钮生命周期断言与前置位移断言。
fn press_at(
    state: &mut MacMouseLifecycle,
    button: MouseButton,
    pos: (f64, f64),
    now: Instant,
) -> Vec<MouseEventPlan> {
    state.plan_mouse_press(button, Some(pos), pos, FLAGS, now)
}

/// 在指定位置抬起，返回完整计划以便同时检查可能存在的 Drag 和 Up。
fn release_at(
    state: &mut MacMouseLifecycle,
    button: MouseButton,
    pos: (f64, f64),
) -> Vec<MouseEventPlan> {
    state.plan_mouse_release(button, Some(pos), FLAGS)
}

/// 提取事件类型序列，让测试直接表达用户可见的 CGEvent 生命循环。
fn kinds(plans: &[MouseEventPlan]) -> Vec<MouseEventKind> {
    plans.iter().map(|plan| plan.kind).collect()
}

/// 断言一组 Down/Drag/Up 共用同一套点击身份，防止只检查事件类型而漏掉字段回归。
fn assert_identity(plans: &[MouseEventPlan], event_number: i64, click_state: i64) {
    for plan in plans {
        assert_eq!(plan.event_number, event_number);
        assert_eq!(plan.click_state, click_state);
    }
}

/// 静止点击及容差内的微小位移都不能产生 Dragged，且 Down/Up 编号一致。
#[test]
fn stationary_click_never_emits_dragged() {
    let now = Instant::now();
    let mut state = MacMouseLifecycle::new((10.0, 10.0));
    let down = press_at(&mut state, MouseButton::Left, (10.0, 10.0), now);
    assert_eq!(kinds(&down), vec![MouseEventKind::Down]);

    let up = release_at(
        &mut state,
        MouseButton::Left,
        (10.0 + MAC_MOUSE_MOVE_EPSILON_PT / 2.0, 10.0),
    );
    assert_eq!(kinds(&up), vec![MouseEventKind::Up]);
    assert_identity(&down, down[0].event_number, 1);
    assert_identity(&up, down[0].event_number, 1);
    assert_eq!(down[0].pressure, 1.0);
    assert_eq!(up[0].pressure, 0.0);
}

/// 没有对应 Down 的异常 Up 使用回退身份，且即使坐标跳变也不能伪造 Drag。
#[test]
fn unmatched_release_uses_fallback_identity_without_drag() {
    let mut state = MacMouseLifecycle::new((0.0, 0.0));
    let plans = release_at(&mut state, MouseButton::Right, (20.0, 20.0));

    assert_eq!(kinds(&plans), vec![MouseEventKind::Up]);
    assert_eq!(plans[0].event_number, 0);
    assert_eq!(plans[0].click_state, 1);
    assert_eq!(plans[0].pressure, 0.0);
    assert_eq!(plans[0].pos, (20.0, 20.0));
    assert!(!state.button_lifecycle(MouseButton::Right).pressed);
}

/// 无坐标按下应使用真实光标位置，无坐标抬起则沿用同一追踪位置和点击身份。
#[test]
fn missing_positions_use_observed_press_cursor_and_tracked_release_cursor() {
    let now = Instant::now();
    let mut state = MacMouseLifecycle::new((1.0, 1.0));
    let down = state.plan_mouse_press(MouseButton::Left, None, (40.0, 50.0), FLAGS, now);
    assert_eq!(kinds(&down), vec![MouseEventKind::Down]);
    assert_eq!(down[0].pos, (40.0, 50.0));
    assert_eq!(state.cursor_pos(), (40.0, 50.0));

    let up = state.plan_mouse_release(MouseButton::Left, None, FLAGS);
    assert_eq!(kinds(&up), vec![MouseEventKind::Up]);
    assert_eq!(up[0].pos, (40.0, 50.0));
    assert_identity(&up, down[0].event_number, down[0].click_state);
}

/// 超过容差的抬起位移产生且仅产生一条 Dragged，随后才是 Up。
#[test]
fn moved_click_emits_down_dragged_up_with_shared_identity() {
    let now = Instant::now();
    let mut state = MacMouseLifecycle::new((10.0, 10.0));
    let down = press_at(&mut state, MouseButton::Left, (10.0, 10.0), now);
    let up = release_at(&mut state, MouseButton::Left, (12.0, 10.0));

    assert_eq!(kinds(&down), vec![MouseEventKind::Down]);
    assert_eq!(
        kinds(&up),
        vec![MouseEventKind::Dragged, MouseEventKind::Up]
    );
    assert_identity(&up, down[0].event_number, 1);
    assert_eq!(up[0].pos, (12.0, 10.0));
    assert_eq!(up[1].pos, (12.0, 10.0));
    assert_eq!(up[0].pressure, 1.0);
    assert_eq!(up[1].pressure, 0.0);
}

/// 按下位置与真实光标不同步时先补 Moved；容差内则只有 Down。
#[test]
fn press_syncs_observed_cursor_with_epsilon_boundary() {
    let now = Instant::now();
    let mut state = MacMouseLifecycle::new((0.0, 0.0));
    let plans = state.plan_mouse_press(
        MouseButton::Left,
        Some((10.0, 10.0)),
        (0.0, 0.0),
        FLAGS,
        now,
    );
    assert_eq!(
        kinds(&plans),
        vec![MouseEventKind::Moved, MouseEventKind::Down]
    );
    assert_eq!(plans[0].button, MouseButton::Left);
    assert_eq!(plans[0].event_number, 0);
    assert_eq!(plans[0].click_state, 0);
    assert_eq!(plans[0].pressure, 0.0);
    assert_eq!(plans[1].pos, (10.0, 10.0));
    assert_eq!(state.cursor_pos(), (10.0, 10.0));

    let mut boundary = MacMouseLifecycle::new((0.0, 0.0));
    let plans = boundary.plan_mouse_press(
        MouseButton::Left,
        Some((MAC_MOUSE_MOVE_EPSILON_PT, 0.0)),
        (0.0, 0.0),
        FLAGS,
        now,
    );
    assert_eq!(kinds(&plans), vec![MouseEventKind::Down]);
    assert_eq!(boundary.cursor_pos(), (MAC_MOUSE_MOVE_EPSILON_PT, 0.0));
}

/// 另一个按键已按住时，按下前的位移补偿必须使用该按键的 Drag 身份。
#[test]
fn press_while_chord_held_emits_existing_button_drag() {
    let now = Instant::now();
    let mut state = MacMouseLifecycle::new((0.0, 0.0));
    let left = press_at(&mut state, MouseButton::Left, (0.0, 0.0), now);
    let plans = state.plan_mouse_press(
        MouseButton::Right,
        Some((10.0, 0.0)),
        (0.0, 0.0),
        FLAGS,
        now + Duration::from_millis(20),
    );

    assert_eq!(
        kinds(&plans),
        vec![MouseEventKind::Dragged, MouseEventKind::Down]
    );
    assert_eq!(plans[0].button, MouseButton::Left);
    assert_eq!(plans[0].event_number, left[0].event_number);
    assert_eq!(plans[0].click_state, left[0].click_state);
    assert_eq!(plans[1].button, MouseButton::Right);
    assert_ne!(plans[1].event_number, left[0].event_number);
}

/// 编号从 1 单调递增，有符号回绕时跳过 0 并回到正数序列。
#[test]
fn event_numbers_are_nonzero_monotonic_and_wrap_safely() {
    let now = Instant::now();
    let mut state = MacMouseLifecycle::new((0.0, 0.0));
    let first = press_at(&mut state, MouseButton::Left, (0.0, 0.0), now);
    let _ = release_at(&mut state, MouseButton::Left, (0.0, 0.0));
    let second = press_at(
        &mut state,
        MouseButton::Left,
        (0.0, 0.0),
        now + Duration::from_millis(600),
    );
    assert_eq!(first[0].event_number, 1);
    assert_eq!(second[0].event_number, 2);

    let mut wrapping = MacMouseLifecycle::with_event_number_seed((0.0, 0.0), i64::MAX - 1);
    let max = press_at(&mut wrapping, MouseButton::Left, (0.0, 0.0), now);
    let _ = release_at(&mut wrapping, MouseButton::Left, (0.0, 0.0));
    let wrapped = press_at(
        &mut wrapping,
        MouseButton::Left,
        (0.0, 0.0),
        now + Duration::from_millis(600),
    );
    assert_eq!(max[0].event_number, i64::MAX);
    assert_eq!(wrapped[0].event_number, 1);
    assert_ne!(wrapped[0].event_number, 0);
}

/// 重复 Pressed 按可靠重传处理：沿用原身份，不推进连击计数或事件编号。
#[test]
fn duplicate_press_reuses_identity_without_advancing_click_state() {
    let t0 = Instant::now();
    let mut state = MacMouseLifecycle::new((0.0, 0.0));
    let first = press_at(&mut state, MouseButton::Left, (0.0, 0.0), t0);
    let duplicate = state.plan_mouse_press(
        MouseButton::Left,
        Some((2.0, 0.0)),
        (0.0, 0.0),
        FLAGS,
        t0 + Duration::from_millis(20),
    );
    assert_eq!(
        kinds(&duplicate),
        vec![MouseEventKind::Dragged, MouseEventKind::Down]
    );
    assert_identity(&duplicate, first[0].event_number, 1);

    let up = release_at(&mut state, MouseButton::Left, (2.0, 0.0));
    assert_identity(&up, first[0].event_number, 1);
    let next = press_at(
        &mut state,
        MouseButton::Left,
        (2.0, 0.0),
        t0 + Duration::from_millis(40),
    );
    assert_eq!(next[0].event_number, first[0].event_number + 1);
    assert_eq!(next[0].click_state, 2);
}

/// Left+Right chord 中，运动优先级和 Right 自身抬起位移不能混用 Left 身份。
#[test]
fn multi_button_chord_preserves_per_button_identity_and_priority() {
    let now = Instant::now();
    let mut state = MacMouseLifecycle::new((0.0, 0.0));
    let left = press_at(&mut state, MouseButton::Left, (0.0, 0.0), now);
    let right = press_at(
        &mut state,
        MouseButton::Right,
        (0.0, 0.0),
        now + Duration::from_millis(20),
    );
    assert_ne!(left[0].event_number, right[0].event_number);

    let motion = state.plan_mouse_motion((1.0, 1.0), Some((3, 4)), FLAGS);
    assert_eq!(motion.kind, MouseEventKind::Dragged);
    assert_eq!(motion.button, MouseButton::Left);
    assert_eq!(motion.event_number, left[0].event_number);
    assert_eq!(motion.delta, Some((3, 4)));

    let right_up = release_at(&mut state, MouseButton::Right, (5.0, 1.0));
    assert_eq!(
        kinds(&right_up),
        vec![MouseEventKind::Dragged, MouseEventKind::Up]
    );
    for plan in &right_up {
        assert_eq!(plan.button, MouseButton::Right);
        assert_eq!(plan.event_number, right[0].event_number);
        assert_eq!(plan.click_state, right[0].click_state);
        assert_eq!(plan.button_number, mouse_button_number(MouseButton::Right));
        assert_ne!(plan.event_number, left[0].event_number);
    }
    assert!(state.button_lifecycle(MouseButton::Left).pressed);
    assert!(!state.button_lifecycle(MouseButton::Right).pressed);
}

/// 中键、后退键和前进键在 Down、Drag、Up 上分别携带 2/3/4。
#[test]
fn auxiliary_button_numbers_survive_all_mouse_phases() {
    let now = Instant::now();
    for (button, expected) in [
        (MouseButton::Middle, 2),
        (MouseButton::Back, 3),
        (MouseButton::Forward, 4),
    ] {
        let mut state = MacMouseLifecycle::new((0.0, 0.0));
        let down = press_at(&mut state, button, (0.0, 0.0), now);
        assert_eq!(down[0].button_number, Some(expected));

        let drag = state.plan_mouse_motion((1.0, 0.0), None, FLAGS);
        assert_eq!(drag.kind, MouseEventKind::Dragged);
        assert_eq!(drag.button_number, Some(expected));
        assert_eq!(drag.event_number, down[0].event_number);

        let up = release_at(&mut state, button, (2.0, 0.0));
        assert_eq!(
            kinds(&up),
            vec![MouseEventKind::Dragged, MouseEventKind::Up]
        );
        for plan in &up {
            assert_eq!(plan.button, button);
            assert_eq!(plan.button_number, Some(expected));
            assert_eq!(plan.event_number, down[0].event_number);
        }
    }
}

/// 单、双、三击以及双击后拖拽的 clickState 应在整组事件中保持一致。
#[test]
fn click_state_tracks_single_double_triple_and_double_click_drag() {
    let t0 = Instant::now();
    let mut state = MacMouseLifecycle::new((100.0, 100.0));

    let single = press_at(&mut state, MouseButton::Left, (100.0, 100.0), t0);
    assert_eq!(single[0].click_state, 1);
    let single_up = release_at(&mut state, MouseButton::Left, (100.0, 100.0));
    assert_identity(&single_up, single[0].event_number, 1);

    let double = press_at(
        &mut state,
        MouseButton::Left,
        (100.0, 100.0),
        t0 + Duration::from_millis(100),
    );
    assert_eq!(double[0].click_state, 2);
    let double_drag = release_at(&mut state, MouseButton::Left, (103.0, 100.0));
    assert_eq!(
        kinds(&double_drag),
        vec![MouseEventKind::Dragged, MouseEventKind::Up]
    );
    assert_identity(&double_drag, double[0].event_number, 2);

    let triple = press_at(
        &mut state,
        MouseButton::Left,
        (103.0, 100.0),
        t0 + Duration::from_millis(200),
    );
    assert_eq!(triple[0].click_state, 3);
    let triple_up = release_at(&mut state, MouseButton::Left, (103.0, 100.0));
    assert_identity(&triple_up, triple[0].event_number, 3);
}

/// Moved/Down/Dragged/Up 的 pressure、delta 和空点击字段各有明确契约。
#[test]
fn pressure_delta_and_empty_motion_fields_are_explicit() {
    let now = Instant::now();
    let mut state = MacMouseLifecycle::new((0.0, 0.0));
    let moved = state.plan_mouse_motion((1.0, 2.0), Some((3, 4)), FLAGS);
    assert_eq!(moved.kind, MouseEventKind::Moved);
    assert_eq!(moved.button, MouseButton::Left);
    assert_eq!(moved.event_number, 0);
    assert_eq!(moved.click_state, 0);
    assert_eq!(moved.pressure, 0.0);
    assert_eq!(moved.delta, Some((3, 4)));

    let down = press_at(&mut state, MouseButton::Left, (1.0, 2.0), now);
    assert_eq!(down[0].pressure, 1.0);
    let dragged = state.plan_mouse_motion((2.0, 2.0), Some((1, 0)), FLAGS);
    assert_eq!(dragged.pressure, 1.0);
    assert_eq!(dragged.event_number, down[0].event_number);
    let up = release_at(&mut state, MouseButton::Left, (2.0, 2.0));
    assert_eq!(kinds(&up), vec![MouseEventKind::Up]);
    assert_eq!(up[0].pressure, 0.0);
}

/// 拓扑变更只清除连击历史，进行中按键仍按原身份抬起，后续新点击重新从单击开始。
#[test]
fn click_history_reset_preserves_active_button_identity() {
    let t0 = Instant::now();
    let mut state = MacMouseLifecycle::new((7.0, 8.0));
    let down = press_at(&mut state, MouseButton::Left, (7.0, 8.0), t0);
    state.reset_click_tracking();

    let up = release_at(&mut state, MouseButton::Left, (7.0, 8.0));
    assert_identity(&up, down[0].event_number, down[0].click_state);
    let next = press_at(
        &mut state,
        MouseButton::Left,
        (7.0, 8.0),
        t0 + Duration::from_millis(20),
    );
    assert_eq!(next[0].click_state, 1);
    assert_eq!(next[0].event_number, down[0].event_number + 1);
}

/// 全释放按固定顺序使用每个键保存的身份，随后清空按键和连击状态但保留编号序列。
#[test]
fn release_all_buttons_uses_saved_identity_then_resets_state() {
    let t0 = Instant::now();
    let mut state = MacMouseLifecycle::new((7.0, 8.0));
    let mut downs = Vec::new();
    for (index, button) in MOUSE_BUTTON_PRIORITY.into_iter().enumerate() {
        let down = press_at(
            &mut state,
            button,
            (7.0, 8.0),
            t0 + Duration::from_millis(index as u64),
        );
        downs.push(down[0]);
    }

    let plans = state.plan_release_all_buttons(FLAGS);
    assert_eq!(plans.len(), MOUSE_BUTTON_PRIORITY.len());
    for (index, plan) in plans.iter().enumerate() {
        assert_eq!(plan.kind, MouseEventKind::Up);
        assert_eq!(plan.button, MOUSE_BUTTON_PRIORITY[index]);
        assert_eq!(plan.pos, (7.0, 8.0));
        assert_eq!(plan.event_number, downs[index].event_number);
        assert_eq!(plan.click_state, downs[index].click_state);
        assert_eq!(plan.pressure, 0.0);
        assert!(!state.button_lifecycle(plan.button).pressed);
    }

    let next = press_at(
        &mut state,
        MouseButton::Forward,
        (7.0, 8.0),
        t0 + Duration::from_millis(20),
    );
    assert_eq!(next[0].click_state, 1);
    assert_eq!(next[0].event_number, 6);
}

/// flags 合成只保留 NonCoalesced，强制位开启时也不会带回本机修饰键污染。
#[test]
fn compose_cg_flags_preserves_only_non_coalesced_and_strips_pollution() {
    let polluted =
        CG_EVENT_FLAG_COMMAND | CG_EVENT_FLAG_CONTROL | CG_EVENT_FLAG_NON_COALESCED | 0x8000_0000;
    assert_eq!(
        compose_cg_flags(CG_EVENT_FLAG_SHIFT, polluted, false),
        CG_EVENT_FLAG_SHIFT | CG_EVENT_FLAG_NON_COALESCED
    );
    assert_eq!(
        compose_cg_flags(CG_EVENT_FLAG_SHIFT, CG_EVENT_FLAG_COMMAND, true),
        CG_EVENT_FLAG_SHIFT | CG_EVENT_FLAG_NON_COALESCED
    );
    assert_eq!(compose_cg_flags(0, 0, false), 0);
    assert_eq!(compose_cg_flags(0, 0, true), CG_EVENT_FLAG_NON_COALESCED);
    assert_eq!(
        compose_cg_flags(CG_EVENT_FLAG_COMMAND, CG_EVENT_FLAG_CONTROL, false),
        CG_EVENT_FLAG_COMMAND
    );
}

/// 滞后的普通键 KeyUp 不应把已经释放的 Command 重新带入后续输入。
#[test]
fn stale_non_modifier_key_up_does_not_resurrect_released_meta() {
    let mut tracker = MacModifierTracker::default();
    let meta = ModifierFlags(ModifierFlags::META);

    let _ = tracker.on_key_event(usage::META_LEFT, true, meta);
    let _ = tracker.on_key_event(usage::META_LEFT, false, ModifierFlags::default());
    let effective = tracker.on_key_event(0x04, false, meta);

    assert!(!effective.contains(ModifierFlags::META));
    assert!(!tracker.effective_flags().contains(ModifierFlags::META));

    let mouse_flags = build_authoritative_cg_flags(tracker.effective_flags(), false, None);
    let mut mouse = MacMouseLifecycle::new((0.0, 0.0));
    let down = mouse.plan_mouse_press(
        MouseButton::Left,
        Some((0.0, 0.0)),
        (0.0, 0.0),
        mouse_flags,
        Instant::now(),
    );
    assert_eq!(down[0].flags & CG_EVENT_FLAG_COMMAND, 0);
}

/// 没有独立修饰键事件的旧控制器仍可通过普通键 Down/Up 维护兜底修饰位。
#[test]
fn legacy_non_modifier_fallback_still_tracks_press_and_release() {
    let mut tracker = MacModifierTracker::default();
    let meta = ModifierFlags(ModifierFlags::META);
    assert!(
        tracker
            .on_key_event(0x04, true, meta)
            .contains(ModifierFlags::META)
    );
    assert!(
        !tracker
            .on_key_event(0x04, false, ModifierFlags::default())
            .contains(ModifierFlags::META)
    );
}
