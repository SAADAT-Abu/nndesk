//! @author kongweiguang

use super::{Action, connection_summary, first_frame_actions};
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

/// 首帧超时只暴露重试动作，且菜单动作具名保持键盘可达。
#[test]
fn first_frame_timeout_offers_keyboard_retry_action() {
    assert!(first_frame_actions(false).is_empty());
    let rows = first_frame_actions(true);
    assert!(matches!(rows.as_slice(), [(Action::Focus, label)] if label == "重试"));
}
