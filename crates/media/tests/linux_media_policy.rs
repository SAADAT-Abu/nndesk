//! Unit tests for Linux display routing, Wayland fractional scaling coordinate conversion, the KWin
//! scroll multiplier and XDG Portal restore token self-healing policy.
//!
//! Every test is based on pure cross-platform logic, running 100% deterministically in Windows /
//! macOS / Linux CI.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::path::{Path, PathBuf};

use nndesk_application::ports::media::DisplayInfo;
use nndesk_media::capture::linux_session::{
    KWIN_FAKE_INPUT_UNITS_PER_STEP, LinuxDisplayBackend, LinuxSessionEnv,
    PORTAL_PERSIST_UNTIL_REVOKED, PortalRecoveryAction, PortalRestoreTokenStateMachine,
    PortalStartOutcome, WaylandStreamGeometry, WheelStepAccumulator, compute_virtual_desktop_union,
    compute_wayland_pointer_scale, desktop_env_contains, detect_current_linux_display_backend,
    detect_linux_display_backend, kwin_portal_scroll_units_per_step,
    legacy_portal_restore_token_path, map_normalized_to_wayland_stream,
    map_physical_to_wayland_stream, map_relative_wayland_delta, portal_restore_token_path,
    resolve_portal_token_dir, sanitize_session_desktop_suffix, scale_portal_discrete_scroll,
    should_scale_wayland_pointer,
};

/// Helper to build a test `DisplayInfo`.
fn make_display(id: u16, x: i32, y: i32, width: u32, height: u32, primary: bool) -> DisplayInfo {
    DisplayInfo {
        id,
        name: format!("DP-{id}"),
        model_name: None,
        width,
        height,
        refresh_hz: 60,
        x,
        y,
        is_primary: primary,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

#[test]
fn detects_wayland_before_x11_to_prevent_xwayland_misrouting() {
    // A typical Wayland + XWayland session exports both WAYLAND_DISPLAY and DISPLAY, and must be
    // routed strictly to Wayland.
    let xwayland_env = LinuxSessionEnv {
        wayland_display: Some("wayland-0".to_owned()),
        xdg_session_type: Some("wayland".to_owned()),
        display: Some(":0".to_owned()),
        xdg_current_desktop: Some("KDE".to_owned()),
        xdg_session_desktop: Some("KDE".to_owned()),
    };
    assert_eq!(
        detect_linux_display_backend(&xwayland_env),
        Ok(LinuxDisplayBackend::Wayland)
    );

    // With only XDG_SESSION_TYPE=Wayland (mixed case) and DISPLAY also present, Wayland must still
    // take priority.
    let session_type_only = LinuxSessionEnv {
        wayland_display: None,
        xdg_session_type: Some("Wayland".to_owned()),
        display: Some(":1".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        detect_linux_display_backend(&session_type_only),
        Ok(LinuxDisplayBackend::Wayland)
    );
}

#[test]
fn detects_x11_when_only_x11_env_present() {
    let display_only = LinuxSessionEnv {
        display: Some(":0".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        detect_linux_display_backend(&display_only),
        Ok(LinuxDisplayBackend::X11)
    );

    let session_type_x11 = LinuxSessionEnv {
        xdg_session_type: Some("X11".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        detect_linux_display_backend(&session_type_x11),
        Ok(LinuxDisplayBackend::X11)
    );
}

#[test]
fn missing_display_env_returns_actionable_systemd_import_diagnostic() {
    let empty_env = LinuxSessionEnv {
        wayland_display: Some("   ".to_owned()),
        xdg_session_type: None,
        display: Some(String::new()),
        ..Default::default()
    };
    let err = detect_linux_display_backend(&empty_env).expect_err("空白环境变量应返回错误诊断");
    assert!(err.contains("systemctl --user import-environment"));
    assert!(err.contains("WAYLAND_DISPLAY"));
    assert!(err.contains("DISPLAY"));

    // Also smoke tests the process environment entry, making sure the function itself does not
    // panic.
    let _ = detect_current_linux_display_backend();
}

#[test]
fn wayland_fractional_scaling_and_pointer_mapping_are_exact() {
    assert!(desktop_env_contains(Some("ubuntu:GNOME"), "gnome"));
    assert!(desktop_env_contains(Some("GNOME:niri"), "NIRI"));
    assert!(!desktop_env_contains(Some("GNOME"), "KDE"));
    assert!(!desktop_env_contains(None, "KDE"));

    assert!(should_scale_wayland_pointer(Some("KDE")));
    assert!(should_scale_wayland_pointer(Some("niri")));
    assert!(should_scale_wayland_pointer(Some("wlroots:NIRI")));
    assert!(!should_scale_wayland_pointer(Some("ubuntu:GNOME")));
    assert!(!should_scale_wayland_pointer(None));

    // 4K 150% fractional scaling (3840 physical / 2560 logical = 1.5).
    let scale_kde = compute_wayland_pointer_scale(3840, 2560, Some("KDE"));
    assert!((scale_kde - 1.5).abs() < 1e-9);
    assert!((compute_wayland_pointer_scale(3840, 2560, Some("GNOME")) - 1.0).abs() < 1e-9);
    assert!((compute_wayland_pointer_scale(0, 2560, Some("KDE")) - 1.0).abs() < 1e-9);

    // Normalized coordinates mapped into the logical stream space.
    assert_eq!(
        map_normalized_to_wayland_stream(0, 0, 2560, 1440),
        (0.0, 0.0)
    );
    assert_eq!(
        map_normalized_to_wayland_stream(u16::MAX, u16::MAX, 2560, 1440),
        (2559.0, 1439.0)
    );
    assert_eq!(
        map_normalized_to_wayland_stream(100, 100, 0, 1440),
        (0.0, 0.0)
    );

    // Physical global coordinates (right secondary display logical origin 2560, 0, 125% scale)
    // mapped to the secondary display stream's local logical coordinates.
    let (lx, ly) = map_physical_to_wayland_stream(
        3840.0,
        1000.0,
        WaylandStreamGeometry {
            origin_x: 2560,
            origin_y: 0,
            logical_width: 2048,
            logical_height: 1280,
            scale_x: 1.25,
            scale_y: 1.25,
        },
    );
    assert!((lx - (3840.0 / 1.25 - 2560.0)).abs() < 1e-9);
    assert!((ly - (1000.0 / 1.25)).abs() < 1e-9);
    // An illegal/zero scale factor falls back safely to 1.0 and is clamped within the stream
    // bounds.
    assert_eq!(
        map_physical_to_wayland_stream(
            9999.0,
            -50.0,
            WaylandStreamGeometry {
                origin_x: 0,
                origin_y: 0,
                logical_width: 1920,
                logical_height: 1080,
                scale_x: f64::NAN,
                scale_y: 0.0,
            },
        ),
        (1919.0, 0.0)
    );

    // Relative mouse delta scaling.
    let (rdx, rdy) = map_relative_wayland_delta(15, -30, 1.5);
    assert!((rdx - 10.0).abs() < 1e-9);
    assert!((rdy + 20.0).abs() < 1e-9);
    assert_eq!(map_relative_wayland_delta(10, -5, -2.0), (10.0, -5.0));
}

#[test]
fn virtual_desktop_union_handles_negative_multimonitor_layouts() {
    let displays = vec![
        make_display(0, -1920, -200, 1920, 1080, false),
        make_display(1, 0, 0, 2560, 1440, true),
    ];
    assert_eq!(
        compute_virtual_desktop_union(&displays),
        Some((-1920, -200, 4480, 1640))
    );
    assert_eq!(compute_virtual_desktop_union(&[]), None);
    assert_eq!(
        compute_virtual_desktop_union(&[make_display(0, 0, 0, 0, 1080, true)]),
        None
    );
}

#[test]
fn kwin_scroll_multiplier_and_high_res_wheel_accumulator() {
    assert_eq!(
        kwin_portal_scroll_units_per_step("5.27.11"),
        KWIN_FAKE_INPUT_UNITS_PER_STEP
    );
    assert_eq!(
        kwin_portal_scroll_units_per_step("6.8.3"),
        KWIN_FAKE_INPUT_UNITS_PER_STEP
    );
    assert_eq!(
        kwin_portal_scroll_units_per_step("6.8.79"),
        KWIN_FAKE_INPUT_UNITS_PER_STEP
    );
    assert_eq!(kwin_portal_scroll_units_per_step("6.8.80"), 1);
    assert_eq!(kwin_portal_scroll_units_per_step("6.8.80-beta1"), 1);
    assert_eq!(kwin_portal_scroll_units_per_step("6.9.0"), 1);
    assert_eq!(kwin_portal_scroll_units_per_step("7.0"), 1);
    assert_eq!(kwin_portal_scroll_units_per_step(""), 1);
    assert_eq!(kwin_portal_scroll_units_per_step("unknown"), 1);

    assert_eq!(
        scale_portal_discrete_scroll(2, Some("KDE"), Some("6.8.3")),
        20
    );
    assert_eq!(
        scale_portal_discrete_scroll(-1, Some("KDE"), Some("6.8.80")),
        -1
    );
    assert_eq!(
        scale_portal_discrete_scroll(3, Some("GNOME"), Some("6.8.3")),
        3
    );
    assert_eq!(
        scale_portal_discrete_scroll(0, Some("KDE"), Some("6.8.3")),
        0
    );

    let mut acc = WheelStepAccumulator::new();
    // Discrete scrolling passes through directly.
    assert_eq!(acc.consume(0, 2, false), (0, 2));
    // High precision 1/120 microsteps output 1 notch once they accumulate to 120.
    assert_eq!(acc.consume(0, 60, true), (0, 0));
    assert_eq!(acc.consume(0, 60, true), (0, 1));
    // Swiping in the reverse direction drops the old direction residual immediately, keeping it
    // responsive.
    assert_eq!(acc.consume(80, 0, true), (0, 0));
    assert_eq!(acc.consume(-120, 0, true), (-1, 0));
    acc.reset();
    assert_eq!(acc.consume(60, 0, true), (0, 0));
}

#[test]
fn portal_restore_token_path_sanitizes_desktop_suffix_and_prevents_traversal() {
    assert_eq!(PORTAL_PERSIST_UNTIL_REVOKED, 2);
    assert_eq!(sanitize_session_desktop_suffix(Some("KDE")), "kde");
    assert_eq!(
        sanitize_session_desktop_suffix(Some("gnome-wayland")),
        "gnome-wayland"
    );
    assert_eq!(
        sanitize_session_desktop_suffix(Some("hypr_land")),
        "hypr_land"
    );
    // Path traversal, slashes, spaces and colons must all collapse to `.unknown`.
    assert_eq!(
        sanitize_session_desktop_suffix(Some("../../etc/passwd")),
        "unknown"
    );
    assert_eq!(
        sanitize_session_desktop_suffix(Some("kde/plasma")),
        "unknown"
    );
    assert_eq!(
        sanitize_session_desktop_suffix(Some("ubuntu:GNOME")),
        "unknown"
    );
    assert_eq!(sanitize_session_desktop_suffix(None), "unknown");
    assert_eq!(sanitize_session_desktop_suffix(Some("   ")), "unknown");

    let base = Path::new("/tmp/nndesk-test-data");
    assert_eq!(
        portal_restore_token_path(base, Some("KDE")),
        base.join("portal_token.kde")
    );
    assert_eq!(
        legacy_portal_restore_token_path(base),
        base.join("portal_token")
    );
    assert_eq!(
        resolve_portal_token_dir(Some("/xdg/data"), Some("/home/alice")),
        Some(PathBuf::from("/xdg/data").join("nndesk"))
    );
    assert_eq!(
        resolve_portal_token_dir(None, Some("/home/alice")),
        Some(PathBuf::from("/home/alice").join(".local/share/nndesk"))
    );
    assert_eq!(resolve_portal_token_dir(None, None), None);
}

#[test]
fn portal_restore_token_state_machine_persists_and_self_heals_once_on_no_streams() {
    // 1. First connection without a token: after success the new token must be persisted
    //    immediately.
    let mut sm = PortalRestoreTokenStateMachine::new(None);
    assert_eq!(sm.current_token(), None);
    assert!(!sm.has_retried_without_token());
    assert_eq!(
        sm.on_start_outcome(PortalStartOutcome::Success {
            new_token: Some("tok-v1".to_owned()),
        }),
        PortalRecoveryAction::Ready {
            persist_token: Some("tok-v1".to_owned()),
        }
    );
    assert_eq!(sm.current_token(), Some("tok-v1"));

    // 2. Receiving the same token on reconnect needs no repeated persistence; receiving a rotated
    //    new token requires persisting it immediately.
    assert_eq!(
        sm.on_start_outcome(PortalStartOutcome::Success {
            new_token: Some("tok-v1".to_owned()),
        }),
        PortalRecoveryAction::Ready {
            persist_token: None,
        }
    );
    assert_eq!(
        sm.on_start_outcome(PortalStartOutcome::Success {
            new_token: Some("tok-v2".to_owned()),
        }),
        PortalRecoveryAction::Ready {
            persist_token: Some("tok-v2".to_owned()),
        }
    );

    // 3. Hitting no_streams with an old token: the old token is cleared automatically and retried
    //    strictly only once; another no_streams aborts immediately.
    let mut stale = PortalRestoreTokenStateMachine::new(Some("tok-stale".to_owned()));
    assert_eq!(
        stale.on_start_outcome(PortalStartOutcome::NoStreams),
        PortalRecoveryAction::ClearTokenAndRetryOnce
    );
    assert_eq!(stale.current_token(), None);
    assert!(stale.has_retried_without_token());
    assert!(matches!(
        stale.on_start_outcome(PortalStartOutcome::NoStreams),
        PortalRecoveryAction::Abort(_)
    ));

    // 4. Hitting no_streams without an old token should not spin on retries, aborting directly.
    let mut fresh = PortalRestoreTokenStateMachine::new(Some("   ".to_owned()));
    assert_eq!(fresh.current_token(), None);
    assert!(matches!(
        fresh.on_start_outcome(PortalStartOutcome::NoStreams),
        PortalRecoveryAction::Abort(_)
    ));

    // 5. Transient failures (such as user cancel/timeout) keep the existing valid token without
    //    deleting it by mistake.
    let mut keep = PortalRestoreTokenStateMachine::new(Some("tok-keep".to_owned()));
    assert_eq!(
        keep.on_start_outcome(PortalStartOutcome::Failed("用户取消授权".to_owned())),
        PortalRecoveryAction::Abort("用户取消授权".to_owned())
    );
    assert_eq!(keep.current_token(), Some("tok-keep"));
}
