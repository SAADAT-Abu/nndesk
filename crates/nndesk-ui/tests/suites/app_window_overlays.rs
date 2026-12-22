//! 覆盖独立应用恢复动作及候选区分，不依赖图形设备。
//! @author kongweiguang

use super::*;
use crate::app_window::{
    AppWindowCandidate, AppWindowControlState, StandaloneAppWindowSnapshot as Snapshot,
    WindowInteraction,
    input::{keyboard_activation, keyboard_selection},
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

/// 远端撤权后旧连接无法恢复，只允许关闭并引导用户从设备列表重新发起。
#[test]
fn ended_session_only_offers_close() {
    let status = Status::SessionEnded {
        message: "远端已结束连接，请从设备列表重新打开".into(),
    };
    let rows = actions(&status);
    assert!(matches!(rows.as_slice(), [(Action::Close, label)] if label == "Close this window"));
    assert_eq!(message(&status).0, "Session ended");
}

/// 打开失败只能重启该应用，重连期间必须提供取消。
#[test]
fn launch_failure_and_reconnecting_offer_correct_actions() {
    let rows = actions(&Status::LaunchFailed {
        message: "失败".into(),
    });
    assert!(matches!(rows.as_slice(), [(Action::Relaunch, label)] if label == "Retry"));
    let rows = actions(&Status::Reconnecting {
        attempt: 1,
        max_attempts: 3,
    });
    assert!(matches!(rows.as_slice(), [(Action::Cancel, label)] if label == "Cancel"));
}

/// 同名候选必须保留窗口标识，点击和键盘都指向相同候选。
#[test]
fn same_name_candidates_are_distinguishable() {
    let rows = actions(&Status::SelectCandidate {
        app_name: "应用".into(),
        candidates: vec![
            AppWindowCandidate {
                window_id: 7,
                title: "相同标题".into(),
            },
            AppWindowCandidate {
                window_id: 8,
                title: "相同标题".into(),
            },
        ],
    });
    assert!(matches!(&rows[0], (Action::Select(7), label) if label.contains('7')));
    assert!(matches!(&rows[1], (Action::Select(8), label) if label.contains('8')));
    assert_ne!(rows[0].1, rows[1].1);
    assert!(matches!(rows[2].0, Action::Cancel));
}

/// 首帧重试与可见动作共用键盘入口，按住按键不得重复请求焦点。
#[test]
fn first_frame_retry_is_keyboard_accessible() {
    use crate::app_window::{input::keyboard_activation, menu::first_frame_actions};
    let pending = first_frame_actions(false);
    assert!(keyboard_activation("enter", false, &pending, 0).is_none());
    let timed_out = first_frame_actions(true);
    assert!(matches!(
        keyboard_activation("enter", false, &timed_out, 0),
        Some(Action::Focus)
    ));
    assert!(matches!(
        keyboard_activation("space", false, &timed_out, 0),
        Some(Action::Focus)
    ));
    assert!(keyboard_activation("enter", true, &timed_out, 0).is_none());
}

/// 双主题下软恢复胶囊文字、按钮前景与焦点环均满足 WCAG 对比度门槛。
#[test]
fn soft_recovery_pill_colors_meet_wcag_contrast_in_both_themes() {
    use crate::theme::{ThemeTokens, contrast_ratio};
    use gpui_kit::px;
    for dark in [false, true] {
        let theme = ThemeTokens::from_dark(dark, px(16.0));
        let style = soft_recovery_style(theme);
        assert_eq!(style.surface, theme.popup_surface);
        assert_eq!(style.border, theme.border_strong);
        assert_eq!(style.copy, theme.muted);
        assert!(
            contrast_ratio(style.copy, style.surface) >= 4.5,
            "copy must be readable in dark={dark}"
        );
        assert!(
            contrast_ratio(style.button_fg, style.button_bg) >= 4.5,
            "action label must clear 4.5:1 against accent in dark={dark}"
        );
        let (ring, border) = soft_action_focus_colors(style, true);
        let (idle_ring, idle_border) = soft_action_focus_colors(style, false);
        assert_eq!(ring, style.focus_ring);
        assert_eq!(border, style.button_fg);
        assert!(
            contrast_ratio(ring, style.surface) >= 3.0,
            "outer focus ring must be visible against the pill in dark={dark}"
        );
        assert!(
            contrast_ratio(border, style.button_bg) >= 4.5,
            "inner focus border must be visible against accent in dark={dark}"
        );
        assert_eq!(contrast_ratio(idle_ring, style.surface), 1.0);
        assert_eq!(idle_border, style.button_bg);
        assert_eq!(soft_action_focus_ring_padding(theme), px(2.0));
    }
    let scaled_theme = ThemeTokens::from_dark(false, px(24.0));
    assert_eq!(soft_action_focus_ring_padding(scaled_theme), px(3.0));
}

/// 软阻塞胶囊文案与动作逐类对齐设计规范，Enter/Space 恢复动作保持可访问。
#[test]
fn soft_recovery_copy_and_keyboard_activation_match_contract() {
    assert_eq!(soft_pill_copy(None), ("Activating…", None));
    assert_eq!(
        soft_pill_copy(Some(AppWindowInputBlock::FocusLost)),
        ("Remote window is not active", Some("Continue control"))
    );
    assert_eq!(
        soft_recovery_copy(AppWindowInputBlock::FocusLost),
        ("Remote window is not active", "Continue control")
    );
    assert_eq!(
        soft_recovery_copy(AppWindowInputBlock::Occluded),
        ("Remote window is covered", "Continue control")
    );
    assert_eq!(
        soft_recovery_copy(AppWindowInputBlock::ObstructionPersistent),
        ("Move the covering window away on the remote side", "Retry")
    );
    for block in [
        AppWindowInputBlock::FocusLost,
        AppWindowInputBlock::Occluded,
        AppWindowInputBlock::ObstructionPersistent,
    ] {
        let rows = soft_actions(block);
        assert!(matches!(rows.as_slice(), [(Action::Focus, _)]));
        assert_eq!(rows[0].1, soft_recovery_copy(block).1);
        assert_eq!(
            keyboard_activation("enter", false, &rows, 0),
            Some(Action::Focus)
        );
        assert_eq!(
            keyboard_activation("space", false, &rows, 0),
            Some(Action::Focus)
        );
        assert!(keyboard_activation("enter", true, &rows, 0).is_none());
    }
}

/// Tab 与 Shift+Tab 使用同一环形选择模型，单动作胶囊始终保留可见焦点环。
#[test]
fn soft_pill_tab_navigation_preserves_selection_and_activation() {
    let rows = soft_actions(AppWindowInputBlock::FocusLost);
    for shift in [false, true] {
        let selected = keyboard_selection("tab", shift, 0, rows.len());
        assert_eq!(selected, Some(0));
        assert_eq!(
            keyboard_activation("enter", false, &rows, selected.unwrap()),
            Some(Action::Focus)
        );
        assert_eq!(
            keyboard_activation("space", false, &rows, selected.unwrap()),
            Some(Action::Focus)
        );
    }
    assert_eq!(keyboard_selection("tab", false, 2, 3), Some(0));
    assert_eq!(keyboard_selection("tab", true, 0, 3), Some(2));
    assert_eq!(keyboard_selection("enter", false, 0, 1), None);
    assert_eq!(keyboard_selection("tab", false, 0, 0), None);
}

/// 延迟绑定在首帧屏障显式消费前不得请求焦点，消费后也只能自动激活一次。
#[test]
fn deferred_auto_activation_waits_for_the_first_frame_barrier() {
    let bridge = Arc::new(PillBridge::default());
    let mut interaction = WindowInteraction::new(Snapshot::default(), bridge.clone());
    interaction.set_focused(true);
    let streaming = Snapshot {
        status: Status::Streaming,
        window_id: 1,
        stream_slot: Some(1),
        generation: 1,
        input_epoch: 1,
        control_state: AppWindowControlState::Background,
        ..Snapshot::default()
    };
    let transition = interaction.apply_binding_deferred(streaming, bridge.clone(), false, false);
    assert!(transition.auto_activation);
    assert_eq!(bridge.focus_count(), 0);
    assert!(interaction.consume_auto_activation());
    assert_eq!(bridge.focus_count(), 1);
    assert!(!interaction.consume_auto_activation());
    assert_eq!(bridge.focus_count(), 1);
}

/// 记录真实视图触发的焦点请求，其它意图在本套件中不产生副作用。
#[derive(Default)]
struct PillBridge {
    focus_calls: AtomicUsize,
}

impl PillBridge {
    /// 读取实际请求次数，供鼠标和键盘入口断言恰好一次。
    fn focus_count(&self) -> usize {
        self.focus_calls.load(Ordering::SeqCst)
    }
}

impl crate::app_window::StandaloneAppWindowBridge for PillBridge {
    fn send_input(&self, _: crate::app_window::AppWindowInputEvent) {}
    fn request_resize(&self, _: u32, _: u32, _: bool) {}
    fn request_focus(&self) {
        self.focus_calls.fetch_add(1, Ordering::SeqCst);
    }
    fn request_keyframe(&self) {}
    fn request_restore_window(&self) {}
    fn request_restore_original_bounds(&self) {}
    fn set_quality_preset(&self, _: crate::app_window::AppWindowQualityPreset) {}
    fn set_clipboard_enabled(&self, _: bool) {}
    fn reconnect(&self) {}
    fn relaunch(&self) {}
    fn select_candidate(&self, _: u64) {}
    fn cancel_launch(&self) {}
    fn detach_and_close(&self) {}
}

/// 构造已绘制且处于软失焦状态的快照，确保胶囊和恢复按钮实际可见。
fn pill_snapshot() -> Snapshot {
    Snapshot {
        status: Status::Streaming,
        window_id: 1,
        stream_slot: Some(1),
        generation: 1,
        input_epoch: 1,
        control_state: AppWindowControlState::Blocked(AppWindowInputBlock::FocusLost),
        ..Snapshot::default()
    }
}

/// 在真实测试窗口中安装已呈现首帧的独立应用视图，并取消无关的首帧超时任务。
fn install_pill_view(
    cx: &mut gpui_kit::TestAppContext,
    bridge: Arc<PillBridge>,
) -> gpui_kit::WindowHandle<StandaloneAppWindowView> {
    cx.add_window(|window, cx| {
        let mut view = StandaloneAppWindowView::new(pill_snapshot(), bridge, window, cx);
        view.interaction.set_focused(true);
        view.interaction
            .presentation()
            .expect("streaming presentation")
            .mark_painted();
        view.first_frame_timer = None;
        view
    })
}

/// 真实鼠标点击必须经过胶囊按钮并恰好提交一次焦点恢复。
#[gpui_kit::test]
fn soft_pill_mouse_click_activates_once(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let bridge = Arc::new(PillBridge::default());
    let handle = install_pill_view(cx, bridge.clone());
    assert!(
        handle
            .read_with(cx, |view, _| view.soft_recovery_blocked().is_some())
            .unwrap()
    );
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("app-soft-recovery-action", cx);
    })
    .unwrap();
    handle
        .update(cx, |view, _, _| {
            assert_eq!(view.selection, 0);
            view.activation_hint_timer = None;
        })
        .unwrap();
    assert_eq!(bridge.focus_count(), 1);
}

/// 真实 Tab、Shift+Tab 和 Enter 共用根视图选择模型，held repeat 不重复提交。
#[gpui_kit::test]
fn soft_pill_tab_and_enter_activate_once(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::{TestEventExt, TestWindowExt};

    cx.update(gpui_kit::init);
    let bridge = Arc::new(PillBridge::default());
    let handle = install_pill_view(cx, bridge.clone());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        for key in ["tab", "shift-tab"] {
            window.key_down(key, false, cx);
            window.key_up(key, cx);
        }
    })
    .unwrap();
    assert_eq!(handle.read_with(cx, |view, _| view.selection).unwrap(), 0);
    cx.update_window(handle.into(), |_, window, cx| {
        window.key_down("enter", false, cx);
        window.key_down("enter", true, cx);
        window.key_up("enter", cx);
    })
    .unwrap();
    handle
        .update(cx, |view, _, _| view.activation_hint_timer = None)
        .unwrap();
    assert_eq!(bridge.focus_count(), 1);
}

/// 真实 Space 键同样恢复且只提交一次，不依赖鼠标焦点。
#[gpui_kit::test]
fn soft_pill_space_activates_once(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::{TestEventExt, TestWindowExt};

    cx.update(gpui_kit::init);
    let bridge = Arc::new(PillBridge::default());
    let handle = install_pill_view(cx, bridge.clone());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.key_down("space", false, cx);
        window.key_up("space", cx);
    })
    .unwrap();
    handle
        .update(cx, |view, _, _| view.activation_hint_timer = None)
        .unwrap();
    assert_eq!(bridge.focus_count(), 1);
}
