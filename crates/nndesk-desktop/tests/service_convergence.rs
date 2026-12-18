//! ServiceHostClient 显式收敛状态机回归：全量配置、身份重启、Endpoint 隔离与离线修订。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use crossbeam_channel::unbounded;
use nndesk_application::ports::transport::RelayPolicy;
use nndesk_desktop::service_host_client::{ConvergenceState, ServiceHostClient};
use nndesk_domain::{AccessPolicy, EndpointIdentity};
use nndesk_infrastructure::{
    HostAssistAuthModeDto, HostHardwareCodecDto, HostHardwareCodecModeDto, HostServiceAdoptPayload,
    HostServiceConfigPatch, HostServiceRequest, HostServiceResponse, HostServiceSnapshot,
    PatchValue, create_host_control_pipe_server, encode_host_secret_b64, read_host_ipc_frame,
    verify_host_control_pipe_client, write_host_ipc_frame,
};
use tokio::sync::{Notify, oneshot};

fn endpoint(byte: char) -> EndpointIdentity {
    EndpointIdentity::parse(byte.to_string().repeat(64)).expect("endpoint")
}

fn full_config() -> HostServiceConfigPatch {
    let access_policy = AccessPolicy {
        allow_incoming: false,
        ..AccessPolicy::default()
    };
    HostServiceConfigPatch {
        device_name: Some("Converged-PC".to_owned()),
        relay_policy: Some(RelayPolicy::Disabled),
        access_policy: Some(access_policy),
        enable_lan_discovery: Some(false),
        assist_auth_mode: Some(HostAssistAuthModeDto::UnattendedOnly),
        allow_file_transfer: Some(false),
        allow_same_account: Some(false),
        unattended_secret_b64: PatchValue::Set(encode_host_secret_b64(b"unattended-pass")),
        account_session_json: PatchValue::Clear,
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

/// 预先创建所有管道实例并用 oneshot 通知就绪，避免测试用固定 sleep 猜测监听时序。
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
    client_with_pending(pipe_name, initial, expected, config, None)
}

fn client_with_pending(
    pipe_name: String,
    initial: HostServiceSnapshot,
    expected: EndpointIdentity,
    config: HostServiceConfigPatch,
    pending: Option<HostServiceAdoptPayload>,
) -> Arc<ServiceHostClient> {
    let (tx, _rx) = unbounded();
    ServiceHostClient::from_test_snapshot_with_convergence(
        pipe_name,
        tokio::runtime::Handle::current(),
        initial,
        expected,
        config,
        pending,
        tx,
    )
}

#[tokio::test]
async fn delayed_identity_adopted_snapshot_still_syncs_complete_config_before_ready() {
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-converge-full-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('a');
    let config = full_config();
    let mut initial = snapshot(expected.clone(), 0, &config);
    initial.host_name = "Stale-Name".to_owned();
    let updated = snapshot(expected.clone(), 1, &config);
    let client = client(pipe_name.clone(), initial.clone(), expected, config.clone());
    client.transition_connected_online(false);

    let initial_for_server = initial.clone();
    let updated_for_server = updated.clone();
    let (ready, join) = spawn_sequence(pipe_name, 3, move |request, index| {
        let initial = initial_for_server.clone();
        let updated = updated_for_server.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(initial))
                }
                (1, HostServiceRequest::UpdateConfig(_)) => HostServiceResponse::Ok,
                (2, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(updated))
                }
                (_, other) => panic!("unexpected request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("pipe sequence ready");
    assert!(client.refresh_snapshot_now().await);
    let recorded = join.await.expect("join pipe sequence");
    let convergence = client.convergence_snapshot();
    assert!(client.is_online());
    assert_eq!(convergence.state, ConvergenceState::Ready);
    assert_eq!(convergence.desired_config_revision, 1);
    assert_eq!(convergence.synced_config_revision, 1);
    let patch = match &recorded[1] {
        HostServiceRequest::UpdateConfig(patch) => patch,
        other => panic!("expected full UpdateConfig, got {other:?}"),
    };
    let mut expected_patch = config;
    expected_patch.config_revision = Some(1);
    assert_eq!(patch, &expected_patch);
}

#[tokio::test]
async fn adopted_restarting_never_marks_ready_before_identity_and_config_confirm() {
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-converge-restart-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('b');
    let config = full_config();
    let mut initial = snapshot(expected.clone(), 0, &config);
    initial.identity_adopted = false;
    let mut restarted = initial.clone();
    restarted.identity_adopted = true;
    let updated = snapshot(expected.clone(), 1, &config);
    let client = client_with_pending(
        pipe_name.clone(),
        initial.clone(),
        expected,
        config.clone(),
        Some(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&[0x11; 32]),
            config: config.clone(),
        }),
    );
    let waiting_tx = Arc::new(Mutex::new(None));
    let waiting_rx = {
        let (tx, rx) = oneshot::channel();
        *waiting_tx.lock().expect("waiting sender") = Some(tx);
        rx
    };
    let release = Arc::new(Notify::new());
    let initial_for_server = initial.clone();
    let restarted_for_server = restarted.clone();
    let updated_for_server = updated.clone();
    let waiting_for_server = Arc::clone(&waiting_tx);
    let release_for_server = Arc::clone(&release);
    let (ready, join) = spawn_sequence(pipe_name, 5, move |request, index| {
        let initial = initial_for_server.clone();
        let restarted = restarted_for_server.clone();
        let updated = updated_for_server.clone();
        let waiting = Arc::clone(&waiting_for_server);
        let release = Arc::clone(&release_for_server);
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(initial))
                }
                (1, HostServiceRequest::AdoptAndSync(_)) => HostServiceResponse::AdoptedRestarting,
                (2, HostServiceRequest::GetSnapshot) => {
                    if let Some(tx) = waiting.lock().expect("waiting sender").take() {
                        let _ = tx.send(());
                    }
                    release.notified().await;
                    HostServiceResponse::Snapshot(Box::new(restarted))
                }
                (3, HostServiceRequest::UpdateConfig(_)) => HostServiceResponse::Ok,
                (4, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(updated))
                }
                (_, other) => panic!("unexpected request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("pipe sequence ready");
    let task_client = Arc::clone(&client);
    let task = tokio::spawn(async move { task_client.refresh_snapshot_now().await });
    tokio::time::timeout(Duration::from_secs(3), waiting_rx)
        .await
        .expect("restart wait reaches snapshot gate")
        .expect("waiting sender");
    assert!(!client.is_online());
    assert!(client.convergence_snapshot().restart_pending);
    let generation = client.connection_generation();
    let transition = client.transition_connected_online(false);
    assert!(!transition.changed, "重启等待期的临时断开不得改写状态");
    assert!(client.convergence_snapshot().restart_pending);
    assert_eq!(client.connection_generation(), generation);
    release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("restart convergence finishes")
            .expect("join refresh task")
    );
    let _recorded = join.await.expect("join pipe sequence");
    assert!(client.is_online());
    assert!(!client.convergence_snapshot().restart_pending);
}

#[tokio::test]
async fn wrong_endpoint_is_rejected_even_when_identity_adopted() {
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-converge-endpoint-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('c');
    let config = full_config();
    let initial = snapshot(expected.clone(), 0, &config);
    let wrong = snapshot(endpoint('d'), 0, &config);
    let client = client(pipe_name.clone(), initial, expected, config.clone());
    let wrong_for_server = wrong.clone();
    let (ready, join) = spawn_sequence(pipe_name, 1, move |request, index| {
        let wrong = wrong_for_server.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(wrong))
                }
                (_, other) => panic!("unexpected request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("pipe sequence ready");
    assert!(!client.refresh_snapshot_now().await);
    let recorded = join.await.expect("join pipe sequence");
    assert_eq!(recorded.len(), 1, "错误 Endpoint 后不得发送配置");
    assert!(!client.is_online());
    assert_eq!(
        client.convergence_snapshot().state,
        ConvergenceState::Connected
    );
    assert_eq!(client.convergence_snapshot().synced_config_revision, 0);
}

#[tokio::test]
async fn offline_changes_converge_to_latest_revision_with_full_snapshot() {
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-converge-offline-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('e');
    let config = full_config();
    let initial = snapshot(expected.clone(), 0, &config);
    let client = client(
        pipe_name.clone(),
        initial.clone(),
        expected.clone(),
        config.clone(),
    );
    client.transition_connected_online(false);

    // 没有监听器时两次修改都失败，但 desired 必须同步保留并单调递增。
    assert!(
        client
            .update_config(HostServiceConfigPatch {
                device_name: Some("Offline-First".to_owned()),
                ..HostServiceConfigPatch::default()
            })
            .await
            .is_err()
    );
    assert!(
        client
            .update_config(HostServiceConfigPatch {
                device_name: Some("Offline-Latest".to_owned()),
                preferred_virtual_display: PatchValue::Clear,
                keep_virtual_displays_on_disconnect: Some(false),
                ..HostServiceConfigPatch::default()
            })
            .await
            .is_err()
    );
    assert_eq!(client.convergence_snapshot().desired_config_revision, 3);

    let mut latest = config.clone();
    latest.device_name = Some("Offline-Latest".to_owned());
    latest.preferred_virtual_display = PatchValue::Clear;
    latest.keep_virtual_displays_on_disconnect = Some(false);
    let updated = snapshot(expected.clone(), 3, &latest);
    let initial_for_server = initial.clone();
    let updated_for_server = updated.clone();
    let (ready, join) = spawn_sequence(pipe_name, 3, move |request, index| {
        let initial = initial_for_server.clone();
        let updated = updated_for_server.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(initial))
                }
                (1, HostServiceRequest::UpdateConfig(_)) => HostServiceResponse::Ok,
                (2, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(updated))
                }
                (_, other) => panic!("unexpected request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("pipe sequence ready");
    assert!(client.refresh_snapshot_now().await);
    let recorded = join.await.expect("join pipe sequence");
    let patch = match &recorded[1] {
        HostServiceRequest::UpdateConfig(patch) => patch,
        other => panic!("expected full UpdateConfig, got {other:?}"),
    };
    let mut expected_patch = latest;
    expected_patch.config_revision = Some(3);
    assert_eq!(patch, &expected_patch);
    assert!(client.is_online());
    assert_eq!(client.convergence_snapshot().synced_config_revision, 3);
}
