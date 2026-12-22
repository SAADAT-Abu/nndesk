//! External unit tests for the `UpdateStatusSnapshot` top bar indicator, dynamic hover hint and
//! version tag normalization contract.
//!
//! @author kongweiguang

use nndesk_application::{UpdatePhase, UpdateStatusSnapshot, normalize_version_tag};

#[test]
fn normalize_version_tag_deduplicates_v_prefix() {
    assert_eq!(normalize_version_tag(""), "v0.0.0");
    assert_eq!(normalize_version_tag("  0.1.9 "), "v0.1.9");
    assert_eq!(normalize_version_tag("v0.1.9"), "v0.1.9");
    assert_eq!(normalize_version_tag("V0.2.0-rc.1"), "v0.2.0-rc.1");
}

#[test]
fn titlebar_indicator_stays_hidden_for_unconfigured_idle_checking_and_up_to_date() {
    let unconfigured = UpdateStatusSnapshot::unavailable("0.1.8", "missing key");
    assert!(!unconfigured.has_titlebar_indicator());
    assert_eq!(unconfigured.titlebar_tooltip(), None);

    let mut snap = UpdateStatusSnapshot::configured_idle("0.1.8");
    assert!(!snap.has_titlebar_indicator());
    assert_eq!(snap.titlebar_tooltip(), None);

    snap.phase = UpdatePhase::Checking;
    assert!(!snap.has_titlebar_indicator());
    assert_eq!(snap.titlebar_tooltip(), None);

    snap.phase = UpdatePhase::UpToDate {
        checked_at: "18:00:00".to_owned(),
    };
    assert!(!snap.has_titlebar_indicator());
    assert_eq!(snap.titlebar_tooltip(), None);
}

#[test]
fn titlebar_indicator_and_tooltips_reflect_active_update_phases() {
    let mut snap = UpdateStatusSnapshot::configured_idle("0.1.8");

    snap.phase = UpdatePhase::Available {
        version: "0.1.9".to_owned(),
        release_tag: "v0.1.9".to_owned(),
        notes: "性能优化".to_owned(),
        published_at: "2026-12-08".to_owned(),
        size_bytes: 10 * 1024 * 1024,
    };
    assert!(snap.has_titlebar_indicator());
    assert!(snap.has_actionable_update());
    assert!(!snap.is_error());
    assert_eq!(
        snap.titlebar_tooltip().as_deref(),
        Some("New version available: v0.1.9")
    );

    snap.phase = UpdatePhase::Downloading {
        version: "v0.1.9".to_owned(),
        received_bytes: 45,
        total_bytes: 100,
    };
    assert!(snap.has_titlebar_indicator());
    assert!(!snap.has_actionable_update());
    assert_eq!(
        snap.titlebar_tooltip().as_deref(),
        Some("Downloading update v0.1.9 (45%)")
    );

    snap.phase = UpdatePhase::ReadyToInstall {
        version: "0.1.9".to_owned(),
        release_tag: "v0.1.9".to_owned(),
        notes: String::new(),
    };
    assert!(snap.has_titlebar_indicator());
    assert!(snap.has_actionable_update());
    assert_eq!(
        snap.titlebar_tooltip().as_deref(),
        Some("Update v0.1.9 is ready; click to restart and install")
    );

    snap.phase = UpdatePhase::Installing {
        version: "0.1.9".to_owned(),
    };
    assert!(snap.has_titlebar_indicator());
    assert_eq!(
        snap.titlebar_tooltip().as_deref(),
        Some("Installing update v0.1.9 and preparing to restart…")
    );

    snap.phase = UpdatePhase::Error {
        message: "network timeout".to_owned(),
    };
    assert!(snap.has_titlebar_indicator());
    assert!(snap.is_error());
    assert_eq!(
        snap.titlebar_tooltip().as_deref(),
        Some("The app update failed; click to view or retry")
    );
}
