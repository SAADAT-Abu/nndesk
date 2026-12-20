//! 硬编偏好代次与迟到探测结果的并发回归。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_domain::VideoCodecKind;
use nndesk_host::HeadlessHostRuntime;
use nndesk_infrastructure::{
    DataDirLayout, HostHardwareCodecModeDto, HostServiceConfigPatch, HostServiceRequest,
    HostServiceResponse,
};
use nndesk_media::{
    CodecBackendKind, CodecDescriptor, CodecProbeReport, HardwareCodecGuardState,
    IsolatedCodecProbeOutcome, build_capabilities_from_descriptors,
};
use tempfile::tempdir;

use super::{CONTROL_IPC_TEST_LOCK, execute_wire, shutdown, test_config};

/// 构造确定性硬件 Active 报告，避免并发回归依赖本机真实 GPU。
fn hardware_probe_report() -> CodecProbeReport {
    let encoders = vec![
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::NvencNative,
            friendly_name: "Test NVENC H.264".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::NvencNative.priority_score(),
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

/// 每个并发用例结束时恢复进程级护盾，失败 panic 也不会污染后续测试。
pub(super) struct CodecGuardReset;

impl CodecGuardReset {
    pub(super) fn new() -> Self {
        Self::reset();
        Self
    }

    fn reset() {
        nndesk_media::set_hardware_codec_driver_fault(None);
        nndesk_media::set_hardware_codec_disabled_by_cli(false);
        nndesk_media::set_hardware_codec_user_enabled(true);
        nndesk_media::clear_hardware_codec_probe_unavailable();
        nndesk_media::set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);
        nndesk_media::clear_admitted_native_nvenc_codecs();
    }
}

impl Drop for CodecGuardReset {
    fn drop(&mut self) {
        Self::reset();
    }
}

#[tokio::test]
async fn stale_active_probe_cannot_override_disable_and_ordinary_update_stays_unblocked() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let _guard_reset = CodecGuardReset::new();
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut config = test_config(&layout);
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let probe_barrier = Arc::clone(&barrier);
    config.codec_probe_override = Some(Arc::new(move |_| {
        // 第一次 wait 表示 Active 探测已进入，第二次 wait 由测试在并发关闭后释放。
        probe_barrier.wait();
        probe_barrier.wait();
        let report = hardware_probe_report();
        let guard_state = HardwareCodecGuardState::Active {
            hw_encoder: report.has_hardware_encoder(),
            hw_decoder: report.has_hardware_decoder(),
        };
        IsolatedCodecProbeOutcome {
            report,
            guard_state,
            freshly_tripped_fault: false,
        }
    }));
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config)
        .await
        .expect("start host");

    // 先形成明确的关闭态，随后开启才会启动受 Barrier 控制的后台 Active 探测。
    let (initial_disable, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(initial_disable, HostServiceResponse::Ok);
    let (enabling, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(enabling, HostServiceResponse::Ok);
    let started = Arc::clone(&barrier);
    tokio::task::spawn_blocking(move || started.wait())
        .await
        .expect("wait until probe starts");

    // 正常开启是软件过渡态，不是失败的 ProbeUnavailable，也不得弹出故障阶段。
    let (transition, _) = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(transition) = transition else {
        panic!("expected snapshot");
    };
    let transition_hw = transition.hardware_codec.expect("transition codec DTO");
    assert!(transition_hw.user_enabled);
    assert_eq!(
        transition_hw.mode,
        HostHardwareCodecModeDto::SoftwareOnlyNoHardware
    );
    assert_eq!(transition_hw.fault_stage, None);
    assert_eq!(transition_hw.fault_reason, None);

    let ordinary = tokio::time::timeout(
        Duration::from_secs(1),
        execute_wire(
            &host,
            HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
                device_name: Some("Unblocked-Name".to_owned()),
                keep_virtual_displays_on_disconnect: Some(true),
                ..HostServiceConfigPatch::default()
            }),
        ),
    )
    .await
    .expect("普通 UpdateConfig 被硬编探测阻塞");
    assert_eq!(ordinary.0, HostServiceResponse::Ok);

    // 探测仍在 Barrier 内时并发关闭；关闭必须立即完成软件态收敛。
    let (disabled, _) = tokio::time::timeout(
        Duration::from_secs(1),
        execute_wire(
            &host,
            HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
                hardware_codec_enabled: Some(false),
                ..HostServiceConfigPatch::default()
            }),
        ),
    )
    .await
    .expect("并发关闭被旧探测阻塞");
    assert_eq!(disabled, HostServiceResponse::Ok);
    let expected_software_caps =
        nndesk_media::software_only_codec_probe_report().host_capabilities();
    assert_eq!(
        host.orchestrator().host_capabilities(),
        expected_software_caps
    );
    assert!(!host.prefer_hardware_encoder());
    assert!(!nndesk_media::is_native_nvenc_admitted_for(
        VideoCodecKind::H264
    ));

    // 释放迟到的 Active 报告并等待后台发布彻底结束，所有状态都不得被旧代次污染。
    let release = Arc::clone(&barrier);
    tokio::task::spawn_blocking(move || release.wait())
        .await
        .expect("release probe");
    host.wait_for_codec_mutation_idle().await;
    assert!(!host.prefer_hardware_encoder());
    assert_eq!(
        host.orchestrator().host_capabilities(),
        expected_software_caps
    );
    assert!(!nndesk_media::is_native_nvenc_admitted_for(
        VideoCodecKind::H264
    ));
    let (final_response, _) = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(final_snapshot) = final_response else {
        panic!("expected snapshot");
    };
    assert_eq!(final_snapshot.host_name, "Unblocked-Name");
    let final_hw = final_snapshot.hardware_codec.expect("final codec DTO");
    assert!(!final_hw.user_enabled);
    assert_eq!(final_hw.mode, HostHardwareCodecModeDto::DisabledByUser);
    assert!(!final_hw.hw_encoder);
    assert_eq!(final_hw.fault_stage, None);
    assert_eq!(final_hw.fault_reason, None);
    shutdown(&host).await;
}

/// 回归：开启硬编非阻塞返回 transitional `SoftwareOnlyNoHardware` 后，
/// `AwaitHardwareCodecProbe` 必须等待在途后台探测落定并使紧随其后的 `GetSnapshot` 返回权威 `Active`。
#[tokio::test]
async fn await_hardware_codec_probe_waits_for_inflight_probe_and_exposes_settled_snapshot() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let _guard_reset = CodecGuardReset::new();
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut config = test_config(&layout);
    let entered = Arc::new(std::sync::Barrier::new(2));
    let release = Arc::new(std::sync::Barrier::new(2));
    let probe_entered = Arc::clone(&entered);
    let probe_release = Arc::clone(&release);
    config.codec_probe_override = Some(Arc::new(move |_| {
        probe_entered.wait();
        probe_release.wait();
        let report = hardware_probe_report();
        let guard_state = HardwareCodecGuardState::Active {
            hw_encoder: report.has_hardware_encoder(),
            hw_decoder: report.has_hardware_decoder(),
        };
        IsolatedCodecProbeOutcome {
            report,
            guard_state,
            freshly_tripped_fault: false,
        }
    }));
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config)
        .await
        .expect("start host");

    let (initial_disable, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(initial_disable, HostServiceResponse::Ok);

    let (enabling, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(enabling, HostServiceResponse::Ok);

    let wait_entered = Arc::clone(&entered);
    tokio::task::spawn_blocking(move || wait_entered.wait())
        .await
        .expect("wait probe entered");

    let host_for_await = Arc::clone(&host);
    let await_task = tokio::spawn(async move {
        execute_wire(&host_for_await, HostServiceRequest::AwaitHardwareCodecProbe).await
    });
    tokio::task::yield_now().await;
    assert!(
        !await_task.is_finished(),
        "在途硬件探测尚未完成前 AwaitHardwareCodecProbe 不得提前返回"
    );

    let release_probe = Arc::clone(&release);
    tokio::task::spawn_blocking(move || release_probe.wait())
        .await
        .expect("release probe");

    let (await_resp, _) = tokio::time::timeout(Duration::from_secs(3), await_task)
        .await
        .expect("AwaitHardwareCodecProbe completes")
        .expect("await_task join");
    assert_eq!(await_resp, HostServiceResponse::Ok);

    let (final_resp, _) = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(final_snap) = final_resp else {
        panic!("expected snapshot");
    };
    let final_hw = final_snap.hardware_codec.expect("final codec DTO");
    assert_eq!(final_hw.mode, HostHardwareCodecModeDto::Active);
    assert!(final_hw.hw_encoder);
    shutdown(&host).await;
}

/// 回归：零拷贝 VRAM 通路门卫依赖 `is_hardware_codec_allowed()`，用户或策略禁用硬编后必须立即拒入。
#[tokio::test]
async fn hardware_codec_allowed_guard_blocks_when_user_disabled() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let _guard_reset = CodecGuardReset::new();
    nndesk_media::set_hardware_codec_user_enabled(true);
    assert!(nndesk_media::is_hardware_codec_allowed());
    nndesk_media::set_hardware_codec_user_enabled(false);
    assert!(!nndesk_media::is_hardware_codec_allowed());
}
