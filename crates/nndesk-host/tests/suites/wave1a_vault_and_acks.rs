//! Wave 1A 无人值守 Vault 鉴权、显示拓扑同步与 SystemControlAck 测试子集。
//! @author kongweiguang

use super::*;

/// 验证无人值守 Vault 密钥启动加载、`AssistAuthMode::UnattendedOnly` 严格阻断 PIN、
/// `HostInfo` 下发、`UpdateProfile` 回发 `NegotiateStream`、虚拟屏同步 `injector.update_displays` 与全量 `SystemControlAck`。
#[tokio::test]
async fn headless_host_unattended_vault_auth_host_info_virtual_display_and_acks() -> TestResult {
    let tmp = TempDirGuard::new("vault-ack")?;
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf())?;
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x88u8; 32]));

    // 预先开启设置中的 `allow_unattended` 并写入无人值守挑战密钥至加密 Vault，
    // 模拟桌面端或运维配置无人值守密码后由无头服务重启自动恢复。
    let settings_store = TomlSettingsStore::from_layout(&layout);
    let mut settings = AppSettings::default();
    settings.access_policy.allow_unattended = true;
    settings_store
        .save_if_revision_matches(&settings, 0)
        .await?;

    let vault = EncryptedSecretVault::new(layout.vault_path(), master_key.clone());
    let unattended_secret = b"super-secret-unattended-key-2026".to_vec();
    vault
        .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, &unattended_secret)
        .await?;

    let vdisp = Arc::new(MockVirtualDisplay::default());
    let injector_log = Arc::new(Mutex::new(Vec::<Vec<DisplayInfo>>::new()));
    // 令 `PrivacyScreen` 模拟失败以同时验证真实 `accepted: true` 与 `accepted: false` 两条 Ack 分支。
    let sys_backend = Arc::new(ConfigurableSystemControlBackend::new(true));
    let sys_adapter = SystemControlAdapter::with_backend(sys_backend);

    let declared_caps = HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: true,
        supports_host_mute: true,
        supports_virtual_display: true,
        supports_ctrl_alt_del: true,
        supports_system_audio: false,
        supports_clipboard: true,
        missing_permissions: vec!["privacy_driver".to_owned()],
        ..HostPlatformCapabilities::default()
    };

    let host = HeadlessHostRuntime::start(
        &tokio::runtime::Handle::current(),
        build_test_host_config(
            layout,
            master_key,
            Arc::clone(&vdisp),
            sys_adapter,
            Arc::clone(&injector_log),
            Some(AssistAuthMode::UnattendedOnly),
            Some(declared_caps.clone()),
        ),
    )
    .await?;

    assert!(host.unattended_secret_loaded());
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::UnattendedOnly);
    assert_eq!(host.platform_capabilities(), declared_caps);

    let host_id = host.local_endpoint_id();
    let pin = host.initial_pin().to_owned();
    let host_addr = host.endpoint().local_peer_address()?;

    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let mut profile = StreamProfile::balanced();
    profile.preferred_codec = VideoCodecKind::H264;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::H264];

    // 1. `UnattendedOnly` 模式下尝试使用临时 PIN 登录必须被明确拒绝。
    let pin_viewer = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    let pin_attempt = pin_viewer
        .connect(
            ViewerConnectRequest {
                target: host_addr.clone(),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: profile.clone(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: caps.clone(),
                client_name: "Pin-Attempt".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await;
    assert!(
        pin_attempt.is_err(),
        "UnattendedOnly 模式绝不能允许临时 PIN 绕过登录"
    );

    // 2. 使用 Vault 恢复的无人值守挑战密钥登录必须成功，且快照携带真实 `remote_capabilities`。
    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_id,
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    let snapshot = viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: profile.clone(),
                auth_method: AuthMethod::UnattendedPassword,
                credential: unattended_secret,
                capabilities: caps,
                client_name: "Unattended-Viewer".to_owned(),
                client_os: DeviceOs::Linux,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await?;
    assert_eq!(snapshot.remote_capabilities, Some(declared_caps));
    assert!(snapshot.remote_os.is_some());

    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后必须持有活跃传输句柄")?;

    // 3. 发送 `UpdateProfile`（请求对端不支持的 4:4:4 + 30fps）：被控端应按交集钳制为 4:2:0 并回发 `NegotiateStream`。
    let mut updated_profile = profile;
    updated_profile.chroma = ChromaSubsampling::Yuv444;
    updated_profile.color_depth = ColorDepth::Bit10;
    updated_profile.target_fps = 30;
    transport
        .send_control(&ControlMessage::UpdateProfile(updated_profile))
        .await?;
    let re_negotiated = wait_for_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::NegotiateStream(neg) => Some(neg),
        _ => None,
    })
    .await?;
    assert_eq!(re_negotiated.selected_codec, VideoCodecKind::H264);
    assert_eq!(re_negotiated.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(re_negotiated.color_depth, ColorDepth::Bit8);
    assert_eq!(re_negotiated.target_fps, 30);

    // 4. 发送 `RequestVirtualDisplay`：必须推送含虚拟屏的新 `DisplayTopology`、回发 `SystemControlAck(VirtualDisplay, true)`
    //    并同步调用 `injector.update_displays`。
    transport
        .send_control(&ControlMessage::RequestVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: true,
        })
        .await?;
    let mut got_vdisp_topology = None;
    let mut got_vdisp_ack = None;
    let vd_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < vd_deadline && (got_vdisp_topology.is_none() || got_vdisp_ack.is_none())
    {
        let remain = vd_deadline.saturating_duration_since(Instant::now());
        if let Ok(Ok(Some(msg))) = tokio::time::timeout(remain, transport.recv_control()).await {
            match msg {
                ControlMessage::DisplayTopology(list) => got_vdisp_topology = Some(list),
                ControlMessage::SystemControlAck {
                    action: SystemControlKind::VirtualDisplay,
                    accepted,
                    detail,
                } => got_vdisp_ack = Some((accepted, detail)),
                _ => {}
            }
        }
    }
    let topo = got_vdisp_topology.ok_or("未收到虚拟显示器新 DisplayTopology")?;
    assert!(
        topo.iter()
            .any(|d| d.is_virtual && d.width == 1920 && d.height == 1080)
    );
    assert_eq!(got_vdisp_ack, Some((true, None)));
    {
        let logged = injector_log.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            logged.iter().any(|list| list.iter().any(|d| d.is_virtual)),
            "激活虚拟屏后必须同步调用 injector.update_displays"
        );
    }

    // 4.1 回归校验：`DetachVirtualDisplay` 失败与成功路径均回发独立的 `SystemControlKind::DetachVirtualDisplay`（绝不误归为 `VirtualDisplay`）。
    transport
        .send_control(&ControlMessage::DetachVirtualDisplay { display_id: 999 })
        .await?;
    let detach_fail_ack = wait_for_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::DetachVirtualDisplay,
            accepted,
            detail,
        } => Some((accepted, detail)),
        _ => None,
    })
    .await?;
    assert!(!detach_fail_ack.0);
    assert!(detach_fail_ack.1.is_some());

    let active_virtual_id = topo
        .iter()
        .find(|d| d.is_virtual)
        .map(|d| d.id)
        .ok_or("拓扑中必须存在刚创建的虚拟屏")?;
    transport
        .send_control(&ControlMessage::DetachVirtualDisplay {
            display_id: active_virtual_id,
        })
        .await?;
    let detach_ok_ack = wait_for_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::DetachVirtualDisplay,
            accepted,
            detail,
        } => Some((accepted, detail)),
        _ => None,
    })
    .await?;
    assert_eq!(detach_ok_ack, (true, None));

    // 5. 发送 `RestoreDisplays`：推送恢复后拓扑并回发 `SystemControlAck(RestoreDisplays, true)`。
    transport
        .send_control(&ControlMessage::RestoreDisplays)
        .await?;
    let restore_ack = wait_for_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::RestoreDisplays,
            accepted,
            detail,
        } => Some((accepted, detail)),
        _ => None,
    })
    .await?;
    assert_eq!(restore_ack, (true, None));
    assert!(vdisp.restore_calls.load(Ordering::SeqCst) >= 1);

    // 6. 发送四类系统控制动作，验证全量真实 `SystemControlAck`（成功返回 true，失败返回 false + 非空 detail）。
    transport
        .send_control(&ControlMessage::LockRemoteInput { locked: true })
        .await?;
    transport
        .send_control(&ControlMessage::MuteHostAudio { muted: true })
        .await?;
    transport
        .send_control(&ControlMessage::PowerAction(RemotePowerAction::LockScreen))
        .await?;
    transport
        .send_control(&ControlMessage::PrivacyScreen { enabled: true })
        .await?;

    let mut acks = Vec::new();
    let ack_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < ack_deadline && acks.len() < 4 {
        let remain = ack_deadline.saturating_duration_since(Instant::now());
        if let Ok(Ok(Some(ControlMessage::SystemControlAck {
            action,
            accepted,
            detail,
        }))) = tokio::time::timeout(remain, transport.recv_control()).await
        {
            acks.push((action, accepted, detail));
        }
    }
    assert!(
        acks.iter()
            .any(|(a, ok, _)| *a == SystemControlKind::LockRemoteInput && *ok)
    );
    assert!(
        acks.iter()
            .any(|(a, ok, _)| *a == SystemControlKind::MuteHostAudio && *ok)
    );
    assert!(acks.iter().any(|(a, ok, _)| {
        *a == SystemControlKind::PowerAction(RemotePowerAction::LockScreen) && *ok
    }));
    assert!(acks.iter().any(|(a, ok, detail)| {
        *a == SystemControlKind::PrivacyScreen && !*ok && detail.is_some()
    }));

    let _ = transport
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    Ok(())
}
