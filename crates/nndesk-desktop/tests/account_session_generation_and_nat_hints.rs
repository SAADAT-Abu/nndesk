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
use nndesk_desktop::account_sync::{AccountSyncInit, AccountSyncManager};
use nndesk_domain::{AccessPolicy, DeviceOs, StreamProfile};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, LocalSealedKeyFileProvider, SqliteDeviceRepository,
    TomlSettingsStore,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, oneshot},
};

/// 构造测试 `AccountSyncManager` 所需的隔离依赖环境。
async fn build_account_manager(dir: &std::path::Path) -> Arc<AccountSyncManager> {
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
    AccountSyncManager::new(AccountSyncInit {
        runtime_handle: tokio::runtime::Handle::current(),
        vault,
        device_repo,
        settings_store,
        cached_settings,
        endpoint,
        host_orchestrator: orchestrator,
        initial_policy: AccessPolicy::default(),
        allow_same_account: true,
        device_name: "Desktop-Test".to_owned(),
        service_host: None,
    })
    .expect("create AccountSyncManager")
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
