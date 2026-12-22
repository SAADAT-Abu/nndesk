//! 系统服务被控端控制面命名管道服务端（`control_ipc`）：
//! 监听 `\\.\pipe\nndesk-host-ctrl-v1`，处理桌面端查询快照、首次平滑身份移交（`AdoptAndSync`）、
//! 运行时配置/策略热同步、刷新临时 PIN、踢出当前入站会话、外设驱动能力热广播与云端会话注销。
//!
//! 设计约束：
//! - 每次入站连接强制经过 `verify_host_control_pipe_client` 令牌与物理控制台会话校验；
//! - 首次身份移交（`AdoptAndSync`）将老节点 32 字节 Ed25519 种子与全套配置原子落盘至 `%ProgramData%\nnDesk\host` 后，
//!   先刷出 `AdoptedRestarting` 响应再触发 Worker 优雅退出，由 `Session0Supervisor` 在 ~500ms 内用新种子冷重启，
//!   彻底规避运行期 Iroh 节点热重启的句柄残留风险。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AssistAuthMode, AuthMethod, ControlMessage, ShutdownDeadline,
    clean_peer_display_name_for_os,
    ports::{
        storage::{AppSettings, SecretVault, SettingsStore},
        transport::{LanDiscovery, PeerTransport, TransportEndpoint},
    },
};
use nndesk_domain::SessionId;
use nndesk_infrastructure::{
    EncryptedSecretVault, HOST_CONTROL_PIPE_NAME, HostIncomingControllerDto,
    HostServiceAdoptPayload, HostServiceConfigPatch, HostServiceRequest, HostServiceResponse,
    HostServiceSnapshot, NODE_IDENTITY_SEED_KEY, VirtualAudioDriverHealth,
    VirtualDisplayDriverHealth, decode_host_secret_b64, probe_driver_health, seed_fingerprint,
};
use nndesk_media::{
    has_audio_capture_endpoint, has_audio_playback_endpoint, has_paired_virtual_mic_endpoint,
};
use nndesk_transport::IrohPeerTransport;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    cloud_sync::{HOST_ACCOUNT_SESSION_VAULT_KEY, StoredHostAccountSession},
    headless_host::{
        HeadlessHostRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, sync_lan_advertising,
    },
    host_prefs::{map_app_auth_mode_to_dto, map_dto_auth_mode},
    shared_peer::{current_device_os, generate_pin_entropy, resolve_effective_device_name},
};

/// 标记服务目录已完成桌面端老节点身份移交的状态文件名。
pub const IDENTITY_ADOPTED_MARKER_FILENAME: &str = ".identity_adopted";

/// 默认控制面管道名称再导出，便于服务运行器与测试统一引用。
pub fn default_control_pipe_name() -> &'static str {
    HOST_CONTROL_PIPE_NAME
}

/// 在系统服务 Worker 进程内运行控制面命名管道服务端，直到 `cancel` 或 `restart_trigger` 触发。
pub async fn run_host_control_pipe_server(
    pipe_name: &str,
    host: Arc<HeadlessHostRuntime>,
    restart_trigger: CancellationToken,
    enforce_console_session: bool,
    cancel: CancellationToken,
) -> Result<(), AppError> {
    #[cfg(windows)]
    {
        use nndesk_infrastructure::{
            create_host_control_pipe_server, read_host_ipc_frame, verify_host_control_pipe_client,
            write_host_ipc_frame,
        };
        use tracing::{debug, info};

        let mut next_server = create_host_control_pipe_server(pipe_name, true)?;
        info!(%pipe_name, "The system service control plane named pipe is ready");
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = restart_trigger.cancelled() => break,
                res = next_server.connect() => {
                    if let Err(err) = res {
                        warn!("The control plane named pipe failed while waiting for a client connection: {err}");
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        next_server = create_host_control_pipe_server(pipe_name, false)?;
                        continue;
                    }
                    let mut connected = next_server;
                    next_server = create_host_control_pipe_server(pipe_name, false)?;
                    let host_conn = Arc::clone(&host);
                    let restart_conn = restart_trigger.clone();
                    tokio::spawn(async move {
                        if let Err(err) =
                            verify_host_control_pipe_client(&connected, enforce_console_session)
                        {
                            warn!("Rejected an unauthorized control plane named pipe connection: {err}");
                            let _ = write_host_ipc_frame(
                                &mut connected,
                                &HostServiceResponse::Error {
                                    message: err.to_string(),
                                },
                            )
                            .await;
                            return;
                        }
                        let req: HostServiceRequest = match read_host_ipc_frame(&mut connected).await
                        {
                            Ok(Some(r)) => r,
                            Ok(None) => return,
                            Err(err) => {
                                debug!("Failed to read the control plane request frame: {err}");
                                return;
                            }
                        };
                        let (resp, should_restart) =
                            execute_control_request(&host_conn, req).await;
                        let _ = write_host_ipc_frame(&mut connected, &resp).await;
                        drop(connected);
                        if should_restart {
                            info!("Control plane identity handover finished; triggering a graceful Worker exit so the Session 0 supervisor cold restarts it seamlessly");
                            restart_conn.cancel();
                        }
                    });
                }
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (
            pipe_name,
            host,
            restart_trigger,
            enforce_console_session,
            cancel,
        );
        Ok(())
    }
}

#[path = "control_ipc_codec.rs"]
pub(crate) mod codec;
#[path = "control_ipc_revision.rs"]
mod revision;
pub use codec::{
    apply_hardware_codec_reprobe_report, apply_hardware_codec_reprobe_report_for_platform,
};

/// 执行单条控制面请求，返回响应消息以及是否需要在刷出响应后触发 Worker 优雅重启。
pub async fn execute_control_request(
    host: &Arc<HeadlessHostRuntime>,
    request: HostServiceRequest,
) -> (HostServiceResponse, bool) {
    match request {
        HostServiceRequest::GetSnapshot => (
            HostServiceResponse::Snapshot(Box::new(build_snapshot(host))),
            false,
        ),
        HostServiceRequest::AdoptAndSync(payload) => handle_adopt_and_sync(host, payload).await,
        HostServiceRequest::UpdateConfig(patch) => match apply_config_patch(host, patch).await {
            Ok(()) => (HostServiceResponse::Ok, false),
            Err(message) => (HostServiceResponse::Error { message }, false),
        },
        HostServiceRequest::RotatePin => match rotate_pin(host) {
            Ok(pin) => (HostServiceResponse::PinRotated { pin }, false),
            Err(message) => (HostServiceResponse::Error { message }, false),
        },
        HostServiceRequest::KickSession { session_id } => {
            match kick_incoming_session(host, session_id).await {
                Ok(()) => (HostServiceResponse::Ok, false),
                Err(message) => (HostServiceResponse::Error { message }, false),
            }
        }
        HostServiceRequest::KickAllSessions => match kick_all_incoming_sessions(host).await {
            Ok(()) => (HostServiceResponse::Ok, false),
            Err(message) => (HostServiceResponse::Error { message }, false),
        },
        HostServiceRequest::RefreshDriversAndBroadcast => {
            refresh_drivers_and_broadcast(host).await;
            (HostServiceResponse::Ok, false)
        }
        HostServiceRequest::ReprobeHardwareCodecs => {
            let _codec_guard = host.codec_mutation_lock.lock().await;
            match codec::reprobe_hardware_codecs_and_refresh(host, true).await {
                Ok(()) => (HostServiceResponse::Ok, false),
                Err(message) => (HostServiceResponse::Error { message }, false),
            }
        }
        HostServiceRequest::AwaitHardwareCodecProbe => {
            loop {
                let notified = host.codec_probe_settled.notified();
                if host.codec_probe_inflight.load(Ordering::Acquire) == 0 {
                    break;
                }
                notified.await;
            }
            let _codec_guard = host.codec_mutation_lock.lock().await;
            (HostServiceResponse::Ok, false)
        }
        HostServiceRequest::ClearCloudSession => {
            let _tx_guard = host.config_tx_lock.lock().await;
            if let Some(ref mgr) = host.cloud_sync {
                let had_session = mgr.has_session()
                    || host
                        .vault
                        .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                        .await
                        .ok()
                        .flatten()
                        .is_some();
                if let Err(message) = mgr.clear_session().await {
                    return (HostServiceResponse::Error { message }, false);
                }
                // 登出后立即剥离旧账号自建中继/STUN/QAD 提示与额外根证书，避免残留到服务重启。
                if had_session && !host.loopback_only {
                    mgr.schedule_relay_rebind_and_sync(
                        Some(host.endpoint.relay_policy()),
                        false,
                        false,
                    );
                }
            } else if let Err(err) = host
                .vault
                .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                .await
            {
                return (
                    HostServiceResponse::Error {
                        message: format!(
                            "Failed to clear the cloud session from the service Vault: {err}"
                        ),
                    },
                    false,
                );
            }
            (HostServiceResponse::Ok, false)
        }
    }
}

/// 构造当前系统服务被控端的只读运行快照（含实时 PIN、直连/中继状态与活跃桌面入站主控会话）。
pub fn build_snapshot(host: &HeadlessHostRuntime) -> HostServiceSnapshot {
    let endpoint_id = host.endpoint.local_endpoint_id();
    let local_addr = host.endpoint.local_peer_address().ok();
    let relay_snap = host.endpoint.relay_connection_snapshot();
    let current_pin = generate_pin_entropy()
        .ok()
        .and_then(|entropy| {
            host.orchestrator
                .ensure_fresh_temporary_pin(entropy, Utc::now())
                .ok()
        })
        .map(|pin| pin.code().to_owned())
        .unwrap_or_else(|| host.initial_pin.clone());

    let now = Utc::now();
    let mut records: Vec<_> = host
        .orchestrator
        .active_sessions()
        .into_iter()
        .filter(|rec| !rec.peer_capabilities.supported_codecs.is_empty())
        .collect();
    records.sort_by_key(|rec| rec.accepted_at);
    let incoming_controllers = records
        .into_iter()
        .map(|rec| {
            let connected_secs = now
                .signed_duration_since(rec.accepted_at)
                .num_seconds()
                .max(0) as u64;
            HostIncomingControllerDto {
                session_id: rec.session_id,
                peer_endpoint: rec.peer_endpoint,
                client_name: clean_peer_display_name_for_os(&rec.client_name, rec.client_os),
                client_os: rec.client_os,
                access_mode: rec.granted_mode,
                same_account: rec.auth_method == AuthMethod::TrustedPeerKey,
                connected_secs,
            }
        })
        .collect();

    // 锁序约束：禁止同时持有 `hardware_codec_status` 与 `runtime_prefs`。
    // `control_ipc_codec` 内按 `runtime_prefs -> hardware_codec_status` 加锁；
    // 此处必须在独立语句与作用域内先克隆并释放读锁，再调用 `revision::current(host)`，
    // 否则结构体字面量中的 `RwLockReadGuard` 临时量会活到构造结束，引发 ABBA 死锁。
    let hardware_codec = {
        host.hardware_codec_status
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    };
    // 新服务即使尚未执行过版本化同步也返回 Some(0)，以区别于旧服务的 None。
    let config_revision = revision::current(host);
    // 独立短作用域读取 `runtime_prefs`，严格避免与 `hardware_codec_status` 或其他锁重叠持锁。
    let allow_same_account = {
        host.runtime_prefs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .allow_same_account
    };

    HostServiceSnapshot {
        endpoint_id,
        direct_addrs: local_addr
            .as_ref()
            .map(|addr| addr.direct_addrs.clone())
            .unwrap_or_default(),
        relay_url: relay_snap
            .home_relay_url
            .or_else(|| local_addr.and_then(|addr| addr.relay_url)),
        relay_connected: relay_snap.connected,
        observed_public_addrs: relay_snap.observed_public_addrs,
        relay_last_error: relay_snap.last_error,
        host_name: host.orchestrator.host_name(),
        current_pin,
        allow_incoming: host.orchestrator.access_policy().allow_incoming,
        allow_file_transfer: host.allow_file_transfer.load(Ordering::Relaxed),
        identity_adopted: identity_adopted_marker_path(host).is_file(),
        incoming_controllers,
        hardware_codec: Some(hardware_codec),
        config_revision: Some(config_revision),
        assist_auth_mode: Some(map_app_auth_mode_to_dto(
            host.orchestrator.assist_auth_mode(),
        )),
        allow_same_account: Some(allow_same_account),
        unattended_password_configured: Some(host.orchestrator.has_unattended_secret()),
    }
}

async fn handle_adopt_and_sync(
    host: &Arc<HeadlessHostRuntime>,
    payload: HostServiceAdoptPayload,
) -> (HostServiceResponse, bool) {
    let raw_seed = match decode_host_secret_b64(&payload.node_seed_b64) {
        Ok(bytes) => bytes,
        Err(err) => {
            return (
                HostServiceResponse::Error {
                    message: format!("Failed to decode the node identity seed: {err}"),
                },
                false,
            );
        }
    };
    let Ok(target_seed): Result<[u8; 32], _> = raw_seed.try_into() else {
        return (
            HostServiceResponse::Error {
                message: "The node identity seed must be exactly 32 bytes".to_owned(),
            },
            false,
        );
    };

    if let Err(message) = apply_config_patch(host, payload.config).await {
        return (HostServiceResponse::Error { message }, false);
    }

    let existing_seed = host.identity_store.load_seed().await.ok().flatten();
    let marker_path = identity_adopted_marker_path(host);
    let fp = seed_fingerprint(&target_seed);

    if existing_seed.as_deref() == Some(&target_seed) {
        let target_endpoint =
            match nndesk_infrastructure::endpoint_id_from_ed25519_seed(&target_seed) {
                Ok(ep) => ep,
                Err(err) => {
                    return (
                        HostServiceResponse::Error {
                            message: err.to_string(),
                        },
                        false,
                    );
                }
            };
        if let Err(err) = std::fs::write(&marker_path, fp.as_bytes()) {
            return (
                HostServiceResponse::Error {
                    message: format!("Failed to write the identity handover state marker: {err}"),
                },
                false,
            );
        }
        if host.endpoint.local_endpoint_id() != target_endpoint {
            return (HostServiceResponse::AdoptedRestarting, true);
        }
        return (
            HostServiceResponse::Snapshot(Box::new(build_snapshot(host))),
            false,
        );
    }

    if let Err(err) = host
        .vault
        .store_secret(NODE_IDENTITY_SEED_KEY, &target_seed)
        .await
    {
        return (
            HostServiceResponse::Error {
                message: format!(
                    "Failed to write the node identity seed to the service Vault: {err}"
                ),
            },
            false,
        );
    }
    if let Err(err) = std::fs::write(&marker_path, fp.as_bytes()) {
        warn!(
            "Failed to write the identity handover state marker (still restarting to load the new seed): {err}"
        );
    }
    (HostServiceResponse::AdoptedRestarting, true)
}

/// 预先解码并校验的无人值守密码补丁，确保非法 Base64 在任何状态落盘前失败。
enum DecodedSecretPatch {
    Unchanged,
    Clear,
    Set(Vec<u8>),
}

/// 预先解析并校验的云端账号会话补丁，避免非法 JSON 导致配置半提交。
enum DecodedSessionPatch {
    Unchanged,
    Clear,
    Set {
        raw_json: String,
        parsed: Box<StoredHostAccountSession>,
    },
}

/// 在修改任何持久化/运行态之前预解码无人值守密钥，消除部分提交风险。
fn decode_unattended_secret_patch(
    patch: &nndesk_infrastructure::PatchValue<String>,
) -> Result<DecodedSecretPatch, String> {
    match patch {
        nndesk_infrastructure::PatchValue::Unchanged => Ok(DecodedSecretPatch::Unchanged),
        nndesk_infrastructure::PatchValue::Clear => Ok(DecodedSecretPatch::Clear),
        nndesk_infrastructure::PatchValue::Set(b64) if b64.trim().is_empty() => {
            Ok(DecodedSecretPatch::Clear)
        }
        nndesk_infrastructure::PatchValue::Set(b64) => decode_host_secret_b64(b64)
            .map(DecodedSecretPatch::Set)
            .map_err(|e| e.to_string()),
    }
}

/// 在修改任何持久化/运行态之前预解析云端账号会话 JSON，消除部分提交风险。
fn decode_account_session_patch(
    patch: &nndesk_infrastructure::PatchValue<String>,
) -> Result<DecodedSessionPatch, String> {
    match patch {
        nndesk_infrastructure::PatchValue::Unchanged => Ok(DecodedSessionPatch::Unchanged),
        nndesk_infrastructure::PatchValue::Clear => Ok(DecodedSessionPatch::Clear),
        nndesk_infrastructure::PatchValue::Set(json) if json.trim().is_empty() => {
            Ok(DecodedSessionPatch::Clear)
        }
        nndesk_infrastructure::PatchValue::Set(json) => {
            let parsed: StoredHostAccountSession = serde_json::from_str(json)
                .map_err(|err| format!("Failed to parse the synced cloud session JSON: {err}"))?;
            Ok(DecodedSessionPatch::Set {
                raw_json: json.clone(),
                parsed: Box::new(parsed),
            })
        }
    }
}

/// 判断配置事务是否需要刷新广播；仅切换 `allow_incoming` 或设备名也必须立即停止/恢复广播。
pub fn should_refresh_lan_advertising(
    previous: &AppSettings,
    next: &AppSettings,
    lan_patch_present: bool,
) -> bool {
    lan_patch_present
        || previous.enable_lan_discovery != next.enable_lan_discovery
        || previous.access_policy.allow_incoming != next.access_policy.allow_incoming
        || previous.device_name != next.device_name
}

/// 将 IPC 配置前后快照、刷新判定和底层广播动作组成单一热更新入口，返回是否实际执行了刷新。
pub async fn sync_lan_advertising_after_config(
    discovery: &dyn LanDiscovery,
    previous: &AppSettings,
    next: &AppSettings,
    lan_patch_present: bool,
) -> Result<bool, AppError> {
    if !should_refresh_lan_advertising(previous, next, lan_patch_present) {
        return Ok(false);
    }
    sync_lan_advertising(
        discovery,
        &next.device_name,
        next.enable_lan_discovery,
        next.access_policy.allow_incoming,
    )
    .await?;
    Ok(true)
}

async fn apply_config_patch(
    host: &Arc<HeadlessHostRuntime>,
    patch: HostServiceConfigPatch,
) -> Result<(), String> {
    // 配置事务锁（`config_tx_lock`）串行化 `validate_request -> 持久化/运行时应用 -> confirm_applied`，
    // 防止并发 `UpdateConfig` 交叉写盘、乱序覆盖或触发修订号竞争；
    // 故意不持有 `codec_mutation_lock`，硬编探测仍留在后台独立任务中执行，避免 15s 探测阻塞 2s IPC。
    let _tx_guard = host.config_tx_lock.lock().await;
    apply_config_patch_inner(host, patch).await
}

/// 尽力将单个 Vault 密钥恢复为事务前备份值，用于后续步骤落盘失败时消除半提交。
async fn restore_vault_secret(vault: &EncryptedSecretVault, key: &str, prev: Option<&[u8]>) {
    let res = match prev {
        Some(bytes) => vault.store_secret(key, bytes).await,
        None => vault.delete_secret(key).await,
    };
    if let Err(err) = res {
        warn!(key, "Failed to roll back the service Vault key: {err}");
    }
}

/// 在持有 `config_tx_lock` 的事务边界内校验并应用配置补丁：
/// 先完成全量输入校验与备份读取，再按 `Vault 凭据 -> host_runtime_prefs.json -> settings.toml`
/// 顺序落盘并在任一步失败时逆序尽力回滚，全部落盘成功后才统一发布内存与运行态，消除半提交风险（Codex M04）。
async fn apply_config_patch_inner(
    host: &Arc<HeadlessHostRuntime>,
    patch: HostServiceConfigPatch,
) -> Result<(), String> {
    // 1. 版本化事务校验与全量敏感输入预校验/预解码：任何校验或解码失败必须在修改磁盘/内存前返回错误。
    let config_revision = revision::validate_request(host, &patch)?;
    if let Some(ref access_policy) = patch.access_policy {
        access_policy
            .validate()
            .map_err(|err| format!("Invalid service access policy: {err}"))?;
    }
    if let Some(ref relay_policy) = patch.relay_policy {
        nndesk_transport::validate_relay_policy(relay_policy)
            .map_err(|err| format!("Invalid service relay policy: {err}"))?;
    }
    let decoded_secret = decode_unattended_secret_patch(&patch.unattended_secret_b64)?;
    let decoded_session = decode_account_session_patch(&patch.account_session_json)?;

    // 2. 在任何写盘前加载持久化现状与备份（`prev_settings` / `prev_prefs` / `prev_secret` / `prev_session_vault`）。
    let prev_settings = host
        .settings_store
        .load()
        .await
        .map_err(|err| format!("Failed to load the service config: {err}"))?;
    let expected_rev = prev_settings.revision;
    let prev_relay_policy = prev_settings.relay_policy.clone();
    let mut candidate_settings = prev_settings.clone();
    let mut settings_dirty = false;
    let relay_patch_present = patch.relay_policy.is_some();
    let lan_patch_present = patch.enable_lan_discovery.is_some() || patch.device_name.is_some();

    if let Some(name) = patch.device_name {
        let effective = resolve_effective_device_name(&name);
        if candidate_settings.device_name != effective {
            candidate_settings.device_name = effective;
            settings_dirty = true;
        }
    }
    if let Some(policy) = patch.relay_policy
        && candidate_settings.relay_policy != policy
    {
        candidate_settings.relay_policy = policy;
        settings_dirty = true;
    }
    if let Some(ref access_policy) = patch.access_policy
        && candidate_settings.access_policy != *access_policy
    {
        candidate_settings.access_policy = access_policy.clone();
        settings_dirty = true;
    }
    if patch.access_policy.is_some() || patch.assist_auth_mode.is_some() {
        // `assist_auth_mode` 是远程协助鉴权的权威开关：无论本补丁修改了 `access_policy` 还是 `assist_auth_mode`，
        // 都将 `settings.access_policy.allow_unattended` 对齐到有效模式，确保 `settings.toml` / `cloud_sync.base_policy` / `orchestrator` 三者一致（Backend M7）。
        let effective_mode = patch
            .assist_auth_mode
            .map(map_dto_auth_mode)
            .unwrap_or_else(|| host.orchestrator.assist_auth_mode());
        let allow_unattended = matches!(
            effective_mode,
            AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
        );
        if candidate_settings.access_policy.allow_unattended != allow_unattended {
            candidate_settings.access_policy.allow_unattended = allow_unattended;
            settings_dirty = true;
        }
    }
    if let Some(enable_lan) = patch.enable_lan_discovery
        && candidate_settings.enable_lan_discovery != enable_lan
    {
        candidate_settings.enable_lan_discovery = enable_lan;
        settings_dirty = true;
    }
    candidate_settings
        .access_policy
        .validate()
        .map_err(|err| format!("Invalid service access policy: {err}"))?;
    let prev_prefs = {
        host.runtime_prefs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    };
    let mut candidate_prefs = prev_prefs.clone();
    let mut prefs_dirty = false;
    let mut hw_pref_changed = false;
    let mut pending_allow_file_transfer: Option<bool> = None;
    let mut pending_assist_auth_mode = None;
    let mut pending_preferred_virtual_display: Option<Option<String>> = None;
    let mut pending_preferred_virtual_audio: Option<Option<String>> = None;
    let mut pending_keep_virtual_displays: Option<bool> = None;

    if let Some(allow_ft) = patch.allow_file_transfer {
        pending_allow_file_transfer = Some(allow_ft);
        if candidate_prefs.allow_file_transfer != allow_ft {
            candidate_prefs.allow_file_transfer = allow_ft;
            prefs_dirty = true;
        }
    }
    if let Some(mode) = patch.assist_auth_mode {
        pending_assist_auth_mode = Some(mode);
        if candidate_prefs.assist_auth_mode != Some(mode) {
            candidate_prefs.assist_auth_mode = Some(mode);
            prefs_dirty = true;
        }
    }
    if let Some(allow_same) = patch.allow_same_account
        && candidate_prefs.allow_same_account != allow_same
    {
        candidate_prefs.allow_same_account = allow_same;
        prefs_dirty = true;
    }
    // 三态驱动偏好：Unchanged 不动；Clear 显式恢复自动（None）；Set(val) 指定驱动。
    match patch.preferred_virtual_display.clone() {
        nndesk_infrastructure::PatchValue::Unchanged => {}
        nndesk_infrastructure::PatchValue::Clear => {
            pending_preferred_virtual_display = Some(None);
            if candidate_prefs.preferred_virtual_display.is_some() {
                candidate_prefs.preferred_virtual_display = None;
                prefs_dirty = true;
            }
        }
        nndesk_infrastructure::PatchValue::Set(val) => {
            let normalized = Some(val);
            pending_preferred_virtual_display = Some(normalized.clone());
            if candidate_prefs.preferred_virtual_display != normalized {
                candidate_prefs.preferred_virtual_display = normalized;
                prefs_dirty = true;
            }
        }
    }
    match patch.preferred_virtual_audio.clone() {
        nndesk_infrastructure::PatchValue::Unchanged => {}
        nndesk_infrastructure::PatchValue::Clear => {
            pending_preferred_virtual_audio = Some(None);
            if candidate_prefs.preferred_virtual_audio.is_some() {
                candidate_prefs.preferred_virtual_audio = None;
                prefs_dirty = true;
            }
        }
        nndesk_infrastructure::PatchValue::Set(val) => {
            let normalized = Some(val)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
            pending_preferred_virtual_audio = Some(normalized.clone());
            if candidate_prefs.preferred_virtual_audio != normalized {
                candidate_prefs.preferred_virtual_audio = normalized;
                prefs_dirty = true;
            }
        }
    }
    if let Some(hw_enabled) = patch.hardware_codec_enabled
        && candidate_prefs.hardware_codec_enabled != hw_enabled
    {
        candidate_prefs.hardware_codec_enabled = hw_enabled;
        prefs_dirty = true;
        hw_pref_changed = true;
    }
    if let Some(keep_vdd) = patch.keep_virtual_displays_on_disconnect {
        pending_keep_virtual_displays = Some(keep_vdd);
        if candidate_prefs.keep_virtual_displays_on_disconnect != keep_vdd {
            candidate_prefs.keep_virtual_displays_on_disconnect = keep_vdd;
            prefs_dirty = true;
        }
    }
    if let Some(rev) = config_revision
        && rev > candidate_prefs.config_revision
    {
        candidate_prefs.config_revision = rev;
        prefs_dirty = true;
    }

    let _session_op_guard = match (&host.cloud_sync, &decoded_session) {
        (Some(mgr), DecodedSessionPatch::Clear | DecodedSessionPatch::Set { .. }) => {
            Some(mgr.session_op_lock.lock().await)
        }
        _ => None,
    };

    let prev_secret = if matches!(decoded_secret, DecodedSecretPatch::Unchanged) {
        None
    } else {
        host.vault
            .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
            .await
            .map_err(|err| format!("Failed to read the current service unattended key: {err}"))?
    };
    let prev_session_vault = if matches!(decoded_session, DecodedSessionPatch::Unchanged) {
        None
    } else {
        host.vault
            .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .map_err(|err| format!("Failed to read the current service cloud session: {err}"))?
    };
    let had_session = matches!(decoded_session, DecodedSessionPatch::Clear)
        && (host
            .cloud_sync
            .as_ref()
            .is_some_and(|mgr| mgr.has_session())
            || prev_session_vault.is_some());

    // 3. 按 `Vault 凭据 -> host_runtime_prefs.json -> settings.toml` 顺序落盘，任一步失败即逆序尽力回滚。
    let mut secret_written = false;
    match &decoded_secret {
        DecodedSecretPatch::Unchanged => {}
        DecodedSecretPatch::Clear => {
            host.vault
                .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                .await
                .map_err(|err| {
                    format!("Failed to clear the unattended key from the service Vault: {err}")
                })?;
            secret_written = true;
        }
        DecodedSecretPatch::Set(raw) => {
            host.vault
                .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, raw)
                .await
                .map_err(|err| format!("Failed to persist the service unattended key: {err}"))?;
            secret_written = true;
        }
    }

    let mut session_vault_written = false;
    match &decoded_session {
        DecodedSessionPatch::Unchanged => {}
        DecodedSessionPatch::Clear => {
            if let Err(err) = host
                .vault
                .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
                .await
            {
                if secret_written {
                    restore_vault_secret(
                        &host.vault,
                        UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                        prev_secret.as_deref(),
                    )
                    .await;
                }
                return Err(format!(
                    "Failed to clear the cloud session from the service Vault: {err}"
                ));
            }
            session_vault_written = true;
        }
        DecodedSessionPatch::Set { raw_json, parsed } => {
            let skip_vault_write = host
                .cloud_sync
                .as_ref()
                .is_some_and(|mgr| mgr.is_same_session(parsed))
                && prev_session_vault.is_some();
            if !skip_vault_write {
                let encoded = if host.cloud_sync.is_some() {
                    serde_json::to_vec(parsed.as_ref()).map_err(|err| {
                        format!("Failed to encode the service account session: {err}")
                    })
                } else {
                    Ok(raw_json.as_bytes().to_vec())
                };
                let bytes = match encoded {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        if secret_written {
                            restore_vault_secret(
                                &host.vault,
                                UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                                prev_secret.as_deref(),
                            )
                            .await;
                        }
                        return Err(err);
                    }
                };
                if let Err(err) = host
                    .vault
                    .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &bytes)
                    .await
                {
                    if secret_written {
                        restore_vault_secret(
                            &host.vault,
                            UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                            prev_secret.as_deref(),
                        )
                        .await;
                    }
                    return Err(format!(
                        "Failed to persist the service cloud session: {err}"
                    ));
                }
                session_vault_written = true;
            }
        }
    }

    let mut prefs_written = false;
    if prefs_dirty {
        if let Err(err) = candidate_prefs.save_atomic(host.layout.root()) {
            if session_vault_written {
                restore_vault_secret(
                    &host.vault,
                    HOST_ACCOUNT_SESSION_VAULT_KEY,
                    prev_session_vault.as_deref(),
                )
                .await;
            }
            if secret_written {
                restore_vault_secret(
                    &host.vault,
                    UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                    prev_secret.as_deref(),
                )
                .await;
            }
            return Err(err);
        }
        prefs_written = true;
    }

    let settings = if settings_dirty {
        match host
            .settings_store
            .save_if_revision_matches(&candidate_settings, expected_rev)
            .await
        {
            Ok(saved) => saved,
            Err(err) => {
                if prefs_written && let Err(rb_err) = prev_prefs.save_atomic(host.layout.root()) {
                    warn!("Failed to roll back the service runtime preference file: {rb_err}");
                }
                if session_vault_written {
                    restore_vault_secret(
                        &host.vault,
                        HOST_ACCOUNT_SESSION_VAULT_KEY,
                        prev_session_vault.as_deref(),
                    )
                    .await;
                }
                if secret_written {
                    restore_vault_secret(
                        &host.vault,
                        UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
                        prev_secret.as_deref(),
                    )
                    .await;
                }
                return Err(format!("Failed to persist the service settings: {err}"));
            }
        }
    } else {
        prev_settings.clone()
    };
    let relay_policy_changed = settings.relay_policy != prev_relay_policy;

    // 4. 全部磁盘落盘均已成功后，统一发布内存态、编解码状态、`orchestrator` 与云端会话状态。
    let mut committed_codec_pref: Option<(u64, bool)> = None;
    {
        let mut prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
        if prefs_dirty {
            *prefs = candidate_prefs;
        }
        if hw_pref_changed {
            host.codec_pref_generation.fetch_add(1, Ordering::AcqRel);
        }
        if let Some(hw_enabled) = patch.hardware_codec_enabled {
            // 偏好值、代次和全局用户门控必须在同一把锁内提交，探测捕获才能形成一致快照。
            if !host.loopback_only {
                nndesk_media::set_hardware_codec_user_enabled(hw_enabled);
            }
            committed_codec_pref = Some((
                host.codec_pref_generation.load(Ordering::Acquire),
                prefs.hardware_codec_enabled,
            ));
        }
    }
    if let Some(allow_ft) = pending_allow_file_transfer {
        host.allow_file_transfer.store(allow_ft, Ordering::Relaxed);
    }
    if let Some(pref_disp) = pending_preferred_virtual_display
        && let Some(ref sys_vdisp) = host.system_virtual_display
    {
        sys_vdisp.set_preferred_driver(pref_disp);
    }
    if let Some(normalized) = pending_preferred_virtual_audio {
        *host
            .preferred_virtual_mic
            .write()
            .unwrap_or_else(|p| p.into_inner()) = normalized;
    }
    if let Some(keep_vdd) = pending_keep_virtual_displays {
        host.orchestrator
            .set_keep_virtual_displays_on_disconnect(keep_vdd);
        if !keep_vdd {
            let _ = host.reclaim_deferred_headless_display_if_idle();
        }
    }
    if let (Some(hw_enabled), Some((generation, _))) =
        (patch.hardware_codec_enabled, committed_codec_pref)
    {
        codec::apply_hardware_codec_preference(host, hw_enabled, hw_pref_changed, generation);
    }

    host.orchestrator.update_host_name(&settings.device_name);

    match decoded_secret {
        DecodedSecretPatch::Unchanged => {}
        DecodedSecretPatch::Clear => host.orchestrator.set_unattended_secret(None),
        DecodedSecretPatch::Set(raw) => host.orchestrator.set_unattended_secret(Some(raw)),
    }

    let policy_or_name_changed = if let Some(ref mgr) = host.cloud_sync {
        mgr.apply_policy_and_name_local(
            settings.access_policy.clone(),
            patch.allow_same_account,
            settings.device_name.clone(),
        )?
    } else {
        host.orchestrator
            .update_access_policy(settings.access_policy.clone())
            .map_err(|err| format!("Failed to update the service access policy: {err}"))?;
        false
    };
    // 必须在 `apply_policy_and_name_local` / `update_access_policy` 之后提交 `assist_auth_mode`，
    // 使 `HostSessionOrchestrator::set_assist_auth_mode` 同步维护的 `allow_unattended` 成为最终真值。
    if let Some(mode) = pending_assist_auth_mode {
        host.orchestrator
            .set_assist_auth_mode(map_dto_auth_mode(mode));
    }

    let mut session_changed = false;
    match decoded_session {
        DecodedSessionPatch::Unchanged => {}
        DecodedSessionPatch::Clear => {
            if let Some(ref mgr) = host.cloud_sync {
                if let Some(ref op_guard) = _session_op_guard {
                    mgr.commit_cleared_session_memory_with_guard(op_guard)
                        .await?;
                }
                // 注销前只要存在过会话即视为变更，确保后续重算中继提示剥离旧账号自建中继/QAD（Codex S13）。
                session_changed = had_session;
            }
        }
        DecodedSessionPatch::Set { parsed, .. } => {
            if let Some(ref mgr) = host.cloud_sync
                && let Some(ref op_guard) = _session_op_guard
            {
                session_changed = mgr.commit_stored_session_memory_with_guard(op_guard, *parsed)?;
            }
        }
    }
    drop(_session_op_guard);

    let relay_rebind_needed = !host.loopback_only
        && (relay_policy_changed
            || session_changed
            || (relay_patch_present && host.endpoint.relay_policy() != settings.relay_policy));

    if !host.loopback_only
        && let Some(ref mdns) = host.lan_discovery
        && let Err(err) = sync_lan_advertising_after_config(
            mdns.as_ref(),
            &prev_settings,
            &settings,
            lan_patch_present,
        )
        .await
    {
        warn!("Failed to refresh the mDNS broadcast state after the IPC config hot update: {err}");
    }

    // 修订已在 Step 2 与偏好原子落盘并提交内存，先完成事务修订确认再异步派发中继热切换与云端同步，
    // 绝不让 `apply_relay_policy_with_hint` 内长达数秒的旧端点 `close()` 或远端 HTTP 阻塞 2s IPC 返回。
    revision::confirm_applied(host, config_revision)?;

    if let Some(ref mgr) = host.cloud_sync {
        let sync_cloud = (policy_or_name_changed || relay_policy_changed || session_changed)
            && mgr.has_session();
        mgr.schedule_relay_rebind_and_sync(
            relay_rebind_needed.then(|| settings.relay_policy.clone()),
            sync_cloud,
            session_changed || relay_policy_changed,
        );
    } else if relay_rebind_needed {
        let host_bg = Arc::clone(host);
        let fallback_policy = settings.relay_policy.clone();
        tokio::spawn(async move {
            let target_policy = host_bg
                .settings_store
                .load()
                .await
                .map(|loaded| loaded.relay_policy)
                .unwrap_or(fallback_policy);
            if let Err(err) = host_bg.endpoint.apply_relay_policy(target_policy).await {
                warn!(
                    "Failed to update the service relay policy asynchronously in the background: {err}"
                );
            }
        });
    }

    Ok(())
}

fn rotate_pin(host: &HeadlessHostRuntime) -> Result<String, String> {
    let entropy = generate_pin_entropy().map_err(|e| e.to_string())?;
    let pin = host
        .orchestrator
        .rotate_temporary_pin_with_policy(entropy, Utc::now())
        .map_err(|e| e.to_string())?;
    Ok(pin.code().to_owned())
}

async fn kick_incoming_session(
    host: &HeadlessHostRuntime,
    session_id: SessionId,
) -> Result<(), String> {
    let requested_session_id = session_id;
    let session_id = host
        .orchestrator
        .revoke_standalone_session(session_id)
        .await
        .unwrap_or(session_id);
    let peer_opt: Option<Arc<IrohPeerTransport>> = {
        let guard = host.active_sessions.lock().await;
        guard.get(&session_id).map(|s| Arc::clone(s.peer()))
    };
    if let Some(peer) = peer_opt {
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            peer.send_control(&ControlMessage::SessionClosing {
                reason: "The host user disconnected the remote control connection".to_owned(),
            }),
        )
        .await;
    }
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = host
        .orchestrator
        .revoke_session(
            session_id,
            "The host user disconnected the remote control connection",
            deadline,
        )
        .await;
    host.reclaim_session(session_id).await;
    if requested_session_id != session_id {
        host.reclaim_session(requested_session_id).await;
    }
    Ok(())
}

async fn kick_all_incoming_sessions(host: &HeadlessHostRuntime) -> Result<(), String> {
    let ids: Vec<SessionId> = host
        .orchestrator
        .active_sessions()
        .into_iter()
        .filter(|rec| rec.owns_interactive_slot())
        .map(|rec| rec.session_id)
        .collect();
    for sid in ids {
        let _ = kick_incoming_session(host, sid).await;
    }
    Ok(())
}

async fn refresh_drivers_and_broadcast(host: &HeadlessHostRuntime) {
    if let Ok((vdisp_ready, mic_ready, playback_ok, capture_ok)) =
        tokio::task::spawn_blocking(|| {
            let report = probe_driver_health();
            let vdisp_ready = matches!(
                report.virtual_display,
                VirtualDisplayDriverHealth::Ready { .. }
            );
            let mic_ready = matches!(report.virtual_audio, VirtualAudioDriverHealth::Ready { .. })
                || has_paired_virtual_mic_endpoint();
            (
                vdisp_ready,
                mic_ready,
                has_audio_playback_endpoint(),
                has_audio_capture_endpoint(),
            )
        })
        .await
    {
        let mut caps = host.orchestrator.platform_capabilities();
        caps.supports_virtual_display = vdisp_ready;
        caps.supports_mic_passthrough = mic_ready;
        caps.supports_voice_intercom = playback_ok;
        caps.supports_system_audio = capture_ok;
        host.orchestrator.set_platform_capabilities(caps);
    }

    let peers: Vec<Arc<IrohPeerTransport>> = {
        let guard = host.active_sessions.lock().await;
        guard
            .values()
            .filter(|sess| !sess.is_cancelled())
            .map(|sess| Arc::clone(sess.peer()))
            .collect()
    };
    if peers.is_empty() {
        return;
    }
    let msg = ControlMessage::HostInfo {
        host_os: current_device_os(),
        host_name: host.orchestrator.host_name(),
        capabilities: host.orchestrator.platform_capabilities(),
    };
    for peer in peers {
        let _ = tokio::time::timeout(Duration::from_secs(2), peer.send_control(&msg)).await;
    }
}

fn identity_adopted_marker_path(host: &HeadlessHostRuntime) -> PathBuf {
    host.layout.root().join(IDENTITY_ADOPTED_MARKER_FILENAME)
}
