//! Regression tests for platform hardware codec capability, state priority and side-effect-free
//! short circuits.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nndesk_media::{
    HardwareCodecFaultRecord, HardwareCodecGuardState, clear_hardware_codec_probe_unavailable,
    driver_fault_guard_path, hardware_codec_block_reason, platform_supports_hardware_codecs,
    platform_supports_hardware_codecs_for_os,
    probe_local_codecs_isolated_with_executable_for_platform, resolve_effective_guard_state,
    set_guard_state_snapshot, set_hardware_codec_disabled_by_cli, set_hardware_codec_driver_fault,
    set_hardware_codec_user_enabled, try_short_circuit_isolated_probe_for_platform,
};

static GLOBAL_PROBE_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Restores the process-wide shield even when a test panics, so cases in the same binary do not
/// pollute each other.
struct GuardResetOnDrop;

impl Drop for GuardResetOnDrop {
    fn drop(&mut self) {
        set_hardware_codec_disabled_by_cli(false);
        set_hardware_codec_user_enabled(true);
        set_hardware_codec_driver_fault(None);
        clear_hardware_codec_probe_unavailable();
        set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);
    }
}

/// Builds a driver fault state without a real GPU, used only for priority assertions.
fn driver_fault() -> HardwareCodecGuardState {
    HardwareCodecGuardState::TrippedByDriverFault(HardwareCodecFaultRecord {
        stage: "test_probe".to_owned(),
        reason: "test fault".to_owned(),
        ..HardwareCodecFaultRecord::default()
    })
}

/// Builds a transient probe failure state without a real child process.
fn probe_unavailable() -> HardwareCodecGuardState {
    HardwareCodecGuardState::ProbeUnavailable {
        stage: "test_probe".to_owned(),
        reason: "test timeout".to_owned(),
    }
}

/// Verifies the compile-time platform decision, explicitly turning off Linux hardware codec
/// capability.
#[test]
fn platform_capability_helpers_are_const_and_explicit_about_linux() {
    const {
        assert!(platform_supports_hardware_codecs_for_os("windows"));
        assert!(platform_supports_hardware_codecs_for_os("macos"));
        assert!(!platform_supports_hardware_codecs_for_os("linux"));
    }
    assert!(!platform_supports_hardware_codecs_for_os("freebsd"));
    assert!(!platform_supports_hardware_codecs_for_os(""));
    assert!(!platform_supports_hardware_codecs_for_os("Windows"));
    assert_eq!(
        platform_supports_hardware_codecs(),
        platform_supports_hardware_codecs_for_os(std::env::consts::OS)
    );
}

/// Verifies the nine shield states and the explicit disable priority.
#[test]
fn effective_guard_state_preserves_all_nine_states_and_explicit_precedence() {
    let states = vec![
        HardwareCodecGuardState::Active {
            hw_encoder: true,
            hw_decoder: false,
        },
        HardwareCodecGuardState::SoftwareOnlyNoHardware,
        HardwareCodecGuardState::PlatformUnsupported,
        HardwareCodecGuardState::DisabledByEnv,
        HardwareCodecGuardState::DisabledByCli,
        HardwareCodecGuardState::DisabledByPolicy,
        HardwareCodecGuardState::DisabledByUser,
        driver_fault(),
        probe_unavailable(),
    ];
    for state in states {
        assert_eq!(
            resolve_effective_guard_state(false, false, true, true, &state),
            state,
            "supported platform must preserve underlying state {state:?}"
        );
    }

    assert_eq!(
        resolve_effective_guard_state(
            true,
            true,
            false,
            false,
            HardwareCodecGuardState::DisabledByPolicy,
        ),
        HardwareCodecGuardState::DisabledByEnv
    );
    assert_eq!(
        resolve_effective_guard_state(
            false,
            true,
            false,
            false,
            HardwareCodecGuardState::DisabledByPolicy,
        ),
        HardwareCodecGuardState::DisabledByCli
    );
    assert_eq!(
        resolve_effective_guard_state(
            false,
            false,
            false,
            false,
            HardwareCodecGuardState::DisabledByPolicy,
        ),
        HardwareCodecGuardState::DisabledByPolicy
    );
    assert_eq!(
        resolve_effective_guard_state(false, false, false, false, driver_fault()),
        HardwareCodecGuardState::DisabledByUser
    );

    for underlying in [
        driver_fault(),
        probe_unavailable(),
        HardwareCodecGuardState::SoftwareOnlyNoHardware,
        HardwareCodecGuardState::Active {
            hw_encoder: true,
            hw_decoder: true,
        },
    ] {
        assert_eq!(
            resolve_effective_guard_state(false, false, true, false, underlying),
            HardwareCodecGuardState::PlatformUnsupported
        );
    }
    assert_eq!(
        resolve_effective_guard_state(
            false,
            false,
            true,
            true,
            HardwareCodecGuardState::PlatformUnsupported,
        ),
        HardwareCodecGuardState::PlatformUnsupported
    );
}

/// Verifies the policy order and software report of the pure short circuit result.
#[test]
fn pure_probe_short_circuit_honors_disable_precedence_and_software_report() {
    let unsupported = try_short_circuit_isolated_probe_for_platform(false, false, true, false)
        .expect("unsupported platform must short circuit");
    assert_eq!(
        unsupported.guard_state,
        HardwareCodecGuardState::PlatformUnsupported
    );
    assert!(!unsupported.report.has_hardware_encoder());
    assert!(!unsupported.report.has_hardware_decoder());
    assert!(!unsupported.freshly_tripped_fault);

    assert_eq!(
        try_short_circuit_isolated_probe_for_platform(true, true, false, false)
            .expect("env disable")
            .guard_state,
        HardwareCodecGuardState::DisabledByEnv
    );
    assert_eq!(
        try_short_circuit_isolated_probe_for_platform(false, true, false, false)
            .expect("cli disable")
            .guard_state,
        HardwareCodecGuardState::DisabledByCli
    );
    assert_eq!(
        try_short_circuit_isolated_probe_for_platform(false, false, false, false)
            .expect("user disable")
            .guard_state,
        HardwareCodecGuardState::DisabledByUser
    );
    assert!(
        try_short_circuit_isolated_probe_for_platform(false, false, true, true).is_none(),
        "supported and explicitly enabled platforms must continue to the real probe"
    );
}

/// The temporary directory is deleted when the test ends, and the script marker is used to detect
/// whether the probe child process was really started.
struct TestDir(PathBuf);

impl TestDir {
    fn create() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "nndesk_platform_probe_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&path).expect("create probe test directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Verifies an injected unsupported platform neither starts a child process nor touches the circuit
/// breaker file even on a forced reprobe.
#[test]
fn injected_unsupported_platform_never_spawns_probe_even_when_forced() {
    let _lock = GLOBAL_PROBE_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _reset = GuardResetOnDrop;
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    let temp = TestDir::create();
    #[cfg(windows)]
    let script = temp.path().join("probe_script.cmd");
    #[cfg(not(windows))]
    let script = temp.path().join("probe_script");
    #[cfg(not(windows))]
    let script_command = format!("/bin/sh '{}'", script.display());
    let marker = temp.path().join("subprocess_was_spawned");

    #[cfg(windows)]
    {
        std::fs::write(
            &script,
            format!("@echo off\r\necho spawned>\"{}\"\r\n", marker.display()),
        )
        .expect("write Windows probe marker script");
        let outcome = probe_local_codecs_isolated_with_executable_for_platform(
            Some(Path::new("cmd.exe")),
            &["/C", script.to_str().expect("script path")],
            Some(temp.path()),
            true,
            Duration::from_secs(2),
            false,
        );
        assert_eq!(
            outcome.guard_state,
            HardwareCodecGuardState::PlatformUnsupported
        );
    }
    #[cfg(not(windows))]
    {
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf spawned > '{}'\n", marker.display()),
        )
        .expect("write Unix probe marker script");
        let outcome = probe_local_codecs_isolated_with_executable_for_platform(
            Some(Path::new("/bin/sh")),
            &["-c", script_command.as_str()],
            Some(temp.path()),
            true,
            Duration::from_secs(2),
            false,
        );
        assert_eq!(
            outcome.guard_state,
            HardwareCodecGuardState::PlatformUnsupported
        );
    }

    assert!(
        !marker.exists(),
        "unsupported platform spawned a probe subprocess"
    );
    assert!(!driver_fault_guard_path(temp.path()).exists());
    assert!(
        hardware_codec_block_reason()
            .expect("platform unsupported must block hardware codec creation")
            .contains("platform does not support")
    );

    // An explicit CLI/user disable still takes priority over the platform state, and likewise does
    // not run the marker script.
    set_hardware_codec_disabled_by_cli(true);
    #[cfg(windows)]
    let cli_outcome = probe_local_codecs_isolated_with_executable_for_platform(
        Some(Path::new("cmd.exe")),
        &["/C", script.to_str().expect("script path")],
        Some(temp.path()),
        true,
        Duration::from_secs(2),
        false,
    );
    #[cfg(not(windows))]
    let cli_outcome = probe_local_codecs_isolated_with_executable_for_platform(
        Some(Path::new("/bin/sh")),
        &["-c", script_command.as_str()],
        Some(temp.path()),
        true,
        Duration::from_secs(2),
        false,
    );
    assert_eq!(
        cli_outcome.guard_state,
        HardwareCodecGuardState::DisabledByCli
    );
    assert!(!marker.exists());
}

/// A real Linux target must make both public probe entries return the software state before any
/// child process, fingerprint or circuit breaker file work.
#[cfg(not(windows))]
#[test]
fn real_unsupported_platform_public_probe_entries_never_spawn_or_touch_guard_file() {
    let _lock = GLOBAL_PROBE_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _reset = GuardResetOnDrop;
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    let temp = TestDir::create();
    let script = temp.path().join("public_probe_script");
    let marker = temp.path().join("public_subprocess_was_spawned");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nprintf spawned > '{}'\n", marker.display()),
    )
    .expect("write public probe marker script");
    let script_command = format!("/bin/sh '{}'", script.display());

    let explicit = nndesk_media::probe_local_codecs_isolated_with_executable(
        Some(Path::new("/bin/sh")),
        &["-c", script_command.as_str()],
        Some(temp.path()),
        true,
        Duration::from_secs(2),
    );
    assert_eq!(
        explicit.guard_state,
        HardwareCodecGuardState::PlatformUnsupported
    );
    assert!(!explicit.report.has_hardware_encoder());
    assert!(!explicit.report.has_hardware_decoder());
    assert!(!marker.exists());
    assert!(!driver_fault_guard_path(temp.path()).exists());

    let in_process = nndesk_media::probe_local_codecs_isolated(Some(temp.path()), true);
    assert_eq!(
        in_process.guard_state,
        HardwareCodecGuardState::PlatformUnsupported
    );
    assert!(!in_process.report.has_hardware_encoder());
    assert!(!in_process.report.has_hardware_decoder());
    assert!(!marker.exists());
    assert!(!driver_fault_guard_path(temp.path()).exists());
}
