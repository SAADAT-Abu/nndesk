//! 覆盖独立应用恢复动作及候选区分，不依赖图形设备。
//! @author kongweiguang

use super::*;
use crate::app_window::AppWindowCandidate;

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
