//! 平台硬件编解码能力、状态优先级与无副作用短路回归测试。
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

/// 在测试 panic 时也恢复进程级护盾，避免同二进制内用例互相污染。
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

/// 构造无需真实 GPU 的驱动故障状态，专用于优先级断言。
fn driver_fault() -> HardwareCodecGuardState {
    HardwareCodecGuardState::TrippedByDriverFault(HardwareCodecFaultRecord {
        stage: "test_probe".to_owned(),
        reason: "test fault".to_owned(),
        ..HardwareCodecFaultRecord::default()
    })
}

/// 构造无需真实子进程的临时探测失败状态。
fn probe_unavailable() -> HardwareCodecGuardState {
    HardwareCodecGuardState::ProbeUnavailable {
        stage: "test_probe".to_owned(),
        reason: "test timeout".to_owned(),
    }
}

/// 验证编译期平台判断，并明确关闭 Linux 硬件编解码能力。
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

/// 验证九种护盾状态及显式禁用优先级。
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

/// 验证纯短路结果的策略顺序与软件报告。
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

/// 临时目录在测试结束时删除，脚本标记用于检测是否真的启动了探针子进程。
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

/// 验证注入的不支持平台在强制重测时也不启动子进程或触碰熔断文件。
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
            .contains("平台暂不支持")
    );

    // 显式 CLI/用户关闭仍优先于平台状态，且同样不会执行标记脚本。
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

/// 真实 Linux 目标必须让两个公开探测入口都在子进程、指纹和熔断文件工作前返回软件态。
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
