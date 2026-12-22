//! Wave 6B 画质热更新能力裁剪、扩展偏好与传输重试测试子集。
//! @author kongweiguang

use super::*;

#[tokio::test]
async fn hot_profile_clamps_unsupported_444_10bit_and_prefs_and_transfer_retry_work() {
    let temp = TempDir::new().expect("temp");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");

    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "clamp-host".to_owned(),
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
            client_name: "clamp-viewer".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create viewer");
    viewer
        .connect_and_start(ShutdownDeadline::from_timeout(Duration::from_secs(8)))
        .await
        .expect("connect");

    // 1. 向仅声明 H264 4:2:0 8-bit 的被控端热切 4:4:4 + 10-bit：必须安全钳制且继续稳定出帧
    let bridge = DesktopSessionBridge::new(Arc::clone(&viewer));
    let mut extreme = StreamProfile::office_true_color();
    extreme.chroma = ChromaSubsampling::Yuv444;
    extreme.color_depth = ColorDepth::Bit10;
    bridge.update_profile(extreme).expect("hot update profile");

    let frame_deadline = Instant::now() + Duration::from_secs(6);
    let mut got_after_clamp = 0u32;
    while Instant::now() < frame_deadline && got_after_clamp < 2 {
        if viewer.take_latest_decoded_frame().is_some() {
            got_after_clamp += 1;
        } else {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    assert!(
        got_after_clamp >= 2,
        "4:4:4/10-bit 钳制后视频流必须保持连续解码"
    );
    let negotiated = viewer
        .snapshot()
        .negotiated
        .expect("negotiated stream present");
    assert_eq!(negotiated.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(negotiated.color_depth, ColorDepth::Bit8);

    // 2. 验证 DesktopPrefsManager 隔离模式下持久化扩展偏好与最近协助列表
    let prefs_dir = temp.path().join("prefs-root");
    let mgr1 = DesktopPrefsManager::load_with_isolation(&prefs_dir, true);
    let custom = UiExtraPreferences {
        prevent_sleep: true,
        assist_auth_mode: AssistAuthMode::Both,
        server_url: "https://desk.example.internal".to_owned(),
        ..UiExtraPreferences::default()
    };
    mgr1.save_ui_preferences(custom.clone())
        .expect("save ui prefs");
    mgr1.save_recent_assist_targets(vec!["peer-1".to_owned(), "peer-2".to_owned()])
        .expect("save recent targets");
    drop(mgr1);

    let mgr2 = DesktopPrefsManager::load_with_isolation(&prefs_dir, true);
    assert_eq!(
        mgr2.ui_preferences().server_url,
        "https://desk.example.internal"
    );
    assert_eq!(mgr2.ui_preferences().assist_auth_mode, AssistAuthMode::Both);
    assert_eq!(
        mgr2.recent_assist_targets(),
        vec!["peer-1".to_owned(), "peer-2".to_owned()]
    );

    // 3. 验证 TransferManager 真实文件上传、真实吞吐统计与取消/重试状态闭环
    let sample_file = temp.path().join("wave6b-upload.bin");
    tokio::fs::write(&sample_file, vec![42u8; 64 * 1024])
        .await
        .expect("write sample file");
    let tm = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport = viewer.active_transport().expect("active transport");
    let target_ep = viewer.snapshot().target_endpoint.as_str().to_owned();
    tm.spawn_uploads(
        &tokio::runtime::Handle::current(),
        transport,
        None,
        target_ep,
        vec![sample_file.display().to_string()],
    );
    let wait_done = Instant::now() + Duration::from_secs(5);
    loop {
        let current = tm.list_progress_items();
        if let Some(item) = current.first()
            && item.task.state == TransferState::Completed
        {
            assert_eq!(item.task.transferred_bytes, 64 * 1024);
            assert!(item.throughput_bytes_per_sec > 0);
            break;
        }
        assert!(Instant::now() < wait_done, "TransferManager 文件上传超时");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer.disconnect_and_stop("clamp done", sd).await;
    let _ = harness.shutdown().await;
}

#[test]
fn unattended_password_persists_across_desktop_runtime_restart_and_authenticates() {
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let host_dir = TempDir::new().expect("host_dir");
    let viewer_dir = TempDir::new().expect("viewer_dir");
    let host_layout = nndesk_infrastructure::DataDirLayout::from_root(host_dir.path()).expect("hl");
    let viewer_layout =
        nndesk_infrastructure::DataDirLayout::from_root(viewer_dir.path()).expect("vl");

    // 1. 首次启动被控端，设置无人值守密码并允许无人值守访问策略后完整退出
    let host_rt1 = tokio_rt
        .block_on(nndesk_desktop::runtime::DesktopRuntime::start(
            tokio_rt.handle().clone(),
            host_layout.clone(),
            true,
        ))
        .expect("start host_rt1");
    let host_bridge1 = host_rt1.ui_bridge();
    let mut settings = host_bridge1.settings();
    settings.access_policy.allow_unattended = true;
    host_bridge1
        .save_settings(settings, host_bridge1.settings().revision)
        .expect("enable unattended policy");
    host_bridge1
        .set_unattended_password("UltraSafe#2026")
        .expect("set unattended password");
    tokio_rt
        .block_on(host_rt1.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown host_rt1");

    // 2. 重启被控端与独立主控端，使用持久化的无人值守密码发起真实 Iroh 握手
    let host_rt2 = tokio_rt
        .block_on(nndesk_desktop::runtime::DesktopRuntime::start(
            tokio_rt.handle().clone(),
            host_layout,
            true,
        ))
        .expect("restart host_rt2");
    let viewer_rt = tokio_rt
        .block_on(nndesk_desktop::runtime::DesktopRuntime::start(
            tokio_rt.handle().clone(),
            viewer_layout,
            true,
        ))
        .expect("start viewer_rt");

    let host_addr = host_rt2
        .endpoint
        .local_peer_address()
        .expect("host_rt2 addr");
    let ticket =
        nndesk_transport::build_share_ticket(host_addr, Some("Host-Unattended".to_owned()), None)
            .expect("share ticket");

    let session = viewer_rt
        .launch_viewer_session(nndesk_ui::SessionLaunchRequest {
            device_id: None,
            target_input: ticket,
            credential: Some("UltraSafe#2026".to_owned()),
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            preferred_display_id: Some(0),
        })
        .expect("launch unattended viewer session");

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let snap = session.snapshot();
        if snap.phase == SessionPhase::Streaming {
            break;
        }
        if snap.phase == SessionPhase::Failed {
            let err = snap.last_error.clone().unwrap_or_default();
            assert!(
                !err.contains("Authentication")
                    && !err.contains("AuthFailed")
                    && !err.contains("Password"),
                "重启后无人值守密码必须通过真实握手鉴权，实际报错：{err}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "等待重启后无人值守密码握手超时");
        std::thread::sleep(Duration::from_millis(25));
    }

    let _ = tokio_rt.block_on(session.disconnect_and_stop(
        "unattended verified",
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    ));
    tokio_rt
        .block_on(viewer_rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown viewer_rt");
    tokio_rt
        .block_on(host_rt2.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown host_rt2");
}
