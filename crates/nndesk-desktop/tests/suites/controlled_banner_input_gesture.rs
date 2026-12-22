//! Windows 被控胶囊捕获/取消/失焦与本地 HTCAPTION 拖动状态机回归测试。
//!
//! @author kongweiguang

use super::controlled_banner_input::{
    BannerInputContext, BannerInputEvent, BannerInputState, BannerMouseButton, HT_CAPTION,
    InputOrigin,
};

const HWND: isize = 0x100;

/// 构造默认几何上下文。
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

/// 验证捕获变化、取消模式、失焦、销毁清理手势与授权；正常抬起同步 WM_CAPTURECHANGED 不误清已提交授权。
#[test]
fn capture_cancel_focus_loss_and_destroy_clear_gesture_state() {
    // 正常抬起提交后同步触发的 WM_CAPTURECHANGED 必须保留刚授予的一次性授权。
    let mut release_sync = BannerInputState::new(HWND);
    release_sync.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    release_sync.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    release_sync.process(
        InputOrigin::Untagged,
        BannerInputEvent::CaptureChanged,
        context(),
    );
    assert!(release_sync.take_action_authorization(HWND));
    release_sync.finish_forwarded_mouse_up();
    assert!(!release_sync.take_action_authorization(HWND));

    // 转发完成后未消费的授权必须立即清空，空白点击不得残留到后续时刻。
    let mut blank_click = BannerInputState::new(HWND);
    blank_click.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    let blank_up = blank_click.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!blank_up.release_capture);
    assert!(blank_up.clear_up_dispatch_state_after_forward);
    blank_click.process(
        InputOrigin::Untagged,
        BannerInputEvent::CaptureChanged,
        context(),
    );
    blank_click.finish_forwarded_mouse_up();
    assert!(!blank_click.take_action_authorization(HWND));
    blank_click.process(
        InputOrigin::Untagged,
        BannerInputEvent::CaptureChanged,
        context(),
    );
    assert!(!blank_click.take_action_authorization(HWND));

    // 按下期间发生捕获变化/取消/失焦后，后续孤立本地抬起绝不授权。
    for cancel in [
        BannerInputEvent::CaptureChanged,
        BannerInputEvent::CancelMode,
        BannerInputEvent::KillFocus,
        BannerInputEvent::Activate { active: false },
    ] {
        let mut canceled = BannerInputState::new(HWND);
        canceled.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        let outcome = canceled.process(InputOrigin::Untagged, cancel, context());
        if matches!(
            cancel,
            BannerInputEvent::CancelMode
                | BannerInputEvent::KillFocus
                | BannerInputEvent::Activate { active: false }
        ) {
            assert!(
                !outcome.release_capture,
                "非拖动取消/失焦不得插手 GPUI 捕获：{cancel:?}"
            );
        }
        canceled.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        assert!(
            !canceled.take_action_authorization(HWND),
            "取消后不得补授权：{cancel:?}"
        );
    }

    // 已授予授权后遇到取消模式/失焦/销毁均立即清空。
    for cancel in [
        BannerInputEvent::CancelMode,
        BannerInputEvent::KillFocus,
        BannerInputEvent::Activate { active: false },
    ] {
        let mut granted = BannerInputState::new(HWND);
        granted.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        granted.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        // 模拟 GPUI 同步 ReleaseCapture 触发的 WM_CAPTURECHANGED 已吸收保护位但授权仍待消费。
        granted.process(
            InputOrigin::Untagged,
            BannerInputEvent::CaptureChanged,
            context(),
        );
        granted.process(InputOrigin::Untagged, cancel, context());
        assert!(
            !granted.take_action_authorization(HWND),
            "取消应清授权：{cancel:?}"
        );
    }

    let mut destroyed = BannerInputState::new(HWND);
    destroyed.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    destroyed.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    destroyed.clear_all();
    assert!(!destroyed.take_action_authorization(HWND));
    assert!(
        !destroyed
            .process(
                InputOrigin::Untagged,
                BannerInputEvent::ClientMove,
                drag_context((900, 900), (0, 0))
            )
            .consume
    );
}

/// 验证本地 `HTCAPTION` 拖动生命周期：自定义捕获、本地移动换算目标位置、忽略注入移动、本地抬起/取消结束。
#[test]
fn local_caption_drag_only_responds_to_untagged_moves_and_ends_cleanly() {
    let mut state = BannerInputState::new(HWND);
    let start = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((500, 300), (100, 100)),
    );
    assert!(start.consume && start.set_capture && !start.release_capture);
    assert_eq!(start.return_value, 0);

    // 注入移动被消费且绝不产生 SetWindowPos 目标；本地移动仍按抓取偏移 (400,200) 计算目标。
    let tagged_move = state.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientMove,
        drag_context((900, 800), (100, 100)),
    );
    assert!(tagged_move.consume && tagged_move.move_window_to.is_none());
    let local_move = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientMove,
        drag_context((530, 350), (100, 100)),
    );
    assert!(local_move.consume);
    assert_eq!(local_move.move_window_to, Some((130, 150)));

    // 注入抬起被消费但不得结束拖动；本地抬起才结束并释放捕获，且不会授予点击动作资格。
    let tagged_up = state.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(tagged_up.consume);
    let still_moving = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientMove,
        drag_context((540, 360), (100, 100)),
    );
    assert_eq!(still_moving.move_window_to, Some((140, 160)));
    let local_up = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(local_up.consume && local_up.release_capture);
    assert!(!state.take_action_authorization(HWND));
    let after_drag = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientMove,
        drag_context((600, 400), (100, 100)),
    );
    assert!(!after_drag.consume && after_drag.move_window_to.is_none());

    // 注入的非客户区 HTCAPTION 按下被消费且绝不启动拖动/捕获。
    let mut tagged_caption = BannerInputState::new(HWND);
    let tagged_start = tagged_caption.process(
        InputOrigin::NndeskTagged,
        BannerInputEvent::NonClientDoubleClick {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((500, 300), (100, 100)),
    );
    assert!(tagged_start.consume && !tagged_start.set_capture);
    let after_tagged = tagged_caption.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientMove,
        drag_context((530, 350), (100, 100)),
    );
    assert!(!after_tagged.consume && after_tagged.move_window_to.is_none());

    // 非 HTCAPTION 的非客户区本地按下透传，不进入自定义拖动。
    let mut non_caption = BannerInputState::new(HWND);
    let passthrough = non_caption.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: 1,
        },
        drag_context((500, 300), (100, 100)),
    );
    assert!(!passthrough.consume && !passthrough.set_capture);

    // 拖动开始会清空旧授权；CancelMode/CaptureChanged/失焦/非客户区抬起均能结束拖动。
    let mut auth_then_drag = BannerInputState::new(HWND);
    auth_then_drag.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    auth_then_drag.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    auth_then_drag.finish_forwarded_mouse_up();
    auth_then_drag.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((500, 300), (100, 100)),
    );
    assert!(!auth_then_drag.take_action_authorization(HWND));

    for (cancel, expect_release) in [
        (
            BannerInputEvent::NonClientUp {
                button: BannerMouseButton::Left,
            },
            true,
        ),
        (BannerInputEvent::CancelMode, true),
        (BannerInputEvent::KillFocus, true),
        (BannerInputEvent::Activate { active: false }, true),
        (BannerInputEvent::CaptureChanged, false),
    ] {
        let mut drag = BannerInputState::new(HWND);
        drag.process(
            InputOrigin::Untagged,
            BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Left,
                hit_test: HT_CAPTION,
            },
            drag_context((500, 300), (100, 100)),
        );
        let end = drag.process(InputOrigin::Untagged, cancel, context());
        assert_eq!(
            end.release_capture, expect_release,
            "拖动结束释放标记：{cancel:?}"
        );
        let moved = drag.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientMove,
            drag_context((530, 350), (100, 100)),
        );
        assert!(
            !moved.consume && moved.move_window_to.is_none(),
            "结束后不得再移动：{cancel:?}"
        );
    }
}

/// 非激活拖动丢失按键状态或 HWND 捕获时立即放弃拖动，并恢复后续单击授权。
#[test]
fn lost_button_or_capture_ends_background_caption_drag_without_consuming_move() {
    for (left_button_down, has_capture, expect_release) in
        [(false, true, true), (true, false, false)]
    {
        let mut state = BannerInputState::new(HWND);
        state.process(
            InputOrigin::Untagged,
            BannerInputEvent::NonClientDown {
                button: BannerMouseButton::Left,
                hit_test: HT_CAPTION,
            },
            drag_context((500, 300), (100, 100)),
        );
        let move_outcome = state.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientMove,
            BannerInputContext {
                cursor_screen: (540, 360),
                window_origin: (100, 100),
                left_button_down,
                has_capture,
            },
        );
        assert!(!move_outcome.consume);
        assert!(move_outcome.move_window_to.is_none());
        assert_eq!(move_outcome.release_capture, expect_release);

        // 丢失 LeftUp 后下一次正常客户区点击仍能独立取得一次性授权。
        state.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        let up = state.process(
            InputOrigin::Untagged,
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Left,
            },
            context(),
        );
        assert!(up.clear_up_dispatch_state_after_forward);
        assert!(state.take_action_authorization(HWND));
        state.finish_forwarded_mouse_up();
    }
}

/// 新的本地客户区按下必须清除意外残留拖动，使其配对抬起走正常一次性授权路径。
#[test]
fn new_local_down_clears_stale_drag_before_normal_press() {
    let mut state = BannerInputState::new(HWND);
    state.process(
        InputOrigin::Untagged,
        BannerInputEvent::NonClientDown {
            button: BannerMouseButton::Left,
            hit_test: HT_CAPTION,
        },
        drag_context((500, 300), (100, 100)),
    );

    let down = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientDown {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!down.consume);
    let up = state.process(
        InputOrigin::Untagged,
        BannerInputEvent::ClientUp {
            button: BannerMouseButton::Left,
        },
        context(),
    );
    assert!(!up.consume && up.clear_up_dispatch_state_after_forward);
    assert!(state.take_action_authorization(HWND));
}
