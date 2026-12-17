//! 覆盖独立应用恢复动作及候选区分，不依赖图形设备。
//! @author kongweiguang

use super::*;
use crate::app_window::{AppWindowCandidate, input::keyboard_activation};

/// 远端撤权后旧连接无法恢复，只允许关闭并引导用户从设备列表重新发起。
#[test]
fn ended_session_only_offers_close() {
    let status = Status::SessionEnded {
        message: "远端已结束连接，请从设备列表重新打开".into(),
    };
    let rows = actions(&status);
    assert!(matches!(rows.as_slice(), [(Action::Close, label)] if label == "关闭此窗口"));
    assert_eq!(message(&status).0, "会话已结束");
}

/// 打开失败只能重启该应用，重连期间必须提供取消。
#[test]
fn launch_failure_and_reconnecting_offer_correct_actions() {
    let rows = actions(&Status::LaunchFailed {
        message: "失败".into(),
    });
    assert!(matches!(rows.as_slice(), [(Action::Relaunch, label)] if label == "重试"));
    let rows = actions(&Status::Reconnecting {
        attempt: 1,
        max_attempts: 3,
    });
    assert!(matches!(rows.as_slice(), [(Action::Cancel, label)] if label == "取消"));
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
        assert!(
            contrast_ratio(style.focus_ring, style.surface) >= 3.0,
            "keyboard focus ring must remain visible in dark={dark}"
        );
    }
}

/// 软阻塞胶囊文案与动作逐类对齐设计规范，Enter/Space 恢复动作保持可访问。
#[test]
fn soft_recovery_copy_and_keyboard_activation_match_contract() {
    assert_eq!(soft_pill_copy(None), ("正在激活…", None));
    assert_eq!(
        soft_pill_copy(Some(AppWindowInputBlock::FocusLost)),
        ("远端窗口未激活", Some("继续控制"))
    );
    assert_eq!(
        soft_recovery_copy(AppWindowInputBlock::FocusLost),
        ("远端窗口未激活", "继续控制")
    );
    assert_eq!(
        soft_recovery_copy(AppWindowInputBlock::Occluded),
        ("远端窗口被遮挡", "继续控制")
    );
    assert_eq!(
        soft_recovery_copy(AppWindowInputBlock::ObstructionPersistent),
        ("请在远端移开遮挡窗口", "重试")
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
