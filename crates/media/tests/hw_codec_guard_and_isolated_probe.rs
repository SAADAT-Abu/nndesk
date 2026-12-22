//! Regression tests for the hardware codec circuit breaker shield, the cross-process isolated probe
//! (simulating `0xC0000094` driver crashes/timeouts/fingerprint self-healing) and DXGI virtual
//! adapter filtering.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use nndesk_application::{AppError, ports::media::EncoderConfig};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::{
    CODEC_PROBE_CLI_FLAG, CODEC_PROBE_STAGE_PREFIX, CodecBackendKind, CodecDescriptor,
    CodecProbeReport, DecoderFactory, EncoderFactory, EncoderSelectionOverride,
    EncoderSelectionRequest, HardwareCodecFaultRecord, HardwareCodecGuardState,
    PreprobedFormatSupport, build_capabilities_from_descriptors,
    clear_hardware_codec_probe_unavailable, current_gpu_driver_fingerprint,
    current_guard_state_snapshot, describe_probe_exit_code, driver_fault_guard_path,
    format_exit_code_hex, hardware_codec_block_reason, is_codec_probe_child_args,
    is_genuine_native_crash_exit_code, is_hardware_codec_allowed,
    is_hardware_codec_driver_fault_tripped, load_driver_fault_record, parse_last_probe_stage,
    parse_truthy_env_flag, save_driver_fault_record, score_dxgi_hardware_adapter_candidate,
    select_encoder, set_guard_state_snapshot, set_hardware_codec_disabled_by_cli,
    set_hardware_codec_driver_fault, set_hardware_codec_probe_unavailable,
    set_hardware_codec_user_enabled, should_reuse_driver_fault_record,
    software_only_codec_probe_report,
};

static GLOBAL_GUARD_TEST_LOCK: Mutex<()> = Mutex::new(());

/// The fake child process tests explicitly simulate "the platform supports hardware", so the POSIX
/// crash, timeout and pipe drain cases still really run on Linux.
/// The real Linux platform short circuit is verified separately by `platform_hw_codec_support.rs`,
/// and must not be bypassed here by a test double.
fn probe_local_codecs_isolated_with_executable(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
) -> nndesk_media::IsolatedCodecProbeOutcome {
    nndesk_media::probe_local_codecs_isolated_with_executable_for_platform(
        executable,
        probe_args,
        state_dir,
        force_reprobe,
        timeout,
        true,
    )
}

/// Computes the visible state for the real platform; the pure priority of the underlying diagnosis
/// is verified by the same resolver, so Linux is not misjudged as a driver fault.
fn visible_guard_state(state: HardwareCodecGuardState) -> HardwareCodecGuardState {
    nndesk_media::resolve_effective_guard_state(
        false,
        false,
        true,
        nndesk_media::platform_supports_hardware_codecs(),
        state,
    )
}

/// Ensures the global static shield state is reset reliably after every test exits (including
/// panics), avoiding cross-case pollution.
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

/// Verifies the DXGI hardware adapter scoring function strictly excludes software rasterizers,
/// Basic Render and virtual display adapters, and correctly prefers real GPUs.
#[test]
fn dxgi_adapter_scoring_rejects_software_basic_render_and_virtual_displays() {
    // Software renderers and Microsoft Basic Render must be excluded
    assert_eq!(
        score_dxgi_hardware_adapter_candidate(
            0x1414,
            0x008C,
            2,
            0,
            "Microsoft Basic Render Driver",
            None
        ),
        None
    );
    assert_eq!(
        score_dxgi_hardware_adapter_candidate(
            0x1414,
            0x008C,
            0,
            0,
            "Microsoft Basic Render Driver",
            None
        ),
        None
    );
    // Virtual display adapters and placeholder adapters with a zero VendorId must be excluded
    assert_eq!(
        score_dxgi_hardware_adapter_candidate(
            0x0000,
            0x0001,
            0,
            0,
            "GameViewer Virtual Display Adapter",
            None
        ),
        None
    );
    assert_eq!(
        score_dxgi_hardware_adapter_candidate(0x1234, 0x5678, 0, 0, "Virtual Display Driver", None),
        None
    );
    assert_eq!(
        score_dxgi_hardware_adapter_candidate(
            0x1234,
            0x5678,
            0,
            0,
            "Parsec Virtual Display Adapter",
            None
        ),
        None
    );

    let amd_igpu = score_dxgi_hardware_adapter_candidate(
        0x1002,
        0x15BF,
        0,
        512 * 1024 * 1024,
        "AMD Radeon(TM) 780M Graphics",
        Some(0x1002),
    )
    .expect("AMD 核显应被识别为有效硬件 GPU");
    let nv_dgpu_without_pref = score_dxgi_hardware_adapter_candidate(
        0x10DE,
        0x2684,
        0,
        16usize * 1024 * 1024 * 1024,
        "NVIDIA GeForce RTX 4090",
        Some(0x1002),
    )
    .expect("NVIDIA 独显应被识别为有效硬件 GPU");
    assert!(
        amd_igpu > nv_dgpu_without_pref,
        "指定 AMD AMF 后端时必须优先匹配 AMD 硬件适配器"
    );

    let nv_no_pref = score_dxgi_hardware_adapter_candidate(
        0x10DE,
        0x2684,
        0,
        16usize * 1024 * 1024 * 1024,
        "NVIDIA GeForce RTX 4090",
        None,
    )
    .unwrap();
    let amd_no_pref = score_dxgi_hardware_adapter_candidate(
        0x1002,
        0x15BF,
        0,
        512 * 1024 * 1024,
        "AMD Radeon(TM) 780M Graphics",
        None,
    )
    .unwrap();
    assert!(
        nv_no_pref > amd_no_pref,
        "无厂商偏好时应优先选择更大专用显存的真实硬件 GPU"
    );
}

/// Verifies the exactness of exit code hex formatting, stage extraction, probe argument recognition
/// and boolean environment variable parsing.
#[test]
fn exit_code_hex_stage_parsing_and_flags_are_exact() {
    let div_zero = 0xC000_0094u32 as i32;
    assert_eq!(format_exit_code_hex(div_zero), "0xC0000094");
    assert!(describe_probe_exit_code(div_zero).contains("integer divide-by-zero"));

    let access_violation = 0xC000_0005u32 as i32;
    assert_eq!(format_exit_code_hex(access_violation), "0xC0000005");
    assert!(describe_probe_exit_code(access_violation).contains("illegal memory access"));

    let stderr = format!(
        "noise line\n{CODEC_PROBE_STAGE_PREFIX}mf_enumerate\n{CODEC_PROBE_STAGE_PREFIX}host_encoder_format_probe\n"
    );
    assert_eq!(parse_last_probe_stage(&stderr), "host_encoder_format_probe");
    assert_eq!(parse_last_probe_stage(""), "startup_init");

    assert!(is_codec_probe_child_args([
        "nnDesk.exe",
        CODEC_PROBE_CLI_FLAG
    ]));
    assert!(!is_codec_probe_child_args(["nnDesk.exe", "--version"]));
    assert!(!is_codec_probe_child_args(["nnDesk.exe"]));

    assert!(parse_truthy_env_flag("1"));
    assert!(parse_truthy_env_flag("TRUE"));
    assert!(parse_truthy_env_flag(" yes "));
    assert!(!parse_truthy_env_flag("0"));
    assert!(!parse_truthy_env_flag("false"));
    assert!(!parse_truthy_env_flag(""));
}

/// M7 regression: generic negative exit codes, missing DLLs, DLL initialization failures, Ctrl-C
/// and ordinary exit codes must not be misjudged as native crashes;
/// only explicit Windows hardware/runtime exception codes (on Unix only negative signals) count as
/// real crashes.
#[test]
fn genuine_crash_classifier_rejects_generic_negative_loader_and_ctrl_c_exits() {
    assert!(!is_genuine_native_crash_exit_code(None));
    assert!(!is_genuine_native_crash_exit_code(Some(0)));
    assert!(!is_genuine_native_crash_exit_code(Some(1)));
    #[cfg(windows)]
    {
        let rejected = [
            -1,
            0xFFFF_FFFFu32 as i32,
            0xC000_0135u32 as i32,
            0xC000_0142u32 as i32,
            0xC000_013Au32 as i32,
            2,
            127,
        ];
        for code in rejected {
            assert!(
                !is_genuine_native_crash_exit_code(Some(code)),
                "通用/配置/控制台退出码 {code:#x} 不得误判为原生崩溃"
            );
        }
        let genuine = [
            0xC000_0005u32 as i32,
            0xC000_001Du32 as i32,
            0xC000_008Cu32 as i32,
            0xC000_0094u32 as i32,
            0xC000_0096u32 as i32,
            0xC000_00FDu32 as i32,
            0xC000_0409u32 as i32,
            0xC000_0374u32 as i32,
            0x8000_0003u32 as i32,
            0x8000_0004u32 as i32,
            0xE06D_7363u32 as i32,
        ];
        for code in genuine {
            assert!(
                is_genuine_native_crash_exit_code(Some(code)),
                "明确的原生硬件/运行时异常码 {code:#x} 必须判定为真实崩溃"
            );
        }
    }
    #[cfg(not(windows))]
    {
        assert!(is_genuine_native_crash_exit_code(Some(-9)));
        for code in [2, 127, 128, 130, 136, 137, 255] {
            assert!(
                !is_genuine_native_crash_exit_code(Some(code)),
                "Unix 普通数字退出码 {code} 不得误判为信号崩溃"
            );
        }
    }
}

/// S2 regression: switching user/CLI policy overrides must not erase underlying probe
/// unavailability or in-memory driver circuit breaker diagnostics.
#[test]
fn raw_off_then_on_preserves_underlying_probe_unavailable_diagnostic() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_user_enabled(true);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_probe_unavailable(
        "hardware_encoder_admission".to_owned(),
        "模拟临时超时".to_owned(),
    );
    let expected_probe_unavailable = HardwareCodecGuardState::ProbeUnavailable {
        stage: "hardware_encoder_admission".to_owned(),
        reason: "模拟临时超时".to_owned(),
    };
    assert_eq!(
        current_guard_state_snapshot(),
        visible_guard_state(expected_probe_unavailable.clone())
    );

    set_hardware_codec_user_enabled(false);
    assert_eq!(
        current_guard_state_snapshot(),
        HardwareCodecGuardState::DisabledByUser
    );
    set_hardware_codec_user_enabled(true);
    assert_eq!(
        current_guard_state_snapshot(),
        visible_guard_state(expected_probe_unavailable.clone()),
        "重新开启后必须恢复底层诊断；不支持平台则明确显示 PlatformUnsupported"
    );

    set_hardware_codec_disabled_by_cli(true);
    assert_eq!(
        current_guard_state_snapshot(),
        HardwareCodecGuardState::DisabledByCli
    );
    set_hardware_codec_disabled_by_cli(false);
    assert_eq!(
        current_guard_state_snapshot(),
        visible_guard_state(expected_probe_unavailable)
    );

    let record = HardwareCodecFaultRecord {
        exit_code: Some(0xC000_0005u32 as i32),
        exit_code_hex: Some("0xC0000005".to_owned()),
        stage: "host_encoder_format_probe".to_owned(),
        reason: "模拟访问违例".to_owned(),
        gpu_fingerprint: current_gpu_driver_fingerprint(),
        recorded_at_unix: 17,
    };
    set_hardware_codec_driver_fault(Some(record.clone()));
    set_hardware_codec_user_enabled(false);
    assert_eq!(
        current_guard_state_snapshot(),
        HardwareCodecGuardState::DisabledByUser
    );
    set_hardware_codec_user_enabled(true);
    assert_eq!(
        current_guard_state_snapshot(),
        visible_guard_state(HardwareCodecGuardState::TrippedByDriverFault(record))
    );
}

/// M7/S2 regression: a missing executable path takes the same path as a transient failure, and a
/// forced reprobe keeps valid on-disk or in-memory crash circuit breakers.
#[test]
fn missing_executable_uses_transient_guard_and_preserves_prior_crash_guard() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    let temp = TempTestDir::create("hw_guard_missing_exe");
    let state_dir = temp.path();
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_user_enabled(true);
    set_hardware_codec_disabled_by_cli(false);
    clear_hardware_codec_probe_unavailable();

    let transient = probe_local_codecs_isolated_with_executable(
        None,
        &[],
        Some(state_dir),
        false,
        Duration::from_secs(1),
    );
    assert!(!transient.freshly_tripped_fault);
    assert!(!transient.guard_state.is_driver_fault_tripped());
    assert!(matches!(
        &transient.guard_state,
        HardwareCodecGuardState::ProbeUnavailable { stage, .. }
            if stage == "resolve_probe_executable"
    ));
    assert!(!is_hardware_codec_allowed());
    assert!(
        !driver_fault_guard_path(state_dir).exists(),
        "缺失可执行文件属于临时失败，绝不能写入熔断文件"
    );

    let prior = HardwareCodecFaultRecord {
        exit_code: Some(0xC000_0005u32 as i32),
        exit_code_hex: Some("0xC0000005".to_owned()),
        stage: "hardware_encoder_admission".to_owned(),
        reason: "模拟访问违例".to_owned(),
        gpu_fingerprint: current_gpu_driver_fingerprint(),
        recorded_at_unix: 7,
    };
    assert!(should_reuse_driver_fault_record(
        &prior,
        &current_gpu_driver_fingerprint()
    ));
    // A real crash protection effective only in memory and not yet persisted must also be kept when
    // a forced reprobe lacks the executable.
    set_hardware_codec_driver_fault(Some(prior.clone()));
    let preserved_memory = probe_local_codecs_isolated_with_executable(
        None,
        &[],
        Some(state_dir),
        true,
        Duration::from_secs(1),
    );
    assert!(!preserved_memory.freshly_tripped_fault);
    assert_eq!(
        preserved_memory.guard_state,
        HardwareCodecGuardState::TrippedByDriverFault(prior.clone())
    );
    assert!(!driver_fault_guard_path(state_dir).exists());

    // A valid crash record already on disk is likewise kept as-is.
    set_hardware_codec_driver_fault(None);
    save_driver_fault_record(state_dir, &prior).expect("write prior guard");
    let preserved_disk = probe_local_codecs_isolated_with_executable(
        None,
        &[],
        Some(state_dir),
        true,
        Duration::from_secs(1),
    );
    assert!(!preserved_disk.freshly_tripped_fault);
    assert_eq!(
        preserved_disk.guard_state,
        HardwareCodecGuardState::TrippedByDriverFault(prior)
    );
    assert!(driver_fault_guard_path(state_dir).is_file());
}

/// S4 regression: when the child process spawns long-lived descendants inheriting the stdout/stderr
/// pipes, a timeout must still return within a bounded grace period.
#[test]
fn timeout_completes_within_bound_even_with_inherited_pipe_descendant() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    let temp = TempTestDir::create("hw_guard_pipe_descendant");
    let state_dir = temp.path();
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_user_enabled(true);
    set_hardware_codec_disabled_by_cli(false);
    clear_hardware_codec_probe_unavailable();

    let timeout = Duration::from_millis(300);
    let started = Instant::now();
    #[cfg(windows)]
    let outcome = probe_local_codecs_isolated_with_executable(
        Some(Path::new("cmd.exe")),
        &[
            "/C",
            "start \"\" /B ping -n 4 127.0.0.1 >NUL & ping -n 6 127.0.0.1 >NUL",
        ],
        Some(state_dir),
        false,
        timeout,
    );
    #[cfg(not(windows))]
    let outcome = probe_local_codecs_isolated_with_executable(
        Some(Path::new("/bin/sh")),
        &["-c", "sleep 3 & sleep 5"],
        Some(state_dir),
        false,
        timeout,
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < timeout + Duration::from_millis(900),
        "后代继承管道时探针仍须在有界时间内返回，实际耗时 {elapsed:?}"
    );
    assert!(!outcome.freshly_tripped_fault);
    assert!(matches!(
        outcome.guard_state,
        HardwareCodecGuardState::ProbeUnavailable { .. }
    ));
    assert!(!driver_fault_guard_path(state_dir).exists());
}

/// Builds a simulated hardware report JSON with `PreprobedFormatSupport` (for the child process
/// success path tests).
fn sample_hardware_probe_report() -> CodecProbeReport {
    let hw_enc = CodecDescriptor {
        codec: VideoCodecKind::Hevc,
        backend: CodecBackendKind::MfAmf,
        friendly_name: "AMD HEVC Hardware Encoder".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::MfAmf.priority_score(),
    };
    let sw_enc = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Software Encoder".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    };
    let hw_dec = CodecDescriptor {
        codec: VideoCodecKind::Hevc,
        backend: CodecBackendKind::D3d11vaNative,
        friendly_name: "Windows Native D3D11VA HEVC Hardware Decoder".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::D3d11vaNative.priority_score(),
    };
    let sw_dec = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Software Decoder".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    };
    let encoders = vec![hw_enc, sw_enc];
    let decoders = vec![hw_dec, sw_dec];
    let capabilities = build_capabilities_from_descriptors(&encoders, &decoders);
    CodecProbeReport {
        encoders,
        decoders,
        capabilities,
        preprobed_format_support: Some(PreprobedFormatSupport {
            host_hdr10: true,
            host_yuv444: false,
            viewer_hdr10: true,
            viewer_yuv444: true,
        }),
    }
}

/// Full cross-process closed loop verification: simulated `0xC0000094` crash -> automatic circuit
/// break persisted and the factory blocked from a second crash ->
/// same GPU fingerprint skips the probe in 0ms -> driver fingerprint change self-heals
/// automatically -> timeout kill circuit break -> `force_reprobe` recovery.
/// Test RAII temporary directory, cleaned up automatically when the test ends.
struct TempTestDir(PathBuf);

impl TempTestDir {
    fn create(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("nndesk_{prefix}_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn isolated_probe_crash_fuse_factory_gate_and_fingerprint_self_heal_closed_loop() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    let temp = TempTestDir::create("hw_codec_guard");
    let state_dir = temp.path();

    // Prepares a temporary file with a legal JSON report written, for the "healthy probe child
    // process" to output to stdout.
    let ok_report = sample_hardware_probe_report();
    let ok_json_path = state_dir.join("ok_report.json");
    std::fs::write(
        &ok_json_path,
        serde_json::to_string(&ok_report).expect("serialize ok report"),
    )
    .expect("write ok report");

    // 1. Simulates the child process crashing with `0xC0000094` (integer divide by zero) in the
    //    `host_encoder_format_probe` stage
    let crash_outcome = run_simulated_crash_probe(state_dir);
    assert!(crash_outcome.freshly_tripped_fault);
    assert!(!crash_outcome.report.has_hardware_encoder());
    assert!(!crash_outcome.report.has_hardware_decoder());
    assert!(!is_hardware_codec_allowed());
    let fault_block_reason = hardware_codec_block_reason().expect("熔断态应返回明确拒绝原因");
    if nndesk_media::platform_supports_hardware_codecs() {
        assert!(fault_block_reason.contains("crash protection"));
    } else {
        assert!(fault_block_reason.contains("platform does not support"));
    }
    let fault = match &crash_outcome.guard_state {
        HardwareCodecGuardState::TrippedByDriverFault(record) => record.clone(),
        other => panic!("期望自动进入驱动异常熔断态，实际为 {other:?}"),
    };
    assert_eq!(fault.stage, "host_encoder_format_probe");
    #[cfg(windows)]
    assert_eq!(fault.exit_code_hex.as_deref(), Some("0xC0000094"));
    assert!(driver_fault_guard_path(state_dir).is_file());
    let loaded = load_driver_fault_record(state_dir).expect("fault record persisted");
    assert_eq!(loaded.stage, "host_encoder_format_probe");
    assert!(should_reuse_driver_fault_record(
        &loaded,
        &current_gpu_driver_fingerprint()
    ));

    // 2. While the circuit break is in effect, the factory layer must force-block hardware codecs
    //    and safely return OpenH264 (never crashing a second time)
    let sw_cfg = EncoderConfig {
        width: 320,
        height: 240,
        target_fps: 30,
        bitrate_kbps: 1_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };
    let (enc_backend, _enc) = EncoderFactory::create(VideoCodecKind::H264, sw_cfg, true)
        .expect("software fallback encoder");
    let (dec_backend, _dec) =
        DecoderFactory::create(VideoCodecKind::H264, true).expect("software fallback decoder");
    assert_eq!(enc_backend, CodecBackendKind::OpenH264Software);
    assert_eq!(dec_backend, CodecBackendKind::OpenH264Software);

    // 3. Starting again with the same GPU fingerprint (`force_reprobe = false`): the circuit break
    //    is reused through a 0ms short circuit, without running the health probe
    let reused = run_simulated_ok_probe(&ok_json_path, state_dir, false);
    assert!(!reused.freshly_tripped_fault);
    assert!(reused.guard_state.is_driver_fault_tripped());
    assert!(!reused.report.has_hardware_encoder());

    // 4. Simulates the user updating the graphics driver (the historical record fingerprint differs
    //    from the current local fingerprint): the circuit break is lifted automatically and probing
    //    recovers
    let mut stale_fault = loaded;
    stale_fault.gpu_fingerprint = "windows:OldDriver@32.0.11039.6002".to_owned();
    save_driver_fault_record(state_dir, &stale_fault).expect("write stale fingerprint");
    let healed = run_simulated_ok_probe(&ok_json_path, state_dir, false);
    assert!(
        !healed.freshly_tripped_fault,
        "指纹变更后健康探针应成功恢复，实际状态：{:?}",
        healed.guard_state
    );
    assert_eq!(
        healed.guard_state,
        HardwareCodecGuardState::Active {
            hw_encoder: true,
            hw_decoder: true,
        }
    );
    assert!(healed.report.has_hardware_encoder());
    assert!(is_hardware_codec_allowed());
    assert!(
        !driver_fault_guard_path(state_dir).exists(),
        "探测恢复后必须清理历史驱动熔断文件"
    );
    // Verifies the preprobed format support cache takes effect directly, without triggering a
    // second MFT activation in the parent process
    assert!(
        healed
            .report
            .host_capabilities_for_platform(true)
            .supports_hdr10
    );
    assert!(
        !healed
            .report
            .host_capabilities_for_platform(true)
            .supports_yuv444
    );
    assert!(
        healed
            .report
            .viewer_capabilities_for_platform(true)
            .supports_yuv444
    );

    // 5. CLI / user disable switch priority and software codec report consistency
    set_hardware_codec_user_enabled(false);
    let user_block_reason = hardware_codec_block_reason().expect("用户关闭态应返回明确拒绝原因");
    assert!(user_block_reason.contains("Settings → General"));
    let user_disabled = run_simulated_ok_probe(&ok_json_path, state_dir, true);
    assert_eq!(
        user_disabled.guard_state,
        HardwareCodecGuardState::DisabledByUser
    );
    assert!(!user_disabled.report.has_hardware_encoder());
    set_hardware_codec_user_enabled(true);

    set_hardware_codec_disabled_by_cli(true);
    let cli_block_reason = hardware_codec_block_reason().expect("CLI 禁用态应返回明确拒绝原因");
    assert!(cli_block_reason.contains("--disable-hw-codec"));
    let cli_disabled = run_simulated_ok_probe(&ok_json_path, state_dir, true);
    assert_eq!(
        cli_disabled.guard_state,
        HardwareCodecGuardState::DisabledByCli
    );
    assert!(cli_disabled.guard_state.is_externally_forced_disabled());
    set_hardware_codec_disabled_by_cli(false);

    // 6. Simulates a transient driver probe timeout: no permanent circuit break may be persisted,
    //    only an in-process temporary gate set; the next startup retries and recovers automatically
    let hung_outcome = run_simulated_hang_probe(state_dir);
    assert!(!hung_outcome.freshly_tripped_fault);
    assert!(!hung_outcome.guard_state.is_driver_fault_tripped());
    assert!(matches!(
        &hung_outcome.guard_state,
        HardwareCodecGuardState::ProbeUnavailable { .. }
    ));
    assert!(!hung_outcome.report.has_hardware_encoder());
    assert!(!is_hardware_codec_allowed());
    let transient_block_reason =
        hardware_codec_block_reason().expect("临时探测未完成态应返回明确拒绝原因");
    if nndesk_media::platform_supports_hardware_codecs() {
        assert!(transient_block_reason.contains("Detect again"));
    } else {
        assert!(transient_block_reason.contains("platform does not support"));
    }
    assert!(!transient_block_reason.contains("driver has a fault"));
    assert!(
        !driver_fault_guard_path(state_dir).exists(),
        "超时等临时探测失败绝不能写入持久化驱动异常熔断文件"
    );
    // Without a persisted record, the next startup (not a forced reprobe) retries automatically and
    // recovers hardware codecs
    let recovered = run_simulated_ok_probe(&ok_json_path, state_dir, false);
    assert!(!recovered.freshly_tripped_fault);
    assert!(recovered.report.has_hardware_encoder());
    assert!(is_hardware_codec_allowed());

    // 7. Verifies the `software_only_codec_probe_report` structure and complete
    //    `HardwareCodecFaultRecord` deserialization
    let sw = software_only_codec_probe_report();
    assert!(!sw.has_hardware_encoder());
    assert!(!sw.has_hardware_decoder());
    assert_eq!(
        sw.preprobed_format_support,
        Some(PreprobedFormatSupport::default())
    );
    assert!(!should_reuse_driver_fault_record(
        &HardwareCodecFaultRecord::default(),
        "windows:any"
    ));
}

/// Regression: historical old versions persisted timeouts with `exit_code: null` as permanent
/// circuit breaks; a new version starting with the same fingerprint must delete the old file
/// automatically and probe successfully.
#[test]
fn legacy_null_exit_code_self_heals() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    let temp = TempTestDir::create("hw_guard_legacy_null");
    let state_dir = temp.path();
    let ok_report = sample_hardware_probe_report();
    let ok_json_path = state_dir.join("ok_report.json");
    std::fs::write(
        &ok_json_path,
        serde_json::to_string(&ok_report).expect("serialize ok report"),
    )
    .expect("write ok report");
    let legacy = HardwareCodecFaultRecord {
        exit_code: None,
        exit_code_hex: None,
        stage: "hardware_encoder_admission".to_owned(),
        reason: "硬件编解码探测在 6s 内未响应".to_owned(),
        gpu_fingerprint: current_gpu_driver_fingerprint(),
        recorded_at_unix: 1,
    };
    assert!(!should_reuse_driver_fault_record(
        &legacy,
        &current_gpu_driver_fingerprint()
    ));
    save_driver_fault_record(state_dir, &legacy).expect("write legacy guard");
    set_hardware_codec_driver_fault(Some(legacy));

    let outcome = run_simulated_ok_probe(&ok_json_path, state_dir, false);
    assert!(!outcome.freshly_tripped_fault);
    assert!(outcome.report.has_hardware_encoder());
    assert!(!outcome.guard_state.is_driver_fault_tripped());
    assert!(is_hardware_codec_allowed());
    assert!(
        !driver_fault_guard_path(state_dir).exists(),
        "历史 null 退出码熔断文件必须被自动清理"
    );
}

/// Regression: when historical old versions persisted the abnormal exit code `Some(0)` as a circuit
/// break, it must also be cleaned up automatically and probing recovered.
#[test]
fn legacy_zero_exit_code_self_heals() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    let temp = TempTestDir::create("hw_guard_legacy_zero");
    let state_dir = temp.path();
    let ok_report = sample_hardware_probe_report();
    let ok_json_path = state_dir.join("ok_report.json");
    std::fs::write(
        &ok_json_path,
        serde_json::to_string(&ok_report).expect("serialize ok report"),
    )
    .expect("write ok report");
    let legacy = HardwareCodecFaultRecord {
        exit_code: Some(0),
        exit_code_hex: Some("0x00000000".to_owned()),
        stage: "hardware_encoder_admission".to_owned(),
        reason: "旧版本误判退出码 0".to_owned(),
        gpu_fingerprint: current_gpu_driver_fingerprint(),
        recorded_at_unix: 1,
    };
    assert!(!should_reuse_driver_fault_record(
        &legacy,
        &current_gpu_driver_fingerprint()
    ));
    save_driver_fault_record(state_dir, &legacy).expect("write legacy guard");
    set_hardware_codec_driver_fault(Some(legacy));

    let outcome = run_simulated_ok_probe(&ok_json_path, state_dir, false);
    assert!(!outcome.freshly_tripped_fault);
    assert!(outcome.report.has_hardware_encoder());
    assert!(is_hardware_codec_allowed());
    assert!(!driver_fault_guard_path(state_dir).exists());
}

/// Regression: a child process returning non-JSON garbage output is a transient failure, which may
/// only set the in-process temporary gate and never writes a circuit break file.
#[test]
fn invalid_json_does_not_trip_guard() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    let temp = TempTestDir::create("hw_guard_invalid_json");
    let state_dir = temp.path();

    #[cfg(windows)]
    let outcome = probe_local_codecs_isolated_with_executable(
        Some(Path::new("cmd.exe")),
        &["/C", "echo not-valid-json"],
        Some(state_dir),
        false,
        Duration::from_secs(4),
    );
    #[cfg(not(windows))]
    let outcome = probe_local_codecs_isolated_with_executable(
        Some(Path::new("/bin/sh")),
        &["-c", "printf 'not-valid-json'"],
        Some(state_dir),
        false,
        Duration::from_secs(4),
    );

    assert!(!outcome.freshly_tripped_fault);
    assert!(!outcome.guard_state.is_driver_fault_tripped());
    assert!(matches!(
        &outcome.guard_state,
        HardwareCodecGuardState::ProbeUnavailable { .. }
    ));
    assert!(!is_hardware_codec_allowed());
    assert!(!driver_fault_guard_path(state_dir).exists());
}

/// Regression: a failure to start the probe executable (spawn error) is a transient failure, not
/// persisted as a circuit break, and blocks factory retries in-process.
#[test]
fn spawn_failure_is_transient() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    let temp = TempTestDir::create("hw_guard_spawn_failure");
    let state_dir = temp.path();
    let missing = state_dir.join("missing_probe_executable");
    let outcome = probe_local_codecs_isolated_with_executable(
        Some(&missing),
        &[],
        Some(state_dir),
        false,
        Duration::from_secs(1),
    );
    assert!(!outcome.freshly_tripped_fault);
    assert!(!outcome.guard_state.is_driver_fault_tripped());
    assert!(matches!(
        &outcome.guard_state,
        HardwareCodecGuardState::ProbeUnavailable { stage, .. } if stage == "spawn_probe_child"
    ));
    assert!(!is_hardware_codec_allowed());
    assert!(!driver_fault_guard_path(state_dir).exists());
}

/// Regression: when a forced reprobe hits a transient failure such as a timeout, the previously
/// persisted valid native crash circuit break record must be kept as-is;
/// only a later successful replacement probe may clean up the old record.
#[test]
fn failed_reprobe_preserves_previous_native_crash_guard() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    let temp = TempTestDir::create("hw_guard_preserve_on_failed_reprobe");
    let state_dir = temp.path();
    let ok_report = sample_hardware_probe_report();
    let ok_json_path = state_dir.join("ok_report.json");
    std::fs::write(
        &ok_json_path,
        serde_json::to_string(&ok_report).expect("serialize ok report"),
    )
    .expect("write ok report");

    let crash_outcome = run_simulated_crash_probe(state_dir);
    assert!(crash_outcome.guard_state.is_driver_fault_tripped());
    let previous = load_driver_fault_record(state_dir).expect("persisted native crash guard");
    assert!(should_reuse_driver_fault_record(
        &previous,
        &current_gpu_driver_fingerprint()
    ));

    let failed_reprobe = run_simulated_hang_probe(state_dir);
    assert!(!failed_reprobe.freshly_tripped_fault);
    assert_eq!(
        failed_reprobe.guard_state,
        HardwareCodecGuardState::TrippedByDriverFault(previous.clone()),
        "替换探针超时后必须恢复并保留此前有效崩溃熔断态"
    );
    assert!(failed_reprobe.guard_state.is_driver_fault_tripped());
    assert!(is_hardware_codec_driver_fault_tripped());
    assert!(!is_hardware_codec_allowed());
    assert_eq!(
        load_driver_fault_record(state_dir),
        Some(previous),
        "重测失败前绝不能删除或覆盖既有有效熔断文件"
    );
    assert!(driver_fault_guard_path(state_dir).is_file());

    let recovered = run_simulated_ok_probe(&ok_json_path, state_dir, true);
    assert!(recovered.report.has_hardware_encoder());
    assert!(is_hardware_codec_allowed());
    assert!(!driver_fault_guard_path(state_dir).exists());
}

#[cfg(windows)]
fn run_simulated_hang_probe(state_dir: &Path) -> nndesk_media::IsolatedCodecProbeOutcome {
    probe_local_codecs_isolated_with_executable(
        Some(Path::new("cmd.exe")),
        &["/C", "ping", "-n", "6", "127.0.0.1", ">NUL"],
        Some(state_dir),
        true,
        Duration::from_millis(250),
    )
}

#[cfg(not(windows))]
fn run_simulated_hang_probe(state_dir: &Path) -> nndesk_media::IsolatedCodecProbeOutcome {
    probe_local_codecs_isolated_with_executable(
        Some(Path::new("/bin/sh")),
        &["-c", "sleep 5"],
        Some(state_dir),
        true,
        Duration::from_millis(250),
    )
}

#[cfg(windows)]
fn run_simulated_crash_probe(state_dir: &Path) -> nndesk_media::IsolatedCodecProbeOutcome {
    let script = format!(
        "echo {CODEC_PROBE_STAGE_PREFIX}host_encoder_format_probe 1>&2 & exit /B -1073741676"
    );
    probe_local_codecs_isolated_with_executable(
        Some(Path::new("cmd.exe")),
        &["/C", &script],
        Some(state_dir),
        false,
        Duration::from_secs(4),
    )
}

#[cfg(not(windows))]
fn run_simulated_crash_probe(state_dir: &Path) -> nndesk_media::IsolatedCodecProbeOutcome {
    let script = format!(
        "printf '%s\\n' '{CODEC_PROBE_STAGE_PREFIX}host_encoder_format_probe' >&2; kill -FPE $$"
    );
    probe_local_codecs_isolated_with_executable(
        Some(Path::new("/bin/sh")),
        &["-c", &script],
        Some(state_dir),
        false,
        Duration::from_secs(4),
    )
}

#[test]
fn disabling_hardware_overrides_preprobed_capabilities() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    set_hardware_codec_user_enabled(false);
    let hevc_hw = CodecDescriptor {
        codec: VideoCodecKind::Hevc,
        backend: CodecBackendKind::MfNvenc,
        friendly_name: "HEVC hardware".to_owned(),
        is_hardware: true,
        score: 1000,
    };
    let h264_hw = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::MfNvenc,
        friendly_name: "H.264 hardware".to_owned(),
        is_hardware: true,
        score: 1000,
    };
    let h264_sw = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264".to_owned(),
        is_hardware: false,
        score: 200,
    };
    let report = CodecProbeReport {
        encoders: vec![hevc_hw.clone(), h264_hw.clone(), h264_sw.clone()],
        decoders: vec![hevc_hw, h264_hw, h264_sw],
        capabilities: build_capabilities_from_descriptors(&[], &[]),
        preprobed_format_support: Some(PreprobedFormatSupport {
            host_hdr10: true,
            host_yuv444: true,
            viewer_hdr10: true,
            viewer_yuv444: true,
        }),
    };
    let host = report.host_capabilities_for_platform(true);
    assert_eq!(host.supported_codecs, vec![VideoCodecKind::H264]);
    assert!(!host.supports_hdr10 && !host.supports_yuv444);
    assert_eq!(host.max_width, 1920);
    let viewer = report.viewer_capabilities_for_platform(true);
    assert_eq!(viewer.supported_codecs, vec![VideoCodecKind::H264]);
    assert!(!viewer.supports_hdr10 && !viewer.supports_yuv444);
    assert!(viewer.prefers_constrained_baseline);
}

#[test]
fn runtime_session_exhaustion_does_not_trip_driver_fault_guard() {
    let _lock = GLOBAL_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = GuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_user_enabled(true);
    assert!(is_hardware_codec_allowed());
    let ctor: EncoderSelectionOverride = Arc::new(|_| {
        Err(AppError::Media(
            "simulated temporary hardware session exhaustion".to_owned(),
        ))
    });
    let request = EncoderSelectionRequest::new(
        VideoCodecKind::H264,
        EncoderConfig {
            width: 1280,
            height: 720,
            target_fps: 30,
            bitrate_kbps: 2_000,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            intra_refresh: false,
        },
        true,
        vec![VideoCodecKind::H264],
        nndesk_application::ports::media::H264ProfileHint::High,
    );
    let err = select_encoder(&request, Some(&ctor), None)
        .err()
        .expect("temporary exhaustion must fail this selection");
    assert!(
        err.to_string()
            .contains("No usable video encoder in this environment")
    );
    assert!(
        is_hardware_codec_allowed(),
        "临时硬件会话耗尽不得触发驱动熔断护盾"
    );
    let block_reason = hardware_codec_block_reason();
    if nndesk_media::platform_supports_hardware_codecs() {
        assert!(block_reason.is_none());
    } else {
        assert!(
            block_reason.is_some_and(|reason| reason.contains("platform does not support")),
            "不支持平台必须返回平台原因，而不得把临时会话耗尽误报为驱动熔断"
        );
    }
}

#[cfg(windows)]
fn run_simulated_ok_probe(
    json_path: &Path,
    state_dir: &Path,
    force_reprobe: bool,
) -> nndesk_media::IsolatedCodecProbeOutcome {
    let path_str = json_path.to_string_lossy();
    probe_local_codecs_isolated_with_executable(
        Some(Path::new("cmd.exe")),
        &["/C", "type", path_str.as_ref()],
        Some(state_dir),
        force_reprobe,
        Duration::from_secs(4),
    )
}

#[cfg(not(windows))]
fn run_simulated_ok_probe(
    json_path: &Path,
    state_dir: &Path,
    force_reprobe: bool,
) -> nndesk_media::IsolatedCodecProbeOutcome {
    let path_str = json_path.to_string_lossy();
    let script = format!("cat '{path_str}'");
    probe_local_codecs_isolated_with_executable(
        Some(Path::new("/bin/sh")),
        &["-c", &script],
        Some(state_dir),
        force_reprobe,
        Duration::from_secs(4),
    )
}
