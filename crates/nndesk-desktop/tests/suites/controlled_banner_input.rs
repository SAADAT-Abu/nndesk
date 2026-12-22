//! Windows 被控胶囊输入来源、手势授权与注入隔离纯状态机回归测试（不创建真实窗口）。
//!
//! @author kongweiguang

use nndesk_application::ports::media::NNDESK_INJECTED_EXTRA_INFO;

use super::controlled_banner_input::{
    BannerInputContext, BannerInputEvent, BannerInputState, BannerMouseButton, HT_CAPTION,
    InputOrigin, MA_NOACTIVATE, MA_NOACTIVATEANDEAT, classify_pointer_origin,
    fallback_outcome_for_missing_state,
};

const HWND: isize = 0x100;

/// 构造默认几何上下文，供不涉及拖动坐标的授权/取消测试复用。
fn context() -> BannerInputContext {
    BannerInputContext::default()
}

/// 构造拖动测试几何上下文（物理屏幕坐标与窗口外框左上角）。
fn drag_context(cursor: (i32, i32), origin: (i32, i32)) -> BannerInputContext {
    BannerInputContext {
        cursor_screen: cursor,
        window_origin: origin,
        left_button_down: true,
        has_capture: true,
    }
}

/// 断言本地左键完整按下/抬起授予一次性动作资格，消费后立即失效。
fn assert_single_local_click_grants_once(button: BannerMouseButton, double_click: bool) {
    let mut state = BannerInputState::new(HWND);
    let down = if double_click {
        BannerInputEvent::ClientDoubleClick { button }
    } else {
        BannerInputEvent::ClientDown { button }
    };
    let down_outcome = state.process(InputOrigin::Untagged, down, context());
    assert!(!down_outcome.consume);
    let up_outcome = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp { button },
        context(),
    );
    assert!(!up_outcome.consume);
    assert!(
        !up_outcome.release_capture,
        "普通客户区抬起不得由 subclass 提前释放 GPUI 捕获"
    );
    assert!(up_outcome.clear_up_dispatch_state_after_forward);
    assert!(state.take_action_authorization(HWND));
    assert!(!state.take_action_authorization(HWND));
    state.finish_forwarded_mouse_up();
}

/// 验证来源严格二分：仅精确注入魔数标记为 `NndeskTagged`，0 与其他值一律 `Untagged`。
#[test]
fn origin_classification_matches_injected_magic_only() {
    assert_eq!(
        classify_pointer_origin(NNDESK_INJECTED_EXTRA_INFO),
        InputOrigin::NndeskTagged
    );
    for value in [0usize, 1, 0x1234_5678, usize::MAX, 0x4E4E_4452] {
        assert_eq!(
            classify_pointer_origin(value),
            InputOrigin::Untagged,
            "extra_info=0x{value:X} 不得误判为远程注入"
        );
    }
}

/// 验证注入的客户区/非客户区按下、双击、抬起、移动、滚轮与键盘消息全部消费且遵守 X 键 TRUE 契约。
#[test]
fn tagged_mouse_and_keyboard_messages_are_consumed_without_authorization() {
    let mut state = BannerInputState::new(HWND);
    let cases = [
        (
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Left,
            },
            0,
        ),
        (
            BannerInputEvent::ClientDoubleClick {
                button: BannerMouseButton::Left,
            },
            0,
        ),
        (
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Right,
            },
            0,
        ),
        (
            BannerInputEvent::ClientDoubleClick {
                button: BannerMouseButton::Right,
            },
            0,
        ),
        (
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Middle,
            },
            0,
        ),
        (
            BannerInputEvent::ClientDoubleClick {
                button: BannerMouseButton::Middle,
            },
            0,
        ),
        (
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::X(1),
            },
            1,
        ),
        (
            BannerInputEvent::ClientDoubleClick {
                button: BannerMouseButton::X(2),
            },
            1,
        ),
        (
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Left,
            },
            0,
        ),
        (
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Right,
            },
            0,
        ),
        (
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Middle,
            },
            0,
        ),
        (
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::X(1),
            },
            1,
        ),
        (BannerInputEvent::ClientMove, 0),
        (BannerInputEvent::ClientWheelVertical, 0),
        (BannerInputEvent::ClientWheelHorizontal, 0),
        (
            BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Left,
                hit_test: HT_CAPTION,
            },
            0,
        ),
        (
            BannerInputEvent::NonClientDoubleClick {
                button: BannerMouseButton::Left,
                hit_test: HT_CAPTION,
            },
            0,
        ),
        (
            BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Right,
                hit_test: HT_CAPTION,
            },
            0,
        ),
        (
            BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Middle,
                hit_test: HT_CAPTION,
            },
            0,
        ),
        (
            BannerInputEvent::NonClientDown {
                button: BannerMouseButton::X(1),
                hit_test: HT_CAPTION,
            },
            1,
        ),
        (
            BannerInputEvent::NonClientUp {
                button: BannerMouseButton::Left,
            },
            0,
        ),
        (
            BannerInputEvent::NonClientUp {
                button: BannerMouseButton::Right,
            },
            0,
        ),
        (
            BannerInputEvent::NonClientUp {
                button: BannerMouseButton::X(2),
            },
            1,
        ),
        (BannerInputEvent::NonClientMove, 0),
        (BannerInputEvent::Keyboard, 0),
    ];
    for (event, expected_return) in cases {
        let outcome = state.process(
            InputOrigin::NndeskTagged,
            event,
            drag_context((500, 300), (100, 100)),
        );
        assert!(outcome.consume, "注入消息必须被消费：{event:?}");
        assert_eq!(
            outcome.return_value, expected_return,
            "返回契约错误：{event:?}"
        );
        assert!(!outcome.set_capture && outcome.move_window_to.is_none());
        assert!(
            !state.take_action_authorization(HWND),
            "注入消息不得授权：{event:?}"
        );
    }
    let snapshot = state.tagged_consumption_snapshot();
    assert!(snapshot.mouse_button > 0, "必须区分注入鼠标按键消费");
    assert_eq!(snapshot.keyboard, 1, "必须单独观察注入键盘消费");
    assert_eq!(snapshot.mouse_activate, 0);
    assert_eq!(snapshot.total(), state.tagged_consumed_count());
}

/// 验证本地完整左键按下/抬起（含双击）授予一次性动作资格，消费后重复请求返回 false。
#[test]
fn untagged_local_press_and_release_grants_one_shot_authorization() {
    assert_single_local_click_grants_once(BannerMouseButton::Left, false);
    assert_single_local_click_grants_once(BannerMouseButton::Left, true);

    let mut state = BannerInputState::new(HWND);
    let right_down = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Right,
        },
        context(),
    );
    assert!(!right_down.consume);
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Right,
        },
        context(),
    );
    assert!(!state.take_action_authorization(HWND));
}

/// 验证交错攻击与孤立抬起均不产生误授权：远程抬起绝不能完成本地按下点击，本地孤立抬起也不授权。
#[test]
fn interleaved_tagged_and_orphan_local_releases_never_authorize() {
    // 本地按下 + 远程注入抬起：注入抬起被消费，但不完成本地按下点击。
    let mut mixed = BannerInputState::new(HWND);
    mixed.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    let tagged_up = mixed.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(tagged_up.consume);
    assert!(!mixed.take_action_authorization(HWND));

    // 远程注入按下/双击 + 本地抬起：没有本地按下候选，绝不授权。
    let mut remote_press = BannerInputState::new(HWND);
    remote_press.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    remote_press.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientDoubleClick {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    remote_press.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!remote_press.take_action_authorization(HWND));

    // 孤立本地抬起与双击交叉抬起均不授权。
    let mut orphan = BannerInputState::new(HWND);
    orphan.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!orphan.take_action_authorization(HWND));

    let mut cross_double = BannerInputState::new(HWND);
    cross_double.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDoubleClick {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    cross_double.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    cross_double.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientDoubleClick {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    cross_double.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!cross_double.take_action_authorization(HWND));
}

/// 验证 `WM_MOUSEACTIVATE` 按来源返回非激活码，且注入消息正向计数与授权代次隔离生效。
#[test]
fn mouse_activate_codes_positive_counter_and_generation_isolation() {
    let mut state = BannerInputState::new(HWND);
    let tagged = state.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::MouseActivate,
        context(),
    );
    assert!(tagged.consume);
    assert_eq!(tagged.return_value, MA_NOACTIVATEANDEAT);
    assert_eq!(state.tagged_consumed_count(), 1);
    let tagged_snapshot = state.tagged_consumption_snapshot();
    assert_eq!(tagged_snapshot.mouse_activate, 1);
    assert_eq!(tagged_snapshot.mouse_button, 0);
    assert_eq!(tagged_snapshot.keyboard, 0);

    let local = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::MouseActivate,
        context(),
    );
    assert!(local.consume);
    assert_eq!(local.return_value, MA_NOACTIVATE);
    assert_eq!(state.tagged_consumed_count(), 1, "本地消息不得增加注入计数");
    assert_eq!(
        state.tagged_consumption_snapshot(),
        tagged_snapshot,
        "本地 MouseActivate 不得改变注入分类快照"
    );

    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(state.take_action_authorization(HWND));
    // 重新授予后推进代次，旧授权即使窗口匹配也不得被消费。
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    state.advance_gesture_gen();
    assert!(
        !state.take_action_authorization(HWND),
        "手势代次不匹配的旧授权必须失效"
    );
}

/// 验证状态缺失/代次过期时的纯返回映射：MouseActivate 永不激活，注入 XButton 仍返回 TRUE。
#[test]
fn missing_state_fallback_preserves_mouse_activate_and_xbutton_contracts() {
    assert_eq!(
        fallback_outcome_for_missing_state(
            InputOrigin::NndeskTagged,
            BannerInputEvent::MouseActivate,
        ),
        Some(MA_NOACTIVATEANDEAT)
    );
    assert_eq!(
        fallback_outcome_for_missing_state(InputOrigin::Untagged, BannerInputEvent::MouseActivate,),
        Some(MA_NOACTIVATE)
    );

    let xbutton_down = BannerInputEvent::ClientDown {
        button: BannerMouseButton::X(1),
    };
    assert_eq!(
        fallback_outcome_for_missing_state(InputOrigin::NndeskTagged, xbutton_down),
        Some(1)
    );
    assert_eq!(
        fallback_outcome_for_missing_state(InputOrigin::Untagged, xbutton_down),
        None,
        "普通本地非 MouseActivate 消息仍应转发"
    );
}

/// 验证按钮手势代次绑定、错代次/跨窗口拒绝及失败请求会清除一次性授权。
#[test]
fn local_action_authorization_is_bound_to_press_generation_and_window() {
    let mut state = BannerInputState::new(HWND);
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    let generation = state
        .active_local_press_generation(HWND)
        .expect("local down must expose its gesture generation");
    assert_eq!(generation, 1);
    assert_eq!(state.active_local_press_generation(HWND + 1), None);
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert_eq!(state.active_local_press_generation(HWND), None);
    assert!(state.take_action_authorization_for_generation(HWND, generation));
    assert!(!state.take_action_authorization_for_generation(HWND, generation));

    let mut wrong_generation = BannerInputState::new(HWND);
    wrong_generation.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    wrong_generation.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!wrong_generation.take_action_authorization_for_generation(HWND, 2));
    assert!(
        !wrong_generation.take_action_authorization_for_generation(HWND, 1),
        "错代次请求必须同时清除仍存在的授权"
    );

    let mut wrong_window = BannerInputState::new(HWND);
    wrong_window.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    wrong_window.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!wrong_window.take_action_authorization_for_generation(HWND + 1, 1));
    assert!(
        !wrong_window.take_action_authorization_for_generation(HWND, 1),
        "跨窗口请求不得留下旧授权供随后误消费"
    );
}
