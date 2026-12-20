//! 硬件编解码熔断护盾、跨进程隔离探针（模拟 `0xC0000094` 驱动崩溃/超时/指纹自愈）与 DXGI 虚拟适配器过滤回归测试。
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

/// 伪子进程测试显式模拟「平台支持硬件」，让 POSIX 崩溃、超时和管道排空用例在 Linux 上仍真实执行。
/// 真实 Linux 的平台短路由 `platform_hw_codec_support.rs` 单独验证，不能在这里被测试替身绕过。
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

/// 按真实平台求可见状态；底层诊断的纯优先级由同一 resolver 验证，不把 Linux 误判为驱动故障。
fn visible_guard_state(state: HardwareCodecGuardState) -> HardwareCodecGuardState {
    nndesk_media::resolve_effective_guard_state(
        false,
        false,
        true,
        nndesk_media::platform_supports_hardware_codecs(),
        state,
    )
}

/// 确保全局静态护盾状态在每次测试退出（含 panic）后可靠复位，避免跨用例污染。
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

/// 验证 DXGI 硬件适配器打分函数严格剔除软件光栅化、Basic Render 与虚拟显示适配器，并正确择优真实 GPU。
#[test]
fn dxgi_adapter_scoring_rejects_software_basic_render_and_virtual_displays() {
    // 软件渲染器与 Microsoft Basic Render 必须剔除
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
    // 虚拟显示器适配器与零 VendorId 占位适配器必须剔除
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

/// 验证退出码十六进制格式化、阶段提取、探针参数识别与布尔环境变量解析的精确性。
#[test]
fn exit_code_hex_stage_parsing_and_flags_are_exact() {
    let div_zero = 0xC000_0094u32 as i32;
    assert_eq!(format_exit_code_hex(div_zero), "0xC0000094");
    assert!(describe_probe_exit_code(div_zero).contains("整数除零"));

    let access_violation = 0xC000_0005u32 as i32;
    assert_eq!(format_exit_code_hex(access_violation), "0xC0000005");
    assert!(describe_probe_exit_code(access_violation).contains("非法内存访问"));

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

/// M7 回归：通用负退出码、缺 DLL、DLL 初始化失败、Ctrl-C 与普通退出码不得误判为原生崩溃；
/// 仅明确 Windows 硬件/运行时异常码（Unix 仅负值信号）视为真实崩溃。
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

/// S2 回归：用户/CLI 策略覆盖切换不得抹除底层探测不可用或内存驱动熔断诊断。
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

/// M7/S2 回归：缺失可执行文件路径走与临时失败一致的路径，且强制重测时保留磁盘或内存有效崩溃熔断。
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
    // 仅内存生效、磁盘尚未落盘的真实崩溃保护在强制重测缺可执行文件时也必须保留。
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

    // 磁盘已有有效崩溃记录时同样原样保留。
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

/// S4 回归：子进程派生继承 stdout/stderr 管道的长寿命后代时，超时仍须在有界宽限内返回。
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

/// 构造带 `PreprobedFormatSupport` 的模拟硬件报告 JSON（供子进程成功路径测试使用）。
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

/// 跨进程完整闭环验证：模拟 `0xC0000094` 崩溃 -> 自动熔断落盘并拦截工厂二次崩溃 ->
/// 同 GPU 指纹 0ms 跳过探针 -> 驱动指纹变更自动自愈 -> 超时强杀熔断 -> `force_reprobe` 恢复。
/// 测试用 RAII 临时目录，测试结束自动清理。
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

    // 准备一个写入了合法 JSON 报告的临时文件供“健康探针子进程”输出到 stdout。
    let ok_report = sample_hardware_probe_report();
    let ok_json_path = state_dir.join("ok_report.json");
    std::fs::write(
        &ok_json_path,
        serde_json::to_string(&ok_report).expect("serialize ok report"),
    )
    .expect("write ok report");

    // 1. 模拟子进程在 `host_encoder_format_probe` 阶段以 `0xC0000094`（整数除零）崩溃
    let crash_outcome = run_simulated_crash_probe(state_dir);
    assert!(crash_outcome.freshly_tripped_fault);
    assert!(!crash_outcome.report.has_hardware_encoder());
    assert!(!crash_outcome.report.has_hardware_decoder());
    assert!(!is_hardware_codec_allowed());
    let fault_block_reason = hardware_codec_block_reason().expect("熔断态应返回明确拒绝原因");
    if nndesk_media::platform_supports_hardware_codecs() {
        assert!(fault_block_reason.contains("防崩溃保护"));
    } else {
        assert!(fault_block_reason.contains("平台暂不支持"));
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

    // 2. 熔断生效期间，工厂层必须强制屏蔽硬件编解码并安全返回 OpenH264（绝不二次崩溃）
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

    // 3. 同 GPU 指纹再次启动（`force_reprobe = false`）：0ms 短路复用熔断，不运行健康探针
    let reused = run_simulated_ok_probe(&ok_json_path, state_dir, false);
    assert!(!reused.freshly_tripped_fault);
    assert!(reused.guard_state.is_driver_fault_tripped());
    assert!(!reused.report.has_hardware_encoder());

    // 4. 模拟用户更新了显卡驱动（历史记录指纹与当前本机指纹不一致）：自动解除熔断并探测恢复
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
    // 验证预探测格式支持缓存直接生效，不触发父进程二次 MFT 激活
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

    // 5. CLI / 用户禁用开关优先级与软编解报告一致性
    set_hardware_codec_user_enabled(false);
    let user_block_reason = hardware_codec_block_reason().expect("用户关闭态应返回明确拒绝原因");
    assert!(user_block_reason.contains("设置 → 常规"));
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

    // 6. 模拟驱动探测临时超时：不得落盘永久熔断，仅置位进程内临时门控；下次启动自动重试恢复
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
        assert!(transient_block_reason.contains("重新检测"));
    } else {
        assert!(transient_block_reason.contains("平台暂不支持"));
    }
    assert!(!transient_block_reason.contains("驱动异常"));
    assert!(
        !driver_fault_guard_path(state_dir).exists(),
        "超时等临时探测失败绝不能写入持久化驱动异常熔断文件"
    );
    // 无持久化记录时，下次启动（非强制重测）自动重试并恢复硬件编解码
    let recovered = run_simulated_ok_probe(&ok_json_path, state_dir, false);
    assert!(!recovered.freshly_tripped_fault);
    assert!(recovered.report.has_hardware_encoder());
    assert!(is_hardware_codec_allowed());

    // 7. 验证 `software_only_codec_probe_report` 结构与 `HardwareCodecFaultRecord` 反序列化完备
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

/// 回归：历史旧版本将超时以 `exit_code: null` 落盘为永久熔断；同指纹新版本启动必须自动删除旧文件并正常探测成功。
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

/// 回归：历史旧版本将异常退出码 `Some(0)` 落盘为熔断时，也必须自动清理并恢复探测。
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

/// 回归：子进程返回非 JSON 垃圾输出属于临时失败，只能置位进程内临时门控，绝不写熔断文件。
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

/// 回归：探针可执行文件启动失败（spawn error）属于临时失败，不落盘熔断且进程内阻止工厂重试。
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

/// 回归：强制重测遇到超时等临时失败时，必须原样保留此前已落盘的有效原生崩溃熔断记录；
/// 只有后续替换探针成功才允许清理旧记录。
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
    assert!(err.to_string().contains("当前环境无可用视频编码器"));
    assert!(
        is_hardware_codec_allowed(),
        "临时硬件会话耗尽不得触发驱动熔断护盾"
    );
    let block_reason = hardware_codec_block_reason();
    if nndesk_media::platform_supports_hardware_codecs() {
        assert!(block_reason.is_none());
    } else {
        assert!(
            block_reason.is_some_and(|reason| reason.contains("平台暂不支持")),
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
