//! 云端会话代次隔离、Vault 清理错误透传与部分 `access_policy` 补丁同步回归测试。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    AssistAuthMode,
    ports::storage::{SecretVault, SettingsStore},
};
use nndesk_domain::{AccessPolicy, EndpointIdentity};
use nndesk_host::{
    HeadlessHostRuntime,
    cloud_sync::{HOST_ACCOUNT_SESSION_VAULT_KEY, HostCloudSyncManager, StoredHostAccountSession},
};
use nndesk_infrastructure::{
    DataDirLayout, HostAssistAuthModeDto, HostServiceConfigPatch, HostServiceRequest,
    HostServiceResponse, PatchValue, encode_host_secret_b64,
};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use super::{CONTROL_IPC_TEST_LOCK, execute_wire, shutdown, test_config};

/// 读取完整 HTTP/1.1 请求头与可选请求体，返回请求首行（如 `"GET /api/v1/devices HTTP/1.1"`）。
async fn read_http_request_line(stream: &mut TcpStream) -> String {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.expect("read http request");
        if n == 0 {
            break buf.len();
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len = header_text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end.saturating_add(content_len) {
        let n = stream.read(&mut chunk).await.expect("read http body");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    header_text.lines().next().unwrap_or_default().to_owned()
}

/// 向测试 HTTP 客户端写回 JSON 响应并主动关闭连接，避免连接池复用阻塞后续请求。
async fn write_json_response(stream: &mut TcpStream, status_line: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// 构造无中继扩展信息的测试云端会话结构。
fn make_stored_session(
    server_url: String,
    username: &str,
    token: &str,
) -> StoredHostAccountSession {
    StoredHostAccountSession {
        server_url,
        username: username.to_owned(),
        token: token.to_owned(),
        relay_url: None,
        relay_quic_port: None,
        relay_stun_ports: None,
        relay_quic_cert_pem: None,
        nat_discovery: None,
    }
}

/// 启动目标账号模拟云端服务端，自动响应设备注册与设备列表接口，并下发指定受信任端点。
async fn spawn_target_account_server(
    trusted_endpoint: String,
) -> (
    String,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind target cloud listener");
    let url = format!("http://{}", listener.local_addr().expect("listener addr"));
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => {
                    let Ok((mut stream, _)) = res else {
                        break;
                    };
                    let req_line = read_http_request_line(&mut stream).await;
                    if req_line.starts_with("POST /api/v1/devices/register") {
                        let body = serde_json::json!({
                            "endpoint_id": "node-self-host-01",
                            "name": "Target-Host",
                            "os": "windows",
                            "role": "host",
                            "favorite": false,
                            "wol_mac": null,
                            "wol_broadcast": null,
                            "relay_url": null,
                            "direct_addrs": [],
                            "last_seen_at": "2026-01-01T00:00:00Z",
                            "online": true
                        })
                        .to_string();
                        write_json_response(&mut stream, "200 OK", &body).await;
                    } else if req_line.starts_with("GET /api/v1/devices") {
                        let body = serde_json::json!({
                            "devices": [],
                            "controller_endpoint_ids": [trusted_endpoint]
                        })
                        .to_string();
                        write_json_response(&mut stream, "200 OK", &body).await;
                    } else {
                        write_json_response(&mut stream, "404 Not Found", "{}").await;
                    }
                }
            }
        }
    });
    (url, stop_tx, task)
}

/// 确定性轮询等待编排器访问策略满足预期条件，避免使用固定时长睡眠猜测异步同步时序。
async fn wait_for_trusted_peer(
    host: &Arc<HeadlessHostRuntime>,
    expected_peer: &EndpointIdentity,
    timeout: Duration,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let trusted = host.orchestrator().access_policy().trusted_peers;
        if trusted
            .iter()
            .any(|tp| &tp.peer_endpoint == expected_peer && !tp.revoked)
        {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等待同账号端点 {expected_peer} 同步至编排器超时，当前白名单：{trusted:?}");
        }
        tokio::task::yield_now().await;
    }
}

/// 独占阻塞或破坏本地 Vault 持久文件以稳定复现删除失败，释放守卫后恢复原状态。
struct VaultDeleteBlocker {
    #[cfg(windows)]
    _file_lock: std::fs::File,
    #[cfg(not(windows))]
    vault_path: std::path::PathBuf,
    #[cfg(not(windows))]
    original_bytes: Vec<u8>,
}

impl VaultDeleteBlocker {
    /// 制造确定性的 `Vault::delete_secret` 失败条件，并在 Drop 时恢复文件可用性。
    fn engage(vault_path: &std::path::Path) -> Self {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let file_lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(vault_path)
                .expect("exclusively lock vault file on windows");
            Self {
                _file_lock: file_lock,
            }
        }
        #[cfg(not(windows))]
        {
            let original_bytes = std::fs::read(vault_path).expect("read original vault");
            std::fs::write(vault_path, b"corrupted = [").expect("corrupt vault for delete error");
            Self {
                vault_path: vault_path.to_path_buf(),
                original_bytes,
            }
        }
    }
}

impl Drop for VaultDeleteBlocker {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        {
            let _ = std::fs::write(&self.vault_path, &self.original_bytes);
        }
    }
}

/// 回归测试：从账号 A 切换到账号 B（`session_generation` 推进）后，
/// 账号 A 在途或迟到的 `list_devices` 200 响应与 `401 unauthorized` 响应
/// 均不得覆盖 B 的白名单端点，也不得误清 B 的会话。
#[tokio::test]
async fn account_switch_blocks_stale_list_devices_and_unauthorized_from_overwriting_or_clearing_new_session()
 {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;

    let ep_a_stale = EndpointIdentity::parse("a".repeat(64)).expect("ep_a_stale");
    let ep_b_active = EndpointIdentity::parse("b".repeat(64)).expect("ep_b_active");
    let probe_peer = EndpointIdentity::parse("c".repeat(64)).expect("probe_peer");

    // 场景 1：账号 A 在途 list_devices 返回 200 OK 时已切换到账号 B，A 的端点不得写入 B 的白名单
    {
        let a_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stale account A listener");
        let server_a_url = format!("http://{}", a_listener.local_addr().expect("a addr"));
        let (a_arrived_tx, a_arrived_rx) = tokio::sync::oneshot::channel::<()>();
        let (a_release_tx, a_release_rx) = tokio::sync::oneshot::channel::<()>();
        let ep_a_for_srv = ep_a_stale.as_str().to_owned();
        let a_task = tokio::spawn(async move {
            let (mut stream, _) = a_listener.accept().await.expect("accept A list_devices");
            let req_line = read_http_request_line(&mut stream).await;
            assert!(
                req_line.starts_with("GET /api/v1/devices"),
                "预期请求 GET /api/v1/devices，实际：{req_line}"
            );
            let _ = a_arrived_tx.send(());
            let _ = a_release_rx.await;
            let body = serde_json::json!({
                "devices": [],
                "controller_endpoint_ids": [ep_a_for_srv]
            })
            .to_string();
            write_json_response(&mut stream, "200 OK", &body).await;
        });

        let (server_b_url, stop_b_tx, b_task) =
            spawn_target_account_server(ep_b_active.as_str().to_owned()).await;

        let dir = tempdir().expect("tempdir");
        let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
        let host =
            HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), test_config(&layout))
                .await
                .expect("start host");

        let mgr = HostCloudSyncManager::new(
            tokio::runtime::Handle::current(),
            Arc::clone(host.vault()),
            Arc::clone(host.endpoint()),
            Arc::clone(host.orchestrator()),
            AccessPolicy::default(),
            true,
            "Switch-List-Host".to_owned(),
        )
        .expect("create mgr");

        mgr.store_session_without_sync(make_stored_session(server_a_url, "user-a", "token-a"))
            .await
            .expect("store account A");

        let mgr_refresh = Arc::clone(&mgr);
        let probe = probe_peer.clone();
        let refresh_task = tokio::spawn(async move {
            mgr_refresh.refresh_trust_for_incoming_peer(&probe).await;
        });

        tokio::time::timeout(Duration::from_secs(3), a_arrived_rx)
            .await
            .expect("等待账号 A list_devices 到达超时")
            .expect("a_arrived_tx dropped");

        // 账号 A 请求挂起期间切换到账号 B，推进 session_generation 并调度 B 同步
        mgr.apply_session(Some(make_stored_session(server_b_url, "user-b", "token-b")))
            .await
            .expect("switch A -> B");

        // 放行账号 A 迟到的 200 list_devices 响应
        let _ = a_release_tx.send(());
        tokio::time::timeout(Duration::from_secs(3), refresh_task)
            .await
            .expect("等待账号 A refresh_trust 完成超时")
            .expect("refresh_task join");

        wait_for_trusted_peer(&host, &ep_b_active, Duration::from_secs(4)).await;
        assert!(mgr.has_session());
        let trusted = host.orchestrator().access_policy().trusted_peers;
        assert!(
            trusted
                .iter()
                .any(|tp| tp.peer_endpoint == ep_b_active && !tp.revoked),
            "账号 B 端点必须生效：{trusted:?}"
        );
        assert!(
            !trusted.iter().any(|tp| tp.peer_endpoint == ep_a_stale),
            "账号 A 迟到的 list_devices 不得污染账号 B 白名单：{trusted:?}"
        );

        let _ = stop_b_tx.send(());
        let _ = a_task.await;
        let _ = b_task.await;
        mgr.shutdown().await;
        shutdown(&host).await;
    }

    // 场景 2：账号 A 在途请求返回 401 unauthorized 时已切换到账号 B，不得误清 B 的会话或白名单
    {
        let a_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 401 account A listener");
        let server_a_url = format!("http://{}", a_listener.local_addr().expect("a 401 addr"));
        let (a_arrived_tx, a_arrived_rx) = tokio::sync::oneshot::channel::<()>();
        let (a_release_tx, a_release_rx) = tokio::sync::oneshot::channel::<()>();
        let a_task = tokio::spawn(async move {
            let (mut stream, _) = a_listener
                .accept()
                .await
                .expect("accept A 401 list_devices");
            let req_line = read_http_request_line(&mut stream).await;
            assert!(req_line.starts_with("GET /api/v1/devices"));
            let _ = a_arrived_tx.send(());
            let _ = a_release_rx.await;
            let body = serde_json::json!({
                "error": {
                    "code": "unauthorized",
                    "message": "账号 A 令牌已过期"
                }
            })
            .to_string();
            write_json_response(&mut stream, "401 Unauthorized", &body).await;
        });

        let (server_b_url, stop_b_tx, b_task) =
            spawn_target_account_server(ep_b_active.as_str().to_owned()).await;

        let dir = tempdir().expect("tempdir");
        let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
        let host =
            HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), test_config(&layout))
                .await
                .expect("start host");

        let mgr = HostCloudSyncManager::new(
            tokio::runtime::Handle::current(),
            Arc::clone(host.vault()),
            Arc::clone(host.endpoint()),
            Arc::clone(host.orchestrator()),
            AccessPolicy::default(),
            true,
            "Switch-401-Host".to_owned(),
        )
        .expect("create mgr");

        mgr.store_session_without_sync(make_stored_session(server_a_url, "user-a", "token-a"))
            .await
            .expect("store account A");

        let mgr_refresh = Arc::clone(&mgr);
        let refresh_task = tokio::spawn(async move {
            mgr_refresh
                .refresh_trust_for_incoming_peer(&probe_peer)
                .await;
        });

        tokio::time::timeout(Duration::from_secs(3), a_arrived_rx)
            .await
            .expect("等待账号 A 401 请求到达超时")
            .expect("a_arrived_tx dropped");

        // 在 A 收到 401 前切换到账号 B
        mgr.apply_session(Some(make_stored_session(server_b_url, "user-b", "token-b")))
            .await
            .expect("switch A -> B");

        // 放行账号 A 的 401 unauthorized 响应
        let _ = a_release_tx.send(());
        tokio::time::timeout(Duration::from_secs(3), refresh_task)
            .await
            .expect("等待账号 A 401 处理完成超时")
            .expect("refresh_task join");

        wait_for_trusted_peer(&host, &ep_b_active, Duration::from_secs(4)).await;
        assert!(
            mgr.has_session(),
            "账号 A 迟到的 401 不得清除账号 B 的内存会话"
        );
        let raw_vault = host
            .vault()
            .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .expect("load vault session")
            .expect("账号 A 迟到的 401 不得删除账号 B 的 Vault 会话");
        let saved: StoredHostAccountSession =
            serde_json::from_slice(&raw_vault).expect("decode stored session");
        assert_eq!(saved.username, "user-b");

        let _ = stop_b_tx.send(());
        let _ = a_task.await;
        let _ = b_task.await;
        mgr.shutdown().await;
        shutdown(&host).await;
    }
}

/// 回归测试：`clear_session` 与 `clear_session_if_generation` 在 Vault 删除失败时必须
/// 显式返回 `Err(...)` 向上透传，绝不能静默吞错返回 `Ok(...)`；同时不匹配代次不得误删 Vault。
#[tokio::test]
async fn clear_session_and_clear_session_if_generation_propagate_vault_delete_errors() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;

    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), test_config(&layout))
        .await
        .expect("start host");

    let mgr = HostCloudSyncManager::new(
        tokio::runtime::Handle::current(),
        Arc::clone(host.vault()),
        Arc::clone(host.endpoint()),
        Arc::clone(host.orchestrator()),
        AccessPolicy::default(),
        true,
        "Vault-Err-Host".to_owned(),
    )
    .expect("create mgr");

    let sess_a = make_stored_session(
        "http://127.0.0.1:9".to_owned(),
        "vault-clear-user-a",
        "token-a",
    );
    mgr.store_session_without_sync(sess_a)
        .await
        .expect("store session a");

    // 1. clear_session 在 Vault 删除受阻时必须返回 Err，解除阻塞后再次清理应成功删库
    {
        let _blocker = VaultDeleteBlocker::engage(host.vault().vault_path());
        let err = mgr
            .clear_session()
            .await
            .expect_err("Vault 删除失败时 clear_session 不得静默返回 Ok");
        assert!(
            err.contains("Failed to clear the cloud session from the service Vault"),
            "错误信息应包含明确上下文，实际：{err}"
        );
    }
    mgr.clear_session()
        .await
        .expect("解除 Vault 阻塞后 clear_session 应成功");
    assert!(
        host.vault()
            .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .expect("load after clear")
            .is_none()
    );

    // 2. clear_session_if_generation：匹配当前代次（新构造实例为 0）时必须向上透传 Vault 删除错误
    let sess_b = make_stored_session(
        "http://127.0.0.1:9".to_owned(),
        "vault-clear-user-b",
        "token-b",
    );
    let encoded_b = serde_json::to_vec(&sess_b).expect("encode sess_b");
    host.vault()
        .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &encoded_b)
        .await
        .expect("seed vault with sess_b");

    let mgr_gen0 = HostCloudSyncManager::new(
        tokio::runtime::Handle::current(),
        Arc::clone(host.vault()),
        Arc::clone(host.endpoint()),
        Arc::clone(host.orchestrator()),
        AccessPolicy::default(),
        true,
        "Vault-Gen0-Host".to_owned(),
    )
    .expect("create mgr_gen0");
    {
        let _blocker = VaultDeleteBlocker::engage(host.vault().vault_path());
        let err = mgr_gen0
            .clear_session_if_generation(0)
            .await
            .expect_err("Vault 删除失败时 clear_session_if_generation 不得静默返回 Ok");
        assert!(
            err.contains("Failed to clear the cloud session from the service Vault"),
            "错误信息应包含明确上下文，实际：{err}"
        );
    }

    // 3. 代次不匹配时不触碰 Vault，直接安全返回 Ok(false)
    mgr_gen0
        .store_session_without_sync(sess_b)
        .await
        .expect("store sess_b on mgr_gen0");
    assert!(
        !mgr_gen0
            .clear_session_if_generation(0)
            .await
            .expect("stale generation returns Ok(false)")
    );
    assert!(mgr_gen0.has_session());
    assert!(
        host.vault()
            .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .expect("load preserved session")
            .is_some()
    );

    mgr.shutdown().await;
    mgr_gen0.shutdown().await;
    shutdown(&host).await;
}

/// 回归测试：下发未携带 `assist_auth_mode` 的局部 `access_policy` 补丁时，
/// `settings.toml` 中的 `access_policy.allow_unattended` 必须始终对齐到有效 `assist_auth_mode`，
/// 避免 `settings.toml` 与 `orchestrator` 出现状态脑裂（含双向对齐与冷重启恢复）。
#[tokio::test]
async fn partial_access_policy_patch_keeps_settings_toml_and_orchestrator_allow_unattended_in_sync()
{
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;

    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), test_config(&layout))
        .await
        .expect("start host");

    // 1. 先启用无人值守密码并切换至 Both，确认 settings.toml 与 orchestrator 均为 true
    let (resp, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            assist_auth_mode: Some(HostAssistAuthModeDto::Both),
            unattended_secret_b64: PatchValue::Set(encode_host_secret_b64(b"sync-pass-1")),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::Both);
    assert!(host.orchestrator().access_policy().allow_unattended);
    assert!(
        host.settings_store()
            .load()
            .await
            .expect("load settings")
            .access_policy
            .allow_unattended
    );

    // 2. 下发仅含 access_policy（故意携带旧的 allow_unattended = false）的局部补丁，且不传 assist_auth_mode：
    //    allow_incoming 必须按补丁生效，同时 settings.toml 与 orchestrator 的 allow_unattended 必须保持 true 一致
    let (resp, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            access_policy: Some(AccessPolicy {
                allow_incoming: false,
                allow_unattended: false,
                ..AccessPolicy::default()
            }),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::Both);
    let orch_policy = host.orchestrator().access_policy();
    assert!(!orch_policy.allow_incoming);
    assert!(orch_policy.allow_unattended);
    let disk_settings = host.settings_store().load().await.expect("load settings");
    assert!(!disk_settings.access_policy.allow_incoming);
    assert!(
        disk_settings.access_policy.allow_unattended,
        "Both 模式下部分 access_policy 补丁不得导致 settings.toml 与 orchestrator 的 allow_unattended 脱节"
    );

    // 3. 切回 PinOnly（不传 access_policy），确认 settings.toml 与 orchestrator 同步落为 false
    let (resp, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            assist_auth_mode: Some(HostAssistAuthModeDto::PinOnly),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::TempPinOnly);
    assert!(!host.orchestrator().access_policy().allow_unattended);
    assert!(
        !host
            .settings_store()
            .load()
            .await
            .expect("load settings")
            .access_policy
            .allow_unattended
    );

    // 4. PinOnly 下下发携带 allow_unattended = true 的局部 access_policy 补丁（不传 assist_auth_mode）：
    //    allow_incoming 恢复为 true，同时 settings.toml 与 orchestrator 的 allow_unattended 必须保持 false
    let (resp, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            access_policy: Some(AccessPolicy {
                allow_incoming: true,
                allow_unattended: true,
                ..AccessPolicy::default()
            }),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);
    assert_eq!(host.assist_auth_mode(), AssistAuthMode::TempPinOnly);
    let orch_policy_pin = host.orchestrator().access_policy();
    assert!(orch_policy_pin.allow_incoming);
    assert!(!orch_policy_pin.allow_unattended);
    let disk_settings_pin = host.settings_store().load().await.expect("load settings");
    assert!(disk_settings_pin.access_policy.allow_incoming);
    assert!(
        !disk_settings_pin.access_policy.allow_unattended,
        "PinOnly 模式下部分 access_policy 补丁不得将 settings.toml 的 allow_unattended 覆写为 true"
    );

    // 5. 切为 UnattendedOnly 并验证冷重启后两边仍保持严格一致
    let (resp, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            assist_auth_mode: Some(HostAssistAuthModeDto::UnattendedOnly),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(resp, HostServiceResponse::Ok);
    shutdown(&host).await;

    let restarted =
        HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), test_config(&layout))
            .await
            .expect("restart host");
    assert_eq!(restarted.assist_auth_mode(), AssistAuthMode::UnattendedOnly);
    assert!(restarted.orchestrator().access_policy().allow_unattended);
    assert!(
        restarted
            .settings_store()
            .load()
            .await
            .expect("load restarted settings")
            .access_policy
            .allow_unattended
    );
    shutdown(&restarted).await;
}

/// 回归：控制面收到 `ClearCloudSession` 后不仅清空服务 Vault 与内存会话，
/// 还必须在非回环模式下触发一次 `relay_rebind` 剥离旧账号残留的自定义 QAD/STUN 发现提示。
#[tokio::test]
async fn wire_clear_cloud_session_strips_stale_custom_relay_hint_via_relay_rebind() {
    use nndesk_application::ports::transport::RelayPolicy;
    use nndesk_host::HeadlessHostConfig;
    use nndesk_infrastructure::LocalSealedKeyFileProvider;
    use nndesk_transport::QadState;

    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let _guard_reset = super::codec_generation::CodecGuardReset::new();
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut cfg = HeadlessHostConfig::production(layout.clone(), false);
    cfg.master_key_provider = Some(Arc::new(LocalSealedKeyFileProvider::new(
        layout.local_vault_key_path(),
    )));
    cfg.displays_override = Some(Vec::new());
    cfg.enable_audio_capture = false;

    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), cfg)
        .await
        .expect("start non-loopback host");

    let relay_url = "https://127.0.0.1:19443/relay";
    let session_json = serde_json::json!({
        "server_url": "http://127.0.0.1:9",
        "username": "clear-relay-user",
        "token": "tok-1",
        "relay_url": relay_url,
        "relay_quic_port": 17842
    })
    .to_string();

    let (set_resp, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            relay_policy: Some(RelayPolicy::Custom(vec![relay_url.to_owned()])),
            enable_lan_discovery: Some(false),
            account_session_json: PatchValue::Set(session_json),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(set_resp, HostServiceResponse::Ok);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let state = host.endpoint().custom_relay_hint().qad_state(relay_url);
        if matches!(state, QadState::Configured { port: 17842, .. }) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等待应用带 QAD 提示的自建中继超时，当前：{state:?}");
        }
        tokio::task::yield_now().await;
    }

    let (clear_resp, _) = execute_wire(&host, HostServiceRequest::ClearCloudSession).await;
    assert_eq!(clear_resp, HostServiceResponse::Ok);
    assert!(
        host.vault()
            .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .expect("load vault after ClearCloudSession")
            .is_none()
    );

    let clear_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let state = host.endpoint().custom_relay_hint().qad_state(relay_url);
        if state == QadState::Unknown {
            break;
        }
        if tokio::time::Instant::now() >= clear_deadline {
            panic!("ClearCloudSession 后未剥离旧账号 QAD 提示，当前：{state:?}");
        }
        tokio::task::yield_now().await;
    }

    shutdown(&host).await;
}
