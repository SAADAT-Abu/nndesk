//! `WindowDragRegion` 纯状态机外置回归测试：覆盖 macOS 显式拖动/双击语义、各类取消边界、
//! 阻断浮层与禁用态、多窗口状态隔离、Windows 原生拖动保留以及被控胶囊禁用双击等场景。
//!
//! @author kongweiguang

use nndesk_domain::DeviceOs;
use nndesk_ui::{
    WindowDragAction, WindowDragButton, WindowDragEvent, WindowDragInteraction, WindowDragPlatform,
    WindowDragPolicy, WindowDragState, reduce_window_drag_event,
};

/// 构造 macOS 普通窗口策略（允许双击标题栏缩放）。
fn mac_policy() -> WindowDragPolicy {
    WindowDragPolicy::new(WindowDragPlatform::MacOs)
}

/// 模拟一次主键按下事件，便于测试聚焦状态迁移本身。
fn left_down(default_prevented: bool) -> WindowDragEvent {
    WindowDragEvent::MouseDown {
        button: WindowDragButton::Left,
        default_prevented,
    }
}

/// 模拟主键按住时的移动事件。
fn left_move() -> WindowDragEvent {
    WindowDragEvent::MouseMove {
        pressed_button: Some(WindowDragButton::Left),
    }
}

/// 模拟主键抬起事件。
fn left_up() -> WindowDragEvent {
    WindowDragEvent::MouseUp {
        button: WindowDragButton::Left,
    }
}

#[test]
/// macOS 左键按下后移动只启动一次窗口移动，单次按下周期内不重复触发。
fn macos_left_press_and_move_starts_window_move_once_per_press() {
    let policy = mac_policy();
    let interaction = WindowDragInteraction::enabled();
    let mut state = WindowDragState::new();

    assert_eq!(
        reduce_window_drag_event(&mut state, policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert!(state.is_drag_armed());

    // 第一次左键按住移动消费资格并启动系统移动。
    assert_eq!(
        reduce_window_drag_event(&mut state, policy, interaction, left_move()),
        WindowDragAction::StartMove
    );
    assert!(!state.is_drag_armed());
    assert!(state.has_started_move_for_press());

    // 同一次按下周期内继续移动绝不重复触发。
    assert_eq!(
        reduce_window_drag_event(&mut state, policy, interaction, left_move()),
        WindowDragAction::None
    );
    assert_eq!(
        reduce_window_drag_event(&mut state, policy, interaction, left_move()),
        WindowDragAction::None
    );

    // 抬起后进入新的按下周期，可再次启动一次拖动。
    assert_eq!(
        reduce_window_drag_event(&mut state, policy, interaction, left_up()),
        WindowDragAction::None
    );
    assert_eq!(
        reduce_window_drag_event(&mut state, policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        reduce_window_drag_event(&mut state, policy, interaction, left_move()),
        WindowDragAction::StartMove
    );
}

#[test]
/// macOS 纯单击抬起后不触发窗口移动。
fn macos_plain_click_does_not_start_move() {
    let policy = mac_policy();
    let interaction = WindowDragInteraction::enabled();
    let mut state = WindowDragState::new();

    assert_eq!(
        state.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert!(state.is_drag_armed());
    assert_eq!(
        state.handle_event(policy, interaction, left_up()),
        WindowDragAction::None
    );
    assert!(!state.is_drag_armed());
    assert_eq!(
        state.handle_event(policy, interaction, left_move()),
        WindowDragAction::None
    );
    assert!(!state.has_started_move_for_press());
}

#[test]
/// `default_prevented == true` 的子控件按下不得进入 `is_drag_armed()`，也不得启动拖动；
/// 对应渲染层仅在 `state.is_drag_armed()` 为真时才抑制文本选区。
fn macos_default_prevented_press_does_not_arm_or_drag() {
    let policy = mac_policy();
    let interaction = WindowDragInteraction::enabled();
    let mut state = WindowDragState::new();

    assert_eq!(
        state.handle_event(policy, interaction, left_down(true)),
        WindowDragAction::None
    );
    // `default_prevented == true` 不建立待拖动资格，后续移动不得转化为 StartMove。
    assert!(!state.is_drag_armed());
    assert_eq!(
        state.handle_event(policy, interaction, left_move()),
        WindowDragAction::None
    );
    assert!(!state.has_started_move_for_press());
}

#[test]
/// 区外按下会清除挂起资格，即使随后移入拖动区也不得触发拖动。
fn macos_press_outside_then_move_inside_does_not_drag() {
    let policy = mac_policy();
    let interaction = WindowDragInteraction::enabled();
    let mut state = WindowDragState::new();

    assert_eq!(
        state.handle_event(
            policy,
            interaction,
            WindowDragEvent::MouseDownOutside {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::None
    );
    assert_eq!(
        state.handle_event(policy, interaction, left_move()),
        WindowDragAction::None
    );

    // 区内按下获得资格后，区外再次按下必须清除资格，移回区内也不能补触发拖动。
    assert_eq!(
        state.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert!(state.is_drag_armed());
    assert_eq!(
        state.handle_event(
            policy,
            interaction,
            WindowDragEvent::MouseDownOutside {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::None
    );
    assert!(!state.is_drag_armed());
    assert_eq!(
        state.handle_event(policy, interaction, left_move()),
        WindowDragAction::None
    );
}

#[test]
/// 在拖动区外抬起左键会清除挂起资格。
fn macos_mouse_up_outside_clears_pending_drag() {
    let policy = mac_policy();
    let interaction = WindowDragInteraction::enabled();
    let mut state = WindowDragState::new();

    assert_eq!(
        state.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        state.handle_event(
            policy,
            interaction,
            WindowDragEvent::MouseUpOutside {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::None
    );
    assert!(!state.is_drag_armed());
    assert_eq!(
        state.handle_event(policy, interaction, left_move()),
        WindowDragAction::None
    );
}

#[test]
/// 移动事件报告左键已松开、非左键按下/移动/抬起都会清除待拖动资格。
fn macos_move_without_pressed_left_or_non_left_button_clears_pending_drag() {
    let policy = mac_policy();
    let interaction = WindowDragInteraction::enabled();

    // 移动事件报告左键已松开：清除资格，后续补报左键按住也不能拖动。
    let mut released_state = WindowDragState::new();
    assert_eq!(
        released_state.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        released_state.handle_event(
            policy,
            interaction,
            WindowDragEvent::MouseMove {
                pressed_button: None,
            },
        ),
        WindowDragAction::None
    );
    assert!(!released_state.is_drag_armed());
    assert_eq!(
        released_state.handle_event(policy, interaction, left_move()),
        WindowDragAction::None
    );

    // 右键/中键按下与移动均不得建立拖动资格。
    for button in [WindowDragButton::Right, WindowDragButton::Middle] {
        let mut state = WindowDragState::new();
        assert_eq!(
            state.handle_event(
                policy,
                interaction,
                WindowDragEvent::MouseDown {
                    button,
                    default_prevented: false,
                },
            ),
            WindowDragAction::None
        );
        assert!(!state.is_drag_armed());
        assert_eq!(
            state.handle_event(
                policy,
                interaction,
                WindowDragEvent::MouseMove {
                    pressed_button: Some(button),
                },
            ),
            WindowDragAction::None
        );
        assert_eq!(
            state.handle_event(policy, interaction, WindowDragEvent::MouseUp { button },),
            WindowDragAction::None
        );
    }

    // 左键按住期间混入非左键按下，也会清除资格并阻止随后拖动。
    let mut mixed_state = WindowDragState::new();
    assert_eq!(
        mixed_state.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert!(mixed_state.is_drag_armed());
    assert_eq!(
        mixed_state.handle_event(
            policy,
            interaction,
            WindowDragEvent::MouseDown {
                button: WindowDragButton::Right,
                default_prevented: false,
            },
        ),
        WindowDragAction::None
    );
    assert!(!mixed_state.is_drag_armed());
    assert_eq!(
        mixed_state.handle_event(policy, interaction, left_move()),
        WindowDragAction::None
    );
    assert_eq!(
        mixed_state.handle_event(policy, interaction, left_up()),
        WindowDragAction::None
    );
}

#[test]
/// macOS 双击仅消费一次系统标题栏动作，且不与拖动同时触发。
fn macos_double_click_triggers_system_action_once_without_dragging() {
    let policy = mac_policy();
    let interaction = WindowDragInteraction::enabled();
    let mut state = WindowDragState::new();

    // 标准双击周期：两次按抬后收到 click_count == 2 触发的 DoubleClick。
    for _ in 0..2 {
        assert_eq!(
            state.handle_event(policy, interaction, left_down(false)),
            WindowDragAction::None
        );
        assert_eq!(
            state.handle_event(policy, interaction, left_up()),
            WindowDragAction::None
        );
    }
    assert_eq!(
        state.handle_event(
            policy,
            interaction,
            WindowDragEvent::DoubleClick {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::TitlebarDoubleClick
    );
    // 同一按下周期内重复 DoubleClick 不得重复触发系统标题栏操作。
    assert_eq!(
        state.handle_event(
            policy,
            interaction,
            WindowDragEvent::DoubleClick {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::None
    );

    // 新一轮按下周期可再次触发双击。
    assert_eq!(
        state.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        state.handle_event(policy, interaction, left_up()),
        WindowDragAction::None
    );
    assert_eq!(
        state.handle_event(
            policy,
            interaction,
            WindowDragEvent::DoubleClick {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::TitlebarDoubleClick
    );

    // 若在资格尚未清除时收到双击，也必须消费/清除资格，随后的移动不能再启动拖动。
    let mut pending_state = WindowDragState::new();
    assert_eq!(
        pending_state.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        pending_state.handle_event(
            policy,
            interaction,
            WindowDragEvent::DoubleClick {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::TitlebarDoubleClick
    );
    assert!(!pending_state.is_drag_armed());
    assert_eq!(
        pending_state.handle_event(policy, interaction, left_move()),
        WindowDragAction::None
    );

    // 本次按下已消费并启动拖动后，即使随后收到双击事件也不得叠加触发缩放。
    let mut dragged_state = WindowDragState::new();
    assert_eq!(
        dragged_state.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        dragged_state.handle_event(policy, interaction, left_move()),
        WindowDragAction::StartMove
    );
    assert_eq!(
        dragged_state.handle_event(policy, interaction, left_up()),
        WindowDragAction::None
    );
    assert_eq!(
        dragged_state.handle_event(
            policy,
            interaction,
            WindowDragEvent::DoubleClick {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::None
    );
}

#[test]
/// macOS 原生全屏由渲染层置 `disabled: true` 模拟：全屏态不得获得拖动资格、
/// 不得启动窗口移动或双击缩放；退出全屏（disabled: false）后新按下周期恢复正常。
fn macos_native_fullscreen_disabled_suppresses_drag_and_double_click() {
    let policy = mac_policy();
    let enabled = WindowDragInteraction::enabled();
    // 用显式结构体模拟 `WindowDragRegion::render` 在 `window.is_fullscreen()` 时的禁用态。
    let fullscreen = WindowDragInteraction {
        disabled: true,
        overlay_blocked: false,
    };
    assert!(fullscreen.blocks_drag());

    let mut state = WindowDragState::new();
    assert_eq!(
        state.handle_event(policy, fullscreen, left_down(false)),
        WindowDragAction::None
    );
    // 全屏按下不进入 `is_drag_armed()`，渲染层也不会抑制文本选区。
    assert!(!state.is_drag_armed());
    assert_eq!(
        state.handle_event(policy, fullscreen, left_move()),
        WindowDragAction::None
    );
    assert_eq!(
        state.handle_event(policy, fullscreen, left_up()),
        WindowDragAction::None
    );
    assert_eq!(
        state.handle_event(
            policy,
            fullscreen,
            WindowDragEvent::DoubleClick {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::None
    );
    // 退出全屏后新的按下周期恢复拖动资格。
    assert_eq!(
        state.handle_event(policy, enabled, left_down(false)),
        WindowDragAction::None
    );
    assert!(state.is_drag_armed());
    assert_eq!(
        state.handle_event(policy, enabled, left_move()),
        WindowDragAction::StartMove
    );
}

#[test]
/// 禁用态与阻断浮层打开时禁止拖动和双击，并清除已有挂起资格。
fn disabled_or_overlay_blocked_state_suppresses_drag_and_double_click() {
    let policy = mac_policy();
    let enabled = WindowDragInteraction::enabled();

    // 禁用态：按下/移动/双击全部无动作。
    let mut disabled_state = WindowDragState::new();
    let disabled = WindowDragInteraction::disabled();
    assert!(disabled.blocks_drag());
    assert_eq!(
        disabled_state.handle_event(policy, disabled, left_down(false)),
        WindowDragAction::None
    );
    assert!(!disabled_state.is_drag_armed());
    assert_eq!(
        disabled_state.handle_event(policy, disabled, left_move()),
        WindowDragAction::None
    );
    assert_eq!(
        disabled_state.handle_event(policy, disabled, left_up()),
        WindowDragAction::None
    );
    assert_eq!(
        disabled_state.handle_event(
            policy,
            disabled,
            WindowDragEvent::DoubleClick {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::None
    );
    // 解除禁用后新的按下周期可正常工作。
    assert_eq!(
        disabled_state.handle_event(policy, enabled, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        disabled_state.handle_event(policy, enabled, left_move()),
        WindowDragAction::StartMove
    );

    // 阻断浮层打开时按下不能获得资格；若在按住期间打开浮层，移动也会清掉资格。
    let mut blocked_state = WindowDragState::new();
    let blocked = WindowDragInteraction::overlay_blocked();
    assert!(blocked.blocks_drag());
    assert_eq!(
        blocked_state.handle_event(policy, blocked, left_down(false)),
        WindowDragAction::None
    );
    assert!(!blocked_state.is_drag_armed());
    assert_eq!(
        blocked_state.handle_event(policy, blocked, left_move()),
        WindowDragAction::None
    );
    assert_eq!(
        blocked_state.handle_event(
            policy,
            blocked,
            WindowDragEvent::DoubleClick {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::None
    );

    assert_eq!(
        blocked_state.handle_event(policy, enabled, left_down(false)),
        WindowDragAction::None
    );
    assert!(blocked_state.is_drag_armed());
    assert_eq!(
        blocked_state.handle_event(policy, blocked, left_move()),
        WindowDragAction::None
    );
    assert!(!blocked_state.is_drag_armed());
    assert_eq!(
        blocked_state.handle_event(policy, enabled, left_move()),
        WindowDragAction::None
    );
}

#[test]
/// 多窗口拖动状态彼此隔离，互不消费或清除对方的按下资格。
fn multiple_windows_keep_drag_state_isolated() {
    let policy = mac_policy();
    let interaction = WindowDragInteraction::enabled();
    let mut window_a = WindowDragState::new();
    let mut window_b = WindowDragState::new();

    // 窗口 A 获得资格不影响窗口 B；两窗口各自只消费自己的资格。
    assert_eq!(
        window_a.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert!(window_a.is_drag_armed());
    assert!(!window_b.is_drag_armed());
    assert_eq!(
        window_b.handle_event(policy, interaction, left_move()),
        WindowDragAction::None
    );

    assert_eq!(
        window_b.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        window_a.handle_event(policy, interaction, left_move()),
        WindowDragAction::StartMove
    );
    assert!(window_b.is_drag_armed());
    assert_eq!(
        window_b.handle_event(policy, interaction, left_move()),
        WindowDragAction::StartMove
    );

    // 窗口 A 的抬起/区外按下不影响窗口 B 后续新周期状态。
    assert_eq!(
        window_a.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        window_a.handle_event(
            policy,
            interaction,
            WindowDragEvent::MouseUpOutside {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::None
    );
    assert_eq!(
        window_b.handle_event(policy, interaction, left_move()),
        WindowDragAction::None
    );
    assert_eq!(
        window_b.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        window_b.handle_event(policy, interaction, left_move()),
        WindowDragAction::StartMove
    );
}

#[test]
/// Windows/Linux 保留原生拖动路径，纯状态机不产生显式拖动或双击动作。
fn windows_and_linux_keep_native_policy_without_explicit_actions() {
    for platform in [
        WindowDragPlatform::Windows,
        WindowDragPlatform::Linux,
        WindowDragPlatform::from_device_os(DeviceOs::Unknown),
    ] {
        let policy = WindowDragPolicy::new(platform);
        let interaction = WindowDragInteraction::enabled();
        let mut state = WindowDragState::new();

        assert_eq!(
            state.handle_event(policy, interaction, left_down(false)),
            WindowDragAction::None
        );
        assert!(!state.is_drag_armed());
        assert_eq!(
            state.handle_event(policy, interaction, left_move()),
            WindowDragAction::None
        );
        assert_eq!(
            state.handle_event(policy, interaction, left_up()),
            WindowDragAction::None
        );
        assert_eq!(
            state.handle_event(
                policy,
                interaction,
                WindowDragEvent::DoubleClick {
                    button: WindowDragButton::Left,
                },
            ),
            WindowDragAction::None
        );
        assert!(!state.has_started_move_for_press());
    }

    assert_eq!(
        WindowDragPlatform::from_device_os(DeviceOs::MacOs),
        WindowDragPlatform::MacOs
    );
    assert_eq!(
        WindowDragPlatform::from_device_os(DeviceOs::Windows),
        WindowDragPlatform::Windows
    );
    assert_eq!(
        WindowDragPlatform::from_device_os(DeviceOs::Linux),
        WindowDragPlatform::Linux
    );
    assert!(WindowDragPlatform::MacOs.uses_explicit_drag());
    assert!(!WindowDragPlatform::Windows.uses_explicit_drag());
    assert!(!WindowDragPlatform::Linux.uses_explicit_drag());
}

#[test]
/// 被控提示胶囊禁用双击缩放，但仍保留 macOS 左键拖动。
fn controlled_banner_disables_double_click_but_keeps_macos_drag() {
    let policy = mac_policy().allow_double_click(false);
    let interaction = WindowDragInteraction::enabled();
    let mut state = WindowDragState::new();

    // 禁用双击不影响左键拖动语义。
    assert_eq!(
        state.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        state.handle_event(policy, interaction, left_move()),
        WindowDragAction::StartMove
    );
    assert_eq!(
        state.handle_event(policy, interaction, left_up()),
        WindowDragAction::None
    );

    // 被控胶囊双击不得触发系统标题栏缩放。
    assert_eq!(
        state.handle_event(policy, interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        state.handle_event(policy, interaction, left_up()),
        WindowDragAction::None
    );
    assert_eq!(
        state.handle_event(
            policy,
            interaction,
            WindowDragEvent::DoubleClick {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::None
    );

    // 同一序列在普通窗口策略下应触发一次系统标题栏双击。
    let mut normal_state = WindowDragState::new();
    assert_eq!(
        normal_state.handle_event(mac_policy(), interaction, left_down(false)),
        WindowDragAction::None
    );
    assert_eq!(
        normal_state.handle_event(mac_policy(), interaction, left_up()),
        WindowDragAction::None
    );
    assert_eq!(
        normal_state.handle_event(
            mac_policy(),
            interaction,
            WindowDragEvent::DoubleClick {
                button: WindowDragButton::Left,
            },
        ),
        WindowDragAction::TitlebarDoubleClick
    );
}
