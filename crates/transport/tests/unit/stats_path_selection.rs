//! 未选中候选路径不得驱动运营统计、ABR 或视频发送预算的路径选择回归。
//!
//! @author kongweiguang

use std::time::Duration;

use iroh::endpoint::PathId;
use nndesk_domain::TransportPathKind;

use crate::stats::{
    ConnectionPathSnapshot, active_path_kind_for_selection, snapshot_for_path_selection,
};

/// 构造一个看似低延迟局域网的未选中候选路径快照。
fn unselected_lan_candidate() -> ConnectionPathSnapshot {
    ConnectionPathSnapshot {
        path_id: Some(PathId::from(7u32)),
        path_kind: TransportPathKind::DirectLan,
        rtt: Duration::from_millis(1),
        rtt_ms_f32: 1.0,
        rtt_ms: 1,
        remote_addr: Some("192.168.1.20".to_owned()),
        path_stats: None,
    }
}

/// `inspect_connection_path` / `inspect_route` 共用的投影在无选中路径时
/// 必须丢弃候选局域网的路径类型、亚毫秒 RTT 与远端地址，避免 ABR 与视频节流被候选路径误导。
#[test]
fn unselected_lan_candidate_projects_to_connecting_for_route_and_stats() {
    let candidate = unselected_lan_candidate();
    let selected_kind = active_path_kind_for_selection(false, candidate.path_kind);
    let projected = snapshot_for_path_selection(candidate.clone(), false);

    assert_eq!(selected_kind, TransportPathKind::Connecting);
    assert_eq!(projected.path_kind, TransportPathKind::Connecting);
    assert_eq!(projected.path_id, None);
    assert_eq!(projected.rtt, Duration::ZERO);
    assert_eq!(projected.rtt_ms, 0);
    assert_eq!(projected.rtt_ms_f32, 0.0);
    assert_eq!(projected.remote_addr, None);
    assert!(projected.path_stats.is_none());

    // 一旦该路径真正被选中，候选详情才允许进入操作快照。
    let selected_kind = active_path_kind_for_selection(true, candidate.path_kind);
    let selected = snapshot_for_path_selection(candidate, true);
    assert_eq!(selected_kind, TransportPathKind::DirectLan);
    assert_eq!(selected.path_kind, TransportPathKind::DirectLan);
    assert_eq!(selected.rtt_ms, 1);
    assert_eq!(selected.remote_addr.as_deref(), Some("192.168.1.20"));
}
