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
            platform_unsupported: None,
        }),
        config_revision: Some(revision),
        assist_auth_mode: config.assist_auth_mode,
        allow_same_account: config.allow_same_account,
        unattended_password_configured: match &config.unattended_secret_b64 {
            PatchValue::Set(_) => Some(true),
            PatchValue::Clear => Some(false),
            PatchValue::Unchanged => None,
        },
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
    let client = client(
        pipe_name.clone(),
        initial.clone(),
        expected.clone(),
        config.clone(),
    );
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
    assert_eq!(client.convergence_snapshot().desired_config_revision, 3);
    assert_eq!(client.convergence_snapshot().synced_config_revision, 0);
    assert!(!client.is_online());

    let initial_for_poll = initial.clone();
    let confirmed_for_poll = snapshot(expected, 3, &config);
    let old_for_assert = old_secret.clone();
    let (ready, join) = spawn_sequence(pipe_name, 3, move |request, index| {
        let initial = initial_for_poll.clone();
        let confirmed = confirmed_for_poll.clone();
        let old_secret = old_for_assert.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(initial))
                }
                (1, HostServiceRequest::UpdateConfig(patch)) => {
                    assert_eq!(patch.config_revision, Some(3));
                    assert_eq!(patch.unattended_secret_b64, old_secret);
                    HostServiceResponse::Ok
                }
                (2, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(confirmed))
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
    assert_eq!(client.convergence_snapshot().synced_config_revision, 3);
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

/// A-06 回归：已进入 `Ready`（`synced_config_revision = 10`）后发起 rev 11 强确认更新失败并回滚，
/// 必须把 `desired_config_revision` 推进到补偿 rev 12，退回 `IdentityVerified`，
/// 并在下次收敛补发旧密码并等待 rev 12 确认后才恢复 `Ready`。
#[tokio::test]
async fn ready_unattended_update_failure_advances_compensation_revision_and_resyncs_old_secret() {
    use nndesk_desktop::service_host_client::ConvergenceState;

    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-a06-ready-rollback-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('r');
    let mut config = full_config();
    let old_secret = config.unattended_secret_b64.clone();
    let snap_9 = snapshot(expected.clone(), 9, &config);
    let snap_10 = snapshot(expected.clone(), 10, &config);
    let client = client(
        pipe_name.clone(),
        snap_9.clone(),
        expected.clone(),
        config.clone(),
    );

    // 先通过服务端 rev 9 -> 10 正常收敛到 desired = 10, synced = 10, Ready。
    let s9_ready = snap_9;
    let s10_ready = snap_10.clone();
    let (ready, join) = spawn_sequence(pipe_name.clone(), 3, move |request, index| {
        let s9 = s9_ready.clone();
        let s10 = s10_ready.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => HostServiceResponse::Snapshot(Box::new(s9)),
                (1, HostServiceRequest::UpdateConfig(patch)) => {
                    assert_eq!(patch.config_revision, Some(10));
                    HostServiceResponse::Ok
                }
                (2, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(s10))
                }
                (_, other) => panic!("unexpected setup request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("setup rev 10 pipe ready");
    assert!(client.refresh_snapshot_now().await);
    join.await.expect("join rev 10");
    assert!(client.is_online());
    assert_eq!(client.convergence_snapshot().desired_config_revision, 10);
    assert_eq!(client.convergence_snapshot().synced_config_revision, 10);

    // 从 Ready (synced = 10) 发起 rev 11 强确认失败：回滚必须分配补偿 rev 12，且不得停留在 Ready。
    let (ready, join) = spawn_sequence(pipe_name.clone(), 1, |request, index| async move {
        match (index, request) {
            (0, HostServiceRequest::UpdateConfig(patch)) => {
                assert_eq!(patch.config_revision, Some(11));
                assert_eq!(
                    patch.unattended_secret_b64,
                    PatchValue::Set(encode_host_secret_b64(b"bad-new-secret"))
                );
                HostServiceResponse::Error {
                    message: "rejected rev 11".to_owned(),
                }
            }
            (_, other) => panic!("unexpected rev 11 request #{index}: {other:?}"),
        }
    });
    ready.await.expect("rev 11 pipe ready");
    assert!(
        client
            .update_unattended_config_strong(HostServiceConfigPatch {
                unattended_secret_b64: PatchValue::Set(encode_host_secret_b64(b"bad-new-secret")),
                ..HostServiceConfigPatch::default()
            })
            .await
            .is_err()
    );
    join.await.expect("join rev 11 failure");

    let after_rollback = client.convergence_snapshot();
    assert!(!client.is_online());
    assert_eq!(after_rollback.state, ConvergenceState::IdentityVerified);
    assert_eq!(after_rollback.desired_config_revision, 12);
    assert_eq!(after_rollback.synced_config_revision, 10);

    // 即使服务端快照仍报告 rev 10（或甚至 rev 11），客户端也绝不能直接跳回 Ready，必须补发 rev 12 与旧密码！
    config.unattended_secret_b64 = old_secret.clone();
    let snap_12 = snapshot(expected, 12, &config);
    let s10_poll = snap_10;
    let s12_poll = snap_12;
    let old_for_assert = old_secret;
    let (ready, join) = spawn_sequence(pipe_name, 3, move |request, index| {
        let s10 = s10_poll.clone();
        let s12 = s12_poll.clone();
        let old = old_for_assert.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(s10))
                }
                (1, HostServiceRequest::UpdateConfig(patch)) => {
                    assert_eq!(patch.config_revision, Some(12));
                    assert_eq!(patch.unattended_secret_b64, old);
                    HostServiceResponse::Ok
                }
                (2, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(s12))
                }
                (_, other) => panic!("unexpected rev 12 poll #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("rev 12 poll pipe ready");
    assert!(client.refresh_snapshot_now().await);
    let recorded = join.await.expect("join rev 12 poll");
    assert_eq!(recorded.len(), 3);
    assert!(client.is_online());
    assert_eq!(client.convergence_snapshot().synced_config_revision, 12);
}

/// A-03 回归：连接 v0.1.29 旧版服务（`config_revision: None` 且使用 `Option<Option<String>>` 解码）时，
/// 清除无人值守密码与云端会话必须编码为 `""` (`Some(Some(""))`) 让旧服务真实清除，而非发送 `null` 假成功。
#[tokio::test]
async fn legacy_v0_1_29_host_receives_empty_string_for_clear_and_clears_secrets() {
    #[derive(serde::Deserialize)]
    struct LegacyV0129ConfigPatch {
        #[serde(default)]
        unattended_secret_b64: Option<Option<String>>,
        #[serde(default)]
        account_session_json: Option<Option<String>>,
        #[serde(default)]
        preferred_virtual_display: Option<Option<String>>,
        #[serde(default)]
        preferred_virtual_audio: Option<Option<String>>,
    }

    #[derive(serde::Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum LegacyV0129Request {
        GetSnapshot,
        UpdateConfig(LegacyV0129ConfigPatch),
    }

    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-a03-legacy-clear-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('v');
    let legacy_snap = HostServiceSnapshot {
        endpoint_id: expected.clone(),
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Legacy-v0.1.29".to_owned(),
        current_pin: "123456".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: Vec::new(),
        hardware_codec: None,
        config_revision: None,
        assist_auth_mode: None,
        allow_same_account: None,
        unattended_password_configured: None,
    };

    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        legacy_snap.clone(),
        tx,
    );

    let stored_unattended = Arc::new(Mutex::new(Some("old-secret".to_owned())));
    let stored_session = Arc::new(Mutex::new(Some("{\"token\":\"old\"}".to_owned())));
    let stored_audio = Arc::new(Mutex::new(Some("vb-cable".to_owned())));
    let stored_display = Arc::new(Mutex::new(Some("mtt_vdd".to_owned())));

    let servers = (0..2)
        .map(|index| {
            create_host_control_pipe_server(&pipe_name, index == 0).expect("create legacy pipe")
        })
        .collect::<Vec<_>>();
    let (ready_tx, ready_rx) = oneshot::channel();
    let legacy_snap_srv = legacy_snap.clone();
    let unattended_srv = Arc::clone(&stored_unattended);
    let session_srv = Arc::clone(&stored_session);
    let audio_srv = Arc::clone(&stored_audio);
    let display_srv = Arc::clone(&stored_display);
    let join = tokio::spawn(async move {
        let _ = ready_tx.send(());
        for (idx, mut server) in servers.into_iter().enumerate() {
            server.connect().await.expect("connect legacy pipe");
            verify_host_control_pipe_client(&server, true).expect("verify legacy client");
            let mut len_buf = [0u8; 4];
            tokio::io::AsyncReadExt::read_exact(&mut server, &mut len_buf)
                .await
                .expect("read frame len");
            let len = u32::from_le_bytes(len_buf) as usize;
            let mut body = vec![0u8; len];
            tokio::io::AsyncReadExt::read_exact(&mut server, &mut body)
                .await
                .expect("read frame body");
            let req: LegacyV0129Request =
                serde_json::from_slice(&body).expect("deserialize via v0.1.29 schema");
            let resp = match (idx, req) {
                (0, LegacyV0129Request::UpdateConfig(patch)) => {
                    // 按 v0.1.29 control_ipc.rs 原样语义执行：只有 Some(Some("")) 会清除，None 会跳过！
                    if let Some(secret_update) = patch.unattended_secret_b64 {
                        match secret_update {
                            Some(b64) if !b64.trim().is_empty() => {
                                *unattended_srv.lock().unwrap() = Some(b64);
                            }
                            _ => {
                                *unattended_srv.lock().unwrap() = None;
                            }
                        }
                    }
                    if let Some(session_update) = patch.account_session_json {
                        match session_update {
                            Some(json) if !json.trim().is_empty() => {
                                *session_srv.lock().unwrap() = Some(json);
                            }
                            _ => {
                                *session_srv.lock().unwrap() = None;
                            }
                        }
                    }
                    if let Some(pref_audio) = patch.preferred_virtual_audio {
                        *audio_srv.lock().unwrap() = pref_audio
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
                    }
                    if let Some(pref_disp) = patch.preferred_virtual_display {
                        *display_srv.lock().unwrap() = pref_disp
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
                    }
                    HostServiceResponse::Ok
                }
                (1, LegacyV0129Request::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(legacy_snap_srv.clone()))
                }
                (other_idx, _) => panic!("unexpected legacy request at #{other_idx}"),
            };
            write_host_ipc_frame(&mut server, &resp)
                .await
                .expect("write legacy resp");
        }
    });

    ready_rx.await.expect("legacy pipe ready");
    client
        .update_config(HostServiceConfigPatch {
            unattended_secret_b64: PatchValue::Clear,
            account_session_json: PatchValue::Clear,
            preferred_virtual_display: PatchValue::Clear,
            preferred_virtual_audio: PatchValue::Clear,
            ..HostServiceConfigPatch::default()
        })
        .await
        .expect("legacy clear update succeeds");
    join.await.expect("join legacy server");

    assert!(stored_unattended.lock().unwrap().is_none());
    assert!(stored_session.lock().unwrap().is_none());
    assert!(stored_audio.lock().unwrap().is_none());
    assert!(stored_display.lock().unwrap().is_none());
}

/// A-07 回归：Vault 读取返回 `Err` 时必须转为 `PatchValue::Unchanged`（绝不生成 `PatchValue::Clear`），
/// 且不得阻断完整版本化配置收敛。
#[tokio::test]
async fn vault_read_error_produces_unchanged_and_does_not_wipe_or_stall_config_sync() {
    use nndesk_application::AppError;
    use nndesk_desktop::runtime::load_vault_service_secrets;

    struct FailingVault;

    #[async_trait::async_trait]
    impl SecretVault for FailingVault {
        async fn store_secret(&self, _key: &str, _secret: &[u8]) -> Result<(), AppError> {
            Ok(())
        }

        async fn load_secret(&self, _key: &str) -> Result<Option<Vec<u8>>, AppError> {
            Err(AppError::Internal("simulated vault read error".to_owned()))
        }

        async fn delete_secret(&self, _key: &str) -> Result<(), AppError> {
            Ok(())
        }
    }

    let loaded = load_vault_service_secrets(&FailingVault).await;
    assert_eq!(loaded.unattended_secret_patch, PatchValue::Unchanged);
    assert_eq!(loaded.account_session_patch, PatchValue::Unchanged);
    assert!(loaded.unattended_secret.is_none());
    assert!(loaded.account_session_json.is_none());

    let mut patch = full_config();
    patch.unattended_secret_b64 = loaded.unattended_secret_patch;
    patch.account_session_json = loaded.account_session_patch;
    assert!(
        patch.is_complete_config_snapshot(),
        "Vault 读取异常保持 Unchanged 时不得破坏非密钥完整配置收敛"
    );

    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-a07-vault-err-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('w');
    let initial = snapshot(expected.clone(), 0, &patch);
    let updated = snapshot(expected.clone(), 2, &patch);
    let client = client(pipe_name.clone(), initial, expected, patch);
    let updated_srv = updated.clone();
    let (ready, join) = spawn_sequence(pipe_name, 2, move |request, index| {
        let updated = updated_srv.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::UpdateConfig(wire_patch)) => {
                    assert_eq!(wire_patch.unattended_secret_b64, PatchValue::Unchanged);
                    assert_eq!(wire_patch.account_session_json, PatchValue::Unchanged);
                    assert_eq!(wire_patch.config_revision, Some(2));
                    HostServiceResponse::Ok
                }
                (1, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(updated))
                }
                (_, other) => panic!("unexpected vault-err request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("vault-err pipe ready");
    client
        .update_config(HostServiceConfigPatch::default())
        .await
        .expect("normal config sync converges without wiping secrets");
    join.await.expect("join vault-err server");
    assert!(client.is_online());
}

/// A-07 兼容回归：旧版带修订服务在 Vault 异常传入 `PatchValue::Unchanged` 时返回
/// `"版本化同步必须携带完整配置快照"` 拒绝后，当 `allow_legacy_fallback == true` 时客户端必须
/// 自动关闭 `config_revisioned` 并以无修订适配补丁重试成功，同时绝不将 `Unchanged` 转为 `Clear` 或空串抹除密钥。
#[tokio::test]
async fn legacy_versioned_host_rejecting_unchanged_falls_back_without_wiping_vault_secrets() {
    use nndesk_desktop::service_host_client::ConvergenceState;

    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-a07-legacy-fallback-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('f');
    let mut config = full_config();
    config.unattended_secret_b64 = PatchValue::Unchanged;
    config.account_session_json = PatchValue::Unchanged;
    config.preferred_virtual_display = PatchValue::Clear;

    let mut initial = snapshot(expected.clone(), 0, &config);
    initial.unattended_password_configured = Some(true);
    let converged = initial.clone();

    let (tx, _rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot_with_legacy_fallback_convergence(
        pipe_name.clone(),
        tokio::runtime::Handle::current(),
        initial,
        expected,
        config,
        None,
        tx,
    );
    assert!(client.convergence_snapshot().config_revisioned);

    let converged_srv = converged;
    let (ready, join) = spawn_sequence(pipe_name, 3, move |request, index| {
        let converged = converged_srv.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::UpdateConfig(patch)) => {
                    assert_eq!(patch.config_revision, Some(2));
                    assert_eq!(patch.unattended_secret_b64, PatchValue::Unchanged);
                    assert_eq!(patch.account_session_json, PatchValue::Unchanged);
                    HostServiceResponse::Error {
                        message: "Versioned sync must carry a full config snapshot".to_owned(),
                    }
                }
                (1, HostServiceRequest::UpdateConfig(fallback_patch)) => {
                    assert_eq!(fallback_patch.config_revision, None);
                    assert_eq!(fallback_patch.unattended_secret_b64, PatchValue::Unchanged);
                    assert_eq!(fallback_patch.account_session_json, PatchValue::Unchanged);
                    assert_eq!(
                        fallback_patch.preferred_virtual_display,
                        PatchValue::Set(String::new())
                    );
                    HostServiceResponse::Ok
                }
                (2, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(converged))
                }
                (_, other) => panic!("unexpected legacy-fallback request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("legacy-fallback pipe ready");

    client
        .update_config(HostServiceConfigPatch::default())
        .await
        .expect("legacy fallback succeeds without wiping Vault secrets");
    let recorded = join.await.expect("join legacy-fallback server");
    assert_eq!(recorded.len(), 3);
    assert!(client.is_online());
    let snap = client.convergence_snapshot();
    assert_eq!(snap.state, ConvergenceState::Ready);
    assert!(!snap.config_revisioned);
}

/// P1-02 回归测试：当启动期 Vault 读取异常使 `desired.unattended_secret_b64` 为 `PatchValue::Unchanged` 时，
/// 后续 `update_unattended_config_strong_with_rollback` 失败后绝不能回滚为 `Unchanged` 把新密码留在服务端，
/// 而必须根据传入的显式检查点补丁在补偿修订上确定性下发旧密钥 `Set` 或显式 `Clear`。
#[tokio::test]
async fn strong_unattended_rollback_with_explicit_checkpoint_overrides_startup_unchanged() {
    for (case_label, rollback_patch) in [
        (
            "restore_prior_secret_set",
            PatchValue::Set(encode_host_secret_b64(b"prior-vault-secret")),
        ),
        ("restore_prior_cleared", PatchValue::Clear),
    ] {
        let pipe_name = format!(
            r"\\.\pipe\nndesk-test-p1-02-{case_label}-{}",
            uuid::Uuid::new_v4()
        );
        let expected = endpoint('x');
        let mut initial_cfg = full_config();
        initial_cfg.unattended_secret_b64 = PatchValue::Unchanged;

        let initial_snap = snapshot(expected.clone(), 0, &initial_cfg);
        let converged_rev1 = snapshot(expected.clone(), 1, &initial_cfg);
        let mut expected_post_rollback_cfg = initial_cfg.clone();
        expected_post_rollback_cfg.unattended_secret_b64 = rollback_patch.clone();
        let converged_rev3 = snapshot(expected.clone(), 3, &expected_post_rollback_cfg);

        let client = client(
            pipe_name.clone(),
            initial_snap.clone(),
            expected.clone(),
            initial_cfg,
        );

        // 1. 先以 Unchanged 正常收敛到 rev = 1, Ready。
        let s0 = initial_snap;
        let s1 = converged_rev1.clone();
        let (ready, join) = spawn_sequence(pipe_name.clone(), 3, move |request, index| {
            let s0 = s0.clone();
            let s1 = s1.clone();
            async move {
                match (index, request) {
                    (0, HostServiceRequest::GetSnapshot) => {
                        HostServiceResponse::Snapshot(Box::new(s0))
                    }
                    (1, HostServiceRequest::UpdateConfig(patch)) => {
                        assert_eq!(patch.unattended_secret_b64, PatchValue::Unchanged);
                        HostServiceResponse::Ok
                    }
                    (2, HostServiceRequest::GetSnapshot) => {
                        HostServiceResponse::Snapshot(Box::new(s1))
                    }
                    (_, other) => panic!("unexpected setup #{index}: {other:?}"),
                }
            }
        });
        ready.await.expect("setup pipe ready");
        assert!(client.refresh_snapshot_now().await);
        join.await.expect("join setup");
        assert!(client.is_online());

        // 2. 强确认设置新密码，模拟服务端已收到 UpdateConfig 但后续 GetSnapshot 校验失败（触发回滚）。
        let new_b64 = encode_host_secret_b64(b"failed-new-secret");
        let new_b64_srv = new_b64.clone();
        let s1_fail = converged_rev1.clone();
        let (ready, join) = spawn_sequence(pipe_name.clone(), 2, move |request, index| {
            let new_b64 = new_b64_srv.clone();
            let s1 = s1_fail.clone();
            async move {
                match (index, request) {
                    (0, HostServiceRequest::UpdateConfig(patch)) => {
                        assert_eq!(patch.config_revision, Some(2));
                        assert_eq!(patch.unattended_secret_b64, PatchValue::Set(new_b64));
                        HostServiceResponse::Ok
                    }
                    (1, HostServiceRequest::GetSnapshot) => {
                        // 返回旧修订 1，触发强确认失败并进入回滚补偿修订 3。
                        HostServiceResponse::Snapshot(Box::new(s1))
                    }
                    (_, other) => panic!("unexpected fail #{index}: {other:?}"),
                }
            }
        });
        ready.await.expect("fail pipe ready");
        let res = client
            .update_unattended_config_strong_with_rollback(
                HostServiceConfigPatch {
                    unattended_secret_b64: PatchValue::Set(new_b64),
                    ..HostServiceConfigPatch::default()
                },
                Some(rollback_patch.clone()),
            )
            .await;
        assert!(res.is_err(), "{case_label}: 强确认未匹配修订必须失败");
        join.await.expect("join fail");
        assert_eq!(client.convergence_snapshot().desired_config_revision, 3);

        // 3. 下次收敛必须发送显式 rollback_patch（Set 或 Clear），绝不能发送 Unchanged。
        let s1_poll = converged_rev1;
        let s3_poll = converged_rev3;
        let expected_rb = rollback_patch.clone();
        let (ready, join) = spawn_sequence(pipe_name, 3, move |request, index| {
            let s1 = s1_poll.clone();
            let s3 = s3_poll.clone();
            let expected_rb = expected_rb.clone();
            async move {
                match (index, request) {
                    (0, HostServiceRequest::GetSnapshot) => {
                        HostServiceResponse::Snapshot(Box::new(s1))
                    }
                    (1, HostServiceRequest::UpdateConfig(patch)) => {
                        assert_eq!(patch.config_revision, Some(3));
                        assert_eq!(
                            patch.unattended_secret_b64, expected_rb,
                            "{case_label}: 补偿修订必须还原显式检查点而非 Unchanged"
                        );
                        HostServiceResponse::Ok
                    }
                    (2, HostServiceRequest::GetSnapshot) => {
                        HostServiceResponse::Snapshot(Box::new(s3))
                    }
                    (_, other) => panic!("unexpected rollback poll #{index}: {other:?}"),
                }
            }
        });
        ready.await.expect("rollback poll pipe ready");
        assert!(client.refresh_snapshot_now().await);
        join.await.expect("join rollback poll");
        assert!(client.is_online());
        assert_eq!(client.convergence_snapshot().synced_config_revision, 3);
    }
}

/// P1-03 回归测试：`execute_unattended_password_op` 仅对正向阶段施加 `timeout_at` 截止时间，
/// 当正向阶段超时取消后，`restore_local_checkpoint` 仍完整执行完毕，本地 Vault 哈希与挑战密钥必须恢复为旧值。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unattended_password_timeout_still_completes_local_checkpoint_restore() {
    use nndesk_desktop::{
        runtime::{DesktopRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY},
        ui_bridge::DesktopUiBridge,
    };
    use nndesk_infrastructure::UNATTENDED_PASSWORD_HASH_KEY;

    let temp = tempdir().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-p1-03-timeout-restore-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('t');
    let cfg = full_config();
    let initial = snapshot(expected.clone(), 1, &cfg);
    let svc = client(pipe_name.clone(), initial, expected, cfg);

    // 阻塞 UpdateConfig 响应直至外部释放，确定性触发服务确认阶段 timeout_at 超时。
    let mut server = create_host_control_pipe_server(&pipe_name, true).expect("create pipe");
    let (entered_tx, entered_rx) = oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    let release_srv = Arc::clone(&release);
    let srv_task = tokio::spawn(async move {
        tokio::select! {
            _ = release_srv.notified() => return,
            res = server.connect() => {
                res.expect("connect pipe");
            }
        }
        verify_host_control_pipe_client(&server, true).expect("verify client");
        let _req: HostServiceRequest = read_host_ipc_frame(&mut server)
            .await
            .expect("read req")
            .expect("req present");
        let _ = entered_tx.send(());
        release_srv.notified().await;
    });

    let rt = DesktopRuntime::start_with_service_host(
        tokio::runtime::Handle::current(),
        layout.clone(),
        true,
        Some(svc),
    )
    .await
    .expect("start desktop runtime");

    // 预置旧的本地无人值守密码与挑战密钥。
    rt.password_store
        .set_password("old-password-123")
        .await
        .expect("seed old password");
    rt.vault
        .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, b"old-password-123")
        .await
        .expect("seed old challenge secret");
    let old_hash = rt
        .vault
        .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
        .await
        .expect("load old hash")
        .expect("old hash exists");

    let bridge = DesktopUiBridge::new(Arc::clone(&rt));

    let err = tokio::task::spawn_blocking(move || {
        bridge.execute_unattended_password_op_with_budget(
            1,
            "new-password-456",
            false,
            Duration::from_secs(2),
        )
    })
    .await
    .expect("join blocking op")
    .expect_err("forward deadline timeout must return error");
    assert!(
        err.contains("Timeout"),
        "预期返回超时错误并附带回滚结果，实际：{err}"
    );
    assert!(
        entered_rx.await.is_ok(),
        "正向操作应已推进至服务 UpdateConfig 阶段并在该阶段触发超时"
    );

    release.notify_one();
    srv_task.await.expect("join pipe server");

    // 即使正向操作已超时，restore_local_checkpoint 仍必须已将本地 Vault 完整恢复为旧值。
    let restored_hash = rt
        .vault
        .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
        .await
        .expect("load restored hash")
        .expect("restored hash exists");
    let restored_secret = rt
        .vault
        .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
        .await
        .expect("load restored secret")
        .expect("restored secret exists");
    assert_eq!(restored_hash, old_hash, "本地密码哈希必须回滚恢复为旧值");
    assert_eq!(
        restored_secret.as_slice(),
        b"old-password-123",
        "本地挑战密钥必须回滚恢复为旧值"
    );

    rt.shutdown(nndesk_application::ShutdownDeadline::from_timeout(
        Duration::from_secs(4),
    ))
    .await
    .expect("shutdown desktop runtime");
}
