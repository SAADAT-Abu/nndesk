//! 登出会话清除与无人值守凭据强确认事务的真实命名管道回归。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use crossbeam_channel::unbounded;
use nndesk_application::{
    DefaultHostAuthVerifier, HostSessionConfig, HostSessionOrchestrator,
    ports::{
        storage::{AppSettings, SecretVault},
        transport::{RelayPolicy, TransportEndpoint},
    },
};
use nndesk_desktop::{
    account_sync::{AccountSyncInit, AccountSyncManager},
    service_host_client::ServiceHostClient,
    shared_peer::current_device_os,
};
use nndesk_domain::{AccessPolicy, EndpointIdentity, StreamProfile};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, HostAssistAuthModeDto, HostHardwareCodecDto,
    HostHardwareCodecModeDto, HostServiceConfigPatch, HostServiceRequest, HostServiceResponse,
    HostServiceSnapshot, LocalSealedKeyFileProvider, PatchValue, SqliteDeviceRepository,
    TomlSettingsStore, create_host_control_pipe_server, encode_host_secret_b64,
    read_host_ipc_frame, verify_host_control_pipe_client, write_host_ipc_frame,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use serde_json::json;
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
};

fn endpoint(byte: char) -> EndpointIdentity {
    EndpointIdentity::parse(byte.to_string().repeat(64)).expect("endpoint")
}

fn full_config() -> HostServiceConfigPatch {
    HostServiceConfigPatch {
        device_name: Some("Converged-PC".to_owned()),
        relay_policy: Some(RelayPolicy::Disabled),
        access_policy: Some(AccessPolicy {
            allow_incoming: false,
            ..AccessPolicy::default()
        }),
        enable_lan_discovery: Some(false),
        assist_auth_mode: Some(HostAssistAuthModeDto::UnattendedOnly),
        allow_file_transfer: Some(false),
        allow_same_account: Some(false),
        unattended_secret_b64: PatchValue::Set(encode_host_secret_b64(b"old-unattended")),
        account_session_json: PatchValue::Set("old-account-session".to_owned()),
        preferred_virtual_display: PatchValue::Set("mtt_vdd".to_owned()),
        preferred_virtual_audio: PatchValue::Set("virtual-mic".to_owned()),
        hardware_codec_enabled: Some(false),
        keep_virtual_displays_on_disconnect: Some(true),
        config_revision: None,
    }
}

fn snapshot(
    endpoint_id: EndpointIdentity,
    revision: u64,
    config: &HostServiceConfigPatch,
) -> HostServiceSnapshot {
    let user_enabled = config.hardware_codec_enabled.unwrap_or(true);
    HostServiceSnapshot {
        endpoint_id,
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: config
            .device_name
            .clone()
            .unwrap_or_else(|| "Converged-PC".to_owned()),
        current_pin: "123456".to_owned(),
        allow_incoming: config
            .access_policy
            .as_ref()
            .is_none_or(|policy| policy.allow_incoming),
        allow_file_transfer: config.allow_file_transfer.unwrap_or(true),
        identity_adopted: true,
        incoming_controllers: Vec::new(),
        hardware_codec: Some(HostHardwareCodecDto {
            mode: if user_enabled {
                HostHardwareCodecModeDto::Active
            } else {
                HostHardwareCodecModeDto::DisabledByUser
            },
            user_enabled,
            hw_encoder: false,
            fault_code_hex: None,
            fault_stage: None,
            fault_reason: None,
            fault_recorded_at_unix: None,
            freshly_tripped_fault: false,
        }),
        config_revision: Some(revision),
    }
}

fn spawn_sequence<F, Fut>(
    pipe_name: String,
    count: usize,
    mut handler: F,
) -> (
    oneshot::Receiver<()>,
    tokio::task::JoinHandle<Vec<HostServiceRequest>>,
)
where
    F: FnMut(HostServiceRequest, usize) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = HostServiceResponse> + Send + 'static,
{
    let servers = (0..count)
        .map(|index| {
            create_host_control_pipe_server(&pipe_name, index == 0).expect("create test pipe")
        })
        .collect::<Vec<_>>();
    let (ready_tx, ready_rx) = oneshot::channel();
    let join = tokio::spawn(async move {
        let _ = ready_tx.send(());
        let mut recorded = Vec::with_capacity(count);
        for (index, mut server) in servers.into_iter().enumerate() {
            server.connect().await.expect("connect test pipe");
            verify_host_control_pipe_client(&server, true).expect("verify test client");
            let request: HostServiceRequest = read_host_ipc_frame(&mut server)
                .await
                .expect("read test request")
                .expect("request present");
            let response = handler(request.clone(), index).await;
            recorded.push(request);
            write_host_ipc_frame(&mut server, &response)
                .await
                .expect("write test response");
        }
        recorded
    });
    (ready_rx, join)
}

fn client(
    pipe_name: String,
    initial: HostServiceSnapshot,
    expected: EndpointIdentity,
    config: HostServiceConfigPatch,
) -> Arc<ServiceHostClient> {
    let (tx, _rx) = unbounded();
    ServiceHostClient::from_test_snapshot_with_convergence(
        pipe_name,
        tokio::runtime::Handle::current(),
        initial,
        expected,
        config,
        None,
        tx,
    )
}

#[tokio::test]
async fn logout_clear_is_sticky_for_later_update_and_reconnect() {
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-logout-clear-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('l');
    let config = full_config();
    let initial = snapshot(expected.clone(), 1, &config);
    let client = client(pipe_name.clone(), initial, expected.clone(), config.clone());

    let (ready, join) = spawn_sequence(pipe_name.clone(), 1, |request, index| async move {
        match (index, request) {
            (0, HostServiceRequest::ClearCloudSession) => HostServiceResponse::Ok,
            (_, other) => panic!("unexpected logout request #{index}: {other:?}"),
        }
    });
    ready.await.expect("logout pipe ready");
    client.clear_cloud_session().await.expect("clear session");
    join.await.expect("join logout request");
    assert_eq!(client.convergence_snapshot().desired_config_revision, 2);

    let mut after_logout = config.clone();
    after_logout.account_session_json = PatchValue::Clear;
    after_logout.device_name = Some("After-Logout".to_owned());
    let updated = snapshot(expected.clone(), 3, &after_logout);
    let updated_for_server = updated.clone();
    let (ready, join) = spawn_sequence(pipe_name.clone(), 2, move |request, index| {
        let updated = updated_for_server.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::UpdateConfig(patch)) => {
                    assert_eq!(patch.config_revision, Some(3));
                    assert_eq!(patch.account_session_json, PatchValue::Clear);
                    HostServiceResponse::Ok
                }
                (1, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(updated))
                }
                (_, other) => panic!("unexpected update request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("update pipe ready");
    client
        .update_config(HostServiceConfigPatch {
            device_name: Some("After-Logout".to_owned()),
            ..HostServiceConfigPatch::default()
        })
        .await
        .expect("update after logout");
    join.await.expect("join post-logout update");
    assert!(client.is_online());

    client.transition_connected_online(false);
    let reconnected = updated.clone();
    let (ready, join) = spawn_sequence(pipe_name, 3, move |request, index| {
        let reconnected = reconnected.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(reconnected.clone()))
                }
                (1, HostServiceRequest::UpdateConfig(patch)) => {
                    assert_eq!(patch.account_session_json, PatchValue::Clear);
                    HostServiceResponse::Ok
                }
                (2, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(reconnected))
                }
                (_, other) => panic!("unexpected reconnect request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("reconnect pipe ready");
    client.retry_connect_await().await.expect("reconnect");
    join.await.expect("join reconnect");
    assert!(client.is_online());
}

#[tokio::test]
async fn failed_unattended_update_rolls_back_before_next_poll() {
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-password-rollback-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('p');
    let config = full_config();
    let initial = snapshot(expected.clone(), 1, &config);
    let client = client(pipe_name.clone(), initial.clone(), expected, config.clone());
    let old_secret = config.unattended_secret_b64.clone();
    let failed_patch = HostServiceConfigPatch {
        unattended_secret_b64: PatchValue::Set(encode_host_secret_b64(b"new-unattended")),
        ..HostServiceConfigPatch::default()
    };

    let (ready, join) = spawn_sequence(pipe_name.clone(), 1, |request, index| async move {
        match (index, request) {
            (0, HostServiceRequest::UpdateConfig(patch)) => {
                assert_eq!(patch.config_revision, Some(2));
                assert_eq!(
                    patch.unattended_secret_b64,
                    PatchValue::Set(encode_host_secret_b64(b"new-unattended"))
                );
                HostServiceResponse::Error {
                    message: "rejected credential".to_owned(),
                }
            }
            (_, other) => panic!("unexpected failed request #{index}: {other:?}"),
        }
    });
    ready.await.expect("failed update pipe ready");
    assert!(
        client
            .update_unattended_config_strong(failed_patch)
            .await
            .is_err()
    );
    join.await.expect("join failed update");
    assert_eq!(client.convergence_snapshot().desired_config_revision, 1);
    assert_eq!(client.convergence_snapshot().synced_config_revision, 0);
    assert!(!client.is_online());

    let initial_for_poll = initial.clone();
    let old_for_assert = old_secret.clone();
    let (ready, join) = spawn_sequence(pipe_name, 3, move |request, index| {
        let initial = initial_for_poll.clone();
        let old_secret = old_for_assert.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(initial))
                }
                (1, HostServiceRequest::UpdateConfig(patch)) => {
                    assert_eq!(patch.config_revision, Some(1));
                    assert_eq!(patch.unattended_secret_b64, old_secret);
                    HostServiceResponse::Ok
                }
                (2, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(initial))
                }
                (_, other) => panic!("unexpected rollback poll #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("rollback poll pipe ready");
    assert!(client.refresh_snapshot_now().await);
    let recorded = join.await.expect("join rollback poll");
    assert_eq!(recorded.len(), 3);
    assert!(client.is_online());
    assert_eq!(client.convergence_snapshot().synced_config_revision, 1);
}

#[tokio::test]
async fn unauthorized_restore_clears_service_desired_before_any_later_sync() {
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let vault = Arc::new(EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    ));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind unauthorized server");
    let server_url = format!("http://{}", listener.local_addr().expect("server addr"));
    let http = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept me request");
        let mut buffer = [0u8; 1024];
        let _ = stream.read(&mut buffer).await.expect("read request");
        let body = br#"{"error":{"code":"unauthorized","message":"expired"}}"#;
        let header = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(header.as_bytes())
            .await
            .expect("write header");
        stream.write_all(body).await.expect("write body");
    });
    let session_json = serde_json::to_vec(&json!({
        "server_url": server_url,
        "username": "expired-user",
        "token": "expired-token",
        "relay_url": null
    }))
    .expect("encode session");
    vault
        .store_secret("nndesk/account/session/v1", &session_json)
        .await
        .expect("store expired session");

    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-unauthorized-clear-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('u');
    let config = full_config();
    let initial = snapshot(expected.clone(), 1, &config);
    let service = client(pipe_name.clone(), initial, expected.clone(), config.clone());
    let mut cleared = config.clone();
    cleared.account_session_json = PatchValue::Clear;
    let cleared_snapshot = snapshot(expected.clone(), 2, &cleared);
    let (ready, join) = spawn_sequence(pipe_name, 2, move |request, index| {
        let cleared_snapshot = cleared_snapshot.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::UpdateConfig(patch)) => {
                    assert_eq!(patch.config_revision, Some(2));
                    assert_eq!(patch.account_session_json, PatchValue::Clear);
                    HostServiceResponse::Ok
                }
                (1, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(cleared_snapshot))
                }
                (_, other) => panic!("unexpected 401 sync #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("401 pipe ready");

    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind account endpoint"),
    );
    let orchestrator = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "401-Test".to_owned(),
                host_os: current_device_os(),
                capabilities: Default::default(),
                displays: Vec::new(),
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("create orchestrator"),
    );
    let manager = AccountSyncManager::new(AccountSyncInit {
        runtime_handle: tokio::runtime::Handle::current(),
        vault,
        device_repo: Arc::new(
            SqliteDeviceRepository::open(layout.devices_db_path()).expect("open device repo"),
        ),
        settings_store: Arc::new(TomlSettingsStore::from_layout(&layout)),
        cached_settings: Arc::new(Mutex::new(AppSettings::default())),
        endpoint: Arc::clone(&endpoint),
        host_orchestrator: orchestrator,
        initial_policy: AccessPolicy::default(),
        allow_same_account: true,
        device_name: "401-Test".to_owned(),
        service_host: Some(service),
    })
    .expect("create account manager");

    manager.restore_saved_session().await;
    let recorded = tokio::time::timeout(Duration::from_secs(5), join)
        .await
        .expect("401 clear sync completes")
        .expect("join 401 sync");
    assert_eq!(recorded.len(), 2);
    assert!(manager.snapshot().username.is_none());
    http.await.expect("join unauthorized server");
    manager.shutdown().await;
    endpoint
        .shutdown(std::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown account endpoint");
}
