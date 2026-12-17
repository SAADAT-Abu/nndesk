//! Wave 2 桌面端深度根因审查闭环测试：
//! 1. **Bug A**：`add_port_forward_rule` 按需建立轻量 Plane 0+3 隧道转发真实 TCP 字节，且新增/启停/删除均以 0ms 置位 `LiveViewerSession::take_force_ui_refresh` 同步顶栏 `🔗 N` 徽章；
//! 2. **Bug B**：关闭「使用硬件编解码」后发送 `UpdateProfile(Hevc + Yuv444 + Bit10)` 严格钳制回 `H264 + Yuv420 + Bit8`（含中文原因），同时同步主屏与拆出副屏运行器不断流；
//! 3. **Bug C**：未开桌面窗时通过轻量 Plane 0+3 扫描远端已安装应用、一次性协助会话（`device_id == None`）全套工具零报错路由，以及粘贴本机自身协助码自回环建链。
//!
//! @author kongweiguang

#[path = "suites/wave2_software_codec_cases.rs"]
mod wave2_software_codec_cases;

use std::{
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, DefaultHostAuthVerifier, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, InstalledAppDescriptor, ShutdownDeadline,
    ports::{storage::DeviceRepository, system::HostPowerControlPort},
};
use nndesk_desktop::{
    host_service::{HostRuntimeDeps, HostRuntimeService},
    runtime::{DesktopRuntime, WindowCommand},
    session_bridge::DesktopSessionBridge,
    shared_peer::current_device_os,
    terminal_client::DesktopTerminalBridge,
};
use nndesk_domain::{
    AccessMode, AccessPolicy, Device, DeviceId, DeviceOs, SessionPhase, StreamProfile, TrustRecord,
    VideoCodecKind,
};
use nndesk_infrastructure::{
    DataDirLayout, HostPlatformCapabilities, create_host_power_control,
    create_persistent_terminal_port,
};
use nndesk_protocol::CodecCapabilities;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint, TransportEndpoint};
use nndesk_ui::{SessionCommandBridge, SessionLaunchRequest};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use wave2_software_codec_cases::{DualDisplaySyntheticCapturer, DummyInjector, dual_displays};

pub(crate) const TEST_WIDTH: u32 = 640;
pub(crate) const TEST_HEIGHT: u32 = 360;

fn h264_software_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264],
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        prefers_constrained_baseline: true,
        ..CodecCapabilities::default()
    }
}

struct AppListingPowerControl {
    inner: Arc<dyn HostPowerControlPort>,
    apps: Vec<InstalledAppDescriptor>,
}

impl HostPowerControlPort for AppListingPowerControl {
    fn capabilities(&self) -> HostPlatformCapabilities {
        let mut caps = self.inner.capabilities();
        caps.supports_quick_launch = true;
        caps
    }
    fn execute_power_action(
        &self,
        action: nndesk_application::RemotePowerAction,
    ) -> Result<(), AppError> {
        self.inner.execute_power_action(action)
    }
    fn set_input_locked(&self, locked: bool) -> Result<(), AppError> {
        self.inner.set_input_locked(locked)
    }
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        self.inner.set_privacy_screen(enabled)
    }
    fn set_privacy_mode(&self, mode: nndesk_domain::PrivacyScreenMode) -> Result<(), AppError> {
        self.inner.set_privacy_mode(mode)
    }
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.inner.set_host_audio_muted(muted)
    }
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.inner.restore_host_audio_state()
    }
    fn list_display_modes(
        &self,
        display_id: u16,
    ) -> Result<Vec<nndesk_application::DisplayModeDescriptor>, AppError> {
        self.inner.list_display_modes(display_id)
    }
    fn set_display_mode(
        &self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), AppError> {
        self.inner
            .set_display_mode(display_id, width, height, refresh_hz)
    }
    fn set_display_scale(&self, display_id: u16, scale_percent: u16) -> Result<(), AppError> {
        self.inner.set_display_scale(display_id, scale_percent)
    }
    fn restore_display_settings(&self) -> Result<(), AppError> {
        self.inner.restore_display_settings()
    }
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(self.apps.clone())
    }
    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        self.inner.launch_remote_app(name, executable_path, args)
    }
}

#[test]
fn port_forward_dials_lightweight_and_wakes_session_badge_and_adhoc_tools_work() {
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio rt");
    let host_dir = TempDir::new().expect("host dir");
    let viewer_dir = TempDir::new().expect("viewer dir");

    let echo_port = tokio_rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    if let Ok(n) = s.read(&mut buf).await
                        && n > 0
                    {
                        let _ = s.write_all(&buf[..n]).await;
                    }
                });
            }
        });
        port
    });

    let viewer_rt = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            DataDirLayout::from_root(viewer_dir.path()).expect("viewer layout"),
            true,
        ))
        .expect("start viewer rt");
    let ui_bridge = viewer_rt.ui_bridge();

    // 构造信任 viewer_rt 的被控端服务（支持终端、文件浏览与已安装应用列表）
    let (host_ep, host_orch, host_svc, pin) = tokio_rt.block_on(async {
        let ep = Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .expect("host ep"),
        );
        let mut policy = AccessPolicy::default();
        policy.trusted_peers.push(TrustRecord {
            peer_endpoint: viewer_rt.endpoint.local_endpoint_id(),
            display_name: "TrustedViewer".to_owned(),
            granted_mode: AccessMode::FullControl,
            trusted_at: Utc::now(),
            expires_at: None,
            revoked: false,
        });
        let cfg = HostSessionConfig {
            host_name: "wave2-host".to_owned(),
            host_os: current_device_os(),
            capabilities: h264_software_caps(),
            displays: nndesk_desktop::shared_peer::display_infos_to_descriptors(&dual_displays()),
            default_profile: StreamProfile::balanced(),
        };
        let orch = Arc::new(
            HostSessionOrchestrator::new(policy, cfg, Arc::new(DefaultHostAuthVerifier), None)
                .expect("host orch"),
        );
        orch.set_platform_capabilities(HostPlatformCapabilities {
            supports_remote_terminal: true,
            supports_quick_launch: true,
            ..HostPlatformCapabilities::default()
        });
        let pin = orch
            .rotate_temporary_pin([7, 6, 5, 4, 3, 2, 1, 0], Utc::now(), 600, false)
            .expect("pin")
            .code()
            .to_owned();
        let dl_dir = host_dir.path().join("dl");
        let dl_res = dl_dir.clone();
        let power: Arc<dyn HostPowerControlPort> = Arc::new(AppListingPowerControl {
            inner: create_host_power_control(),
            apps: vec![InstalledAppDescriptor {
                name: "VS Code".to_owned(),
                executable_path: "C:\\Tools\\Code.exe".to_owned(),
                icon_key: Some("code".to_owned()),
            }],
        });
        let deps = HostRuntimeDeps {
            endpoint: Arc::clone(&ep),
            orchestrator: Arc::clone(&orch),
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            system_control: power,
            audio_endpoint: None,
            terminal_port: Some(create_persistent_terminal_port()),
            sleep_inhibitor: None,
            displays: dual_displays(),
            download_dir: dl_dir,
            download_dir_resolver: Arc::new(move || dl_res.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: false,
            prefer_vram_zero_copy: false,
            enable_audio_capture: false,
            use_paired_capture_and_input: false,
            capturer_builder: Arc::new(|id, _| {
                Ok(Box::new(DualDisplaySyntheticCapturer {
                    display_id: id,
                    seq: 0,
                }))
            }),
            injector_builder: Arc::new(|_| Ok(Box::new(DummyInjector))),
            on_sessions_changed: None,
            encoder_override: None,
        };
        let svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);
        (ep, orch, svc, pin)
    });

    // 1. 未开启远程桌面窗口时：扫描远端已安装应用 + 新增端口映射均自动建立轻量 Plane 0+3 通道！
    let host_addr = host_ep.local_peer_address().expect("host addr");
    let mut saved_dev = Device::new(
        "trusted-host",
        host_addr.endpoint_id.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("dev");
    saved_dev.mark_online(host_addr.direct_addrs.clone(), Utc::now());
    let saved_id = saved_dev.id;
    tokio_rt
        .block_on(DeviceRepository::save_device(
            &*viewer_rt.device_repo,
            &saved_dev,
        ))
        .expect("save dev");
    viewer_rt.set_cached_devices(vec![saved_dev]);

    let apps = ui_bridge
        .list_remote_installed_apps(saved_id)
        .expect("lightweight list_remote_installed_apps");
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].name, "VS Code");

    let local_pf_port = ui_bridge.recommend_available_local_port(23100);
    let created_pf = ui_bridge
        .add_port_forward_rule(saved_id, local_pf_port, "127.0.0.1".to_owned(), echo_port)
        .expect("add pf without desktop window");
    assert!(created_pf.rule.enabled);
    let bound_str = created_pf
        .active_local_addr
        .expect("active local addr bound");
    tokio_rt.block_on(async {
        let mut s = TcpStream::connect(&bound_str).await.expect("connect pf");
        s.write_all(b"wave2-pf").await.expect("w");
        let mut out = [0u8; 8];
        s.read_exact(&mut out).await.expect("r");
        assert_eq!(&out, b"wave2-pf");
    });
    ui_bridge
        .remove_port_forward_rule(created_pf.rule.id)
        .expect("remove pf");

    // 离线未配对设备新增端口映射：优雅落盘为 enabled=false 且不抛错
    let offline_view = ui_bridge
        .add_port_forward_rule(DeviceId::new(), 23199, "127.0.0.1".to_owned(), 80)
        .expect("offline add pf");
    assert!(!offline_view.rule.enabled);
    assert!(offline_view.active_local_addr.is_none());

    // 2. 发起一次性远程协助会话（`device_id == None`，`effective_device_id()` 不在设备簿）：验证工具路由与 0ms 徽章唤醒
    let ticket = nndesk_transport::build_share_ticket(host_addr, Some("adhoc".into()), None)
        .expect("ticket");
    let adhoc_session = viewer_rt
        .launch_viewer_session(SessionLaunchRequest {
            device_id: None,
            target_input: ticket,
            credential: Some(pin),
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            preferred_display_id: Some(0),
        })
        .expect("launch adhoc");
    let wait_stream = Instant::now() + Duration::from_secs(8);
    while adhoc_session.snapshot().phase != SessionPhase::Streaming {
        assert!(Instant::now() < wait_stream, "一次性协助建链超时");
        std::thread::sleep(Duration::from_millis(20));
    }
    let adhoc_dev_id = adhoc_session.effective_device_id();
    let _ = adhoc_session.take_force_ui_refresh();

    let sess_bridge = DesktopSessionBridge::with_desktop_hooks_for_display(
        Arc::clone(&adhoc_session),
        None,
        viewer_rt.window_command_sender(),
        Arc::clone(&viewer_rt.transfer_manager),
        Arc::clone(&viewer_rt.port_forward_runtime),
    );
    assert_eq!(sess_bridge.active_port_forward_count(), 0);

    let adhoc_pf_port = ui_bridge.recommend_available_local_port(23200);
    let adhoc_pf = ui_bridge
        .add_port_forward_rule(
            adhoc_dev_id,
            adhoc_pf_port,
            "127.0.0.1".to_owned(),
            echo_port,
        )
        .expect("adhoc add pf");
    assert!(adhoc_pf.rule.enabled);
    assert!(
        adhoc_session.take_force_ui_refresh(),
        "新增端口映射后必须 0ms 置位会话窗口强制刷新位以点亮 🔗 徽章"
    );
    assert_eq!(sess_bridge.active_port_forward_count(), 1);

    let roots = ui_bridge
        .list_remote_roots(adhoc_dev_id)
        .expect("adhoc list_remote_roots");
    assert!(!roots.entries.is_empty());
    let adhoc_apps = ui_bridge
        .list_remote_installed_apps(adhoc_dev_id)
        .expect("adhoc installed apps");
    assert_eq!(adhoc_apps.len(), 1);
    let term_bridge = tokio_rt
        .block_on(DesktopTerminalBridge::connect_and_prefetch(
            Arc::clone(&viewer_rt),
            adhoc_dev_id,
        ))
        .expect("adhoc terminal connect");
    term_bridge.shutdown();
    sess_bridge
        .open_shortcut_settings()
        .expect("open shortcut settings");
    let rx = viewer_rt
        .take_window_command_receiver()
        .expect("window cmd rx");
    let mut saw_shortcut_cmd = false;
    while let Ok(cmd) = rx.try_recv() {
        if matches!(cmd, WindowCommand::OpenConsoleShortcutSettings) {
            saw_shortcut_cmd = true;
        }
    }
    assert!(saw_shortcut_cmd);

    ui_bridge
        .remove_port_forward_rule(adhoc_pf.rule.id)
        .expect("remove adhoc pf");
    assert!(
        adhoc_session.take_force_ui_refresh(),
        "删除端口映射后必须立即唤醒会话窗口将 🔗 徽章归零"
    );
    assert_eq!(sess_bridge.active_port_forward_count(), 0);

    // 3. 验证粘贴本机自身协助码 + PIN 自回环连接（绝不触发 `Connecting to ourself is not supported`）
    let self_ticket = ui_bridge.local_share_ticket();
    let self_pin = ui_bridge.local_temporary_pin();
    let self_session = viewer_rt
        .launch_viewer_session(SessionLaunchRequest {
            device_id: None,
            target_input: self_ticket,
            credential: Some(self_pin),
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            preferred_display_id: Some(0),
        })
        .expect("launch self loopback");
    let self_deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let snap = self_session.snapshot();
        if snap.phase == SessionPhase::Streaming {
            break;
        }
        if snap.phase == SessionPhase::Failed {
            let err = snap.last_error.unwrap_or_default();
            assert!(
                !err.contains("ourself"),
                "本机自身票据连接不得触发 Iroh 自连接错误：{err}"
            );
            break;
        }
        assert!(Instant::now() < self_deadline, "自回环握手超时");
        std::thread::sleep(Duration::from_millis(20));
    }

    tokio_rt.block_on(async {
        let sd = ShutdownDeadline::from_timeout(Duration::from_secs(4));
        let _ = adhoc_session.disconnect_and_stop("done", sd).await;
        let _ = self_session.disconnect_and_stop("done", sd).await;
        let _ = host_svc.shutdown(sd).await;
        let _ = host_orch.shutdown_all(sd).await;
        let _ = host_ep.shutdown(sd.as_instant()).await;
        let _ = viewer_rt.shutdown(sd).await;
    });
}
