//! @author kongweiguang

use super::{Action, action_arms_auto_activation, connection_summary, first_frame_actions};
use crate::app_window::StandaloneAppWindowSnapshot;

/// 缺失遥测时不能留下空页脚或孤立分隔符，真实零值仍有意义。
#[test]
fn menu_summary_shows_only_available_measurements() {
    let mut snapshot = StandaloneAppWindowSnapshot::default();
    assert_eq!(connection_summary(&snapshot), None);
    snapshot.rtt_ms = Some(0);
    assert_eq!(connection_summary(&snapshot).as_deref(), Some("0 ms"));
    snapshot.path_label = "直连".into();
    snapshot.fps = Some(60);
    assert_eq!(
        connection_summary(&snapshot).as_deref(),
        Some("直连 · 0 ms · 60 FPS")
    );
}

/// 仅显式恢复动作重武装首流自动激活，常规菜单与后台重绑不得抢焦点。
#[test]
fn explicit_recovery_actions_rearm_auto_activation() {
    let paused_budget = crate::app_window::StandaloneAppWindowStatus::Paused {
        reason: crate::app_window::AppWindowPauseReason::BudgetSuspended,
        can_restore: true,
    };
    let streaming = crate::app_window::StandaloneAppWindowStatus::Streaming;
    assert!(action_arms_auto_activation(Action::Restore, &paused_budget));
    assert!(action_arms_auto_activation(
        Action::Relaunch,
        &paused_budget
    ));
    assert!(action_arms_auto_activation(
        Action::Reconnect,
        &paused_budget
    ));
    assert!(action_arms_auto_activation(Action::Focus, &paused_budget));
    assert!(!action_arms_auto_activation(Action::Focus, &streaming));
    assert!(!action_arms_auto_activation(
        Action::Quality(crate::app_window::AppWindowQualityPreset::Auto),
        &paused_budget
    ));
}

/// 首帧超时只暴露重试动作，且菜单动作具名保持键盘可达。
#[test]
fn first_frame_timeout_offers_keyboard_retry_action() {
    assert!(first_frame_actions(false).is_empty());
    let rows = first_frame_actions(true);
    assert!(matches!(rows.as_slice(), [(Action::Focus, label)] if label == "Retry"));
}
