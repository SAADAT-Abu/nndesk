//! @author kongweiguang

use super::connection_summary;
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
