//! 无头被控端同进程硬件编码与显存零拷贝恢复、配置禁用保护回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::ShutdownDeadline;
use nndesk_domain::VideoCodecKind;
use nndesk_host::{
    HeadlessHostConfig, HeadlessHostRuntime,
    control_ipc::{
        apply_hardware_codec_reprobe_report_for_platform, build_snapshot, execute_control_request,
    },
};
use nndesk_infrastructure::{
    DataDirLayout, HostHardwareCodecModeDto, HostServiceConfigPatch, HostServiceRequest,
    HostServiceResponse, LocalSealedKeyFileProvider,
};
use nndesk_media::{
    CodecBackendKind, CodecDescriptor, CodecProbeReport, HardwareCodecFaultRecord,
    HardwareCodecGuardState, IsolatedCodecProbeOutcome, build_capabilities_from_descriptors,
    clear_admitted_native_nvenc_codecs, clear_hardware_codec_probe_unavailable,
    current_gpu_driver_fingerprint, set_guard_state_snapshot, set_hardware_codec_disabled_by_cli,
    set_hardware_codec_driver_fault, set_hardware_codec_probe_unavailable,
    set_hardware_codec_user_enabled, software_only_codec_probe_report,
};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn std::error::Error>>;

static HOST_RECOVERY_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// 确保每次用例（含 panic）结束后都恢复全局硬件护盾与原生 NVENC 准入态，避免跨用例污染。
struct HostGuardResetOnDrop;

impl Drop for HostGuardResetOnDrop {
    fn drop(&mut self) {
        set_hardware_codec_driver_fault(None);
        set_hardware_codec_disabled_by_cli(false);
        set_hardware_codec_user_enabled(true);
        clear_hardware_codec_probe_unavailable();
        set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);
        clear_admitted_native_nvenc_codecs();
    }
}

/// 构造只含可用硬件 H.264 编码器的确定性探针报告，避免测试依赖真实 GPU 硬件。
fn hardware_probe_report() -> CodecProbeReport {
    let encoders = vec![
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::MfQsv,
            friendly_name: "Test QSV H.264".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfQsv.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::OpenH264Software,
            friendly_name: "OpenH264 Software Encoder".to_owned(),
            is_hardware: false,
            score: CodecBackendKind::OpenH264Software.priority_score(),
        },
    ];
    let decoders = vec![CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::D3d11vaNative,
        friendly_name: "Test D3D11VA H.264".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::D3d11vaNative.priority_score(),
    }];
    let capabilities = build_capabilities_from_descriptors(&encoders, &decoders);
    CodecProbeReport {
        encoders,
        decoders,
        capabilities,
        preprobed_format_support: None,
    }
}

/// 合成硬件报告显式模拟支持平台，保留 Linux 上原有的恢复、配置优先级与显存联动回归覆盖。
/// 真实 Linux 的公开入口仍由平台短路测试验证，不得用此替身证明本机具备 GPU 加速。
fn apply_hardware_codec_reprobe_report(host: &HeadlessHostRuntime, report: &CodecProbeReport) {
    apply_hardware_codec_reprobe_report_for_platform(host, report, true);
}

/// 写入一条真实原生崩溃形态的进程内熔断态，强制被测宿主启动时走软件回退且不触发真实硬件探测。
fn trip_in_memory_driver_fault() {
    set_hardware_codec_driver_fault(Some(HardwareCodecFaultRecord {
        exit_code: Some(0xC000_0094u32 as i32),
        exit_code_hex: Some("0xC0000094".to_owned()),
        stage: "test_driver_crash".to_owned(),
        reason: "模拟驱动崩溃".to_owned(),
        gpu_fingerprint: current_gpu_driver_fingerprint(),
        recorded_at_unix: 1,
    }));
}

/// 构造隔离无头宿主配置，避免触碰真实桌面的显示/音频/剪贴板资源。
fn isolated_config(
    layout: DataDirLayout,
    prefer_hardware_encoder: bool,
    prefer_vram_zero_copy: bool,
) -> HeadlessHostConfig {
    let mut cfg = HeadlessHostConfig::production(layout.clone(), true);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());
    cfg.prefer_hardware_encoder = prefer_hardware_encoder;
    cfg.prefer_vram_zero_copy = prefer_vram_zero_copy;
    cfg.enable_audio_capture = false;
    cfg
}

async fn shutdown_host(host: &HeadlessHostRuntime) -> TestResult {
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(4)))
        .await?;
    Ok(())
}

/// 回归 P0：启动期落入软件兜底后，同进程重测成功必须同时恢复硬件编码与配置启用的显存零拷贝，无需重启服务。
#[tokio::test]
async fn software_startup_recovers_vram_for_new_sessions() -> TestResult {
    let _lock = HOST_RECOVERY_TEST_LOCK.lock().await;
    let _reset = HostGuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    clear_admitted_native_nvenc_codecs();
    let temp = TempDir::new()?;
    let layout = DataDirLayout::from_root(temp.path().to_path_buf())?;
    trip_in_memory_driver_fault();

    let cfg = isolated_config(layout, true, true);
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;
    assert!(host.configured_prefer_hardware_encoder());
    assert!(host.configured_prefer_vram_zero_copy());
    assert!(
        !host.effective_session_prefer_hardware_encoder(),
        "启动期驱动熔断必须回落软件编码"
    );
    assert!(
        !host.effective_session_prefer_vram_zero_copy(),
        "软件回退期间显存零拷贝必须随硬件编码同步关闭"
    );

    // 解除进程内护盾并模拟一次权威重测成功。
    set_hardware_codec_driver_fault(None);
    assert!(
        !host.effective_session_prefer_hardware_encoder(),
        "护盾解除但尚未重测前不得擅自恢复硬件编码"
    );
    let report = hardware_probe_report();
    apply_hardware_codec_reprobe_report(&host, &report);
    assert!(
        host.effective_session_prefer_hardware_encoder(),
        "同进程重测成功后下一条会话必须恢复硬件编码"
    );
    assert!(
        host.effective_session_prefer_vram_zero_copy(),
        "同进程重测成功后必须恢复配置启用的显存零拷贝，不得被启动期回退永久屏蔽"
    );

    shutdown_host(&host).await?;
    set_hardware_codec_driver_fault(None);
    clear_admitted_native_nvenc_codecs();
    Ok(())
}

/// 回归：启动配置明确关闭显存零拷贝时，即使重测恢复硬件编码也不得擅自启用显存零拷贝。
#[tokio::test]
async fn explicit_vram_disable_survives_reprobe() -> TestResult {
    let _lock = HOST_RECOVERY_TEST_LOCK.lock().await;
    let _reset = HostGuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    clear_admitted_native_nvenc_codecs();
    let temp = TempDir::new()?;
    let layout = DataDirLayout::from_root(temp.path().to_path_buf())?;
    trip_in_memory_driver_fault();

    let cfg = isolated_config(layout, true, false);
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;
    assert!(host.configured_prefer_hardware_encoder());
    assert!(!host.configured_prefer_vram_zero_copy());
    assert!(!host.effective_session_prefer_hardware_encoder());
    assert!(!host.effective_session_prefer_vram_zero_copy());

    set_hardware_codec_driver_fault(None);
    let report = hardware_probe_report();
    apply_hardware_codec_reprobe_report(&host, &report);
    assert!(host.effective_session_prefer_hardware_encoder());
    assert!(
        !host.effective_session_prefer_vram_zero_copy(),
        "显式关闭显存零拷贝的配置必须跨重测保持有效"
    );

    shutdown_host(&host).await?;
    set_hardware_codec_driver_fault(None);
    clear_admitted_native_nvenc_codecs();
    Ok(())
}

/// 回归：临时 ProbeUnavailable 降级后，权威恢复报告必须同步恢复下一条会话的硬件编码与显存零拷贝能力。
#[tokio::test]
async fn probe_unavailable_recovery_restores_effective_session_hardware_and_vram() -> TestResult {
    let _lock = HOST_RECOVERY_TEST_LOCK.lock().await;
    let _reset = HostGuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    clear_admitted_native_nvenc_codecs();
    set_hardware_codec_probe_unavailable(
        "hardware_encoder_admission".to_owned(),
        "模拟临时探测超时".to_owned(),
    );

    let temp = TempDir::new()?;
    let layout = DataDirLayout::from_root(temp.path().to_path_buf())?;
    let cfg = isolated_config(layout, true, true);
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;
    assert!(
        !host.effective_session_prefer_hardware_encoder(),
        "ProbeUnavailable 期间必须强制关闭下一条会话硬件编码"
    );
    assert!(
        !host.effective_session_prefer_vram_zero_copy(),
        "ProbeUnavailable 期间必须同步关闭显存零拷贝"
    );

    // 模拟临时故障消除后的权威恢复报告（不依赖本机真实 GPU 硬件）。
    clear_hardware_codec_probe_unavailable();
    let report = hardware_probe_report();
    apply_hardware_codec_reprobe_report(&host, &report);
    assert!(
        host.effective_session_prefer_hardware_encoder(),
        "恢复报告发布后必须恢复下一条会话硬件编码"
    );
    assert!(
        host.effective_session_prefer_vram_zero_copy(),
        "恢复报告发布后必须恢复配置启用的显存零拷贝"
    );

    shutdown_host(&host).await?;
    Ok(())
}

/// 回归：启动配置显式关闭硬件编码时，控制面重测请求与权威报告应用均不得重新开启硬件编码或显存零拷贝。
#[tokio::test]
async fn configured_hardware_disable_survives_reprobe() -> TestResult {
    let _lock = HOST_RECOVERY_TEST_LOCK.lock().await;
    let _reset = HostGuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    clear_admitted_native_nvenc_codecs();
    let temp = TempDir::new()?;
    let layout = DataDirLayout::from_root(temp.path().to_path_buf())?;

    let cfg = isolated_config(layout, false, true);
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;
    assert!(!host.configured_prefer_hardware_encoder());
    assert!(host.configured_prefer_vram_zero_copy());
    assert!(!host.effective_session_prefer_hardware_encoder());
    assert!(!host.effective_session_prefer_vram_zero_copy());

    // 即便传入含硬件的权威报告，也必须被配置禁用门控拦截。
    let report = hardware_probe_report();
    apply_hardware_codec_reprobe_report(&host, &report);
    assert!(
        !host.effective_session_prefer_hardware_encoder(),
        "显式禁用硬件编码的主机不得因重测报告重新启用硬编"
    );
    assert!(!host.effective_session_prefer_vram_zero_copy());

    // 控制面显式重测请求同样不得绕过配置禁用。
    let (response, _) = nndesk_host::control_ipc::execute_control_request(
        &host,
        HostServiceRequest::ReprobeHardwareCodecs,
    )
    .await;
    assert_eq!(response, HostServiceResponse::Ok);
    assert!(!host.effective_session_prefer_hardware_encoder());
    assert!(!host.effective_session_prefer_vram_zero_copy());

    shutdown_host(&host).await?;
    Ok(())
}

/// 验证主机发布可选平台标记，且重新开启不会再次执行探针。
#[tokio::test]
async fn platform_unsupported_dto_and_reenable_short_circuit_are_published() -> TestResult {
    let _lock = HOST_RECOVERY_TEST_LOCK.lock().await;
    let _reset = HostGuardResetOnDrop;
    set_hardware_codec_driver_fault(None);
    set_hardware_codec_disabled_by_cli(false);
    set_hardware_codec_user_enabled(true);
    clear_hardware_codec_probe_unavailable();
    trip_in_memory_driver_fault();

    let temp = TempDir::new()?;
    let layout = DataDirLayout::from_root(temp.path().to_path_buf())?;
    let mut cfg = isolated_config(layout, true, false);
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_probe = Arc::clone(&probe_calls);
    cfg.codec_probe_override = Some(Arc::new(move |_| {
        calls_for_probe.fetch_add(1, Ordering::SeqCst);
        IsolatedCodecProbeOutcome {
            report: software_only_codec_probe_report(),
            guard_state: HardwareCodecGuardState::PlatformUnsupported,
            freshly_tripped_fault: false,
        }
    }));
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg).await?;

    let (response, _) =
        execute_control_request(&host, HostServiceRequest::ReprobeHardwareCodecs).await;
    assert_eq!(response, HostServiceResponse::Ok);
    let published = build_snapshot(&host)
        .hardware_codec
        .expect("platform result must publish a codec DTO");
    assert_eq!(
        published.mode,
        HostHardwareCodecModeDto::SoftwareOnlyNoHardware
    );
    assert_eq!(published.platform_unsupported, Some(true));
    assert!(!published.hw_encoder);
    let calls_after_probe = probe_calls.load(Ordering::SeqCst);

    let (response, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(response, HostServiceResponse::Ok);
    let disabled = build_snapshot(&host)
        .hardware_codec
        .expect("disabled codec DTO");
    assert_eq!(disabled.mode, HostHardwareCodecModeDto::DisabledByUser);

    let (response, _) = execute_control_request(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(response, HostServiceResponse::Ok);
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        calls_after_probe,
        "re-enabling an unsupported platform must not start another probe"
    );
    let enabled = build_snapshot(&host)
        .hardware_codec
        .expect("re-enabled codec DTO");
    assert_eq!(
        enabled.mode,
        HostHardwareCodecModeDto::SoftwareOnlyNoHardware
    );
    assert_eq!(enabled.platform_unsupported, Some(true));

    shutdown_host(&host).await?;
    Ok(())
}
