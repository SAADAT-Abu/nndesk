//! 首次安装身份移交、重启保护与稳态 Ready 轮询的对抗性回归。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::time::Duration;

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
use tokio::sync::oneshot;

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

/// 用预排响应驱动真实命名管道；若客户端提前 Ready 而少发请求，有界等待会直接失败。
async fn refresh_with_responses(
    client: &std::sync::Arc<ServiceHostClient>,
    pipe_name: &str,
    responses: Vec<HostServiceResponse>,
) -> (bool, Vec<HostServiceRequest>) {
    let count = responses.len();
    let (ready, join) = spawn_sequence(pipe_name.to_owned(), count, move |_request, index| {
        let response = responses[index].clone();
        async move { response }
    });
    ready.await.expect("pipe sequence ready");
    let refreshed = client.refresh_snapshot_now().await;
    let recorded = tokio::time::timeout(Duration::from_secs(2), join)
        .await
        .expect("client must complete the expected convergence sequence")
        .expect("join pipe sequence");
    (refreshed, recorded)
}

fn client_with_pending(
    pipe_name: String,
    initial: HostServiceSnapshot,
    expected: EndpointIdentity,
    config: HostServiceConfigPatch,
    pending: Option<HostServiceAdoptPayload>,
) -> (
    std::sync::Arc<ServiceHostClient>,
    crossbeam_channel::Receiver<nndesk_desktop::runtime::WindowCommand>,
) {
    let (tx, rx) = unbounded();
    let client = ServiceHostClient::from_test_snapshot_with_convergence(
        pipe_name,
        tokio::runtime::Handle::current(),
        initial,
        expected,
        config,
        pending,
        tx,
    );
    (client, rx)
}

#[tokio::test]
async fn first_install_random_endpoint_defers_cache_and_completes_adopt_before_ready() {
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-first-install-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('b');
    let config = full_config();
    let mut cached = snapshot(expected.clone(), 0, &config);
    cached.identity_adopted = false;
    let mut random = snapshot(endpoint('z'), 0, &config);
    random.identity_adopted = false;
    let restarted = snapshot(expected.clone(), 0, &config);
    let updated = snapshot(expected.clone(), 1, &config);
    let (client, _rx) = client_with_pending(
        pipe_name.clone(),
        cached,
        expected.clone(),
        config.clone(),
        Some(HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&[0x11; 32]),
            config: config.clone(),
        }),
    );

    let observed = std::sync::Arc::clone(&client);
    let expected_observation = expected.clone();
    let random_for_server = random.clone();
    let restarted_for_server = restarted.clone();
    let updated_for_server = updated.clone();
    let (ready, join) = spawn_sequence(pipe_name, 5, move |request, index| {
        let observed = std::sync::Arc::clone(&observed);
        let expected = expected_observation.clone();
        let random = random_for_server.clone();
        let restarted = restarted_for_server.clone();
        let updated = updated_for_server.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(random))
                }
                (1, HostServiceRequest::AdoptAndSync(payload)) => {
                    assert_eq!(payload.config.config_revision, Some(1));
                    assert_eq!(observed.snapshot().endpoint_id, expected);
                    assert!(!observed.snapshot().identity_adopted);
                    assert!(!observed.is_online());
                    assert!(!observed.connection_failed());
                    assert_eq!(
                        observed.convergence_snapshot().state,
                        ConvergenceState::Connected
                    );
                    HostServiceResponse::AdoptedRestarting
                }
                (2, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(restarted))
                }
                (3, HostServiceRequest::UpdateConfig(patch)) => {
                    assert_eq!(patch.config_revision, Some(1));
                    HostServiceResponse::Ok
                }
                (4, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(updated))
                }
                (_, other) => panic!("unexpected request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("pipe sequence ready");
    assert!(client.refresh_snapshot_now().await);
    let recorded = tokio::time::timeout(Duration::from_secs(5), join)
        .await
        .expect("first install convergence completes")
        .expect("join pipe sequence");
    assert_eq!(recorded.len(), 5);
    assert!(client.is_online());
    assert_eq!(client.snapshot().endpoint_id, expected);
    assert!(client.snapshot().identity_adopted);
    assert!(!client.convergence_snapshot().restart_pending);
}

#[tokio::test]
async fn steady_ready_poll_has_no_state_downgrade_or_redundant_refresh() {
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-steady-ready-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('s');
    let config = full_config();
    let confirmed = snapshot(expected.clone(), 1, &config);
    let (client, rx) =
        client_with_pending(pipe_name.clone(), confirmed.clone(), expected, config, None);

    let initial = confirmed.clone();
    let (ready, join) = spawn_sequence(pipe_name.clone(), 3, move |request, index| {
        let confirmed = initial.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(confirmed))
                }
                (1, HostServiceRequest::UpdateConfig(_)) => HostServiceResponse::Ok,
                (2, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(confirmed))
                }
                (_, other) => panic!("unexpected request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("pipe sequence ready");
    assert!(client.refresh_snapshot_now().await);
    join.await.expect("join initial convergence");
    assert!(client.is_online());
    while rx.try_recv().is_ok() {}

    let steady = confirmed.clone();
    let (ready, join) = spawn_sequence(pipe_name, 1, move |request, index| {
        let steady = steady.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(steady))
                }
                (_, other) => panic!("unexpected steady request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("steady pipe ready");
    let before = client.convergence_snapshot();
    assert!(client.refresh_snapshot_now().await);
    join.await.expect("join steady poll");
    assert_eq!(client.convergence_snapshot(), before);
    assert!(client.is_online());
    assert_eq!(
        rx.try_iter().count(),
        0,
        "稳态 Ready 轮询不得降级再升级或派发冗余刷新"
    );
}

#[tokio::test]
async fn hardware_codec_revision_is_recorded_before_convergence_wait() {
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-converge-codec-revision-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('g');
    let mut config = full_config();
    config.hardware_codec_enabled = Some(false);
    let initial = snapshot(expected.clone(), 0, &config);
    let (client, _rx) = client_with_pending(
        pipe_name.clone(),
        initial,
        expected.clone(),
        config.clone(),
        None,
    );

    // 记录在返回前已经可见；后续等待即使超时，UI 也持有这个原操作标识。
    let revision = client.record_hardware_codec_preference(true);
    assert_eq!(revision, 2);
    assert_eq!(client.convergence_snapshot().desired_config_revision, 2);
    assert_eq!(client.convergence_snapshot().synced_config_revision, 0);
    assert!(!client.is_online());

    config.hardware_codec_enabled = Some(true);
    let updated = snapshot(expected, 2, &config);
    let (ready, join) = spawn_sequence(pipe_name, 2, move |request, index| {
        let updated = updated.clone();
        async move {
            match (index, request) {
                (0, HostServiceRequest::UpdateConfig(patch)) => {
                    assert_eq!(patch.config_revision, Some(2));
                    assert_eq!(patch.hardware_codec_enabled, Some(true));
                    HostServiceResponse::Ok
                }
                (1, HostServiceRequest::GetSnapshot) => {
                    HostServiceResponse::Snapshot(Box::new(updated))
                }
                (_, other) => panic!("unexpected request #{index}: {other:?}"),
            }
        }
    });
    ready.await.expect("pipe sequence ready");
    client
        .converge_hardware_codec_preference_await()
        .await
        .expect("converge prepared revision");
    let recorded = join.await.expect("join pipe sequence");
    assert_eq!(recorded.len(), 2);
    assert_eq!(client.convergence_snapshot().desired_config_revision, 2);
    assert_eq!(client.convergence_snapshot().synced_config_revision, 2);
    assert!(client.is_online());
}

#[tokio::test]
async fn regressed_or_missing_revision_receipt_never_restores_ready_without_reconvergence() {
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-converge-revision-regression-{}",
        uuid::Uuid::new_v4()
    );
    let expected = endpoint('f');
    let config = full_config();
    let confirmed = snapshot(expected.clone(), 1, &config);
    let (client, _rx) = client_with_pending(
        pipe_name.clone(),
        confirmed.clone(),
        expected.clone(),
        config.clone(),
        None,
    );

    let (refreshed, recorded) = refresh_with_responses(
        &client,
        &pipe_name,
        vec![
            HostServiceResponse::Snapshot(Box::new(confirmed.clone())),
            HostServiceResponse::Ok,
            HostServiceResponse::Snapshot(Box::new(confirmed.clone())),
        ],
    )
    .await;
    assert!(refreshed);
    assert!(client.is_online());
    assert_eq!(recorded.len(), 3);

    // 服务回读修订从 1 回退到 0：不得沿用旧的 synced=1 直接恢复 Ready。
    let regressed = snapshot(expected.clone(), 0, &config);
    let (refreshed, recorded) = refresh_with_responses(
        &client,
        &pipe_name,
        vec![
            HostServiceResponse::Snapshot(Box::new(regressed)),
            HostServiceResponse::Ok,
            HostServiceResponse::Snapshot(Box::new(confirmed.clone())),
        ],
    )
    .await;
    assert!(refreshed);
    assert!(client.is_online());
    assert_eq!(recorded.len(), 3);
    match &recorded[1] {
        HostServiceRequest::UpdateConfig(patch) => {
            assert_eq!(patch.config_revision, Some(1));
            assert_eq!(patch.device_name, config.device_name);
        }
        other => panic!("expected reconvergent UpdateConfig, got {other:?}"),
    }

    // 现代服务回执消失也不允许兼容分支静默恢复在线，必须撤回 synced 并保持非 Ready。
    let mut missing_receipt = confirmed;
    missing_receipt.config_revision = None;
    let (_refreshed, recorded) = refresh_with_responses(
        &client,
        &pipe_name,
        vec![HostServiceResponse::Snapshot(Box::new(missing_receipt))],
    )
    .await;
    assert_eq!(recorded.len(), 1);
    let convergence = client.convergence_snapshot();
    assert!(!client.is_online());
    assert_eq!(convergence.state, ConvergenceState::IdentityVerified);
    assert_eq!(convergence.desired_config_revision, 1);
    assert_eq!(convergence.synced_config_revision, 0);
    assert!(convergence.config_revisioned);
}
