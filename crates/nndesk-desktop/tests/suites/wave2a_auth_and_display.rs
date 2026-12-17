//! Wave 2A 6 位固定无人值守密码协商与预设显示器切换测试子集。
//! @author kongweiguang

use super::*;

/// 回归测试 2：6 位纯数字固定无人值守密码在 `UnattendedOnly` 与 `Both` 模式下均能智能鉴权通过，
/// 同时验证 `preferred_display_id` 建链后自动切换至目标显示器。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn six_digit_unattended_password_and_preferred_display_id_take_effect() {
    // 1. 纯逻辑智能选择校验
    assert_eq!(
        select_auth_method_for_challenge(Some("654321"), &[AuthMethod::UnattendedPassword]),
        Some(AuthMethod::UnattendedPassword)
    );
    assert_eq!(
        select_auth_method_for_challenge(
            Some("654321"),
            &[AuthMethod::TemporaryPin, AuthMethod::UnattendedPassword]
        ),
        Some(AuthMethod::TemporaryPin)
    );
    assert_eq!(
        select_auth_method_for_challenge(Some("my-secret-pass"), &[AuthMethod::UnattendedPassword]),
        Some(AuthMethod::UnattendedPassword)
    );
    assert_eq!(
        select_auth_method_for_challenge(None, &[AuthMethod::TrustedPeerKey]),
        Some(AuthMethod::TrustedPeerKey)
    );

    let temp = TempDir::new().expect("temp dir");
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

    let displays = vec![
        DisplayInfo {
            id: 0,
            name: "Primary".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
        DisplayInfo {
            id: 1,
            name: "Secondary".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: TEST_WIDTH as i32,
            y: 0,
            is_primary: false,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
    ];
    let descriptors: Vec<DisplayDescriptor> = displays
        .iter()
        .map(|d| DisplayDescriptor {
            id: d.id,
            name: d.name.clone(),
            model_name: d.model_name.clone(),
            width: d.width,
            height: d.height,
            refresh_hz: d.refresh_hz,
            x: d.x,
            y: d.y,
            is_primary: d.is_primary,
            is_virtual: d.is_virtual,
            scale_percent: d.scale_percent,
            dpi_scale_percent: d.dpi_scale_percent,
        })
        .collect();

    let host_config = HostSessionConfig {
        host_name: "unattended-6digit-host".to_owned(),
        host_os: DeviceOs::MacOs,
        capabilities: h264_software_caps(),
        displays: descriptors,
        default_profile: StreamProfile::balanced(),
    };
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                allow_unattended: true,
                ..AccessPolicy::default()
            },
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orch"),
    );
    host_orch.set_unattended_secret(Some(b"654321".to_vec()));
    let _ = host_orch
        .rotate_temporary_pin([1, 1, 2, 2, 3, 3, 4, 4], Utc::now(), 300, false)
        .expect("pin");
    // 先设为 UnattendedOnly，验证 6 位纯数字固定密码绝不会因硬判 TemporaryPin 而失败。
    host_orch.set_assist_auth_mode(AppAssistAuthMode::UnattendedOnly);

    let dl_dir = temp.path().join("dl");
    let dl_res = dl_dir.clone();
    let deps = HostRuntimeDeps {
        endpoint: Arc::clone(&host_ep),
        orchestrator: Arc::clone(&host_orch),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: Arc::new(MockCrossPlatformPowerPort::default()),
        audio_endpoint: None,
        sleep_inhibitor: None,
        terminal_port: None,
        displays,
        download_dir: dl_dir,
        download_dir_resolver: Arc::new(move || dl_res.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|_, _| Ok(Box::new(SyntheticCapturer::new()))),
        injector_builder: Arc::new(|_| {
            Ok(Box::new(OrderedInputRecorder {
                scancodes: Arc::new(Mutex::new(Vec::new())),
                releases: Arc::new(AtomicU32::new(0)),
                updated_displays: Arc::new(Mutex::new(Vec::new())),
            }))
        }),
        on_sessions_changed: None,
        encoder_override: None,
    };
    let host_svc = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);

    let (primary_auth, fallback_auth, cred) = resolve_launch_auth_strategy(Some("654321"));
    assert_eq!(primary_auth, AuthMethod::TemporaryPin);
    assert_eq!(fallback_auth, Some(AuthMethod::UnattendedPassword));

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "unattended-6digit-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_ep.local_peer_address().expect("addr"),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: primary_auth,
            credential: cred,
            capabilities: h264_software_caps(),
            client_name: "viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("viewer");
    viewer.set_fallback_auth_method(fallback_auth);
    viewer.set_preferred_display_id(Some(1));

    let snap = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(10)))
        .await
        .expect("6 位固定无人值守密码必须自动协商通过");
    assert_eq!(
        snap.active_display_id,
        Some(1),
        "preferred_display_id=1 必须在建链后生效"
    );
    assert_eq!(snap.remote_os, Some(DeviceOs::MacOs));

    let wait_until = Instant::now() + Duration::from_secs(3);
    loop {
        let active_id = host_orch
            .active_sessions()
            .first()
            .and_then(|rec| host_orch.active_display_id(rec.session_id));
        if active_id == Some(1) {
            break;
        }
        assert!(Instant::now() < wait_until, "被控端未切换到预设副屏 id=1");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let stop = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("done", stop).await;
    let _ = host_svc.shutdown(stop).await;
    let _ = viewer_ep.shutdown(stop.as_instant()).await;
    let _ = host_ep.shutdown(stop.as_instant()).await;
}
