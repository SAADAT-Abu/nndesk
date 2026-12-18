//! 桌面端账号会话代次防误清（`session_generation`）与纯 STUN `DefaultN0` 发现提示回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_application::{
    DefaultHostAuthVerifier, HostSessionConfig, HostSessionOrchestrator,
    ports::{storage::AppSettings, storage::SecretVault, transport::RelayPolicy},
};
use nndesk_desktop::{
    account_sync::{AccountSyncInit, AccountSyncManager},
    runtime::load_vault_service_secrets,
    service_host_client::ServiceHostClient,
};
use nndesk_domain::{AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, StreamProfile};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, LocalSealedKeyFileProvider, PatchValue,
    SqliteDeviceRepository, TomlSettingsStore,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, oneshot},
};

/// 构造测试 `AccountSyncManager` 及可观测其策略的 `HostSessionOrchestrator`。
async fn build_account_manager_with_orchestrator(
    dir: &std::path::Path,
) -> (Arc<AccountSyncManager>, Arc<HostSessionOrchestrator>) {
    build_account_manager_with_service(dir, None).await
}

/// 构造可注入委派服务客户端的测试管理器，供跨进程注销竞态回归复用。
async fn build_account_manager_with_service(
    dir: &std::path::Path,
    service_host: Option<Arc<ServiceHostClient>>,
) -> (Arc<AccountSyncManager>, Arc<HostSessionOrchestrator>) {
    let layout = DataDirLayout::from_root(dir.to_path_buf()).expect("layout");
    let vault = Arc::new(EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    ));
    let device_repo =
        Arc::new(SqliteDeviceRepository::open(layout.devices_db_path()).expect("device repo"));
    let settings_store = Arc::new(TomlSettingsStore::from_layout(&layout));
    let cached_settings = Arc::new(Mutex::new(AppSettings::default()));
    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind loopback endpoint"),
    );
    let orchestrator = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "Desktop-Test".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: Default::default(),
                displays: Vec::new(),
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("create HostSessionOrchestrator"),
    );
    let manager = AccountSyncManager::new(AccountSyncInit {
        runtime_handle: tokio::runtime::Handle::current(),
        vault,
        device_repo,
        settings_store,
        cached_settings,
        endpoint,
        host_orchestrator: Arc::clone(&orchestrator),
        initial_policy: AccessPolicy::default(),
        allow_same_account: true,
        device_name: "Desktop-Test".to_owned(),
        service_host,
    })
    .expect("create AccountSyncManager");
    (manager, orchestrator)
}

/// 保留原测试入口，仅返回账号管理器。
async fn build_account_manager(dir: &std::path::Path) -> Arc<AccountSyncManager> {
    build_account_manager_with_orchestrator(dir).await.0
}

/// 生成符合 `ServerDeviceView` 契约的单台设备 JSON。
fn device_view_json(endpoint_id: &str, name: &str) -> String {
    format!(
        r#"{{"endpoint_id":"{endpoint_id}","name":"{name}","os":"windows","role":"host","favorite":false,"wol_mac":null,"wol_broadcast":null,"relay_url":null,"direct_addrs":[],"last_seen_at":"2026-01-01T00:00:00Z","online":true}}"#
    )
}

/// 生成设备清单响应 JSON，便于mock云端同账号主机列表。
fn devices_response_json(devices: &[(&str, &str)]) -> String {
    let items = devices
        .iter()
        .map(|(endpoint_id, name)| device_view_json(endpoint_id, name))
        .collect::<Vec<_>>()
        .join(",");
    format!(r#"{{"devices":[{items}],"controller_endpoint_ids":[]}}"#)
}

/// 生成登录成功响应 JSON。
fn login_response_json(token: &str, username: &str) -> String {
    format!(
        r#"{{"token":"{token}","expires_at":"2099-01-01T00:00:00Z","user":{{"id":"u-{username}","username":"{username}"}}}}"#
    )
}

/// 判断编排器当前策略是否仍授予指定端点动态信任。
fn policy_has_trusted_peer(orchestrator: &HostSessionOrchestrator, endpoint_id: &str) -> bool {
    let Ok(endpoint) = EndpointIdentity::parse(endpoint_id) else {
        return false;
    };
    orchestrator
        .access_policy()
        .trusted_peers
        .iter()
        .any(|record| record.peer_endpoint == endpoint && !record.revoked)
}

/// 读取 HTTP/1.1 请求并返回请求行。
async fn read_request_line(stream: &mut TcpStream) -> String {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 512];
    loop {
        let n = stream.read(&mut chunk).await.expect("read req");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// 写出标准 JSON HTTP 响应。
async fn write_json(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await.expect("write resp");
}

/// 启动可编程的账号 HTTP 服务；可选的 DELETE 门控用于把旧注销请求悬停在新登录窗口内。
#[cfg(windows)]
fn spawn_account_http_server(
    listener: TcpListener,
    username: String,
    token: String,
    devices_json: String,
    delete_gate: Option<(oneshot::Sender<()>, Arc<Notify>)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut delete_gate = delete_gate;
        loop {
            let (mut stream, _) = listener.accept().await.expect("accept account http");
            let line = read_request_line(&mut stream).await;
            if line.starts_with("POST /api/v1/auth/login") {
                write_json(
                    &mut stream,
                    "200 OK",
                    &login_response_json(&token, &username),
                )
                .await;
            } else if line.starts_with("GET /api/v1/health") {
                write_json(
                    &mut stream,
                    "200 OK",
                    r#"{"status":"ok","version":"0.1.29","relay_url":null,"embedded_relay_enabled":false,"registration_mode":"open"}"#,
                )
                .await;
            } else if line.starts_with("POST /api/v1/devices") {
                write_json(
                    &mut stream,
                    "200 OK",
                    &device_view_json("register-http", "Desktop-Test"),
                )
                .await;
            } else if line.starts_with("GET /api/v1/devices") {
                write_json(&mut stream, "200 OK", &devices_json).await;
            } else if line.starts_with("DELETE /api/v1/devices/") {
                if let Some((entered_tx, release)) = delete_gate.take() {
                    let _ = entered_tx.send(());
                    release.notified().await;
                }
                write_json(&mut stream, "200 OK", "{}").await;
            } else if line.starts_with("POST /api/v1/auth/logout") {
                write_json(&mut stream, "200 OK", "{}").await;
            } else {
                write_json(&mut stream, "404 Not Found", "{}").await;
            }
        }
    })
}

/// 启动记录全部控制请求的测试命名管道；UpdateConfig 故意快速失败，避免后台收敛请求干扰竞态断言。
#[cfg(windows)]
fn spawn_service_request_recorder(
    pipe_name: String,
    snapshot: nndesk_infrastructure::HostServiceSnapshot,
) -> (
    Arc<Mutex<Vec<nndesk_infrastructure::HostServiceRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    use nndesk_infrastructure::{
        HostServiceRequest, HostServiceResponse, create_host_control_pipe_server,
        read_host_ipc_frame, verify_host_control_pipe_client, write_host_ipc_frame,
    };

    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let mut server = create_host_control_pipe_server(&pipe_name, true).expect("create test pipe");
    let join = tokio::spawn(async move {
        loop {
            server.connect().await.expect("connect test pipe");
            verify_host_control_pipe_client(&server, true).expect("verify test client");
            let request: HostServiceRequest = read_host_ipc_frame(&mut server)
                .await
                .expect("read test request")
                .expect("request present");
            recorded
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(request.clone());
            let response = match request {
                HostServiceRequest::GetSnapshot => {
                    HostServiceResponse::Snapshot(Box::new(snapshot.clone()))
                }
                HostServiceRequest::UpdateConfig(_) => HostServiceResponse::Error {
                    message: "test recorder stops convergence".to_owned(),
                },
                HostServiceRequest::ClearCloudSession => HostServiceResponse::Ok,
                other => HostServiceResponse::Error {
                    message: format!("unexpected test request: {other:?}"),
                },
            };
            write_host_ipc_frame(&mut server, &response)
                .await
                .expect("write test response");
            server = create_host_control_pipe_server(&pipe_name, false).expect("next test pipe");
        }
    });
    (requests, join)
}

/// 判断控制请求是否携带指定令牌的账号会话 Set 补丁。
#[cfg(windows)]
fn service_request_sets_token(
    request: &nndesk_infrastructure::HostServiceRequest,
    token: &str,
) -> bool {
    match request {
        nndesk_infrastructure::HostServiceRequest::UpdateConfig(patch) => matches!(
            &patch.account_session_json,
            PatchValue::Set(json) if json.contains(token)
        ),
        _ => false,
    }
}

/// 判断控制请求是否会清除服务侧账号会话（显式 ClearCloudSession 或 UpdateConfig Clear）。
#[cfg(windows)]
fn service_request_clears_account_session(
    request: &nndesk_infrastructure::HostServiceRequest,
) -> bool {
    match request {
        nndesk_infrastructure::HostServiceRequest::ClearCloudSession => true,
        nndesk_infrastructure::HostServiceRequest::UpdateConfig(patch) => {
            matches!(patch.account_session_json, PatchValue::Clear)
        }
        _ => false,
    }
}

/// 等待录制器出现符合条件的控制请求，返回其在请求列表中的位置。
#[cfg(windows)]
async fn wait_for_service_request_index(
    requests: &Arc<Mutex<Vec<nndesk_infrastructure::HostServiceRequest>>>,
    predicate: impl Fn(&nndesk_infrastructure::HostServiceRequest) -> bool,
) -> usize {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let index = {
                let recorded = requests.lock().unwrap_or_else(|p| p.into_inner());
                recorded.iter().position(&predicate)
            };
            if let Some(index) = index {
                break index;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for service request")
}

/// 回归：启动服务配置移交必须复用账号会话解码器，把注销墓碑映射为明确 `Clear`，
/// 而不能把墓碑 JSON 当作合法会话 `Set` 发给 host 控制面。
#[tokio::test]
async fn logout_marker_bootstrap_loads_clear_instead_of_set() {
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let vault = EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    );
    vault
        .store_secret("nndesk/account/session/v1", br#"{"state":"logged_out"}"#)
        .await
        .expect("seed logout marker");

    let loaded = load_vault_service_secrets(&vault).await;

    assert!(loaded.account_session_json.is_none());
    assert!(
        matches!(loaded.account_session_patch, PatchValue::Clear),
        "注销墓碑必须翻译为 PatchValue::Clear，实际为 {:?}",
        loaded.account_session_patch
    );
}

/// 回归：启动恢复旧会话时 `/api/v1/me` 若在用户完成新账号登录之后才返回 `401 unauthorized`，
/// 必须因为 `session_generation` 已推进而被忽略，绝不能误清刚登录的新会话。
#[tokio::test]
async fn stale_restore_unauthorized_cannot_wipe_newer_logged_in_session() {
    let dir = tempdir().expect("tempdir");
    let mgr = build_account_manager(dir.path()).await;

    // 1. 预置服务器 A：`/api/v1/me` 到达后挂起，等待新登录完成后再吐出 401 unauthorized。
    let listener_a = TcpListener::bind("127.0.0.1:0").await.expect("bind A");
    let url_a = format!("http://{}", listener_a.local_addr().expect("addr A"));
    let (me_entered_tx, me_entered_rx) = oneshot::channel::<()>();
    let release_me = Arc::new(Notify::new());
    let release_me_srv = Arc::clone(&release_me);
    let srv_a = tokio::spawn(async move {
        let (mut stream, _) = listener_a.accept().await.expect("accept A /auth/me");
        let line = read_request_line(&mut stream).await;
        assert!(
            line.starts_with("GET /api/v1/auth/me"),
            "unexpected request line: {line}"
        );
        let _ = me_entered_tx.send(());
        release_me_srv.notified().await;
        write_json(
            &mut stream,
            "401 Unauthorized",
            r#"{"error":{"code":"unauthorized","message":"expired"}}"#,
        )
        .await;
    });

    // 在 Vault 写入旧会话并启动 restore_saved_session。
    let seeded = serde_json::json!({
        "server_url": url_a,
        "username": "old-alice",
        "token": "old-token",
        "relay_url": null
    })
    .to_string();
    // 借用公开路径通过独立 Vault 实例写入种子会话。
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let seed_vault = EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    );
    seed_vault
        .store_secret("nndesk/account/session/v1", seeded.as_bytes())
        .await
        .expect("seed old session");

    let restore_mgr = Arc::clone(&mgr);
    let restore_task = tokio::spawn(async move {
        restore_mgr.restore_saved_session().await;
    });
    tokio::time::timeout(Duration::from_secs(3), me_entered_rx)
        .await
        .expect("restore reaches /api/v1/me")
        .expect("me_entered");

    // 2. 启动服务器 B 并完成新账号 bob 登录（含纯 STUN v2 发现元信息）。
    let listener_b = TcpListener::bind("127.0.0.1:0").await.expect("bind B");
    let url_b = format!("http://{}", listener_b.local_addr().expect("addr B"));
    let srv_b = tokio::spawn(async move {
        for _ in 0..4 {
            let (mut stream, _) = listener_b.accept().await.expect("accept B");
            let line = read_request_line(&mut stream).await;
            if line.starts_with("POST /api/v1/auth/login") {
                write_json(
                    &mut stream,
                    "200 OK",
                    r#"{"token":"new-bob-token","expires_at":"2099-01-01T00:00:00Z","user":{"id":"u-bob","username":"bob"}}"#,
                )
                .await;
            } else if line.starts_with("GET /api/v1/health") {
                write_json(
                    &mut stream,
                    "200 OK",
                    r#"{"status":"ok","version":"0.1.29","relay_url":null,"embedded_relay_enabled":false,"registration_mode":"open","nat_discovery":{"version":2,"stun_sites":[{"id":"edge","host":"198.51.100.7","ports":[3478,3479],"supports_rfc5780":false}],"qad":[]}}"#,
                )
                .await;
            } else if line.starts_with("POST /api/v1/devices") {
                write_json(
                    &mut stream,
                    "200 OK",
                    r#"{"endpoint_id":"b","name":"Desktop-Test","os":"windows","favorite":false,"wol_mac":null,"wol_broadcast":null,"relay_url":null,"direct_addrs":[],"last_seen_at":"2026-01-01T00:00:00Z","online":true}"#,
                )
                .await;
            } else if line.starts_with("GET /api/v1/devices") {
                write_json(
                    &mut stream,
                    "200 OK",
                    r#"{"devices":[],"controller_endpoint_ids":[]}"#,
                )
                .await;
            } else {
                write_json(&mut stream, "404 Not Found", "{}").await;
            }
        }
    });

    let logged_in = mgr
        .login(&url_b, "bob", "StrongPass!2026")
        .await
        .expect("login bob");
    assert!(logged_in.signed_in);
    assert_eq!(logged_in.username.as_deref(), Some("bob"));

    // 3. 放行旧会话迟到的 401 unauthorized；bob 会话必须安然无恙。
    release_me.notify_one();
    restore_task.await.expect("restore task join");
    srv_a.await.expect("srv_a join");
    srv_b.await.expect("srv_b join");

    let current = mgr.snapshot();
    assert!(current.signed_in, "旧会话 401 不得清空更新的登录会话");
    assert_eq!(current.username.as_deref(), Some("bob"));

    // 4. 顺便验证纯 STUN 服务器在 DefaultN0 下仍提取 stun_sites，且 Disabled 返回空。
    let default_hint = mgr.nat_discovery_hint_for(&RelayPolicy::DefaultN0);
    assert_eq!(
        default_hint.stun_addrs,
        [
            "198.51.100.7:3478".parse().unwrap(),
            "198.51.100.7:3479".parse().unwrap(),
        ]
    );
    let disabled_hint = mgr.nat_discovery_hint_for(&RelayPolicy::Disabled);
    assert!(disabled_hint.stun_addrs.is_empty());

    mgr.shutdown().await;
}

/// 回归 P0：账号 A 的迟到成功设备清单响应到达时账号 B 已登录，
/// 必须按会话代次丢弃，且切换账号那一刻立即清除 A 的动态信任，绝不能把 A 设备授予 B 会话。
#[tokio::test]
async fn stale_successful_cloud_response_cannot_leak_previous_account_trust() {
    let dir = tempdir().expect("tempdir");
    let (mgr, orchestrator) = build_account_manager_with_orchestrator(dir.path()).await;
    let endpoint_a = "aaaa1111aaaa1111";
    let endpoint_b = "bbbb2222bbbb2222";
    let a_devices = devices_response_json(&[(endpoint_a, "Alice Workstation")]);
    let b_devices = devices_response_json(&[(endpoint_b, "Bob Workstation")]);

    // 服务器 A：前 4 个请求完成 alice 登录；第 5/6 个请求来自后台 sync_devices，
    // 其中设备清单响应挂起，等 B 会话安装后再释放，模拟跨账号迟到成功响应。
    let listener_a = TcpListener::bind("127.0.0.1:0").await.expect("bind A");
    let url_a = format!("http://{}", listener_a.local_addr().expect("addr A"));
    let (stale_list_entered_tx, stale_list_entered_rx) = oneshot::channel::<()>();
    let release_stale = Arc::new(Notify::new());
    let release_stale_srv = Arc::clone(&release_stale);
    let a_devices_srv = a_devices.clone();
    let srv_a = tokio::spawn(async move {
        let mut stale_list_entered_tx = Some(stale_list_entered_tx);
        let mut request_index = 0usize;
        loop {
            let (mut stream, _) = listener_a.accept().await.expect("accept A");
            request_index += 1;
            let line = read_request_line(&mut stream).await;
            if line.starts_with("POST /api/v1/auth/login") {
                write_json(
                    &mut stream,
                    "200 OK",
                    &login_response_json("alice-token", "alice"),
                )
                .await;
            } else if line.starts_with("GET /api/v1/health") {
                write_json(
                    &mut stream,
                    "200 OK",
                    r#"{"status":"ok","version":"0.1.29","relay_url":null,"embedded_relay_enabled":false,"registration_mode":"open"}"#,
                )
                .await;
            } else if line.starts_with("POST /api/v1/devices") {
                write_json(
                    &mut stream,
                    "200 OK",
                    &device_view_json("register0001", "Desktop-Test"),
                )
                .await;
            } else if line.starts_with("GET /api/v1/devices") {
                if request_index == 4 {
                    write_json(&mut stream, "200 OK", &a_devices_srv).await;
                } else {
                    if let Some(tx) = stale_list_entered_tx.take() {
                        let _ = tx.send(());
                    }
                    release_stale_srv.notified().await;
                    write_json(&mut stream, "200 OK", &a_devices_srv).await;
                }
            } else {
                write_json(&mut stream, "404 Not Found", "{}").await;
            }
            if request_index >= 6 {
                break;
            }
        }
    });

    let logged_in_a = mgr
        .login(&url_a, "alice", "StrongPass!2026")
        .await
        .expect("login alice");
    assert!(logged_in_a.signed_in);
    assert!(
        policy_has_trusted_peer(&orchestrator, endpoint_a),
        "alice 登录后其云端设备应进入动态信任"
    );

    // 触发一次 A 会话下的设备同步，并让其 list_devices响应悬停。
    let sync_mgr = Arc::clone(&mgr);
    let sync_task = tokio::spawn(async move { sync_mgr.sync_devices().await });
    tokio::time::timeout(Duration::from_secs(3), stale_list_entered_rx)
        .await
        .expect("stale A list_devices entered")
        .expect("stale list signal");

    // 服务器 B：bob 登录并返回自己的设备列表。
    let listener_b = TcpListener::bind("127.0.0.1:0").await.expect("bind B");
    let url_b = format!("http://{}", listener_b.local_addr().expect("addr B"));
    let b_devices_srv = b_devices.clone();
    let srv_b = tokio::spawn(async move {
        for _ in 0..4 {
            let (mut stream, _) = listener_b.accept().await.expect("accept B");
            let line = read_request_line(&mut stream).await;
            if line.starts_with("POST /api/v1/auth/login") {
                write_json(
                    &mut stream,
                    "200 OK",
                    &login_response_json("bob-token", "bob"),
                )
                .await;
            } else if line.starts_with("GET /api/v1/health") {
                write_json(
                    &mut stream,
                    "200 OK",
                    r#"{"status":"ok","version":"0.1.29","relay_url":null,"embedded_relay_enabled":false,"registration_mode":"open"}"#,
                )
                .await;
            } else if line.starts_with("POST /api/v1/devices") {
                write_json(
                    &mut stream,
                    "200 OK",
                    &device_view_json("register0002", "Desktop-Test"),
                )
                .await;
            } else if line.starts_with("GET /api/v1/devices") {
                write_json(&mut stream, "200 OK", &b_devices_srv).await;
            } else {
                write_json(&mut stream, "404 Not Found", "{}").await;
            }
        }
    });

    let login_mgr = Arc::clone(&mgr);
    let login_url_b = url_b.clone();
    let login_task = tokio::spawn(async move {
        login_mgr
            .login(&login_url_b, "bob", "StrongPass!2026")
            .await
    });

    // B 的内存会话安装发生在其等待 sync_lock 之前；此时必须已经撤销 A 的动态信任。
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if mgr.snapshot().username.as_deref() == Some("bob") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bob session installed while A response is stale");
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if !policy_has_trusted_peer(&orchestrator, endpoint_a) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("switching account immediately clears previous dynamic trust");
    assert!(!policy_has_trusted_peer(&orchestrator, endpoint_a));

    // 释放 A 的迟到成功响应；它必须被代次校验丢弃，随后 B 的同步才能继续。
    release_stale.notify_one();
    let stale_count = tokio::time::timeout(Duration::from_secs(3), sync_task)
        .await
        .expect("stale sync timeout")
        .expect("stale sync task panicked")
        .expect("stale sync should complete");
    assert_eq!(stale_count, 0, "过期会话响应不得计入当前账号同步结果");

    let logged_in_b = tokio::time::timeout(Duration::from_secs(3), login_task)
        .await
        .expect("login bob timeout")
        .expect("login bob task panicked")
        .expect("login bob");
    assert!(logged_in_b.signed_in);
    assert_eq!(logged_in_b.username.as_deref(), Some("bob"));

    let policy = orchestrator.access_policy();
    assert!(
        !policy
            .trusted_peers
            .iter()
            .any(|record| record.peer_endpoint.as_str() == endpoint_a && !record.revoked),
        "账号 A 的设备绝不能在账号 B 会话下获得信任"
    );
    assert!(
        policy.trusted_peers.iter().any(|record| {
            record.peer_endpoint.as_str() == endpoint_b
                && record.granted_mode == AccessMode::FullControl
                && !record.revoked
        }),
        "账号 B 自己的设备应正常获得动态信任"
    );

    srv_a.await.expect("srv_a join");
    srv_b.await.expect("srv_b join");
    mgr.shutdown().await;
}

/// 回归 P1：本地 Vault 删除失败时 logout 必须返回错误，
/// 但内存会话与动态信任必须已经撤销，不能报告成功却保留可恢复凭据对应的权限。
#[tokio::test]
async fn logout_surfaces_vault_delete_failure_after_revoking_memory_trust() {
    let dir = tempdir().expect("tempdir");
    let (mgr, orchestrator) = build_account_manager_with_orchestrator(dir.path()).await;
    let endpoint_a = "cccc3333cccc3333";
    let a_devices = devices_response_json(&[(endpoint_a, "Alice Workstation")]);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind logout server");
    let url = format!(
        "http://{}",
        listener.local_addr().expect("addr logout server")
    );
    let srv = tokio::spawn(async move {
        for _ in 0..5 {
            let (mut stream, _) = listener.accept().await.expect("accept logout server");
            let line = read_request_line(&mut stream).await;
            if line.starts_with("POST /api/v1/auth/login") {
                write_json(
                    &mut stream,
                    "200 OK",
                    &login_response_json("alice-token", "alice"),
                )
                .await;
            } else if line.starts_with("GET /api/v1/health") {
                write_json(
                    &mut stream,
                    "200 OK",
                    r#"{"status":"ok","version":"0.1.29","relay_url":null,"embedded_relay_enabled":false,"registration_mode":"open"}"#,
                )
                .await;
            } else if line.starts_with("POST /api/v1/devices") {
                write_json(
                    &mut stream,
                    "200 OK",
                    &device_view_json("register0003", "Desktop-Test"),
                )
                .await;
            } else if line.starts_with("GET /api/v1/devices") {
                write_json(&mut stream, "200 OK", &a_devices).await;
            } else if line.starts_with("POST /api/v1/auth/logout") {
                write_json(&mut stream, "200 OK", r#"{"status":"ok"}"#).await;
            } else {
                write_json(&mut stream, "404 Not Found", "{}").await;
            }
        }
    });

    mgr.login(&url, "alice", "StrongPass!2026")
        .await
        .expect("login alice");
    assert!(
        policy_has_trusted_peer(&orchestrator, endpoint_a),
        "登录后应存在动态信任以便验证注销撤销"
    );

    // 将 vault.toml 替换为同名目录，使 delete_secret/stable 写入均失败，模拟持久层故障。
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let vault_path = layout.vault_path();
    std::fs::remove_file(&vault_path).expect("remove vault file before fault injection");
    std::fs::create_dir(&vault_path).expect("replace vault file with directory");

    let logout_result = mgr.logout().await;
    assert!(
        logout_result.is_err(),
        "Vault 删除失败必须向调用方传播，而非返回 Ok(())：{logout_result:?}"
    );
    assert!(
        !mgr.snapshot().signed_in,
        "即使 Vault 删除失败，内存会话也必须立即清除"
    );
    assert!(
        !policy_has_trusted_peer(&orchestrator, endpoint_a),
        "即使 Vault 删除失败，旧账号动态信任也必须立即撤销"
    );

    srv.await.expect("logout server join");
    mgr.shutdown().await;
}

/// 回归 P1：Vault 中残留的显式注销墓碑绝不能被当作可恢复会话在启动时静默恢复。
#[tokio::test]
async fn logged_out_vault_marker_prevents_stale_session_restore() {
    let dir = tempdir().expect("tempdir");
    let mgr = build_account_manager(dir.path()).await;
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let seed_vault = EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    );
    // 同时带有合法会话字段，确保若实现误解析为 StoredAccountSession 也会尝试恢复，从而暴露回归。
    let marker = br#"{"state":"logged_out","server_url":"stale","username":"stale-alice","token":"stale-token","relay_url":null}"#;
    seed_vault
        .store_secret("nndesk/account/session/v1", marker)
        .await
        .expect("seed logout marker");

    mgr.restore_saved_session().await;

    assert!(
        !mgr.snapshot().signed_in,
        "显式注销墓碑不得被静默恢复为登录会话"
    );
    mgr.shutdown().await;
}

/// 回归 P1：旧账号的远程 DELETE 悬停期间完成新登录后，
/// 旧 logout 绝不能在响应到达时向系统服务补发针对新会话的清除请求。
#[cfg(windows)]
#[tokio::test]
async fn slow_remote_logout_cannot_clear_newer_login() {
    use nndesk_infrastructure::HostServiceSnapshot;

    let dir = tempdir().expect("tempdir");
    let pipe_name = format!(
        r"\\.\pipe\nndesk-test-account-logout-{}",
        uuid::Uuid::new_v4()
    );
    let snapshot = HostServiceSnapshot {
        endpoint_id: EndpointIdentity::parse("e".repeat(64)).expect("service endpoint"),
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Desktop-Test".to_owned(),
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
    let (requests, service_join) =
        spawn_service_request_recorder(pipe_name.clone(), snapshot.clone());
    let (service_tx, _service_rx) = crossbeam_channel::unbounded();
    let service = ServiceHostClient::from_test_snapshot(
        pipe_name,
        tokio::runtime::Handle::current(),
        snapshot,
        service_tx,
    );
    let (mgr, _orchestrator) =
        build_account_manager_with_service(dir.path(), Some(Arc::clone(&service))).await;

    // A 登录后，logout 的 DELETE 响应被门控挂起。
    let listener_a = TcpListener::bind("127.0.0.1:0").await.expect("bind A");
    let url_a = format!("http://{}", listener_a.local_addr().expect("addr A"));
    let (delete_entered_tx, delete_entered_rx) = oneshot::channel::<()>();
    let release_delete = Arc::new(Notify::new());
    let http_a = spawn_account_http_server(
        listener_a,
        "alice".to_owned(),
        "alice-token".to_owned(),
        devices_response_json(&[]),
        Some((delete_entered_tx, Arc::clone(&release_delete))),
    );
    mgr.login(&url_a, "alice", "StrongPass!2026")
        .await
        .expect("login alice");
    wait_for_service_request_index(&requests, |request| {
        service_request_sets_token(request, "alice-token")
    })
    .await;

    let logout_mgr = Arc::clone(&mgr);
    let logout_task = tokio::spawn(async move { logout_mgr.logout().await });
    tokio::time::timeout(Duration::from_secs(3), delete_entered_rx)
        .await
        .expect("old logout reached slow DELETE")
        .expect("DELETE gate signal");

    // 在旧 DELETE 返回前完成 B 登录，并确认新会话已经推送到服务欲同步状态。
    let listener_b = TcpListener::bind("127.0.0.1:0").await.expect("bind B");
    let url_b = format!("http://{}", listener_b.local_addr().expect("addr B"));
    let http_b = spawn_account_http_server(
        listener_b,
        "bob".to_owned(),
        "bob-token".to_owned(),
        devices_response_json(&[]),
        None,
    );
    let logged_in_b = mgr
        .login(&url_b, "bob", "StrongPass!2026")
        .await
        .expect("login bob during old logout");
    assert_eq!(logged_in_b.username.as_deref(), Some("bob"));
    let bob_request_index = wait_for_service_request_index(&requests, |request| {
        service_request_sets_token(request, "bob-token")
    })
    .await;

    // 放行旧远程响应并等待整个旧 logout 结束；此后不应再出现任何针对 B 的清除请求。
    release_delete.notify_one();
    let logout_result = tokio::time::timeout(Duration::from_secs(5), logout_task)
        .await
        .expect("old logout timeout")
        .expect("old logout task panicked");
    assert!(
        logout_result.is_ok(),
        "old logout should finish cleanly: {logout_result:?}"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;

    let late_clears = {
        let recorded = requests.lock().unwrap_or_else(|p| p.into_inner());
        recorded
            .iter()
            .skip(bob_request_index + 1)
            .filter(|request| service_request_clears_account_session(request))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(
        late_clears.is_empty(),
        "旧 logout 不得在新登录后清除服务会话：{late_clears:?}"
    );
    assert_eq!(mgr.snapshot().username.as_deref(), Some("bob"));

    http_a.abort();
    http_b.abort();
    service_join.abort();
    service.shutdown();
    mgr.shutdown().await;
}
