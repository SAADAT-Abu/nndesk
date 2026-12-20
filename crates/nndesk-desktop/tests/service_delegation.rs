//! 桌面端系统服务委派模式（`ServiceHostClient`）、双身份 `{V, H}` 过滤与种子推导一致性的隔离回归测试。
//!
//! @author kongweiguang

use std::time::Duration;

#[cfg(windows)]
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crossbeam_channel::unbounded;
use nndesk_application::ports::transport::TransportEndpoint;
use nndesk_desktop::service_host_client::ServiceHostClient;
use nndesk_domain::{AccessMode, DeviceOs, EndpointIdentity, SessionId};
use nndesk_infrastructure::{
    HostIncomingControllerDto, HostServiceSnapshot, endpoint_id_from_ed25519_seed,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};

#[tokio::test]
async fn ed25519_seed_derivation_matches_iroh_endpoint_identity_exactly() {
    let seed = [0x3Cu8; 32];
    let derived = endpoint_id_from_ed25519_seed(&seed).expect("derive endpoint id");
    let ep = IrohTransportEndpoint::bind(EndpointConfig::loopback().with_secret_key(seed))
        .await
        .expect("bind loopback endpoint");
    assert_eq!(derived, ep.local_endpoint_id());
    ep.shutdown(std::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown endpoint");
}

#[tokio::test]
async fn service_host_client_optimistic_disconnect_and_snapshot_accessors() {
    let host_ep = EndpointIdentity::parse("c".repeat(64)).expect("host ep");
    let peer_ep = EndpointIdentity::parse("d".repeat(64)).expect("peer ep");
    let sid = SessionId::new();
    let snap = HostServiceSnapshot {
        config_revision: None,
        endpoint_id: host_ep.clone(),
        direct_addrs: vec!["192.168.1.20:51234".to_owned()],
        relay_url: Some("https://relay.example.com".to_owned()),
        relay_connected: true,
        observed_public_addrs: 1,
        relay_last_error: None,
        host_name: "Office-PC".to_owned(),
        current_pin: "135790".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: vec![HostIncomingControllerDto {
            session_id: sid,
            peer_endpoint: peer_ep.clone(),
            client_name: "iPad".to_owned(),
            client_os: DeviceOs::MacOs,
            access_mode: AccessMode::FullControl,
            same_account: true,
            connected_secs: 45,
        }],
        hardware_codec: None,
        assist_auth_mode: None,
        allow_same_account: None,
        unattended_password_configured: None,
    };
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        r"\\.\pipe\nndesk-unused-test-pipe".to_owned(),
        tokio::runtime::Handle::current(),
        snap,
        tx,
    );

    assert_eq!(client.endpoint_id(), host_ep);
    assert_eq!(client.temporary_pin(), "135790");
    assert_eq!(
        client.peer_address().direct_addrs,
        vec!["192.168.1.20:51234"]
    );
    assert_eq!(client.incoming_controllers().len(), 1);
    assert_eq!(client.incoming_controllers()[0].peer_endpoint, peer_ep);

    // 0ms 乐观标记踢出后立即从快照中剔除，防止双击重复报错
    assert!(client.mark_session_disconnecting(sid));
    assert!(client.incoming_controllers().is_empty());
    assert!(!client.mark_session_disconnecting(SessionId::new()));
}

#[cfg(windows)]
#[tokio::test]
async fn service_host_client_routes_rotate_pin_update_config_and_clear_cloud_over_named_pipe() {
    use nndesk_infrastructure::{
        HostServiceConfigPatch, HostServiceRequest, HostServiceResponse,
        create_host_control_pipe_server, read_host_ipc_frame, verify_host_control_pipe_client,
        write_host_ipc_frame,
    };

    let pipe_name = format!(r"\\.\pipe\nndesk-test-desktop-svc-{}", uuid::Uuid::new_v4());
    let host_ep = EndpointIdentity::parse("e".repeat(64)).expect("host ep");
    let initial_snap = HostServiceSnapshot {
        config_revision: None,
        endpoint_id: host_ep,
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Workstation".to_owned(),
        current_pin: "111111".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: Vec::new(),
        hardware_codec: None,
        assist_auth_mode: None,
        allow_same_account: None,
        unattended_password_configured: None,
    };

    let pipe_for_srv = pipe_name.clone();
    // P2-04：通过 oneshot 显式等待首个管道创建就绪，消除固定 sleep 竞争。
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let mut ready_tx = Some(ready_tx);
    let mut snapshot_for_srv = initial_snap.clone();
    let srv = tokio::spawn(async move {
        let mut received = Vec::new();
        for expected_idx in 0..4 {
            let mut server = create_host_control_pipe_server(&pipe_for_srv, expected_idx == 0)
                .expect("create pipe");
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(());
            }
            server.connect().await.expect("connect");
            verify_host_control_pipe_client(&server, true).expect("verify client");
            let req: HostServiceRequest = read_host_ipc_frame(&mut server)
                .await
                .expect("read req")
                .expect("some req");
            let resp = match &req {
                HostServiceRequest::RotatePin => HostServiceResponse::PinRotated {
                    pin: "998877".to_owned(),
                },
                HostServiceRequest::UpdateConfig(patch) => {
                    if let Some(name) = &patch.device_name {
                        snapshot_for_srv.host_name = name.clone();
                    }
                    HostServiceResponse::Ok
                }
                HostServiceRequest::GetSnapshot => {
                    HostServiceResponse::Snapshot(Box::new(snapshot_for_srv.clone()))
                }
                HostServiceRequest::ClearCloudSession => HostServiceResponse::Ok,
                other => panic!("unexpected req #{expected_idx}: {other:?}"),
            };
            received.push(req);
            write_host_ipc_frame(&mut server, &resp)
                .await
                .expect("write resp");
        }
        received
    });

    ready_rx.await.expect("server pipe ready");
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name,
        tokio::runtime::Handle::current(),
        initial_snap,
        tx,
    );

    let rotated = client.rotate_pin().await.expect("rotate pin");
    assert_eq!(rotated, "998877");
    assert_eq!(client.temporary_pin(), "998877");

    client
        .update_config(HostServiceConfigPatch {
            device_name: Some("Renamed-PC".to_owned()),
            ..HostServiceConfigPatch::default()
        })
        .await
        .expect("update config");

    client
        .clear_cloud_session()
        .await
        .expect("clear cloud session");

    let recorded = srv.await.expect("join server");
    assert!(matches!(recorded[0], HostServiceRequest::RotatePin));
    assert!(matches!(recorded[1], HostServiceRequest::UpdateConfig(_)));
    assert!(matches!(recorded[2], HostServiceRequest::GetSnapshot));
    assert!(matches!(recorded[3], HostServiceRequest::ClearCloudSession));
}

#[test]
fn host_service_state_maps_cleanly_to_ui_snapshot() {
    use nndesk_desktop::ui_bridge::map_host_service_state_to_snapshot;
    use nndesk_infrastructure::HostServiceRuntimeState;

    let unsupported =
        map_host_service_state_to_snapshot(HostServiceRuntimeState::Unsupported, false);
    assert!(!unsupported.supported);
    assert!(!unsupported.installed);
    assert!(!unsupported.running);

    let not_installed =
        map_host_service_state_to_snapshot(HostServiceRuntimeState::NotInstalled, false);
    assert!(not_installed.supported);
    assert!(!not_installed.installed);
    assert!(!not_installed.running);

    let stopped = map_host_service_state_to_snapshot(HostServiceRuntimeState::Stopped, false);
    assert!(stopped.supported);
    assert!(stopped.installed);
    assert!(!stopped.running);
    assert!(!stopped.stopping);

    let running = map_host_service_state_to_snapshot(HostServiceRuntimeState::Running, true);
    assert!(running.supported);
    assert!(running.installed);
    assert!(running.running);
    assert!(running.delegated_active);
    assert!(running.ipc_online);
    assert!(!running.starting);
    assert!(!running.stopping);

    let starting = map_host_service_state_to_snapshot(HostServiceRuntimeState::StartPending, true);
    assert!(starting.running);
    assert!(starting.starting);
    assert!(!starting.stopping);
    assert!(!starting.ipc_online);

    // 停用过渡态（StopPending）必须显式置位 stopping，同时保持 installed=true 与 running=false。
    let stopping = map_host_service_state_to_snapshot(HostServiceRuntimeState::StopPending, true);
    assert!(stopping.supported);
    assert!(stopping.installed);
    assert!(!stopping.running);
    assert!(stopping.stopping);
    assert!(!stopping.starting);
    assert!(!stopping.ipc_online);
}

#[cfg(windows)]
fn test_codec_snapshot(
    mode: nndesk_infrastructure::HostHardwareCodecModeDto,
    user_enabled: bool,
    hw_encoder: bool,
) -> HostServiceSnapshot {
    HostServiceSnapshot {
        config_revision: None,
        endpoint_id: EndpointIdentity::parse("f".repeat(64)).expect("endpoint"),
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Codec-Host".to_owned(),
        current_pin: "246810".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: Vec::new(),
        hardware_codec: Some(nndesk_infrastructure::HostHardwareCodecDto {
            mode,
            user_enabled,
            hw_encoder,
            fault_code_hex: None,
            fault_stage: None,
            fault_reason: None,
            fault_recorded_at_unix: None,
            freshly_tripped_fault: false,
            platform_unsupported: None,
        }),
        assist_auth_mode: None,
        allow_same_account: None,
        unattended_password_configured: None,
    }
}

#[cfg(windows)]
#[tokio::test]
async fn service_host_client_codec_only_snapshot_diff_notifies_console() {
    use nndesk_desktop::runtime::WindowCommand;
    use nndesk_infrastructure::{
        HostHardwareCodecModeDto, HostServiceRequest, HostServiceResponse,
        create_host_control_pipe_server, read_host_ipc_frame, verify_host_control_pipe_client,
        write_host_ipc_frame,
    };

    let pipe_name = format!(r"\\.\pipe\nndesk-test-codec-diff-{}", uuid::Uuid::new_v4());
    let initial = test_codec_snapshot(HostHardwareCodecModeDto::Active, true, true);
    let mut updated = initial.clone();
    updated.hardware_codec = Some(nndesk_infrastructure::HostHardwareCodecDto {
        mode: HostHardwareCodecModeDto::SoftwareOnlyNoHardware,
        user_enabled: true,
        hw_encoder: false,
        fault_code_hex: None,
        fault_stage: None,
        fault_reason: None,
        fault_recorded_at_unix: None,
        freshly_tripped_fault: false,
        platform_unsupported: None,
    });
    let (tx, rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial,
        tx,
    );

    // P2-04：通过 oneshot 显式等待首个管道创建就绪，消除固定 sleep 竞争。
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn({
        let pipe_for_srv = pipe_name.clone();
        let updated_for_srv = updated.clone();
        async move {
            let mut server = create_host_control_pipe_server(&pipe_for_srv, true).expect("pipe");
            let _ = ready_tx.send(());
            server.connect().await.expect("connect");
            verify_host_control_pipe_client(&server, true).expect("verify");
            let req: HostServiceRequest = read_host_ipc_frame(&mut server)
                .await
                .expect("read")
                .expect("some");
            assert_eq!(req, HostServiceRequest::GetSnapshot);
            write_host_ipc_frame(
                &mut server,
                &HostServiceResponse::Snapshot(Box::new(updated_for_srv)),
            )
            .await
            .expect("write");
        }
    });
    ready_rx.await.expect("server pipe ready");
    assert!(client.refresh_snapshot_now().await);
    server.await.expect("server");

    let commands: Vec<_> = rx.try_iter().collect();
    assert!(
        commands
            .iter()
            .any(|cmd| matches!(cmd, WindowCommand::RefreshConsoleSnapshots)),
        "仅 hardware_codec DTO 变化也必须触发控制台快照刷新"
    );
    assert_eq!(client.snapshot().hardware_codec, updated.hardware_codec);
}

#[cfg(windows)]
#[tokio::test]
async fn service_host_client_disconnect_and_reconnect_flip_notifications() {
    use nndesk_desktop::runtime::WindowCommand;
    use nndesk_infrastructure::{
        HostHardwareCodecModeDto, HostServiceRequest, HostServiceResponse,
        create_host_control_pipe_server, read_host_ipc_frame, verify_host_control_pipe_client,
        write_host_ipc_frame,
    };

    let pipe_name = format!(r"\\.\pipe\nndesk-test-reconnect-{}", uuid::Uuid::new_v4());
    let initial = test_codec_snapshot(HostHardwareCodecModeDto::Active, true, true);
    let (tx, rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial.clone(),
        tx,
    );
    assert!(client.is_online());
    // 尚无服务端监听同一命名管道 -> 首次刷新失败翻转在线态为离线并通知控制台。
    assert!(!client.refresh_snapshot_now().await);
    assert!(!client.is_online());
    let offline_commands: Vec<_> = rx.try_iter().collect();
    assert!(
        offline_commands
            .iter()
            .any(|cmd| matches!(cmd, WindowCommand::RefreshConsoleSnapshots)),
        "断开连接翻转必须通知控制台刷新"
    );

    // P2-04：通过 oneshot 显式等待首个管道创建就绪，消除固定 sleep 竞争。
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn({
        let pipe_for_srv = pipe_name.clone();
        let snap = initial.clone();
        async move {
            let mut server = create_host_control_pipe_server(&pipe_for_srv, true).expect("pipe");
            let _ = ready_tx.send(());
            server.connect().await.expect("connect");
            verify_host_control_pipe_client(&server, true).expect("verify");
            let req: HostServiceRequest = read_host_ipc_frame(&mut server)
                .await
                .expect("read")
                .expect("some");
            assert_eq!(req, HostServiceRequest::GetSnapshot);
            write_host_ipc_frame(&mut server, &HostServiceResponse::Snapshot(Box::new(snap)))
                .await
                .expect("write");
        }
    });
    ready_rx.await.expect("server pipe ready");
    assert!(client.refresh_snapshot_now().await);
    assert!(client.is_online());
    server.await.expect("server");
    let online_commands: Vec<_> = rx.try_iter().collect();
    assert!(
        online_commands
            .iter()
            .any(|cmd| matches!(cmd, WindowCommand::RefreshConsoleSnapshots)),
        "恢复连接翻转必须通知控制台刷新"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn service_host_client_reprobe_await_refreshes_snapshot_immediately() {
    use nndesk_infrastructure::{
        HostHardwareCodecModeDto, HostServiceRequest, HostServiceResponse,
        create_host_control_pipe_server, read_host_ipc_frame, verify_host_control_pipe_client,
        write_host_ipc_frame,
    };

    let pipe_name = format!(r"\\.\pipe\nndesk-test-reprobe-{}", uuid::Uuid::new_v4());
    let initial = test_codec_snapshot(HostHardwareCodecModeDto::Active, true, false);
    let mut updated = initial.clone();
    updated.hardware_codec = Some(nndesk_infrastructure::HostHardwareCodecDto {
        mode: HostHardwareCodecModeDto::Active,
        user_enabled: true,
        hw_encoder: true,
        fault_code_hex: None,
        fault_stage: None,
        fault_reason: None,
        fault_recorded_at_unix: None,
        freshly_tripped_fault: false,
        platform_unsupported: None,
    });
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial,
        tx,
    );
    let updated_for_srv = updated.clone();
    // P2-04：通过 oneshot 显式等待首个管道创建就绪，消除固定 sleep 竞争。
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let mut ready_tx = Some(ready_tx);
    let server = tokio::spawn({
        let pipe_for_srv = pipe_name.clone();
        async move {
            let mut recorded = Vec::new();
            for idx in 0..2 {
                let mut server =
                    create_host_control_pipe_server(&pipe_for_srv, idx == 0).expect("pipe");
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(());
                }
                server.connect().await.expect("connect");
                verify_host_control_pipe_client(&server, true).expect("verify");
                let req: HostServiceRequest = read_host_ipc_frame(&mut server)
                    .await
                    .expect("read")
                    .expect("some");
                let resp = match &req {
                    HostServiceRequest::ReprobeHardwareCodecs => HostServiceResponse::Ok,
                    HostServiceRequest::GetSnapshot => {
                        HostServiceResponse::Snapshot(Box::new(updated_for_srv.clone()))
                    }
                    other => panic!("unexpected request: {other:?}"),
                };
                recorded.push(req);
                write_host_ipc_frame(&mut server, &resp)
                    .await
                    .expect("write");
            }
            recorded
        }
    });
    ready_rx.await.expect("server pipe ready");
    let snap = client
        .reprobe_hardware_codecs_await()
        .await
        .expect("reprobe await");
    let recorded = server.await.expect("server");
    assert!(matches!(
        recorded[0],
        HostServiceRequest::ReprobeHardwareCodecs
    ));
    assert!(matches!(recorded[1], HostServiceRequest::GetSnapshot));
    assert_eq!(snap.hardware_codec, updated.hardware_codec);
    assert_eq!(client.snapshot().hardware_codec, updated.hardware_codec);
}

#[cfg(windows)]
#[tokio::test]
async fn service_host_client_sync_preference_await_updates_snapshot() {
    use nndesk_infrastructure::{
        HostServiceRequest, HostServiceResponse, create_host_control_pipe_server,
        read_host_ipc_frame, verify_host_control_pipe_client, write_host_ipc_frame,
    };

    let pipe_name = format!(r"\\.\pipe\nndesk-test-sync-pref-{}", uuid::Uuid::new_v4());
    let initial = test_codec_snapshot(
        nndesk_infrastructure::HostHardwareCodecModeDto::Active,
        true,
        true,
    );
    let mut updated = initial.clone();
    updated.hardware_codec = Some(nndesk_infrastructure::HostHardwareCodecDto {
        mode: nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByUser,
        user_enabled: false,
        hw_encoder: false,
        fault_code_hex: None,
        fault_stage: None,
        fault_reason: None,
        fault_recorded_at_unix: None,
        freshly_tripped_fault: false,
        platform_unsupported: None,
    });
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial,
        tx,
    );
    let updated_for_srv = updated.clone();
    // P2-04：通过 oneshot 显式等待首个管道创建就绪，消除固定 sleep 竞争。
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let mut ready_tx = Some(ready_tx);
    let server = tokio::spawn({
        let pipe_for_srv = pipe_name.clone();
        async move {
            for idx in 0..2 {
                let mut server =
                    create_host_control_pipe_server(&pipe_for_srv, idx == 0).expect("pipe");
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(());
                }
                server.connect().await.expect("connect");
                verify_host_control_pipe_client(&server, true).expect("verify");
                let req: HostServiceRequest = read_host_ipc_frame(&mut server)
                    .await
                    .expect("read")
                    .expect("some");
                let resp = match &req {
                    HostServiceRequest::UpdateConfig(patch) => {
                        assert_eq!(patch.hardware_codec_enabled, Some(false));
                        HostServiceResponse::Ok
                    }
                    HostServiceRequest::GetSnapshot => {
                        HostServiceResponse::Snapshot(Box::new(updated_for_srv.clone()))
                    }
                    other => panic!("unexpected request: {other:?}"),
                };
                write_host_ipc_frame(&mut server, &resp)
                    .await
                    .expect("write");
            }
        }
    });
    ready_rx.await.expect("server pipe ready");
    let snap = client
        .sync_hardware_codec_preference_await(false)
        .await
        .expect("sync pref await");
    server.await.expect("server");
    assert_eq!(snap.hardware_codec, updated.hardware_codec);
    assert_eq!(client.snapshot().hardware_codec, updated.hardware_codec);
}

#[cfg(windows)]
#[tokio::test]
async fn service_host_client_late_connect_reconciles_desired_codec_preference() {
    use nndesk_desktop::runtime::WindowCommand;
    use nndesk_infrastructure::{
        HostHardwareCodecModeDto, HostServiceRequest, HostServiceResponse,
        create_host_control_pipe_server, read_host_ipc_frame, verify_host_control_pipe_client,
        write_host_ipc_frame,
    };

    let pipe_name = format!(r"\\.\pipe\nndesk-test-late-online-{}", uuid::Uuid::new_v4());
    let initial = test_codec_snapshot(HostHardwareCodecModeDto::Active, true, true);
    let mut updated = initial.clone();
    updated.hardware_codec = Some(nndesk_infrastructure::HostHardwareCodecDto {
        mode: HostHardwareCodecModeDto::DisabledByUser,
        user_enabled: false,
        hw_encoder: false,
        fault_code_hex: None,
        fault_stage: None,
        fault_reason: None,
        fault_recorded_at_unix: None,
        freshly_tripped_fault: false,
        platform_unsupported: None,
    });
    let (tx, rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial.clone(),
        tx,
    );
    // 服务尚未上线：同步失败但必须记录期望偏好并翻转离线态。
    assert!(
        client
            .sync_hardware_codec_preference_await(false)
            .await
            .is_err()
    );
    assert!(!client.is_online());
    assert!(
        rx.try_iter()
            .any(|cmd| matches!(cmd, WindowCommand::RefreshConsoleSnapshots))
    );

    // P2-04：通过 oneshot 显式等待首个管道创建就绪，消除固定 sleep 竞争。
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let mut ready_tx = Some(ready_tx);
    let server = tokio::spawn({
        let pipe_for_srv = pipe_name.clone();
        let initial_for_srv = initial.clone();
        let updated_for_srv = updated.clone();
        async move {
            let mut recorded = Vec::new();
            for idx in 0..3 {
                let mut server =
                    create_host_control_pipe_server(&pipe_for_srv, idx == 0).expect("pipe");
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(());
                }
                server.connect().await.expect("connect");
                verify_host_control_pipe_client(&server, true).expect("verify");
                let req: HostServiceRequest = read_host_ipc_frame(&mut server)
                    .await
                    .expect("read")
                    .expect("some");
                let resp = match (&req, idx) {
                    (HostServiceRequest::GetSnapshot, 0) => {
                        HostServiceResponse::Snapshot(Box::new(initial_for_srv.clone()))
                    }
                    (HostServiceRequest::UpdateConfig(patch), 1) => {
                        assert_eq!(patch.hardware_codec_enabled, Some(false));
                        HostServiceResponse::Ok
                    }
                    (HostServiceRequest::GetSnapshot, 2) => {
                        HostServiceResponse::Snapshot(Box::new(updated_for_srv.clone()))
                    }
                    (other, _) => panic!("unexpected request #{idx}: {other:?}"),
                };
                recorded.push(req);
                write_host_ipc_frame(&mut server, &resp)
                    .await
                    .expect("write");
            }
            recorded
        }
    });
    ready_rx.await.expect("server pipe ready");
    assert!(client.refresh_snapshot_now().await);
    let recorded = server.await.expect("server");
    assert!(matches!(recorded[0], HostServiceRequest::GetSnapshot));
    match &recorded[1] {
        HostServiceRequest::UpdateConfig(patch) => {
            assert_eq!(patch.hardware_codec_enabled, Some(false));
        }
        other => panic!("expected UpdateConfig reconcile, got {other:?}"),
    }
    assert!(matches!(recorded[2], HostServiceRequest::GetSnapshot));
    assert!(client.is_online());
    assert_eq!(client.snapshot().hardware_codec, updated.hardware_codec);
}

#[cfg(windows)]
fn legacy_snapshot() -> HostServiceSnapshot {
    HostServiceSnapshot {
        config_revision: None,
        endpoint_id: EndpointIdentity::parse("c".repeat(64)).expect("endpoint"),
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Legacy-Host".to_owned(),
        current_pin: "111111".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: Vec::new(),
        hardware_codec: None,
        assist_auth_mode: None,
        allow_same_account: None,
        unattended_password_configured: None,
    }
}

#[cfg(windows)]
fn spawn_pipe_responder<F, Fut>(
    pipe_name: String,
    handler: F,
) -> (
    tokio_util::sync::CancellationToken,
    tokio::task::JoinHandle<()>,
)
where
    F: Fn(nndesk_infrastructure::HostServiceRequest) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Option<nndesk_infrastructure::HostServiceResponse>>
        + Send
        + 'static,
{
    use nndesk_infrastructure::{
        HostServiceRequest, create_host_control_pipe_server, read_host_ipc_frame,
        verify_host_control_pipe_client, write_host_ipc_frame,
    };
    use tokio_util::sync::CancellationToken;

    let cancel = CancellationToken::new();
    let cancel_loop = cancel.clone();
    let handler = Arc::new(handler);
    // 首个管道实例同步创建完成，避免测试刚启动服务端就立刻轮询时因尚未绑定出现偶发连接失败。
    let first_server = create_host_control_pipe_server(&pipe_name, true).expect("create test pipe");
    let join = tokio::spawn(async move {
        let mut pending_server = Some(first_server);
        let mut tasks = Vec::new();
        loop {
            if cancel_loop.is_cancelled() {
                break;
            }
            let mut server = match pending_server.take() {
                Some(server) => server,
                None => match create_host_control_pipe_server(&pipe_name, false) {
                    Ok(server) => server,
                    Err(_) => {
                        tokio::task::yield_now().await;
                        continue;
                    }
                },
            };
            tokio::select! {
                _ = cancel_loop.cancelled() => break,
                result = server.connect() => {
                    if result.is_err() {
                        continue;
                    }
                }
            }
            if verify_host_control_pipe_client(&server, true).is_err() {
                continue;
            }
            let Ok(Some(request)) = read_host_ipc_frame::<_, HostServiceRequest>(&mut server).await
            else {
                continue;
            };
            let handler = Arc::clone(&handler);
            tasks.push(tokio::spawn(async move {
                if let Some(response) = handler(request).await {
                    let _ = write_host_ipc_frame(&mut server, &response).await;
                }
            }));
        }
        for task in tasks {
            let _ = task.await;
        }
    });
    (cancel, join)
}

#[cfg(windows)]
async fn stop_pipe_responder(
    cancel: tokio_util::sync::CancellationToken,
    join: tokio::task::JoinHandle<()>,
) {
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), join).await;
}

#[cfg(windows)]
#[tokio::test]
async fn legacy_online_service_reconciles_once_across_multiple_polls() {
    use nndesk_infrastructure::{HostServiceRequest, HostServiceResponse};

    let pipe_name = format!(r"\\.\pipe\nndesk-test-legacy-once-{}", uuid::Uuid::new_v4());
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        legacy_snapshot(),
        tx,
    );
    assert!(
        client
            .sync_hardware_codec_preference_await(true)
            .await
            .is_err()
    );
    assert!(!client.is_online());

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_server = Arc::clone(&recorded);
    let snapshot_for_server = legacy_snapshot();
    let (cancel, join) = spawn_pipe_responder(pipe_name, move |request| {
        recorded_server
            .lock()
            .expect("record")
            .push(request.clone());
        let response = match request {
            HostServiceRequest::GetSnapshot => {
                HostServiceResponse::Snapshot(Box::new(snapshot_for_server.clone()))
            }
            HostServiceRequest::UpdateConfig(patch) => {
                assert_eq!(patch.hardware_codec_enabled, Some(true));
                HostServiceResponse::Ok
            }
            other => panic!("unexpected request: {other:?}"),
        };
        async move { Some(response) }
    });

    for _ in 0..3 {
        assert!(client.refresh_snapshot_now().await);
    }
    stop_pipe_responder(cancel, join).await;

    let seen = recorded.lock().expect("record").clone();
    let updates = seen
        .iter()
        .filter(|request| matches!(request, HostServiceRequest::UpdateConfig(_)))
        .count();
    assert_eq!(
        updates, 1,
        "旧版服务每次连接/偏好最多补同步一次，实际请求：{seen:?}"
    );
    assert_eq!(
        seen.iter()
            .filter(|request| matches!(request, HostServiceRequest::GetSnapshot))
            .count(),
        4,
        "3 次轮询加 1 次首次对账回读，后续仅只读 GetSnapshot"
    );
    assert!(client.is_online());
}

#[cfg(windows)]
#[tokio::test]
async fn modern_degraded_service_with_matching_pref_emits_zero_reconcile_writes() {
    use nndesk_infrastructure::{
        HostHardwareCodecModeDto, HostServiceRequest, HostServiceResponse,
    };

    for mode in [
        HostHardwareCodecModeDto::DisabledByEnvOrCli,
        HostHardwareCodecModeDto::DriverFaultFallback,
        HostHardwareCodecModeDto::ProbeUnavailable,
    ] {
        let pipe_name = format!(
            r"\\.\pipe\nndesk-test-degraded-zero-{}",
            uuid::Uuid::new_v4()
        );
        let snapshot = test_codec_snapshot(mode, true, false);
        let (tx, _rx) = unbounded();
        let client = ServiceHostClient::from_test_snapshot(
            pipe_name.clone(),
            tokio::runtime::Handle::current(),
            snapshot.clone(),
            tx,
        );
        assert!(
            client
                .sync_hardware_codec_preference_await(true)
                .await
                .is_err()
        );

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_server = Arc::clone(&recorded);
        let snapshot_for_server = snapshot.clone();
        let (cancel, join) = spawn_pipe_responder(pipe_name, move |request| {
            recorded_server
                .lock()
                .expect("record")
                .push(request.clone());
            let response = match request {
                HostServiceRequest::GetSnapshot => {
                    HostServiceResponse::Snapshot(Box::new(snapshot_for_server.clone()))
                }
                HostServiceRequest::UpdateConfig(_) => {
                    panic!("degraded service with matching user_enabled must not get UpdateConfig")
                }
                other => panic!("unexpected request: {other:?}"),
            };
            async move { Some(response) }
        });

        for _ in 0..3 {
            assert!(client.refresh_snapshot_now().await);
        }
        stop_pipe_responder(cancel, join).await;
        let seen = recorded.lock().expect("record").clone();
        assert_eq!(
            seen.len(),
            3,
            "mode={mode:?} 只允许 3 次只读 GetSnapshot，实得 {seen:?}"
        );
        assert!(
            seen.iter()
                .all(|request| matches!(request, HostServiceRequest::GetSnapshot)),
            "mode={mode:?} 必须零 UpdateConfig 写入，实得 {seen:?}"
        );
    }
}

#[cfg(windows)]
#[tokio::test]
async fn failed_reconciliation_backs_off_instead_of_spamming_every_poll() {
    use nndesk_infrastructure::{HostServiceRequest, HostServiceResponse};

    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-reconcile-backoff-{}",
        uuid::Uuid::new_v4()
    );
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        legacy_snapshot(),
        tx,
    );
    assert!(
        client
            .sync_hardware_codec_preference_await(true)
            .await
            .is_err()
    );

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_server = Arc::clone(&recorded);
    let snapshot_for_server = legacy_snapshot();
    let (cancel, join) = spawn_pipe_responder(pipe_name, move |request| {
        recorded_server
            .lock()
            .expect("record")
            .push(request.clone());
        let response = match request {
            HostServiceRequest::GetSnapshot => {
                HostServiceResponse::Snapshot(Box::new(snapshot_for_server.clone()))
            }
            HostServiceRequest::UpdateConfig(_) => HostServiceResponse::Error {
                message: "模拟服务端拒绝".to_owned(),
            },
            other => panic!("unexpected request: {other:?}"),
        };
        async move { Some(response) }
    });

    for _ in 0..4 {
        assert!(client.refresh_snapshot_now().await);
    }
    stop_pipe_responder(cancel, join).await;

    let seen = recorded.lock().expect("record").clone();
    let update_count = seen
        .iter()
        .filter(|request| matches!(request, HostServiceRequest::UpdateConfig(_)))
        .count();
    assert_eq!(
        update_count, 1,
        "失败对账必须进入退避，不得在 4 次快速轮询中重复写配置：{seen:?}"
    );
    assert_eq!(
        seen.iter()
            .filter(|request| matches!(request, HostServiceRequest::GetSnapshot))
            .count(),
        4
    );
}

#[cfg(windows)]
#[tokio::test]
async fn stale_poll_response_and_stale_offline_error_cannot_overwrite_newer_mutation() {
    use nndesk_infrastructure::{
        HostHardwareCodecModeDto, HostServiceRequest, HostServiceResponse,
    };
    use tokio::sync::Notify;

    // 阶段 A：延迟的旧 GetSnapshot 响应不得覆盖已完成硬件偏好同步的新快照。
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-stale-snapshot-{}",
        uuid::Uuid::new_v4()
    );
    let old_snapshot = test_codec_snapshot(HostHardwareCodecModeDto::Active, true, true);
    let mut new_snapshot =
        test_codec_snapshot(HostHardwareCodecModeDto::DisabledByUser, false, false);
    new_snapshot.current_pin = "222222".to_owned();
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        old_snapshot.clone(),
        tx,
    );
    let poll_received = Arc::new(Notify::new());
    let release_poll = Arc::new(Notify::new());
    let first_get = Arc::new(AtomicBool::new(false));
    let old_for_server = old_snapshot.clone();
    let new_for_server = new_snapshot.clone();
    let poll_received_server = Arc::clone(&poll_received);
    let release_poll_server = Arc::clone(&release_poll);
    let (cancel, join) = spawn_pipe_responder(pipe_name, move |request| {
        let first_get = Arc::clone(&first_get);
        let poll_received = Arc::clone(&poll_received_server);
        let release_poll = Arc::clone(&release_poll_server);
        let old_snapshot = old_for_server.clone();
        let new_snapshot = new_for_server.clone();
        async move {
            match request {
                HostServiceRequest::GetSnapshot => {
                    if !first_get.swap(true, Ordering::SeqCst) {
                        poll_received.notify_one();
                        release_poll.notified().await;
                        Some(HostServiceResponse::Snapshot(Box::new(old_snapshot)))
                    } else {
                        Some(HostServiceResponse::Snapshot(Box::new(new_snapshot)))
                    }
                }
                HostServiceRequest::UpdateConfig(_) => Some(HostServiceResponse::Ok),
                other => panic!("unexpected request: {other:?}"),
            }
        }
    });
    let poll_client = Arc::clone(&client);
    let poll_task = tokio::spawn(async move { poll_client.refresh_snapshot_now().await });
    tokio::time::timeout(Duration::from_secs(3), poll_received.notified())
        .await
        .expect("poll request reaches server");
    let synced = client
        .sync_hardware_codec_preference_await(false)
        .await
        .expect("newer mutation completes");
    assert_eq!(synced.current_pin, "222222");
    assert_eq!(synced.hardware_codec, new_snapshot.hardware_codec);
    release_poll.notify_one();
    assert!(poll_task.await.expect("poll task"));
    let after_poll = client.snapshot();
    assert_eq!(after_poll.current_pin, "222222");
    assert_eq!(after_poll.hardware_codec, new_snapshot.hardware_codec);
    stop_pipe_responder(cancel, join).await;

    // 阶段 B：延迟的旧 GetSnapshot 失败不得把已完成新变更的客户端翻转为离线。
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-stale-offline-{}",
        uuid::Uuid::new_v4()
    );
    let old_snapshot = test_codec_snapshot(HostHardwareCodecModeDto::Active, true, true);
    let mut new_snapshot =
        test_codec_snapshot(HostHardwareCodecModeDto::DisabledByUser, false, false);
    new_snapshot.current_pin = "444444".to_owned();
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        old_snapshot,
        tx,
    );
    let poll_received = Arc::new(Notify::new());
    let release_offline = Arc::new(Notify::new());
    let first_get = Arc::new(AtomicBool::new(false));
    let new_for_server = new_snapshot.clone();
    let poll_received_server = Arc::clone(&poll_received);
    let release_offline_server = Arc::clone(&release_offline);
    let (cancel, join) = spawn_pipe_responder(pipe_name, move |request| {
        let first_get = Arc::clone(&first_get);
        let poll_received = Arc::clone(&poll_received_server);
        let release_offline = Arc::clone(&release_offline_server);
        let new_snapshot = new_for_server.clone();
        async move {
            match request {
                HostServiceRequest::GetSnapshot => {
                    if !first_get.swap(true, Ordering::SeqCst) {
                        poll_received.notify_one();
                        release_offline.notified().await;
                        None
                    } else {
                        Some(HostServiceResponse::Snapshot(Box::new(new_snapshot)))
                    }
                }
                HostServiceRequest::UpdateConfig(_) => Some(HostServiceResponse::Ok),
                other => panic!("unexpected request: {other:?}"),
            }
        }
    });
    let poll_client = Arc::clone(&client);
    let poll_task = tokio::spawn(async move { poll_client.refresh_snapshot_now().await });
    tokio::time::timeout(Duration::from_secs(3), poll_received.notified())
        .await
        .expect("stale poll request reaches server");
    client
        .sync_hardware_codec_preference_await(false)
        .await
        .expect("newer mutation completes");
    release_offline.notify_one();
    assert!(
        !poll_task.await.expect("poll task"),
        "延迟旧轮询因服务端断开而收到错误"
    );
    assert!(
        client.is_online(),
        "旧轮询错误不得在新变更已推进快照代次后翻转离线态"
    );
    assert!(!client.connection_failed());
    assert_eq!(client.snapshot().current_pin, "444444");
    assert_eq!(
        client.snapshot().hardware_codec,
        new_snapshot.hardware_codec
    );
    stop_pipe_responder(cancel, join).await;
}

#[cfg(windows)]
#[tokio::test]
async fn overlapping_retry_and_adopt_are_serialized_and_carry_latest_hardware_pref() {
    use nndesk_infrastructure::{
        HostHardwareCodecModeDto, HostServiceAdoptPayload, HostServiceConfigPatch,
        HostServiceRequest, HostServiceResponse, encode_host_secret_b64,
    };
    use tokio::sync::Notify;

    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-overlap-adopt-{}",
        uuid::Uuid::new_v4()
    );
    let mut initial = legacy_snapshot();
    initial.identity_adopted = false;
    let mut updated = test_codec_snapshot(HostHardwareCodecModeDto::DisabledByUser, false, false);
    updated.identity_adopted = true;
    updated.endpoint_id = initial.endpoint_id.clone();
    updated.current_pin = "343434".to_owned();

    let payload = HostServiceAdoptPayload {
        node_seed_b64: encode_host_secret_b64(&[0x11u8; 32]),
        config: HostServiceConfigPatch {
            hardware_codec_enabled: Some(true),
            ..HostServiceConfigPatch::default()
        },
    };
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot_with_pending_adopt(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial.clone(),
        payload,
        Some(false),
        tx,
    );

    let first_snapshot_seen = Arc::new(Notify::new());
    let release_first_snapshot = Arc::new(Notify::new());
    let second_snapshot_served = Arc::new(Notify::new());
    let first_get = Arc::new(AtomicBool::new(false));
    let second_get = Arc::new(AtomicBool::new(false));
    let adopt_count = Arc::new(AtomicUsize::new(0));
    let adopt_prefs = Arc::new(Mutex::new(Vec::new()));

    let initial_for_server = initial.clone();
    let updated_for_server = updated.clone();
    let first_seen_for_server = Arc::clone(&first_snapshot_seen);
    let release_first_for_server = Arc::clone(&release_first_snapshot);
    let second_served_for_server = Arc::clone(&second_snapshot_served);
    let adopt_count_for_server = Arc::clone(&adopt_count);
    let adopt_prefs_for_server = Arc::clone(&adopt_prefs);
    let (cancel, join) = spawn_pipe_responder(pipe_name, move |request| {
        let first_get = Arc::clone(&first_get);
        let second_get = Arc::clone(&second_get);
        let first_snapshot_seen = Arc::clone(&first_seen_for_server);
        let release_first_snapshot = Arc::clone(&release_first_for_server);
        let second_snapshot_served = Arc::clone(&second_served_for_server);
        let adopt_count = Arc::clone(&adopt_count_for_server);
        let adopt_prefs = Arc::clone(&adopt_prefs_for_server);
        let initial = initial_for_server.clone();
        let updated = updated_for_server.clone();
        async move {
            match request {
                HostServiceRequest::GetSnapshot => {
                    if !first_get.swap(true, Ordering::SeqCst) {
                        first_snapshot_seen.notify_one();
                        release_first_snapshot.notified().await;
                        Some(HostServiceResponse::Snapshot(Box::new(initial)))
                    } else if !second_get.swap(true, Ordering::SeqCst) {
                        second_snapshot_served.notify_one();
                        Some(HostServiceResponse::Snapshot(Box::new(initial)))
                    } else {
                        Some(HostServiceResponse::Snapshot(Box::new(updated)))
                    }
                }
                HostServiceRequest::AdoptAndSync(payload) => {
                    adopt_count.fetch_add(1, Ordering::SeqCst);
                    adopt_prefs
                        .lock()
                        .expect("adopt prefs")
                        .push(payload.config.hardware_codec_enabled);
                    Some(HostServiceResponse::Snapshot(Box::new(updated)))
                }
                HostServiceRequest::UpdateConfig(_) => Some(HostServiceResponse::Ok),
                other => panic!("unexpected request: {other:?}"),
            }
        }
    });

    let retry_client = Arc::clone(&client);
    let retry_task = tokio::spawn(async move { retry_client.retry_connect_await().await });
    tokio::time::timeout(Duration::from_secs(3), first_snapshot_seen.notified())
        .await
        .expect("retry GetSnapshot reaches server");

    let poll_client = Arc::clone(&client);
    let poll_task = tokio::spawn(async move { poll_client.refresh_snapshot_now().await });
    tokio::time::timeout(Duration::from_secs(3), second_snapshot_served.notified())
        .await
        .expect("poll GetSnapshot reaches server");
    assert!(poll_task.await.expect("poll task"));
    assert_eq!(
        adopt_count.load(Ordering::SeqCst),
        0,
        "重试持有 mutation_lock 时轮询不得并发重复发送 AdoptAndSync"
    );

    release_first_snapshot.notify_one();
    let returned = tokio::time::timeout(Duration::from_secs(3), retry_task)
        .await
        .expect("retry task finishes")
        .expect("retry task join")
        .expect("retry connect succeeds");
    assert!(returned.identity_adopted);
    assert_eq!(returned.current_pin, "343434");
    assert_eq!(returned.hardware_codec, updated.hardware_codec);
    assert_eq!(
        adopt_count.load(Ordering::SeqCst),
        1,
        "重叠重试与轮询只允许发出一次 AdoptAndSync"
    );
    assert_eq!(
        *adopt_prefs.lock().expect("adopt prefs"),
        vec![Some(false)],
        "发送 AdoptAndSync 前必须刷新为最新期望硬件偏好"
    );
    stop_pipe_responder(cancel, join).await;
}

/// 回归：`await_hardware_codec_probe_await` 发出 `AwaitHardwareCodecProbe` 后刷新最新权威快照，
/// 且兼容旧版服务返回错误响应而不使开启操作失败。
#[cfg(windows)]
#[tokio::test]
async fn await_hardware_codec_probe_await_refreshes_snapshot_and_tolerates_legacy_error() {
    use nndesk_infrastructure::{
        HostHardwareCodecModeDto, HostServiceRequest, HostServiceResponse,
    };

    let pipe_name = format!(r"\\.\pipe\nndesk-test-await-probe-{}", uuid::Uuid::new_v4());
    let initial = test_codec_snapshot(
        HostHardwareCodecModeDto::SoftwareOnlyNoHardware,
        true,
        false,
    );
    let updated = test_codec_snapshot(HostHardwareCodecModeDto::Active, true, true);
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial,
        tx,
    );

    let updated_for_srv = updated.clone();
    let await_calls = Arc::new(AtomicUsize::new(0));
    let await_calls_srv = Arc::clone(&await_calls);
    let (cancel, join) = spawn_pipe_responder(pipe_name, move |req| {
        let updated = updated_for_srv.clone();
        let await_calls = Arc::clone(&await_calls_srv);
        async move {
            match req {
                HostServiceRequest::AwaitHardwareCodecProbe => {
                    if await_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        Some(HostServiceResponse::Ok)
                    } else {
                        Some(HostServiceResponse::Error {
                            message: "legacy unsupported op".to_owned(),
                        })
                    }
                }
                HostServiceRequest::GetSnapshot => {
                    Some(HostServiceResponse::Snapshot(Box::new(updated)))
                }
                other => panic!("unexpected request: {other:?}"),
            }
        }
    });

    let snap = client
        .await_hardware_codec_probe_await()
        .await
        .expect("modern daemon await probe ok");
    assert_eq!(snap.hardware_codec, updated.hardware_codec);
    assert_eq!(client.snapshot().hardware_codec, updated.hardware_codec);

    let snap_legacy = client
        .await_hardware_codec_probe_await()
        .await
        .expect("legacy error must still fall back to snapshot refresh");
    assert_eq!(snap_legacy.hardware_codec, updated.hardware_codec);
    stop_pipe_responder(cancel, join).await;
}

/// 回归：`clear_cloud_session` 必须串行获取 `mutation_lock`，不与在途重测或收敛并发交错写管道。
#[cfg(windows)]
#[tokio::test]
async fn clear_cloud_session_acquires_mutation_lock_before_ipc() {
    use nndesk_infrastructure::{
        HostHardwareCodecModeDto, HostServiceRequest, HostServiceResponse,
    };
    use tokio::sync::Notify;

    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-clear-cloud-lock-{}",
        uuid::Uuid::new_v4()
    );
    let snap = test_codec_snapshot(HostHardwareCodecModeDto::Active, true, true);
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        snap.clone(),
        tx,
    );

    let reprobe_entered = Arc::new(Notify::new());
    let release_reprobe = Arc::new(Notify::new());
    let seen_order = Arc::new(Mutex::new(Vec::new()));
    let reprobe_entered_srv = Arc::clone(&reprobe_entered);
    let release_reprobe_srv = Arc::clone(&release_reprobe);
    let seen_order_srv = Arc::clone(&seen_order);
    let snap_srv = snap;
    let (cancel, join) = spawn_pipe_responder(pipe_name, move |req| {
        let reprobe_entered = Arc::clone(&reprobe_entered_srv);
        let release_reprobe = Arc::clone(&release_reprobe_srv);
        let seen_order = Arc::clone(&seen_order_srv);
        let snap = snap_srv.clone();
        async move {
            match req {
                HostServiceRequest::ReprobeHardwareCodecs => {
                    seen_order.lock().expect("order").push("reprobe");
                    reprobe_entered.notify_one();
                    release_reprobe.notified().await;
                    Some(HostServiceResponse::Ok)
                }
                HostServiceRequest::GetSnapshot => {
                    Some(HostServiceResponse::Snapshot(Box::new(snap)))
                }
                HostServiceRequest::UpdateConfig(_) => Some(HostServiceResponse::Ok),
                HostServiceRequest::ClearCloudSession => {
                    seen_order
                        .lock()
                        .expect("order")
                        .push("clear_cloud_session");
                    Some(HostServiceResponse::Ok)
                }
                other => panic!("unexpected request: {other:?}"),
            }
        }
    });

    let reprobe_client = Arc::clone(&client);
    let reprobe_task =
        tokio::spawn(async move { reprobe_client.reprobe_hardware_codecs_await().await });
    tokio::time::timeout(Duration::from_secs(3), reprobe_entered.notified())
        .await
        .expect("reprobe reaches server");

    let clear_client = Arc::clone(&client);
    let clear_task = tokio::spawn(async move { clear_client.clear_cloud_session().await });
    tokio::task::yield_now().await;
    assert_eq!(
        *seen_order.lock().expect("order"),
        vec!["reprobe"],
        "mutation_lock 持有期间 clear_cloud_session 不得越过锁并发发送 IPC"
    );

    release_reprobe.notify_one();
    reprobe_task
        .await
        .expect("reprobe join")
        .expect("reprobe ok");
    clear_task.await.expect("clear join").expect("clear ok");
    assert_eq!(
        *seen_order.lock().expect("order"),
        vec!["reprobe", "clear_cloud_session"]
    );
    stop_pipe_responder(cancel, join).await;
}
