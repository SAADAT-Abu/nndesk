//! 真实 Iroh + H.264 编解码全链路回环 E2E 测试子集。
//! @author kongweiguang

use super::*;

#[tokio::test]
async fn real_iroh_and_codec_e2e_loopback_full_pipeline() {
    let temp = TempDir::new().expect("temp dir");
    let download_dir = temp.path().join("host-downloads");
    let diag_dir = temp.path().join("viewer-diag");

    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind host endpoint"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind viewer endpoint"),
    );
    let host_addr = host_ep.local_peer_address().expect("host peer address");

    let probe = probe_local_codecs();
    let host_displays = vec![DisplayDescriptor {
        id: 0,
        name: "E2E Display 1".to_owned(),
        model_name: None,
        width: TEST_WIDTH,
        height: TEST_HEIGHT,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }];
    let host_config = HostSessionConfig {
        host_name: "e2e-host".to_owned(),
        host_os: current_device_os(),
        capabilities: probe.host_capabilities(),
        displays: host_displays,
        default_profile: StreamProfile::balanced(),
    };
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orchestrator"),
    );
    let pin = host_orch
        .rotate_temporary_pin([11, 22, 33, 44, 55, 66, 77, 88], Utc::now(), 300, false)
        .expect("pin rotated");

    let observed_input = Arc::new(Mutex::new(ObservedInputState::default()));
    let observed_for_builder = Arc::clone(&observed_input);
    let host_ft = Arc::new(FileTransferService::new());

    let dl_for_resolver = download_dir.clone();
    let host_deps = HostRuntimeDeps {
        endpoint: Arc::clone(&host_ep),
        orchestrator: Arc::clone(&host_orch),
        file_transfer: Arc::clone(&host_ft),
        clipboard: None,
        system_control: Arc::new(SystemControlAdapter::with_backend(Arc::new(
            NoopSystemControl,
        ))),
        audio_endpoint: None,
        sleep_inhibitor: None,
        terminal_port: None,
        displays: vec![DisplayInfo {
            id: 0,
            name: "E2E Display 1".to_owned(),
            model_name: None,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }],
        download_dir: download_dir.clone(),
        download_dir_resolver: Arc::new(move || dl_for_resolver.clone()),
        allow_file_transfer: Arc::new(AtomicBool::new(true)),
        prefer_hardware_encoder: true,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        use_paired_capture_and_input: false,
        capturer_builder: Arc::new(|_, _| {
            Ok(Box::new(AnimatedPatternCapturer::new(
                TEST_WIDTH,
                TEST_HEIGHT,
            )))
        }),
        injector_builder: Arc::new(move |_| {
            Ok(Box::new(RecordingInputInjector {
                state: Arc::clone(&observed_for_builder),
            }))
        }),
        on_sessions_changed: None,
        encoder_override: None,
    };
    let host_service = HostRuntimeService::start(&tokio::runtime::Handle::current(), host_deps);

    // 1. 验证错误 PIN 必须被真实被控端拒绝且返回可读鉴权失败错误
    let bad_viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "e2e-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr.clone(),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: b"000000".to_vec(),
            capabilities: probe.viewer_capabilities(),
            client_name: "e2e-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: diag_dir.clone(),
        prefer_hardware_decoder: true,
        enable_audio_playback: false,
    })
    .expect("bad viewer session");

    let bad_res = bad_viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await;
    assert!(
        matches!(bad_res, Err(AppError::AuthFailed(_))),
        "错误 PIN 必须触发 AuthFailed，实际得到：{bad_res:?}"
    );

    // 2. 使用正确 PIN 建立完整真实 QUIC 会话并启动硬件/软件编解码闭环
    let viewer_ft = Arc::new(FileTransferService::new());
    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "e2e-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: host_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: pin.code().as_bytes().to_vec(),
            capabilities: probe.viewer_capabilities(),
            client_name: "e2e-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::clone(&viewer_ft),
        clipboard: None,
        diagnostics_dir: diag_dir,
        prefer_hardware_decoder: true,
        enable_audio_playback: false,
    })
    .expect("good viewer session");

    let connected = viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(10)))
        .await
        .expect("viewer connects with valid PIN");
    assert_eq!(connected.phase, SessionPhase::Streaming);

    // 3. 等待真实编解码管线通过 Iroh Plane 2 交付至少 3 帧有效 BGRA 解码画面
    let wait_deadline = Instant::now() + Duration::from_secs(10);
    let mut received_frames = 0u32;
    let mut last_decode_us = 0u32;
    let mut sample_e2e_us = 0u64;
    while Instant::now() < wait_deadline && received_frames < 3 {
        if let Some(frame) = viewer.take_latest_decoded_frame() {
            assert_eq!(frame.width, TEST_WIDTH);
            assert_eq!(frame.height, TEST_HEIGHT);
            assert_eq!(frame.pixel_format, PixelFormat::Bgra8);
            assert!(
                frame.data.iter().any(|&byte| byte != 0),
                "解码画面像素不得为全零黑屏"
            );
            last_decode_us = frame.decode_time_us;
            sample_e2e_us = now_unix_us().saturating_sub(frame.capture_timestamp_us);
            received_frames += 1;
        } else {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    assert!(
        received_frames >= 3,
        "10 秒内未能通过真实 Iroh Plane 2 收到 3 帧解码画面（实际收到 {received_frames} 帧）"
    );

    // 4. 通过 DesktopSessionBridge 发送真实 Plane 0 可靠按键、Plane 1 Datagram 鼠标移动与热切画质
    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    bridge
        .send_reliable_input(ReliableInputEvent::Key {
            scancode: 0x1E,
            hid_usage: Some(0x04),
            state: KeyState::Pressed,
            modifiers: ModifierFlags::default(),
        })
        .expect("send key");
    bridge
        .send_mouse_move(0, 32_768, 16_384)
        .expect("send mouse move");
    let mut updated_profile = StreamProfile::office_true_color();
    updated_profile.target_fps = 60;
    bridge
        .update_profile(updated_profile.clone())
        .expect("hot profile update");

    let input_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (has_key, has_move) = {
            let guard = observed_input.lock().unwrap_or_else(|p| p.into_inner());
            (
                !guard.reliable_events.is_empty(),
                !guard.mouse_moves.is_empty(),
            )
        };
        if has_key && has_move {
            break;
        }
        assert!(
            Instant::now() < input_deadline,
            "等待被控端收到真实键鼠事件超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 5. 验证截屏 PNG 导出与诊断报告导出真实可用
    let screenshot_msg = bridge.capture_screenshot().expect("capture screenshot");
    assert!(screenshot_msg.contains(".png"));
    let diag_msg = bridge.export_diagnostics().expect("export diagnostics");
    assert!(diag_msg.contains(".json"));

    // 6. 验证真实 Plane 3 BulkStream 文件传输 + BLAKE3 完整性校验与落盘一致
    let transport = viewer.active_transport().expect("active viewer transport");
    let bulk_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await
        .expect("open file bulk stream");
    let payload: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
    let sent_task = viewer_ft
        .send_bytes(
            &*bulk_stream,
            "e2e-artifact.bin".to_owned(),
            "memory://e2e-artifact.bin".to_owned(),
            "/incoming/e2e-artifact.bin".to_owned(),
            &payload,
            Some(32 * 1024),
        )
        .await
        .expect("real bulk file transfer succeeds with receiver BLAKE3 ack");
    let _ = bulk_stream.close().await;
    assert_eq!(sent_task.transferred_bytes, payload.len() as u64);

    let saved_file = download_dir.join("e2e-artifact.bin");
    let file_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < file_deadline && !saved_file.exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let received_disk = tokio::fs::read(&saved_file)
        .await
        .expect("read received file on host");
    assert_eq!(received_disk, payload);

    // 7. 等待至少一次 500ms 遥测采样并输出实测性能指标
    tokio::time::sleep(Duration::from_millis(600)).await;
    let final_snap = viewer.snapshot();
    println!(
        "E2E_LOOPBACK_METRICS codec={:?} hw_dec={} rtt_ms={} decode_us={} sample_e2e_ms={:.2} fps={:.1} bitrate_kbps={}",
        final_snap.telemetry.codec,
        final_snap.telemetry.hw_accelerated,
        final_snap.telemetry.rtt_ms,
        last_decode_us,
        sample_e2e_us as f64 / 1000.0,
        final_snap.telemetry.fps,
        final_snap.telemetry.bitrate_kbps,
    );

    // 8. 统一有界关闭，验证无卡死、无僵尸线程
    let shutdown_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
    let closed_snap = viewer
        .disconnect_and_stop("e2e complete", shutdown_deadline)
        .await
        .expect("viewer disconnect");
    assert_eq!(closed_snap.phase, SessionPhase::Closed);
    host_service
        .shutdown(shutdown_deadline)
        .await
        .expect("host service shutdown");
    viewer_ep
        .shutdown(shutdown_deadline.as_instant())
        .await
        .expect("viewer endpoint shutdown");
    host_ep
        .shutdown(shutdown_deadline.as_instant())
        .await
        .expect("host endpoint shutdown");
}
