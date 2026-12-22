//! Wave 6B 桌面端全闭环核心能力回归测试：
//! 1. `disconnect_with_auto_lock(true)` 串行时序（先发 `LockScreen` 再断链）+ `SessionSystemControlGuard` 退出自动释放输入锁与隐私屏 + 诚实音频静音/麦克风能力边界；
//! 2. 双端 250ms 剪贴板轮询泵（`MemoryClipboardBackend` + `blake3` 防回环抑制，无死循环回传）；
//! 3. 不支持 4:4:4 / 10-bit 时热切 `UpdateProfile` 安全钳制不黑屏、`DesktopPrefsManager` 持久化与 `TransferManager` 取消/重试闭环。
//!
//! @author kongweiguang

mod common;

use std::{
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AuthMethod, DefaultHostAuthVerifier, DisplayDescriptor, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, ShutdownDeadline, ViewerConnectRequest,
    ports::{
        media::DisplayInfo,
        system::{ClipboardPayload, ClipboardPort},
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    desktop_prefs::DesktopPrefsManager,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    session_bridge::DesktopSessionBridge,
    shared_peer::current_device_os,
    transfer_manager::TransferManager,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, SessionPhase, StreamProfile,
    TransferState,
};
use nndesk_infrastructure::{
    ClipboardBackend, MemoryClipboardBackend, SystemClipboardPort, SystemControlAdapter,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::{AssistAuthMode, SessionCommandBridge, UiExtraPreferences};
use tempfile::TempDir;

use crate::common::{
    CountingInjector, PatternCapturer, RecordingSystemControl, TEST_HEIGHT, TEST_WIDTH,
    h264_software_caps, setup_real_host,
};

#[tokio::test]
async fn disconnect_with_auto_lock_orders_lock_before_guard_release_and_honest_audio_controls() {
    let temp = TempDir::new().expect("temp");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "lock-host".to_owned(),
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
            client_name: "lock-viewer".to_owned(),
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
        .expect("connect");
    assert_eq!(snap.phase, SessionPhase::Streaming);

    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    // 诚实能力边界：虚拟麦克风与语音对讲通道未声明时均必须诚实拦截报错；主控端静音可真实切换
    assert!(
        bridge.set_mic_passthrough(true).is_err(),
        "缺少成对虚拟声卡时不得伪造虚拟麦克风成功"
    );
    assert!(
        bridge.set_voice_intercom(true).is_err(),
        "缺少扬声器对讲能力声明时不得伪造语音对讲成功"
    );
    bridge.set_host_muted(true).expect("mute host playback");
    assert!(viewer.is_host_muted());

    // 开启输入锁定与隐私屏
    bridge.set_lock_remote_input(true).expect("lock input");
    bridge.set_privacy_screen(true).expect("privacy on");
    let pre_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let evs = harness
            .system_control_events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if evs.iter().any(|e| e == "input_locked:true")
            && evs.iter().any(|e| e == "privacy_screen:true")
        {
            break;
        }
        assert!(
            Instant::now() < pre_deadline,
            "被控端未收到输入锁/隐私屏指令：{evs:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 触发「断开时自动锁定远端屏幕」，验证先送达 lock_screen 再断链并由 Guard 自动恢复安全默认值
    bridge
        .disconnect_with_auto_lock(true)
        .expect("disconnect_with_auto_lock");
    let post_deadline = Instant::now() + Duration::from_secs(5);
    let final_events = loop {
        let evs = harness
            .system_control_events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let has_lock = evs.iter().any(|e| e == "lock_screen");
        let has_unlock_input = evs.iter().any(|e| e == "input_locked:false");
        let has_unlock_privacy = evs.iter().any(|e| e == "privacy_screen:false");
        if has_lock
            && has_unlock_input
            && has_unlock_privacy
            && harness.host_orch.active_sessions().is_empty()
        {
            break evs;
        }
        assert!(
            Instant::now() < post_deadline,
            "期望观察到 lock_screen 及退出自动释放输入锁/隐私屏，实际：{evs:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    let lock_idx = final_events
        .iter()
        .position(|e| e == "lock_screen")
        .expect("lock_screen recorded");
    let release_input_idx = final_events
        .iter()
        .position(|e| e == "input_locked:false")
        .expect("input_locked:false recorded");
    assert!(
        lock_idx < release_input_idx,
        "LockScreen 必须在会话断开触发 Guard 清理前送达被控端：{final_events:?}"
    );

    let _ = harness.shutdown().await;
}

#[tokio::test]
async fn bidirectional_clipboard_poll_pumps_sync_both_ways_without_echo_loop() {
    let temp = TempDir::new().expect("temp");
    let host_backend = Arc::new(MemoryClipboardBackend::new());
    let viewer_backend = Arc::new(MemoryClipboardBackend::new());
    let host_clip: Arc<dyn ClipboardPort> =
        Arc::new(SystemClipboardPort::with_backend(host_backend.clone()));
    let viewer_clip: Arc<dyn ClipboardPort> =
        Arc::new(SystemClipboardPort::with_backend(viewer_backend.clone()));

    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("host ep"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("viewer ep"),
    );
    let host_addr = host_ep.local_peer_address().expect("host addr");
    let host_config = HostSessionConfig {
        host_name: "clip-host".to_owned(),
        host_os: current_device_os(),
        capabilities: h264_software_caps(),
        displays: vec![DisplayDescriptor {
            id: 0,
            name: "Clip Display".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 30,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }],
        default_profile: StreamProfile::balanced(),
    };
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orch"),
    );
    let pin = host_orch
        .rotate_temporary_pin([3, 1, 4, 1, 5, 9, 2, 6], Utc::now(), 300, false)
        .expect("pin")
        .code()
        .to_owned();

    let dl_dir = temp.path().join("dl");
    let dl_for_resolver = dl_dir.clone();
    let deps = HostRuntimeDeps {
        endpoint: Arc::clone(&host_ep),
        orchestrator: Arc::clone(&host_orch),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: Some(host_clip),
        system_control: Arc::new(SystemControlAdapter::with_backend(Arc::new(
            RecordingSystemControl::default(),
        ))),
        audio_endpoint: None,
        sleep_inhibitor: None,
        terminal_port: None,
        displays: vec![DisplayInfo {
            id: 0,
            name: "Clip Display".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 30,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }],
        download_dir: dl_dir,
        download_dir_resolver: Arc::new(move || dl_for_resolver.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|_, _| Ok(Box::new(PatternCapturer::new()))),
        injector_builder: Arc::new(|_| {
            Ok(Box::new(CountingInjector::new(Arc::new(Mutex::new(0)))))
        }),
        on_sessions_changed: None,
        encoder_override: None,
    };
    let host_service = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "clip-host".to_owned(),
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
            client_name: "clip-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: Some(viewer_clip),
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("viewer");
    let snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect");
    assert_eq!(snap.phase, SessionPhase::Streaming);

    // 1. 主控端复制 -> 250ms 轮询泵同步到被控端
    viewer_backend
        .simulate_local_copy(Some(ClipboardPayload::Text("viewer-to-host-6b".to_owned())))
        .expect("viewer copy");
    let v2h_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if host_backend.read_raw().ok().flatten()
            == Some(ClipboardPayload::Text("viewer-to-host-6b".to_owned()))
        {
            break;
        }
        assert!(
            Instant::now() < v2h_deadline,
            "主控端剪贴板未自动同步至被控端"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // 2. 被控端复制 -> 250ms 轮询泵反向同步回主控端
    host_backend
        .simulate_local_copy(Some(ClipboardPayload::Text("host-to-viewer-6b".to_owned())))
        .expect("host copy");
    let h2v_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if viewer_backend.read_raw().ok().flatten()
            == Some(ClipboardPayload::Text("host-to-viewer-6b".to_owned()))
        {
            break;
        }
        assert!(
            Instant::now() < h2v_deadline,
            "被控端剪贴板未自动反向同步至主控端"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // 3. 静置 600ms，确认双端保持一致且不出现回传风暴覆盖
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        viewer_backend.read_raw().ok().flatten(),
        Some(ClipboardPayload::Text("host-to-viewer-6b".to_owned()))
    );
    assert_eq!(
        host_backend.read_raw().ok().flatten(),
        Some(ClipboardPayload::Text("host-to-viewer-6b".to_owned()))
    );

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("clip done", sd).await;
    host_service.shutdown(sd).await.expect("host shutdown");
    viewer_ep
        .shutdown(sd.as_instant())
        .await
        .expect("viewer ep");
    host_ep.shutdown(sd.as_instant()).await.expect("host ep");
}

struct PendingConnectEndpoint {
    id: nndesk_domain::EndpointIdentity,
}

#[async_trait::async_trait]
impl TransportEndpoint for PendingConnectEndpoint {
    fn local_endpoint_id(&self) -> nndesk_domain::EndpointIdentity {
        self.id.clone()
    }

    async fn apply_relay_policy(
        &self,
        _policy: nndesk_application::ports::transport::RelayPolicy,
    ) -> Result<(), nndesk_application::AppError> {
        Ok(())
    }

    async fn connect(
        &self,
        _target: nndesk_application::ports::transport::PeerAddress,
        _deadline: Instant,
    ) -> Result<
        Box<dyn nndesk_application::ports::transport::PeerTransport>,
        nndesk_application::AppError,
    > {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Err(nndesk_application::AppError::Timeout("dial timeout".into()))
    }

    async fn accept(
        &self,
    ) -> Result<
        Box<dyn nndesk_application::ports::transport::PeerTransport>,
        nndesk_application::AppError,
    > {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Err(nndesk_application::AppError::Cancelled("closed".into()))
    }

    async fn shutdown(&self, _deadline: Instant) -> Result<(), nndesk_application::AppError> {
        Ok(())
    }
}

#[tokio::test]
async fn disconnect_cancels_in_flight_connect_immediately_without_waiting_dial_timeout() {
    let temp = TempDir::new().expect("temp");
    let unreachable_id = nndesk_domain::EndpointIdentity::parse(
        "5866666666666666666666666666666666666666666666666666666666666666",
    )
    .expect("valid ed25519 endpoint id");
    let viewer_ep: Arc<dyn TransportEndpoint> = Arc::new(PendingConnectEndpoint {
        id: unreachable_id.clone(),
    });
    let target = nndesk_application::ports::transport::PeerAddress {
        endpoint_id: unreachable_id,
        relay_url: None,
        direct_addrs: vec!["127.0.0.1:65431".parse().expect("socket addr")],
    };

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "unreachable-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: viewer_ep,
        request: ViewerConnectRequest {
            target,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: b"123456".to_vec(),
            capabilities: h264_software_caps(),
            client_name: "cancel-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create viewer");

    let v_connect = Arc::clone(&viewer);
    let connect_handle = tokio::spawn(async move {
        v_connect
            .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(30)))
            .await
    });

    // 等待进入挂起的打洞建链态（持有 lifecycle_lock）
    let wait_connecting = Instant::now() + Duration::from_secs(2);
    while viewer.snapshot().phase != SessionPhase::ConnectingTransport {
        assert!(
            Instant::now() < wait_connecting,
            "未进入 ConnectingTransport"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // 模拟用户在「正在连接...」弹窗点击取消或按 Esc：必须在 200ms 内抢占返回，绝不可卡死等待 30 秒超时！
    let cancel_started = Instant::now();
    let snap = viewer
        .disconnect_and_stop(
            "User pressed Esc to cancel the connection",
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("disconnect_and_stop");
    let elapsed = cancel_started.elapsed();
    assert!(
        elapsed < Duration::from_millis(200),
        "取消建链被 lifecycle_lock 阻塞过久：{elapsed:?}"
    );
    assert_eq!(snap.phase, SessionPhase::Closed);
    assert!(connect_handle.await.expect("join").is_err());
}

#[path = "suites/wave6b_profile_and_retry.rs"]
mod wave6b_profile_and_retry;

/// 验证被控端仅有扬声器对讲能力（无成对虚拟声卡）时：虚拟麦克风被诚实拦截，语音对讲可正常下发且不与虚拟麦克风混淆。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn voice_intercom_and_virtual_mic_capabilities_are_independent() {
    let temp = TempDir::new().expect("temp");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let mut caps = harness.host_orch.platform_capabilities();
    caps.supports_mic_passthrough = false;
    caps.supports_voice_intercom = true;
    harness.host_orch.set_platform_capabilities(caps);

    let host_addr = harness.host_ep.local_peer_address().expect("host addr");
    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "voice-split-host".to_owned(),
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
            client_name: "voice-split-viewer".to_owned(),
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
        .expect("connect");
    assert_eq!(snap.phase, SessionPhase::Streaming);
    let remote_caps = snap
        .remote_capabilities
        .as_ref()
        .expect("remote capabilities");
    assert!(!remote_caps.supports_mic_passthrough);
    assert!(remote_caps.supports_voice_intercom);

    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    // 虚拟麦克风必须因缺少成对虚拟声卡被拦截
    let mic_err = bridge
        .set_mic_passthrough(true)
        .expect_err("无成对虚拟声卡时必须拒绝虚拟麦克风");
    assert!(
        mic_err.contains("virtual sound card") || mic_err.contains("虚拟外设与驱动"),
        "错误文案应明确引导配置虚拟声卡：{mic_err}"
    );
    // 语音对讲具备独立能力位，可成功派发开启与关闭指令
    bridge
        .set_voice_intercom(true)
        .expect("具备 supports_voice_intercom 时应允许发起语音对讲");
    assert!(viewer.is_voice_intercom_requested());
    // 模拟 UI 8 秒 Ack 超时清理：同步重置底层未确认的语音请求位，防止迟到回执意外拉起采集
    bridge.clear_pending_voice_requests();
    assert!(!viewer.is_voice_intercom_requested());
    assert!(!viewer.is_mic_requested());
    bridge
        .set_voice_intercom(false)
        .expect("应允许关闭语音对讲");

    // 模拟被控端在线安装/启用虚拟屏与虚拟声卡后热广播最新 HostInfo，已连接会话免重连立即解锁能力
    let mut updated_caps = harness.host_orch.platform_capabilities();
    updated_caps.supports_virtual_display = true;
    updated_caps.supports_mic_passthrough = true;
    updated_caps.supports_system_audio = true;
    harness.host_orch.set_platform_capabilities(updated_caps);
    let sent = harness.host_service.broadcast_host_info().await;
    assert_eq!(sent, 1, "应向已连接的 1 条活跃会话成功广播最新 HostInfo");

    let broadcast_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(live_caps) = viewer.snapshot().remote_capabilities
            && live_caps.supports_virtual_display
            && live_caps.supports_mic_passthrough
            && live_caps.supports_system_audio
        {
            break;
        }
        assert!(
            Instant::now() < broadcast_deadline,
            "主控端未在免重连状态下收到热广播的新 HostInfo 能力位"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let _ = viewer
        .disconnect_and_stop(
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await;
    let _ = harness
        .host_service
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3)))
        .await;
}
