//! 桌面端系统服务委派模式（`ServiceHostClient`）、双身份 `{V, H}` 过滤与种子推导一致性的隔离回归测试。
//!
//! @author kongweiguang

use std::time::Duration;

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
    };

    let pipe_for_srv = pipe_name.clone();
    let srv = tokio::spawn(async move {
        let mut received = Vec::new();
        for expected_idx in 0..3 {
            let mut server = create_host_control_pipe_server(&pipe_for_srv, expected_idx == 0)
                .expect("create pipe");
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
                HostServiceRequest::UpdateConfig(_) | HostServiceRequest::ClearCloudSession => {
                    HostServiceResponse::Ok
                }
                other => panic!("unexpected req #{expected_idx}: {other:?}"),
            };
            received.push(req);
            write_host_ipc_frame(&mut server, &resp)
                .await
                .expect("write resp");
        }
        received
    });

    tokio::time::sleep(Duration::from_millis(60)).await;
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
    assert!(matches!(recorded[2], HostServiceRequest::ClearCloudSession));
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

    let running = map_host_service_state_to_snapshot(HostServiceRuntimeState::Running, true);
    assert!(running.supported);
    assert!(running.installed);
    assert!(running.running);
    assert!(running.delegated_active);
    assert!(running.ipc_online);
    assert!(!running.starting);

    let starting = map_host_service_state_to_snapshot(HostServiceRuntimeState::StartPending, true);
    assert!(starting.running);
    assert!(starting.starting);
    assert!(!starting.ipc_online);
}

#[cfg(windows)]
fn test_codec_snapshot(
    mode: nndesk_infrastructure::HostHardwareCodecModeDto,
    user_enabled: bool,
    hw_encoder: bool,
) -> HostServiceSnapshot {
    HostServiceSnapshot {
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
        }),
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
    });
    let (tx, rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial,
        tx,
    );

    let server = tokio::spawn({
        let pipe_for_srv = pipe_name.clone();
        let updated_for_srv = updated.clone();
        async move {
            let mut server = create_host_control_pipe_server(&pipe_for_srv, true).expect("pipe");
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
    tokio::time::sleep(Duration::from_millis(80)).await;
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

    let server = tokio::spawn({
        let pipe_for_srv = pipe_name.clone();
        let snap = initial.clone();
        async move {
            let mut server = create_host_control_pipe_server(&pipe_for_srv, true).expect("pipe");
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
    tokio::time::sleep(Duration::from_millis(80)).await;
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
    });
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial,
        tx,
    );
    let updated_for_srv = updated.clone();
    let server = tokio::spawn({
        let pipe_for_srv = pipe_name.clone();
        async move {
            let mut recorded = Vec::new();
            for idx in 0..2 {
                let mut server =
                    create_host_control_pipe_server(&pipe_for_srv, idx == 0).expect("pipe");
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
    tokio::time::sleep(Duration::from_millis(80)).await;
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
    });
    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial,
        tx,
    );
    let updated_for_srv = updated.clone();
    let server = tokio::spawn({
        let pipe_for_srv = pipe_name.clone();
        async move {
            for idx in 0..2 {
                let mut server =
                    create_host_control_pipe_server(&pipe_for_srv, idx == 0).expect("pipe");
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
    tokio::time::sleep(Duration::from_millis(80)).await;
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

    let server = tokio::spawn({
        let pipe_for_srv = pipe_name.clone();
        let initial_for_srv = initial.clone();
        let updated_for_srv = updated.clone();
        async move {
            let mut recorded = Vec::new();
            for idx in 0..3 {
                let mut server =
                    create_host_control_pipe_server(&pipe_for_srv, idx == 0).expect("pipe");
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
    tokio::time::sleep(Duration::from_millis(80)).await;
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
