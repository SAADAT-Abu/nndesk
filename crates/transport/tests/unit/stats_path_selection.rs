//! Path selection regression: unselected candidate paths must not drive operational statistics, ABR
//! or the video send budget.
//!
//! @author kongweiguang

use std::time::Duration;

use iroh::endpoint::PathId;
use nndesk_domain::TransportPathKind;

use crate::stats::{
    ConnectionPathSnapshot, active_path_kind_for_selection, snapshot_for_path_selection,
};

/// Builds an unselected candidate path snapshot that looks like a low-latency LAN.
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

/// When no path is selected, the projection shared by `inspect_connection_path` / `inspect_route`
/// must discard the candidate LAN's path type, sub-millisecond RTT and remote address, so ABR and
/// video throttling are not misled by candidate paths.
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

    // Only once that path is really selected may the candidate details enter the operational
    // snapshot.
    let selected_kind = active_path_kind_for_selection(true, candidate.path_kind);
    let selected = snapshot_for_path_selection(candidate, true);
    assert_eq!(selected_kind, TransportPathKind::DirectLan);
    assert_eq!(selected.path_kind, TransportPathKind::DirectLan);
    assert_eq!(selected.rtt_ms, 1);
    assert_eq!(selected.remote_addr.as_deref(), Some("192.168.1.20"));
}
