//! 账号同步同账号免密握手与 Plane 3 TCP 端口转发环回测试子集。
//! @author kongweiguang

use super::*;

#[test]
fn account_http_sync_vault_restore_and_same_account_pinless_handshake() {
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let (server_url, server_state, server_task) = tokio_rt.block_on(spawn_mock_nndesk_server());

    let dir_a = TempDir::new().expect("dir_a");
    let dir_b = TempDir::new().expect("dir_b");
    let layout_a = DataDirLayout::from_root(dir_a.path()).expect("layout_a");
    let layout_b = DataDirLayout::from_root(dir_b.path()).expect("layout_b");

    let node_a = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout_a.clone(),
            true,
        ))
        .expect("start node_a");
    let node_b = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout_b,
            true,
        ))
        .expect("start node_b");

    let bridge_a = node_a.ui_bridge();
    let bridge_b = node_b.ui_bridge();

    // 1. 探测自建服务器健康接口
    let probe = bridge_a
        .test_server_connection(&server_url)
        .expect("probe server health");
    assert!(probe.relay_status.contains("registration mode: open"));

    // 2. 节点 A 注册账号，节点 B 登录同账号并拉取双端设备清单
    let snap_a = bridge_a
        .register_account(&server_url, "alice", "strong-pass-99", None)
        .expect("node_a register");
    assert!(snap_a.signed_in);
    assert_eq!(snap_a.username.as_deref(), Some("alice"));

    let snap_b = bridge_b
        .login_account(&server_url, "alice", "strong-pass-99")
        .expect("node_b login");
    assert!(snap_b.signed_in);
    let synced_a = bridge_a.sync_account_devices().expect("node_a sync");
    assert_eq!(synced_a, 2, "同账号两台在线设备必须双向同步完成");

    // 3. 验证节点 A 已自动把节点 B 注入同账号免 PIN 信任白名单（允许同账号免密控制默认开启）
    let ep_a = node_a.endpoint.local_endpoint_id();
    let ep_b = node_b.endpoint.local_endpoint_id();
    assert!(
        node_a
            .host_orchestrator
            .access_policy()
            .trusted_peers
            .iter()
            .any(|tp| tp.peer_endpoint == ep_b && !tp.revoked),
        "登录同账号后被控端必须将同账号对端节点注入 TrustedPeer 白名单"
    );

    // 4. 节点 B 对同步来的节点 A 执行无 PIN（credential: None）一键连接，验证直通 Streaming，
    //    同时核验本机自身节点不会被写入本地设备簿，且 RegisterDeviceRequest.favorite=None 时序列化省略该字段。
    let reg_json = serde_json::to_value(nndesk_desktop::server_client::RegisterDeviceRequest {
        endpoint_id: ep_b.as_str().to_owned(),
        name: "Self-Node".to_owned(),
        os: "windows".to_owned(),
        role: None,
        favorite: None,
        wol_mac: None,
        wol_broadcast: None,
        relay_url: None,
        direct_addrs: Vec::new(),
    })
    .expect("serialize RegisterDeviceRequest");
    assert!(
        reg_json.get("favorite").is_none(),
        "注册设备时 favorite=None 必须省略字段以免覆写云端已收藏状态"
    );

    let devs_b = bridge_b.devices();
    assert!(
        !devs_b.iter().any(|d| d.endpoint_id == ep_b),
        "云端同步列表必须自动剔除本机自身节点，避免设备簿出现连接自己的无效项"
    );
    let target_dev = devs_b
        .iter()
        .find(|d| d.endpoint_id == ep_a)
        .expect("node_b should have synced node_a device");
    assert_eq!(
        target_dev.status,
        DeviceStatus::Online,
        "云端在线状态必须映射到 SQLite 设备快照"
    );

    let session = node_b
        .launch_viewer_session(SessionLaunchRequest {
            device_id: Some(target_dev.id),
            target_input: ep_a.as_str().to_owned(),
            credential: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            preferred_display_id: Some(0),
        })
        .expect("launch pinless same-account session");

    // 仅验证同账号免 PIN 握手成功（离开 Handshaking/Authenticating 进入 Streaming 或被控无采集器环境返回 Failed 但绝非 AuthFailed）
    let wait_deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let snap = session.snapshot();
        if snap.phase == SessionPhase::Streaming {
            break;
        }
        if snap.phase == SessionPhase::Failed {
            let err = snap.last_error.clone().unwrap_or_default();
            assert!(
                !err.contains("Authentication") && !err.contains("AuthFailed"),
                "同账号免 PIN 建链不得因鉴权失败被拒绝：{err}"
            );
            break;
        }
        assert!(Instant::now() < wait_deadline, "同账号免 PIN 握手超时");
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = tokio_rt.block_on(session.disconnect_and_stop(
        "pinless verified",
        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
    ));

    // 5. 本地重命名触发服务端 PATCH 同步
    bridge_b
        .rename_device(target_dev.id, "Studio-Node-A".to_owned())
        .expect("rename synced device");
    let patch_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let patched = server_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .patched_names
            .iter()
            .any(|(ep, name)| ep == ep_a.as_str() && name == "Studio-Node-A");
        if patched {
            break;
        }
        assert!(
            Instant::now() < patch_deadline,
            "重命名设备未异步 PATCH 至自建服务器"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 6. 重启节点 A，验证从加密 Vault 自动恢复已登录会话，再退出登录清空会话
    tokio_rt
        .block_on(node_a.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown node_a");
    let node_a_restarted = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout_a,
            true,
        ))
        .expect("restart node_a");
    let bridge_a2 = node_a_restarted.ui_bridge();
    let restore_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snap = bridge_a2.account_snapshot();
        if snap.signed_in && snap.username.as_deref() == Some("alice") {
            break;
        }
        assert!(
            Instant::now() < restore_deadline,
            "重启后未从加密 Vault 自动恢复账号会话：{snap:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    bridge_a2.logout_account().expect("logout node_a");
    assert!(!bridge_a2.account_snapshot().signed_in);

    tokio_rt
        .block_on(node_a_restarted.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown node_a_restarted");
    tokio_rt
        .block_on(node_b.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown node_b");
    server_task.abort();
}

#[tokio::test]
async fn plane3_tcp_port_forward_end_to_end_roundtrip() {
    let temp = TempDir::new().expect("temp");
    let harness = setup_real_host(temp.path().join("downloads"), AccessPolicy::default()).await;
    let host_addr = harness.host_ep.local_peer_address().expect("host addr");

    // 1. 启动被控端本地真实 TCP Echo 目标服务
    let echo_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind echo server");
    let echo_port = echo_listener.local_addr().expect("echo addr").port();
    let echo_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = echo_listener.accept().await {
            let mut buf = [0u8; 1024];
            while let Ok(n) = sock.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if sock.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    });

    // 2. 建立真实双端 Iroh 会话
    let viewer = LiveViewerSession::create(ViewerSessionInit {
        device_name: "pf-host".to_owned(),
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
            client_name: "pf-viewer".to_owned(),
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
        .expect("viewer connect");
    assert_eq!(snap.phase, SessionPhase::Streaming);

    // 3. 探测可用本地端口并启动 Plane 3 TCP 端口映射隧道
    let free_port = {
        let probe = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("probe free port");
        probe.local_addr().expect("probe addr").port()
    };
    let rule = PortMappingRule {
        id: Uuid::new_v4(),
        name: "Echo-Tunnel".to_owned(),
        protocol: PortProtocol::Tcp,
        direction: PortForwardDirection::LocalToRemote,
        bind_host: "127.0.0.1".to_owned(),
        bind_port: free_port,
        target_host: "127.0.0.1".to_owned(),
        target_port: echo_port,
        enabled: true,
    };
    let pf_runtime = PortForwardRuntime::new();
    let transport = viewer.active_transport().expect("active transport");
    let _first_bound = pf_runtime
        .start_tcp_forward(rule.clone(), Arc::clone(&transport))
        .await
        .expect("start tcp port forward");
    // 原地同 rule_id 复用同一本地端口重启监听必须先释放旧端口再绑定，绝不报 EADDRINUSE。
    let bound_addr = pf_runtime
        .start_tcp_forward(rule, transport)
        .await
        .expect("rebind same rule_id and local port without EADDRINUSE");

    // 4. 连接主控端本地映射端口并完成端到端全双工字节往返校验
    let mut client = TcpStream::connect(bound_addr)
        .await
        .expect("connect mapped local tcp port");
    let message = b"nndesk-plane3-tcp-port-forward-ok";
    client.write_all(message).await.expect("write tunnel");
    let mut echoed = vec![0u8; message.len()];
    tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
        .await
        .expect("tunnel read timeout")
        .expect("tunnel read bytes");
    assert_eq!(echoed, message);
    drop(client);

    let sd = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    pf_runtime.shutdown_all().await;
    let _ = viewer.disconnect_and_stop("pf done", sd).await;
    echo_task.abort();
    let _ = harness.shutdown().await;
}

#[test]
fn invite_registration_policy_probe_and_structured_error_closure() {
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let (server_url, server_state, server_task) = tokio_rt.block_on(spawn_mock_nndesk_server());
    {
        let mut st = server_state.lock().unwrap_or_else(|p| p.into_inner());
        st.registration_mode = "invite".to_owned();
        st.invite_code = Some("INV-2026".to_owned());
    }
    let dir = TempDir::new().expect("dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let node = tokio_rt
        .block_on(DesktopRuntime::start(
            tokio_rt.handle().clone(),
            layout,
            true,
        ))
        .expect("start node");
    let bridge = node.ui_bridge();

    // 1. 只读策略探测返回 invite，不修改设置修订号也不改变登录态。
    let before_settings = bridge.settings();
    let probe = bridge
        .probe_server_registration_policy(&server_url)
        .expect("probe invite policy");
    assert_eq!(probe.registration_mode, RegistrationMode::Invite);
    assert!(!probe.embedded_relay_enabled);
    assert_eq!(bridge.settings().revision, before_settings.revision);
    assert!(!bridge.account_snapshot().signed_in);

    // 2. 缺邀请码/错邀请码返回稳定结构化分类，绝不暴露原始 forbidden 死胡同。
    let missing = bridge
        .register_account(&server_url, "carol", "strong-pass-99", None)
        .expect_err("missing invite must fail");
    assert_eq!(missing.kind, RegistrationErrorKind::InviteCodeInvalid);
    assert_eq!(missing.kind.as_wire(), "invite_code_invalid");
    assert!(missing.message.contains("邀请码"), "err={missing}");
    assert!(!missing.message.contains("(forbidden)"), "err={missing}");

    let wrong = bridge
        .register_account(&server_url, "carol", "strong-pass-99", Some("WRONG"))
        .expect_err("wrong invite must fail");
    assert_eq!(wrong.kind, RegistrationErrorKind::InviteCodeInvalid);

    // 旧版无错误码的 403 文本仍在基础设施边界识别，UI 只收到稳定分类。
    {
        let mut st = server_state.lock().unwrap_or_else(|p| p.into_inner());
        st.legacy_registration_error = true;
    }
    let legacy = bridge
        .register_account(&server_url, "carol", "strong-pass-99", None)
        .expect_err("legacy invite error must fail");
    assert_eq!(legacy.kind, RegistrationErrorKind::InviteCodeInvalid);
    {
        let mut st = server_state.lock().unwrap_or_else(|p| p.into_inner());
        st.legacy_registration_error = false;
    }

    // 3. 正确邀请码（自动裁剪首尾空白）完成注册并登录。
    let snap = bridge
        .register_account(&server_url, "carol", "strong-pass-99", Some(" INV-2026 "))
        .expect("invite registration succeeds");
    assert!(snap.signed_in);
    assert_eq!(snap.username.as_deref(), Some("carol"));
    bridge.logout_account().expect("logout");

    // 4. 切换为 closed 后探测与注册均给出明确注册已关闭提示。
    {
        let mut st = server_state.lock().unwrap_or_else(|p| p.into_inner());
        st.registration_mode = "closed".to_owned();
    }
    let closed_probe = bridge
        .probe_server_registration_policy(&server_url)
        .expect("probe closed policy");
    assert_eq!(closed_probe.registration_mode, RegistrationMode::Closed);
    {
        let mut st = server_state.lock().unwrap_or_else(|p| p.into_inner());
        st.legacy_registration_error = true;
    }
    let legacy_closed = bridge
        .register_account(&server_url, "dave", "strong-pass-99", None)
        .expect_err("legacy closed registration must fail");
    assert_eq!(
        legacy_closed.kind,
        RegistrationErrorKind::RegistrationClosed
    );
    {
        let mut st = server_state.lock().unwrap_or_else(|p| p.into_inner());
        st.legacy_registration_error = false;
    }
    let closed = bridge
        .register_account(&server_url, "dave", "strong-pass-99", None)
        .expect_err("closed registration must fail");
    assert_eq!(closed.kind, RegistrationErrorKind::RegistrationClosed);
    assert_eq!(closed.kind.as_wire(), "registration_closed");
    assert!(closed.message.contains("注册已关闭"));

    tokio_rt
        .block_on(node.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))))
        .expect("shutdown node");
    server_task.abort();
}
