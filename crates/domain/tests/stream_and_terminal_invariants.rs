//! External unit tests for the domain 500Mbps stream cap, end-to-end frame time calculation and
//! persistent terminal invariants.
//!
//! @author kongweiguang

use nndesk_domain::{
    CursorMode, MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_PERSISTENT_TERMINAL_SESSIONS,
    MAX_STREAM_BITRATE_KBPS, MAX_TOTAL_DISPLAYS, QualityPreset, StreamProfile, TelemetrySnapshot,
    TerminalSessionInfo, VirtualDisplayMode, validate_terminal_dimensions,
};

#[test]
fn stream_profile_accepts_up_to_500_mbps_and_rejects_above_ceiling() {
    assert_eq!(MAX_STREAM_BITRATE_KBPS, 500_000);
    assert_eq!(MAX_EXTEND_VIRTUAL_DISPLAYS, 3);
    assert_eq!(MAX_TOTAL_DISPLAYS, 5);
    assert_eq!(MAX_PERSISTENT_TERMINAL_SESSIONS, 5);

    let mut custom = StreamProfile::balanced();
    custom.quality_preset = QualityPreset::Custom;
    custom.cursor_mode = CursorMode::Smart;
    custom.min_bitrate_kbps = 1_000;
    custom.max_bitrate_kbps = 500_000;
    custom
        .validate()
        .expect("500 Mbps custom bitrate must pass validation");

    custom.max_bitrate_kbps = 500_001;
    assert!(
        custom.validate().is_err(),
        "bitrate above 500 Mbps must be rejected"
    );
}

#[test]
fn telemetry_snapshot_computes_frame_delay_ms_from_encode_and_decode_durations() {
    let snap = TelemetrySnapshot {
        encode_ms: 1.85,
        decode_ms: 1.35,
        ..TelemetrySnapshot::default()
    };
    assert!((snap.frame_delay_ms() - 3.20).abs() < 1e-4);

    let guarded = TelemetrySnapshot {
        encode_ms: -2.0,
        decode_ms: f32::NAN,
        ..TelemetrySnapshot::default()
    };
    assert_eq!(guarded.frame_delay_ms(), 0.0);
    assert_eq!(VirtualDisplayMode::default(), VirtualDisplayMode::Extend);
}

#[test]
fn terminal_session_info_validates_non_empty_identity_and_safe_dimensions() {
    let valid = TerminalSessionInfo {
        session_id: "term-1".to_owned(),
        name: "PowerShell 1".to_owned(),
        shell: "pwsh.exe".to_owned(),
        rows: 32,
        cols: 120,
        created_at_unix_secs: 1_700_000_000,
        alive: true,
    };
    valid.validate().expect("valid terminal session");

    let mut empty_name = valid.clone();
    empty_name.name = "   ".to_owned();
    assert!(empty_name.validate().is_err());

    assert!(validate_terminal_dimensions(0, 80).is_err());
    assert!(validate_terminal_dimensions(24, 1).is_err());
    assert!(validate_terminal_dimensions(24, 2_000).is_err());
}
