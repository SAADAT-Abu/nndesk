//! 主控端被动断线收尾、会话注册表去僵尸与 UI 桥接校验回归测试：
//! 1. 被控端主动断开后主控端自动退出 `Streaming` 并停止 `ViewerMediaRunner` 解码线程；
//! 2. `DesktopRuntime` 清理已关闭主控会话、`find_viewer_session_by_endpoint` 仅命中最新活跃会话；
//! 3. `DesktopUiBridge::save_settings` 原子拒止非法中继 URL 且 `send_power_action` 异步派发不阻塞。
//!
//! @author kongweiguang

mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AuthMethod, FileTransferService, RemotePowerAction, ShutdownDeadline, ViewerConnectRequest,
    ports::{
        storage::{DeviceRepository, SettingsStore},
        transport::{RelayPolicy, TransportEndpoint},
    },
};
use nndesk_desktop::{
    runtime::DesktopRuntime,
    shared_peer::current_device_os,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{AccessMode, AccessPolicy, Device, DeviceOs, SessionPhase, StreamProfile};
use nndesk_infrastructure::DataDirLayout;
use nndesk_transport::build_share_ticket;
use nndesk_ui::SessionLaunchRequest;
use tempfile::TempDir;

use crate::common::{h264_software_caps, setup_real_host};

#[tokio::test]
async fn viewer_leaves_streaming_and_stops_decoder_when_host_disconnects() {
    let temp = TempDir::new().expect("temp dir");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "reg-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&harness.viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: harness.pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "viewer-drop-test".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create viewer");
    let snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect viewer");
    assert_eq!(snap.phase, SessionPhase::Streaming);
    assert!(viewer.is_decoder_running().await);

    // 被控端主动断开会话。
    let active = harness.host_orch.active_sessions();
    assert_eq!(active.len(), 1);
    harness
        .host_orch
        .disconnect_session(
            active[0].session_id,
            "host kicked viewer",
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("host disconnect session");

    // 主控端必须自动离开 Streaming、切入 Failed（附可读 last_error）并立即停止解码线程。
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snap = viewer.snapshot();
        let dec_running = viewer.is_decoder_running().await;
        if snap.phase == SessionPhase::Failed
            && snap.last_error.is_some()
            && !dec_running
            && viewer.active_transport().is_none()
        {
            break;
        }
        assert!(
            Instant::now() < wait_deadline,
            "被控端断开后主控端未自动切入 Failed 或未停止解码线程：phase={:?}, err={:?}, dec_running={dec_running}",
            snap.phase,
            snap.last_error
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let releases = harness.shutdown().await;
    assert!(
        releases >= 1,
        "被控端断开 FullControl 会话后必须兜底释放修饰键"
    );
}

#[tokio::test]
async fn host_capture_access_denied_propagates_failed_phase_and_uac_warning() {
    let temp = TempDir::new().expect("temp dir");
    let host_ep = Arc::new(
        nndesk_transport::IrohTransportEndpoint::bind(nndesk_transport::EndpointConfig::loopback())
            .await
            .expect("bind host endpoint"),
    );
    let viewer_ep = Arc::new(
        nndesk_transport::IrohTransportEndpoint::bind(nndesk_transport::EndpointConfig::loopback())
            .await
            .expect("bind viewer endpoint"),
    );
    let host_addr = host_ep.local_peer_address().expect("host addr");

    let host_config = nndesk_application::HostSessionConfig {
        host_name: "uac-host".to_owned(),
        host_os: current_device_os(),
        capabilities: h264_software_caps(),
        displays: vec![nndesk_application::DisplayDescriptor {
            id: 0,
            name: "Display 1".to_owned(),
            model_name: None,
            width: 1280,
            height: 720,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }],
        default_profile: StreamProfile::balanced(),
    };
    let host_orch = Arc::new(
        nndesk_application::HostSessionOrchestrator::new(
            AccessPolicy::default(),
            host_config,
            Arc::new(nndesk_application::DefaultHostAuthVerifier),
            None,
        )
        .expect("host orch"),
    );
    let pin = host_orch
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 300, false)
        .expect("pin")
        .code()
        .to_owned();

    let dl_dir = temp.path().join("downloads");
    let mut deps = nndesk_desktop::host_service::HostRuntimeDeps::production(
        Arc::clone(&host_ep),
        Arc::clone(&host_orch),
        Arc::new(FileTransferService::new()),
        None,
        vec![],
        dl_dir,
    );
    deps.system_control = Arc::new(nndesk_infrastructure::SystemControlAdapter::with_backend(
        Arc::new(common::RecordingSystemControl::default()),
    ));
    deps.prefer_hardware_encoder = false;
    deps.prefer_vram_zero_copy = false;
    deps.enable_audio_capture = false;
    deps.use_paired_capture_and_input = false;
    deps.capturer_builder = Arc::new(|_, _| {
        Err(nndesk_application::AppError::Media(
            "DuplicateOutput 失败：拒绝访问。 (0x80070005)".to_owned(),
        ))
    });
    deps.injector_builder =
        Arc::new(|_| Err(nndesk_application::AppError::Media("unused".to_owned())));
    let host_service = nndesk_desktop::host_service::HostRuntimeService::start(
        &tokio::runtime::Handle::current(),
        deps,
    );

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "uac-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin.as_bytes().to_vec(),
            capabilities: h264_software_caps(),
            client_name: "viewer-uac-test".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create viewer");

    let _ = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await;

    // 必须收到被控端可读中文关闭原因、切入 Failed，且终态断线后不得残留 `uac_warning = true`
    // 以免顶缘 UAC 横幅与终态失败弹窗重叠（操作引导统一收口在 Failed 卡片内）。
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snap = viewer.snapshot();
        if snap.phase == SessionPhase::Failed
            && snap
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("0x80070005") && e.contains("UAC"))
            && !viewer.uac_warning()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "期望捕获 0x80070005 后主控端切入 Failed 且不残留 UAC 横幅告警，实际 phase={:?}, err={:?}, uac={}",
            snap.phase,
            snap.last_error,
            viewer.uac_warning()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("cleanup", sd).await;
    host_service.shutdown(sd).await.expect("host shutdown");
    viewer_ep
        .shutdown(sd.as_instant())
        .await
        .expect("viewer ep");
    host_ep.shutdown(sd.as_instant()).await.expect("host ep");
}

#[test]
fn desktop_runtime_session_registry_and_ui_bridge_settings_validation() {
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build multi-thread runtime");
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path()).expect("layout");

    let desktop_rt = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout,
            true,
        ))
        .expect("start desktop runtime");
    let ui_bridge = desktop_rt.ui_bridge();

    // 1. save_settings 必须原子拒止非法自定义中继 URL，且绝不污染磁盘与内存缓存。
    let initial_settings = ui_bridge.settings();
    let mut bad_draft = initial_settings.clone();
    bad_draft.relay_policy = RelayPolicy::Custom(vec!["not-a-valid-url".to_owned()]);
    let save_err = ui_bridge.save_settings(bad_draft, initial_settings.revision);
    assert!(
        save_err.is_err(),
        "非法自定义中继 URL 必须返回错误，不得静默保存"
    );
    let disk_settings = tokio_rt
        .block_on(desktop_rt.settings_store.load())
        .expect("reload settings");
    assert_eq!(disk_settings.revision, initial_settings.revision);
    assert_eq!(disk_settings.relay_policy, initial_settings.relay_policy);
    assert_eq!(
        ui_bridge.settings().relay_policy,
        initial_settings.relay_policy
    );

    // 2. 启动独立真实回环对端主机，验证僵尸会话跳过、最新会话命中与 send_power_action 异步非阻塞派发。
    let peer_harness = tokio_rt.block_on(setup_real_host(
        temp.path().join("peer-dl"),
        AccessPolicy::default(),
    ));
    let peer_addr = peer_harness
        .host_ep
        .local_peer_address()
        .expect("peer addr");
    let peer_ep = peer_harness.host_ep.local_endpoint_id();
    let peer_dev =
        Device::new("peer-host", peer_ep.clone(), DeviceOs::Windows, Utc::now()).expect("device");
    let dev_id = peer_dev.id;
    tokio_rt
        .block_on(desktop_rt.device_repo.save_device(&peer_dev))
        .expect("save device");

    let share_ticket = build_share_ticket(
        peer_addr,
        Some("peer-host".to_owned()),
        Some(DeviceOs::Windows),
    )
    .expect("share ticket");
    let pin = peer_harness.pin.clone();
    let s1 = desktop_rt
        .launch_viewer_session(SessionLaunchRequest {
            device_id: Some(dev_id),
            target_input: share_ticket.clone(),
            credential: Some(pin.clone()),
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            preferred_display_id: Some(0),
        })
        .expect("launch s1");
    let wait_s1 = Instant::now() + Duration::from_secs(8);
    loop {
        let snap = s1.snapshot();
        if snap.phase == SessionPhase::Streaming {
            break;
        }
        assert!(
            snap.phase != SessionPhase::Failed && Instant::now() < wait_s1,
            "等待会话 #1 建链失败或超时：phase={:?}, err={:?}",
            snap.phase,
            snap.last_error
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        desktop_rt
            .find_viewer_session_by_endpoint(peer_ep.as_str())
            .expect("find s1")
            .session_id(),
        s1.session_id()
    );

    // 断开会话 #1 后（即便尚未手动 remove），find_viewer_session_by_endpoint 也不得命中僵尸会话。
    tokio_rt
        .block_on(s1.disconnect_and_stop(
            "close s1",
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        ))
        .expect("disconnect s1");
    assert!(
        desktop_rt
            .find_viewer_session_by_endpoint(peer_ep.as_str())
            .is_none(),
        "已关闭旧会话绝不能被 find_viewer_session_by_endpoint 命中"
    );

    // 发起会话 #2：自动清理已终态的会话 #1，find 命中最新会话 #2，且 send_power_action 异步非阻塞返回 Ok。
    let s2 = desktop_rt
        .launch_viewer_session(SessionLaunchRequest {
            device_id: Some(dev_id),
            target_input: share_ticket,
            credential: Some(pin),
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            preferred_display_id: Some(0),
        })
        .expect("launch s2");
    assert_eq!(desktop_rt.viewer_session_count(), 1);
    let wait_s2 = Instant::now() + Duration::from_secs(8);
    loop {
        let snap = s2.snapshot();
        if snap.phase == SessionPhase::Streaming {
            break;
        }
        assert!(
            snap.phase != SessionPhase::Failed && Instant::now() < wait_s2,
            "等待会话 #2 建链失败或超时：phase={:?}, err={:?}",
            snap.phase,
            snap.last_error
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        desktop_rt
            .find_viewer_session_by_endpoint(peer_ep.as_str())
            .expect("find s2")
            .session_id(),
        s2.session_id()
    );
    ui_bridge
        .send_power_action(dev_id, RemotePowerAction::LockScreen)
        .expect("async send_power_action should succeed without blocking");

    assert!(desktop_rt.remove_viewer_session(s2.session_id()));
    assert_eq!(desktop_rt.viewer_session_count(), 0);
    let _ = tokio_rt.block_on(s2.disconnect_and_stop(
        "close s2",
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    ));

    let _ = tokio_rt.block_on(peer_harness.shutdown());
    tokio_rt
        .block_on(desktop_rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown desktop runtime");
}

/// 回归测试：`ViewerFrameRecoveryGate` 在发生 `seq_gap` 或解码器丢包时立即进入 `awaiting_idr`，
/// 跳过后续残缺 P 帧冻结清晰画面防止灰块涂抹，按 250ms 局域网冷却索要 IDR，收到干净 IDR 后无缝恢复解码。
#[test]
fn viewer_frame_recovery_gate_freezes_on_gap_and_recovers_on_idr() {
    use nndesk_desktop::viewer_pumps::{FrameRecoveryDecision, ViewerFrameRecoveryGate};

    let mut gate = ViewerFrameRecoveryGate::new();
    let t0 = Instant::now();

    // 正常首帧 IDR 与连续 P 帧均直接放行解码。
    assert_eq!(
        gate.on_incoming_frame(1, true, 2, t0),
        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    );
    assert_eq!(
        gate.on_incoming_frame(2, false, 2, t0 + Duration::from_millis(16)),
        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    );
    assert!(!gate.is_awaiting_idr());

    // 丢掉 #3、收到 #4（非关键帧）：必须进入 awaiting_idr，跳过残缺 #4 避免花屏，并立即请求 IDR。
    assert_eq!(
        gate.on_incoming_frame(4, false, 2, t0 + Duration::from_millis(50)),
        FrameRecoveryDecision {
            submit_to_decoder: false,
            request_idr: true,
        }
    );
    assert!(gate.is_awaiting_idr());

    // 100ms 后收到残缺 #5（仍在 250ms 冷却期内）：继续跳过不送解码器，不重复刷屏发 IDR。
    assert_eq!(
        gate.on_incoming_frame(5, false, 2, t0 + Duration::from_millis(150)),
        FrameRecoveryDecision {
            submit_to_decoder: false,
            request_idr: false,
        }
    );

    // 超过 250ms 局域网冷却期仍未收到 IDR：允许再次触发 IDR 请求自愈。
    assert_eq!(
        gate.on_incoming_frame(6, false, 2, t0 + Duration::from_millis(320)),
        FrameRecoveryDecision {
            submit_to_decoder: false,
            request_idr: true,
        }
    );

    // 收到干净 IDR #7：解除 awaiting_idr 并立即恢复解码，后续 #8 正常放行。
    assert_eq!(
        gate.on_incoming_frame(7, true, 2, t0 + Duration::from_millis(350)),
        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    );
    assert!(!gate.is_awaiting_idr());
    assert_eq!(
        gate.on_incoming_frame(8, false, 2, t0 + Duration::from_millis(366)),
        FrameRecoveryDecision {
            submit_to_decoder: true,
            request_idr: false,
        }
    );

    // 解码输入队列满导致丢帧时，同样切入 awaiting_idr 保护参考链。
    assert!(gate.on_submit_dropped(2, t0 + Duration::from_millis(700)));
    assert!(gate.is_awaiting_idr());

    // 编解码器热重建调用 reset_awaiting_idr() 后，旧解码器在途残留的 P 帧必须被门控拦下，
    // 直至新编码器发出的干净 IDR 到达才恢复解码。
    gate.reset_awaiting_idr();
    assert!(gate.is_awaiting_idr());
    let stale_p = gate.on_incoming_frame(9, false, 2, t0 + Duration::from_millis(720));
    assert!(!stale_p.submit_to_decoder);
    let fresh_idr = gate.on_incoming_frame(1, true, 2, t0 + Duration::from_millis(740));
    assert!(fresh_idr.submit_to_decoder);
    assert!(!gate.is_awaiting_idr());
}
