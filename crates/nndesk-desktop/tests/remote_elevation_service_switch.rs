//! 远程一键请求高权限系统服务接管、300ms QUIC 回执刷出后切换服务托管与主控端自动有界重连外置回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crossbeam_channel::unbounded;
use nndesk_application::{
    AppError, AssistAuthMode, AuthMethod, CodecCapabilities, ControlMessage,
    DefaultHostAuthVerifier, DisplayDescriptor, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, ReliableInputEvent, ShutdownDeadline, SystemControlKind,
    ViewerConnectRequest,
    ports::{media::InputInjector, transport::TransportEndpoint},
};
use nndesk_desktop::{
    acceptance_capturer::AcceptanceDesktopCapturer,
    host_control_os::{
        AUTO_SWITCH_HOST_SERVICE_ACK_DETAIL, AUTO_SWITCH_QUIC_FLUSH_DELAY,
        finalize_elevation_success_with,
    },
    host_service::{HostRuntimeDeps, HostRuntimeService},
    runtime::WindowCommand,
    session_bridge::DesktopSessionBridge,
    shared_peer::current_device_os,
    viewer_pumps::should_auto_reconnect_for_service_takeover,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{AccessMode, AccessPolicy, SessionPhase, StreamProfile, VideoCodecKind};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::SessionCommandBridge;
use tempfile::TempDir;

/// 零副作用输入注入桩，防止测试触碰开发者本机桌面键鼠。
struct NoopInjector;

impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, _: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 构造仅启用 H.264 软编解码的轻量测试能力集合。
fn h264_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        supports_opus_audio: false,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

/// 验证 `finalize_elevation_success_with` 在生产模式下严格遵守“先回发 `AUTO_SWITCH_HOST_SERVICE_ACK_DETAIL`、
/// 让步刷出 QUIC 帧后再触发自重启退出”，且在隔离测试模式下不误触发自重启。
#[tokio::test]
async fn finalize_elevation_success_flushes_ack_before_relaunch_and_skips_in_isolated_mode() {
    assert_eq!(AUTO_SWITCH_QUIC_FLUSH_DELAY, Duration::from_millis(300));
    assert!(should_auto_reconnect_for_service_takeover(Some(
        AUTO_SWITCH_HOST_SERVICE_ACK_DETAIL
    )));
    assert!(should_auto_reconnect_for_service_takeover(Some(
        "被控端高权限系统服务已就绪，正在自动切换至服务托管并重连…"
    )));
    assert!(!should_auto_reconnect_for_service_takeover(Some(
        "被控端已运行于系统服务高权限模式"
    )));
    assert!(!should_auto_reconnect_for_service_takeover(Some(
        "The host is already running in elevated system service mode"
    )));
    assert!(!should_auto_reconnect_for_service_takeover(None));

    // 1. 生产模式（can_auto_relaunch = true）：必须先发自动切换回执 -> 等待 flush_delay -> 再调用自重启并投递 QuitApplication
    let events: Arc<Mutex<Vec<(String, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
    let (win_tx, win_rx) = unbounded();
    let flush_delay = Duration::from_millis(60);

    let ev_ack = Arc::clone(&events);
    let ev_relaunch = Arc::clone(&events);
    let relaunched = finalize_elevation_success_with(
        true,
        "静态回退说明".to_owned(),
        flush_delay,
        move |kind, detail| {
            let ev_ack = Arc::clone(&ev_ack);
            async move {
                assert_eq!(kind, SystemControlKind::HostServiceTakeover);
                assert_eq!(detail, AUTO_SWITCH_HOST_SERVICE_ACK_DETAIL);
                ev_ack
                    .lock()
                    .expect("events lock")
                    .push(("ack_sent".to_owned(), Instant::now()));
            }
        },
        move || {
            ev_relaunch
                .lock()
                .expect("events lock")
                .push(("relaunch_called".to_owned(), Instant::now()));
            win_tx.send(WindowCommand::QuitApplication).is_ok()
        },
    )
    .await;

    assert!(relaunched);
    assert!(matches!(
        win_rx.try_recv(),
        Ok(WindowCommand::QuitApplication)
    ));
    let recorded = events.lock().expect("events lock").clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].0, "ack_sent");
    assert_eq!(recorded[1].0, "relaunch_called");
    assert!(
        recorded[1].1.saturating_duration_since(recorded[0].1) >= Duration::from_millis(45),
        "必须在发送回执并让步刷出 QUIC 帧后才触发自重启退出"
    );

    // 2. 隔离或无窗口通道模式（can_auto_relaunch = false）：仅发送 EnableHostService 静态成功文案，严禁触发自重启
    let fallback = "被控端后台系统服务已安装并启动".to_owned();
    let skipped = finalize_elevation_success_with(
        false,
        fallback.clone(),
        AUTO_SWITCH_QUIC_FLUSH_DELAY,
        move |kind, detail| {
            let fallback = fallback.clone();
            async move {
                assert_eq!(kind, SystemControlKind::EnableHostService);
                assert_eq!(detail, fallback);
            }
        },
        || panic!("隔离模式严禁触发自重启"),
    )
    .await;
    assert!(!skipped);

    // 3. 生产模式但自重启调度失败（relaunch_fn 返回 false）：必须立即补发 EnableHostService 静态引导回执而非静默吞错
    let failed_kinds: Arc<Mutex<Vec<SystemControlKind>>> = Arc::new(Mutex::new(Vec::new()));
    let fk = Arc::clone(&failed_kinds);
    let failed_relaunch = finalize_elevation_success_with(
        true,
        "请手动重启 nnDesk".to_owned(),
        Duration::ZERO,
        move |kind, _detail| {
            let fk = Arc::clone(&fk);
            async move {
                fk.lock().expect("fk").push(kind);
            }
        },
        || false,
    )
    .await;
    assert!(!failed_relaunch);
    assert_eq!(
        *failed_kinds.lock().expect("fk"),
        vec![
            SystemControlKind::HostServiceTakeover,
            SystemControlKind::EnableHostService
        ]
    );
}

/// 在共享 `IrohTransportEndpoint`（模拟同一持久化 `host_seed` 移交前后）构造被控端 `HostRuntimeService`。
fn start_loopback_host(
    host_ep: &Arc<IrohTransportEndpoint>,
    temp: &TempDir,
    unattended_secret: &[u8],
    win_tx: Option<crossbeam_channel::Sender<WindowCommand>>,
) -> Arc<HostRuntimeService> {
    let host_config = HostSessionConfig {
        host_name: "elevate-switch-host".to_owned(),
        host_os: current_device_os(),
        capabilities: h264_caps(),
        displays: vec![DisplayDescriptor {
            width: 1920,
            height: 1080,
            ..DisplayDescriptor::default()
        }],
        default_profile: StreamProfile::balanced(),
    };
    let policy = AccessPolicy {
        default_access_mode: AccessMode::FullControl,
        allow_unattended: true,
        ..AccessPolicy::default()
    };
    let orch = Arc::new(
        HostSessionOrchestrator::new(policy, host_config, Arc::new(DefaultHostAuthVerifier), None)
            .expect("host orch"),
    );
    orch.set_unattended_secret(Some(unattended_secret.to_vec()));
    orch.set_assist_auth_mode(AssistAuthMode::Both);

    let mut deps = HostRuntimeDeps::production(
        Arc::clone(host_ep),
        orch,
        Arc::new(FileTransferService::new()),
        None,
        vec![AcceptanceDesktopCapturer::display_info(320, 240)],
        temp.path().join("dl"),
    );
    deps.prefer_hardware_encoder = false;
    deps.prefer_vram_zero_copy = false;
    deps.enable_audio_capture = false;
    deps.use_paired_capture_and_input = false;
    deps.capturer_builder = Arc::new(|_, _| Ok(Box::new(AcceptanceDesktopCapturer::new(320, 240))));
    deps.injector_builder = Arc::new(|_| Ok(Box::new(NoopInjector)));
    let svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);
    if let Some(tx) = win_tx {
        svc.set_window_command_sender(tx);
    }
    svc
}

/// 验证真实 Iroh 环回端到端闭环：旧非服务被控端下发 `AUTO_SWITCH_HOST_SERVICE_ACK_DETAIL` 并退出切换至高权限服务宿主后，
/// 主控端无需任何人工点击自动完成重连并恢复 `SessionPhase::Streaming`（代数递增）。
#[tokio::test]
async fn viewer_automatically_reconnects_when_elevated_host_restarts_into_service_delegation() {
    let temp = TempDir::new().expect("tempdir");
    let secret = b"service-handover-secret-2026";
    let host_seed = [0x42u8; 32];

    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_secret_key(host_seed))
            .await
            .expect("bind host_ep"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind viewer_ep"),
    );

    let (win_tx, win_rx) = unbounded();
    let host_svc_embedded = start_loopback_host(&host_ep, &temp, secret, Some(win_tx.clone()));

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "elevate-switch-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_ep.local_peer_address().expect("host addr"),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::UnattendedPassword,
            credential: secret.to_vec(),
            capabilities: h264_caps(),
            client_name: "elevate-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create viewer");

    let initial_snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("initial connect");
    assert_eq!(initial_snap.phase, SessionPhase::Streaming);
    let initial_gen = initial_snap.generation;
    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));

    // 等待被控端完成握手后的 OpenH264 编码泵装配并登记进 active_sessions
    let pump_ready_deadline = Instant::now() + Duration::from_secs(3);
    while host_svc_embedded.active_session_count().await == 0 {
        assert!(
            Instant::now() < pump_ready_deadline,
            "等待被控端登记活跃会话超时"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 模拟被控端确认 NNDeskHostService 已启动：通过 finalize_elevation_success_with 先发结构化 HostServiceTakeover 回执再退出旧内嵌宿主
    let host_for_ack = Arc::clone(&host_svc_embedded);
    finalize_elevation_success_with(
        true,
        String::new(),
        Duration::from_millis(60),
        move |kind, detail| {
            let host_for_ack = Arc::clone(&host_for_ack);
            async move {
                let sent = host_for_ack
                    .broadcast_control_to_active_sessions(&ControlMessage::SystemControlAck {
                        action: kind,
                        accepted: true,
                        detail: Some(detail),
                    })
                    .await;
                assert_eq!(sent, 1);
            }
        },
        || win_tx.send(WindowCommand::QuitApplication).is_ok(),
    )
    .await;
    assert!(matches!(
        win_rx.try_recv(),
        Ok(WindowCommand::QuitApplication)
    ));

    // 主控端桥接队列必须收到结构化 HostServiceTakeover 切换成功回执
    let ack_deadline = Instant::now() + Duration::from_secs(3);
    let received_ack = loop {
        if let Some(ack) = bridge
            .poll_system_control_acks()
            .into_iter()
            .find(|a| a.action == SystemControlKind::HostServiceTakeover)
        {
            break ack;
        }
        assert!(Instant::now() < ack_deadline, "等待提权切换回执超时");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(received_ack.accepted);
    assert_eq!(
        received_ack.detail.as_deref(),
        Some(AUTO_SWITCH_HOST_SERVICE_ACK_DETAIL)
    );

    // 旧内嵌宿主主动断开并关闭，紧接着模拟系统服务接管同一 host_seed 启动新被控服务
    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = host_svc_embedded
        .disconnect_all_incoming_sessions("切换至高权限系统服务托管")
        .await;
    host_svc_embedded.shutdown(sd).await.expect("stop embedded");

    // 服务交接断线瞬间不得闪现 Failed 全屏大红框（应平稳过渡至 Reconnecting 或直接恢复 Streaming）
    let host_svc_service = start_loopback_host(&host_ep, &temp, secret, None);

    // 不调用任何手动 bridge.reconnect()，断言主控端自动完成重连并以更高 generation 恢复 Streaming！
    let reconnect_deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let snap = viewer.snapshot();
        assert_ne!(
            snap.phase,
            SessionPhase::Failed,
            "服务托管切换自动重连期间绝不得闪现全屏连接失败红框：{snap:?}"
        );
        if snap.phase == SessionPhase::Streaming && snap.generation != initial_gen {
            break;
        }
        assert!(
            Instant::now() < reconnect_deadline,
            "主控端未能在被控端切入服务托管后自动重连恢复推流，当前快照：{snap:?}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let teardown_sd = ShutdownDeadline::from_timeout(Duration::from_secs(4));
    let _ = viewer.disconnect_and_stop("test done", teardown_sd).await;
    host_svc_service
        .shutdown(teardown_sd)
        .await
        .expect("stop service host");
    viewer_ep
        .shutdown(teardown_sd.as_instant())
        .await
        .expect("stop viewer_ep");
    host_ep
        .shutdown(teardown_sd.as_instant())
        .await
        .expect("stop host_ep");
}
