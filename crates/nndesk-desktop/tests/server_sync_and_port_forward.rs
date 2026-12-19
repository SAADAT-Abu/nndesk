//! Wave 6B 自建服务器账号/设备同步闭环与 Plane 3 真实 TCP 端口映射集成测试：
//! 1. 进程内环回 HTTP/1.1 测试服务器实现 `nndesk-server/docs/api.md` 全部 `/api/v1/*` 契约，
//!    端到端验证健康探测、注册/登录、Vault 加密持久化自动恢复、双节点云端设备同步、重命名/收藏同步
//!    以及「同账号免 PIN 信任节点（`TrustedPeerKey`）」零 PIN 建链；
//! 2. 在双端真实 Iroh QUIC 会话上验证 `PortForwardRuntime` 经 Plane 3 `BulkChannelKind::PortForward`
//!    穿透至被控端真实本地 TCP Echo 服务完成全双工字节往返。
//!
//! @author kongweiguang

mod common;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AuthMethod, FileTransferService, ShutdownDeadline, ViewerConnectRequest,
    ports::transport::TransportEndpoint,
};
use nndesk_desktop::{
    port_forward_runtime::PortForwardRuntime,
    runtime::DesktopRuntime,
    shared_peer::current_device_os,
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceStatus, PortForwardDirection, PortMappingRule, PortProtocol,
    SessionPhase, StreamProfile,
};
use nndesk_infrastructure::DataDirLayout;
use nndesk_ui::{RegistrationErrorKind, RegistrationMode, SessionLaunchRequest};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use uuid::Uuid;

use crate::common::{h264_software_caps, setup_real_host};

/// 进程内环回测试服务器的内存账号与设备注册表（严格对齐 `nndesk-server/docs/api.md` v1）。
#[derive(Default)]
struct MockServerState {
    users: HashMap<String, String>,
    tokens: HashMap<String, String>,
    devices: HashMap<String, Value>,
    patched_names: Vec<(String, String)>,
    registration_mode: String,
    invite_code: Option<String>,
    legacy_registration_error: bool,
}

/// 启动环回 HTTP/1.1 测试服务器，返回基础 URL（`http://127.0.0.1:{port}`）与可观测状态引用。
async fn spawn_mock_nndesk_server() -> (
    String,
    Arc<Mutex<MockServerState>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock http server");
    let addr = listener.local_addr().expect("mock server local_addr");
    let state = Arc::new(Mutex::new(MockServerState::default()));
    let state_loop = Arc::clone(&state);

    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&state_loop);
            tokio::spawn(async move {
                handle_http_conn(stream, st).await;
            });
        }
    });
    (format!("http://{addr}"), state, handle)
}

/// 读取单条 HTTP/1.1 请求（含 `Content-Length` 正文）并按 `/api/v1/*` 契约返回 JSON 响应。
async fn handle_http_conn(mut stream: TcpStream, state: Arc<Mutex<MockServerState>>) {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head_str.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();

    let mut content_len = 0usize;
    let mut bearer: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            } else if key == "authorization"
                && let Some(tok) = val.strip_prefix("Bearer ")
            {
                bearer = Some(tok.trim().to_owned());
            }
        }
    }
    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body_bytes = &buf[body_start..(body_start + content_len).min(buf.len())];
    let body_json: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);

    let (status, resp_body) = route_mock_api(&method, &path, bearer.as_deref(), &body_json, &state);
    let payload = serde_json::to_vec(&resp_body).unwrap_or_default();
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(&payload).await;
    let _ = stream.shutdown().await;
}

/// 路由全部 10 个 `/api/v1/*` 契约端点，严格校验 Bearer Token 并维护多节点设备簿状态。
fn route_mock_api(
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &Value,
    state: &Arc<Mutex<MockServerState>>,
) -> (&'static str, Value) {
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    let registration_mode = if guard.registration_mode.is_empty() {
        "open".to_owned()
    } else {
        guard.registration_mode.clone()
    };
    match (method, path) {
        ("GET", "/api/v1/health") => (
            "200 OK",
            json!({
                "status": "ok",
                "version": "0.1.0-test",
                "relay_url": null,
                "embedded_relay_enabled": false,
                "registration_mode": registration_mode
            }),
        ),
        ("POST", "/api/v1/auth/register") => {
            if guard.legacy_registration_error {
                let message = if registration_mode == "closed" {
                    "注册已关闭"
                } else {
                    "邀请码无效或缺失"
                };
                // 旧版服务器直接返回非信封文本；JSON 字符串仅便于复用现有响应写出逻辑。
                return ("403 Forbidden", json!(message));
            }
            if registration_mode == "closed" {
                return (
                    "403 Forbidden",
                    json!({ "error": { "code": "registration_closed", "message": "注册已关闭" } }),
                );
            }
            if registration_mode == "invite" {
                let provided = body["invite_code"]
                    .as_str()
                    .map(str::trim)
                    .filter(|code| !code.is_empty());
                if provided != guard.invite_code.as_deref() {
                    return (
                        "403 Forbidden",
                        json!({ "error": { "code": "invite_code_invalid", "message": "邀请码无效或缺失" } }),
                    );
                }
            }
            let username = body["username"].as_str().unwrap_or_default().to_owned();
            let password = body["password"].as_str().unwrap_or_default().to_owned();
            guard.users.insert(username.clone(), password);
            let token = format!("tok-{}", Uuid::new_v4());
            guard.tokens.insert(token.clone(), username.clone());
            (
                "201 Created",
                json!({
                    "token": token,
                    "expires_at": "2030-01-01T00:00:00Z",
                    "user": { "id": "u-1", "username": username }
                }),
            )
        }
        ("POST", "/api/v1/auth/login") => {
            let username = body["username"].as_str().unwrap_or_default();
            let password = body["password"].as_str().unwrap_or_default();
            if guard.users.get(username).map(String::as_str) != Some(password) {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "用户名或密码错误" } }),
                );
            }
            let token = format!("tok-{}", Uuid::new_v4());
            guard.tokens.insert(token.clone(), username.to_owned());
            (
                "200 OK",
                json!({
                    "token": token,
                    "expires_at": "2030-01-01T00:00:00Z",
                    "user": { "id": "u-1", "username": username }
                }),
            )
        }
        ("POST", "/api/v1/auth/logout") => {
            if let Some(tok) = bearer {
                guard.tokens.remove(tok);
            }
            ("200 OK", json!({ "ok": true }))
        }
        ("GET", "/api/v1/auth/me") => {
            let Some(user) = bearer.and_then(|t| guard.tokens.get(t)).cloned() else {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            };
            (
                "200 OK",
                json!({
                    "id": "u-1",
                    "username": user,
                    "device_count": guard.devices.len() as u64
                }),
            )
        }
        ("POST", "/api/v1/devices/register") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = body["endpoint_id"].as_str().unwrap_or_default().to_owned();
            let view = json!({
                "endpoint_id": ep,
                "name": body["name"].as_str().unwrap_or("Host"),
                "os": body["os"].as_str().unwrap_or("windows"),
                "favorite": body["favorite"].as_bool().unwrap_or(false),
                "wol_mac": body["wol_mac"],
                "wol_broadcast": body["wol_broadcast"],
                "relay_url": body["relay_url"],
                "direct_addrs": body["direct_addrs"],
                "last_seen_at": "2026-12-02T00:00:00Z",
                "online": true
            });
            guard.devices.insert(ep, view.clone());
            ("200 OK", view)
        }
        ("POST", "/api/v1/devices/heartbeat") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = body["endpoint_id"].as_str().unwrap_or_default().to_owned();
            if let Some(entry) = guard.devices.get_mut(&ep) {
                entry["direct_addrs"] = body["direct_addrs"].clone();
                entry["relay_url"] = body["relay_url"].clone();
                entry["online"] = json!(true);
                return ("200 OK", entry.clone());
            }
            (
                "404 Not Found",
                json!({ "error": { "code": "not_found", "message": "设备未注册" } }),
            )
        }
        ("GET", "/api/v1/devices") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let list: Vec<Value> = guard.devices.values().cloned().collect();
            ("200 OK", json!({ "devices": list }))
        }
        ("PATCH", p) if p.starts_with("/api/v1/devices/") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = p.trim_start_matches("/api/v1/devices/").to_owned();
            if let Some(name) = body["name"].as_str() {
                guard.patched_names.push((ep.clone(), name.to_owned()));
            }
            if let Some(entry) = guard.devices.get_mut(&ep) {
                if let Some(name) = body["name"].as_str() {
                    entry["name"] = json!(name);
                }
                if let Some(fav) = body["favorite"].as_bool() {
                    entry["favorite"] = json!(fav);
                }
                return ("200 OK", entry.clone());
            }
            (
                "404 Not Found",
                json!({ "error": { "code": "not_found", "message": "设备不存在" } }),
            )
        }
        ("DELETE", p) if p.starts_with("/api/v1/devices/") => {
            if bearer.and_then(|t| guard.tokens.get(t)).is_none() {
                return (
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthorized", "message": "未认证" } }),
                );
            }
            let ep = p.trim_start_matches("/api/v1/devices/");
            guard.devices.remove(ep);
            ("200 OK", json!({ "ok": true }))
        }
        _ => (
            "404 Not Found",
            json!({ "error": { "code": "not_found", "message": "未知接口" } }),
        ),
    }
}

#[path = "suites/server_sync_and_pf_cases.rs"]
mod server_sync_and_pf_cases;
