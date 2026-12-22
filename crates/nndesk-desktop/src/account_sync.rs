//! 自建服务器账号与设备同步管理器（`AccountSyncManager`）：
//! 负责加密保存/恢复 Bearer Token（经 `EncryptedSecretVault`）、登录后自动绑定本机与 30s 心跳、
//! 云端设备在线态与直连地址同步、同账号免 PIN 信任白名单注入及退出注销清理。
//!
//! @author kongweiguang

#[path = "account_sync_registration.rs"]
mod registration;
#[path = "account_sync_relay.rs"]
mod relay;
#[path = "account_sync_tasks.rs"]
mod tasks;
pub use relay::extract_startup_custom_relay_hint;
#[path = "account_sync_trust.rs"]
mod trust;
pub(crate) use trust::strip_dynamic_same_account_trusted_peers;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    HostSessionOrchestrator,
    ports::{
        storage::{AppSettings, SecretVault},
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{AccessPolicy, EndpointIdentity};
use nndesk_infrastructure::{EncryptedSecretVault, SqliteDeviceRepository, TomlSettingsStore};
use nndesk_transport::IrohTransportEndpoint;
use nndesk_ui::{AccountSessionSnapshot, RegistrationMode, ServerProbeResult};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    server_client::{PatchDeviceRequest, ServerApiClient},
    service_host_client::ServiceHostClient,
    shared_peer::resolve_effective_device_name,
};

pub(crate) const ACCOUNT_SESSION_VAULT_KEY: &str = "nndesk/account/session/v1";
/// 显式注销后若无法删除 Vault 条目，则回写该墓碑标记覆盖旧凭据，确保下次启动不会静默恢复已注销会话。
pub(crate) const ACCOUNT_SESSION_LOGOUT_MARKER_JSON: &[u8] = br#"{"state":"logged_out"}"#;
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// 判断 Vault 原始字节是否为显式注销墓碑标记；仅接受固定 state 字符串，避免误判正常会话 JSON。
fn is_logged_out_session_marker(raw: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| {
            value
                .get("state")
                .and_then(|state| state.as_str())
                .map(str::to_owned)
        })
        .is_some_and(|state| state == "logged_out")
}

/// 统一解码 Vault 中的账号会话文本，供启动恢复与服务配置移交共用。
/// 空白内容及显式注销墓碑返回 `Ok(None)`；非法 UTF-8 返回错误，调用方不得把它降级成清除或非法 `Set`。
pub(crate) fn decode_stored_account_session_json(raw: &[u8]) -> Result<Option<String>, String> {
    if raw.is_empty() || is_logged_out_session_marker(raw) {
        return Ok(None);
    }
    let text = std::str::from_utf8(raw)
        .map_err(|err| format!("The encrypted Vault cloud session is not valid UTF-8: {err}"))?
        .to_owned();
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(text))
}

/// 加密存储在 `EncryptedSecretVault` 中的持久化账号会话凭据（新增字段使用 `serde(default)` 兼容旧版本）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredAccountSession {
    pub(crate) server_url: String,
    pub(crate) username: String,
    pub(crate) token: String,
    pub(crate) relay_url: Option<String>,
    #[serde(default)]
    pub(crate) relay_quic_port: Option<u16>,
    #[serde(default)]
    pub(crate) relay_stun_ports: Option<[u16; 2]>,
    #[serde(default)]
    pub(crate) relay_quic_cert_pem: Option<String>,
    #[serde(default)]
    pub(crate) nat_discovery: Option<nndesk_infrastructure::cloud::server_client::NatDiscovery>,
}

/// 最近一次从 `/api/v1/health` 发现的自建中继元信息（含 QAD UDP 端口与证书固定 PEM）。
#[derive(Clone, Debug, Default)]
pub(crate) struct DiscoveredRelayInfo {
    pub(crate) relay_url: Option<String>,
    pub(crate) relay_stun_ports: Option<[u16; 2]>,
    pub(crate) relay_quic_port: Option<u16>,
    pub(crate) relay_quic_cert_pem: Option<String>,
    pub(crate) nat_discovery: Option<nndesk_infrastructure::cloud::server_client::NatDiscovery>,
}

/// 账号同步运行时共享内存状态。
#[derive(Default)]
pub(crate) struct AccountRuntimeState {
    pub(crate) session: Option<StoredAccountSession>,
    pub(crate) discovered_relay: DiscoveredRelayInfo,
    pub(crate) last_synced_at: Option<String>,
    pub(crate) last_synced_instant: Option<Instant>,
    pub(crate) last_sync_count: usize,
    pub(crate) peer_hints: HashMap<String, PeerAddress>,
    pub(crate) synced_endpoints: Vec<EndpointIdentity>,
    pub(crate) controller_endpoints: Vec<EndpointIdentity>,
}

/// 桌面端自建服务器账号、30s 心跳与同账号免 PIN 信任协调器。
pub struct AccountSyncManager {
    pub(crate) api: ServerApiClient,
    pub(crate) runtime_handle: tokio::runtime::Handle,
    pub(crate) vault: Arc<EncryptedSecretVault>,
    pub(crate) device_repo: Arc<SqliteDeviceRepository>,
    pub(crate) settings_store: Arc<TomlSettingsStore>,
    pub(crate) cached_settings: Arc<Mutex<AppSettings>>,
    pub(crate) endpoint: Arc<IrohTransportEndpoint>,
    pub(crate) host_orchestrator: Arc<HostSessionOrchestrator>,
    pub(crate) service_host: Option<Arc<ServiceHostClient>>,
    pub(crate) state: Mutex<AccountRuntimeState>,
    pub(crate) base_policy: Mutex<AccessPolicy>,
    pub(crate) allow_same_account: Mutex<bool>,
    pub(crate) device_name: Mutex<String>,
    pub(crate) sync_lock: AsyncMutex<()>,
    /// 串行化 `base_policy` / `allow_same_account` 更新与向 `host_orchestrator` 发布有效策略，
    /// 避免并发云端同步与本地开关竞态导致已关闭的 `allow_incoming` 被旧策略覆盖。
    pub(crate) policy_apply_lock: Mutex<()>,
    pub(crate) settings_save_lock: OnceLock<Arc<AsyncMutex<()>>>,
    pub(crate) runtime_weak: OnceLock<Weak<crate::runtime::DesktopRuntime>>,
    pub(crate) heartbeat_cancel: AsyncMutex<Option<CancellationToken>>,
    /// 单调递增的登录会话代次；仅在 `session_op_lock` 保护下切换会话或清理时推进，
    /// 防止旧登录/心跳/预检任务收到的延迟 `401 unauthorized` 误清空更新的登录态。
    pub(crate) session_generation: AtomicU64,
    /// 串行化账号会话 Vault 读写、状态切换与本地清理，与 `sync_lock` 保持零交叉加锁。
    pub(crate) session_op_lock: AsyncMutex<()>,
}

/// 构造 `AccountSyncManager` 的结构化初始化参数，保持装配清晰无位置歧义。
pub struct AccountSyncInit {
    pub runtime_handle: tokio::runtime::Handle,
    pub vault: Arc<EncryptedSecretVault>,
    pub device_repo: Arc<SqliteDeviceRepository>,
    pub settings_store: Arc<TomlSettingsStore>,
    pub cached_settings: Arc<Mutex<AppSettings>>,
    pub endpoint: Arc<IrohTransportEndpoint>,
    pub host_orchestrator: Arc<HostSessionOrchestrator>,
    pub initial_policy: AccessPolicy,
    pub allow_same_account: bool,
    pub device_name: String,
    pub service_host: Option<Arc<ServiceHostClient>>,
}

impl AccountSyncManager {
    /// 构造账号同步管理器（尚未发起网络请求，随后通过 `restore_saved_session` 按需恢复登录态）。
    pub fn new(init: AccountSyncInit) -> Result<Arc<Self>, String> {
        let clean_name = resolve_effective_device_name(&init.device_name);
        init.host_orchestrator.update_host_name(&clean_name);
        Ok(Arc::new(Self {
            api: ServerApiClient::new()?,
            runtime_handle: init.runtime_handle,
            vault: init.vault,
            device_repo: init.device_repo,
            settings_store: init.settings_store,
            cached_settings: init.cached_settings,
            endpoint: init.endpoint,
            host_orchestrator: init.host_orchestrator,
            service_host: init.service_host,
            state: Mutex::new(AccountRuntimeState::default()),
            base_policy: Mutex::new(init.initial_policy),
            allow_same_account: Mutex::new(init.allow_same_account),
            device_name: Mutex::new(clean_name),
            sync_lock: AsyncMutex::new(()),
            policy_apply_lock: Mutex::new(()),
            settings_save_lock: OnceLock::new(),
            runtime_weak: OnceLock::new(),
            heartbeat_cancel: AsyncMutex::new(None),
            session_generation: AtomicU64::new(0),
            session_op_lock: AsyncMutex::new(()),
        }))
    }

    /// 注入桌面端设置持久化串行锁，保证后台中继自动切换与用户设置保存队列互斥不丢修订。
    pub fn attach_settings_save_lock(&self, lock: Arc<AsyncMutex<()>>) {
        let _ = self.settings_save_lock.set(lock);
    }

    /// 注入所属 `DesktopRuntime` 弱引用，供后台自动切换中继时在持 `settings_save_lock` 期间先排空待落盘 GUI 设置队列。
    pub fn attach_desktop_runtime(&self, runtime: &Arc<crate::runtime::DesktopRuntime>) {
        let _ = self.runtime_weak.set(Arc::downgrade(runtime));
    }

    /// 启动时从 `EncryptedSecretVault` 静默恢复已保存的账号会话，刷新健康检查 QAD 提示并启动 30s 心跳。
    ///
    /// 设计约束：加载与写入内存会话在 `session_op_lock` 下推进 `session_generation` 并清除旧动态信任；
    /// 显式注销墓碑直接跳过恢复；等待 `api.me`/`health` 后若代次已变化则放弃过期覆盖。
    pub async fn restore_saved_session(self: &Arc<Self>) {
        let (stored, expected_gen) = {
            let _op_guard = self.session_op_lock.lock().await;
            let Ok(Some(raw)) = self.vault.load_secret(ACCOUNT_SESSION_VAULT_KEY).await else {
                return;
            };
            let decoded = match decode_stored_account_session_json(&raw) {
                Ok(Some(text)) => text,
                Ok(None) => {
                    debug!(
                        "The local Vault has no recoverable account session (empty value or explicit sign-out marker)"
                    );
                    return;
                }
                Err(err) => {
                    warn!(
                        "Failed to decode the encrypted Vault cloud session; ignored and staying offline: {err}"
                    );
                    return;
                }
            };
            let Ok(stored) = serde_json::from_str::<StoredAccountSession>(&decoded) else {
                warn!(
                    "The account session JSON in the encrypted Vault is corrupted; ignored and staying offline"
                );
                return;
            };
            let next_gen = {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if guard.session.is_some() {
                    return;
                }
                guard.discovered_relay = DiscoveredRelayInfo {
                    relay_url: stored.relay_url.clone(),
                    relay_quic_port: stored.relay_quic_port,
                    relay_stun_ports: stored.relay_stun_ports,
                    relay_quic_cert_pem: stored.relay_quic_cert_pem.clone(),
                    nat_discovery: stored.nat_discovery.clone(),
                };
                guard.session = Some(stored.clone());
                guard.last_synced_at = None;
                guard.last_synced_instant = None;
                guard.last_sync_count = 0;
                guard.peer_hints.clear();
                guard.synced_endpoints.clear();
                guard.controller_endpoints.clear();
                self.session_generation.fetch_add(1, Ordering::SeqCst) + 1
            };
            // 安装会话后立即重算策略，清除上一次登录遗留的动态同账号信任。
            if let Err(err) = self.apply_effective_access_policy() {
                warn!(
                    "Failed to clean up the old dynamic trust policy after restoring the account session: {err}"
                );
            }
            (stored, next_gen)
        };
        match self.api.me(&stored.server_url, &stored.token).await {
            Ok(me) => {
                if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                    debug!(
                        "The account session was replaced by a new sign in or sign out during startup recovery; ignoring the expired recovery response"
                    );
                    return;
                }
                info!(username = %me.username, "Restored the self-hosted server account sign-in automatically");
                if let Ok((health, _)) = self.api.health(&stored.server_url).await {
                    if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                        return;
                    }
                    if !self.record_discovered_health_if_generation(expected_gen, &health) {
                        return;
                    }
                    self.update_session_relay_metadata_and_persist(expected_gen, &health)
                        .await;
                    if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                        return;
                    }
                    // 纯 STUN 服务器恢复时同样要把自建 STUN 站点推给端点（审计 P0-02）。
                    self.apply_health_hint(&health).await;
                    if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                        return;
                    }
                }
                self.push_current_session_to_service_host();
                self.reapply_matching_custom_relay_hint().await;
                if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                    return;
                }
                let _ = self.register_local_and_sync().await;
                if self.session_generation.load(Ordering::SeqCst) == expected_gen {
                    self.restart_heartbeat_task().await;
                }
            }
            Err(err) if err.contains("unauthorized") => {
                warn!(
                    "The saved account token has expired; switched back to signed out automatically: {err}"
                );
                if let Err(clear_err) = self.clear_local_session_if_generation(expected_gen).await {
                    warn!(
                        "Failed to clear local credentials of the expired account session: {clear_err}"
                    );
                }
            }
            Err(err) => {
                if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                    return;
                }
                warn!(
                    "The server is not reachable yet while restoring the account; keeping the session and retrying in the background with heartbeats: {err}"
                );
                self.reapply_matching_custom_relay_hint().await;
                if self.session_generation.load(Ordering::SeqCst) == expected_gen {
                    self.restart_heartbeat_task().await;
                }
            }
        }
    }

    /// 返回当前面向 UI 的只读账号会话快照（含自建服务器通告的中继地址与 QAD 端口）。
    pub fn snapshot(&self) -> AccountSessionSnapshot {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match &guard.session {
            Some(sess) => {
                let sync_summary = if guard.controller_endpoints.is_empty() {
                    format!(
                        "Synced {} account devices · 30s online heartbeat",
                        guard.last_sync_count
                    )
                } else {
                    format!(
                        "Synced {} account devices (including {} passwordless controllers) · 30s online heartbeat",
                        guard.last_sync_count,
                        guard.controller_endpoints.len()
                    )
                };
                let advertised_relay_url = sess
                    .relay_url
                    .clone()
                    .or_else(|| guard.discovered_relay.relay_url.clone());
                let qad_port = advertised_relay_url.as_deref().and_then(|url| {
                    sess.nat_discovery
                        .as_ref()
                        .and_then(|discovery| discovery.qad_for_relay(url))
                        .map(|entry| entry.port)
                        .or_else(|| {
                            guard
                                .discovered_relay
                                .nat_discovery
                                .as_ref()
                                .and_then(|discovery| discovery.qad_for_relay(url))
                                .map(|entry| entry.port)
                        })
                });
                AccountSessionSnapshot {
                    signed_in: true,
                    username: Some(sess.username.clone()),
                    server_url: sess.server_url.clone(),
                    sync_summary,
                    last_synced_at: guard.last_synced_at.clone(),
                    advertised_relay_url,
                    relay_quic_port: qad_port
                        .or(sess.relay_quic_port)
                        .or(guard.discovered_relay.relay_quic_port),
                }
            }
            None => AccountSessionSnapshot::default(),
        }
    }

    /// 按对端 `EndpointId` 查询云端最新同步的直连地址与中继 URL 提示，辅助 P2P 一键建链。
    pub fn peer_address_hint(&self, endpoint_id: &str) -> Option<PeerAddress> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .peer_hints
            .get(endpoint_id)
            .cloned()
    }

    /// 返回当前已同步缓存的同账号移动端主控节点（`controller_endpoint_ids`）只读列表。
    pub fn controller_endpoints(&self) -> Vec<EndpointIdentity> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .controller_endpoints
            .clone()
    }

    /// 同步用户核心设置变更（设备名与基础 `AccessPolicy`），更新被控编排器主机名并在已登录时后台同步云端。
    pub fn update_base_policy_and_name(
        self: &Arc<Self>,
        policy: AccessPolicy,
        device_name: String,
    ) -> Result<(), String> {
        self.update_base_policy_and_name_with_service_sync(policy, device_name, true)
    }

    /// 供完整设置保存路径调用：在 `policy_apply_lock` 保护下先更新 `base_policy` 再合成发布有效策略，
    /// 失败时原子回滚 `base_policy`，防止并发云端同步在更新窗口内读到旧策略并覆盖新修改。
    pub(crate) fn update_base_policy_and_name_with_service_sync(
        self: &Arc<Self>,
        policy: AccessPolicy,
        device_name: String,
        push_to_service: bool,
    ) -> Result<(), String> {
        policy
            .validate()
            .map_err(|err| format!("Failed to update the host access policy: {err}"))?;
        let effective = resolve_effective_device_name(&device_name);
        {
            let _apply_guard = self
                .policy_apply_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let prev_policy = {
                let mut guard = self.base_policy.lock().unwrap_or_else(|p| p.into_inner());
                let prev = guard.clone();
                *guard = policy.clone();
                prev
            };
            if let Err(err) = self.apply_effective_access_policy_locked() {
                *self.base_policy.lock().unwrap_or_else(|p| p.into_inner()) = prev_policy;
                return Err(err);
            }
            *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = effective.clone();
            self.host_orchestrator.update_host_name(&effective);
            if push_to_service && let Some(ref svc) = self.service_host {
                svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                    device_name: Some(effective),
                    access_policy: Some(policy),
                    ..nndesk_infrastructure::HostServiceConfigPatch::default()
                });
            }
        }
        let signed_in = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .is_some();
        if signed_in {
            let mgr = Arc::clone(self);
            self.runtime_handle.spawn(async move {
                let _ = mgr.register_local_and_sync().await;
            });
        }
        Ok(())
    }

    /// 动态开关「允许同账号设备免密直接控制本机」，实时增删被控端信任白名单。
    pub fn set_allow_same_account_control(&self, allow: bool) -> Result<(), String> {
        self.set_allow_same_account_control_with_service_sync(allow, true)
    }

    /// 完整偏好保存可跳过内部推送，由外层与其他字段合并为单次 UpdateConfig；
    /// 更新与发布均受 `policy_apply_lock` 串行保护，失败时回滚旧开关。
    pub(crate) fn set_allow_same_account_control_with_service_sync(
        &self,
        allow: bool,
        push_to_service: bool,
    ) -> Result<(), String> {
        let _apply_guard = self
            .policy_apply_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_allow = {
            let mut guard = self
                .allow_same_account
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let prev = *guard;
            *guard = allow;
            prev
        };
        if let Err(err) = self.apply_effective_access_policy_locked() {
            *self
                .allow_same_account
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = prev_allow;
            return Err(err);
        }
        if push_to_service && let Some(ref svc) = self.service_host {
            svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                allow_same_account: Some(allow),
                ..nndesk_infrastructure::HostServiceConfigPatch::default()
            });
        }
        Ok(())
    }

    /// 探测自建服务器 `/api/v1/health` 连通性，缓存 QAD 端口与证书固定信息并返回实测延迟与中继状态。
    pub async fn test_server_connection(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let (health, latency_ms) = self.api.health(server_url).await?;
        self.record_discovered_health(&health);
        let effective_qad_port =
            health.effective_qad_port_for(health.relay_url.as_deref().unwrap_or_default());
        let relay_status = match (&health.relay_url, effective_qad_port) {
            (Some(url), Some(port)) => format!(
                "Relay available: {url} (QAD UDP {port} · registration mode: {})",
                health.registration_mode
            ),
            (Some(url), None) => {
                format!(
                    "Relay available: {url} (registration mode: {})",
                    health.registration_mode
                )
            }
            (None, _) => format!(
                "Directory/direct only mode, no built-in relay advertised (registration mode: {})",
                health.registration_mode
            ),
        };
        Ok(ServerProbeResult {
            latency_ms,
            relay_status,
            relay_url: health.relay_url,
            relay_quic_port: effective_qad_port,
            registration_mode: RegistrationMode::parse(&health.registration_mode),
            embedded_relay_enabled: health.embedded_relay_enabled,
        })
    }

    /// 退出登录（服务委派安全时序）：
    /// 0. 先立即清空内存会话、推进代次并撤销动态同账号信任（即使 Vault 删除失败也不会保留权限）；
    /// 1. 串行删除本地加密 Vault 会话凭据并在失败时写入注销墓碑，删除失败必须向上传播而非静默成功；
    /// 2. 委派模式下趁捕获的旧 Bearer 清理纯主控记录；服务清除必须重新持锁并核对注销代次，绝不能迟到的旧请求清空新登录；
    /// 3. 最后调用一次 `/api/v1/auth/logout` 尽力吊销令牌（远端失败仅记录日志，不影响本地注销结果）。
    pub async fn logout(&self) -> Result<(), String> {
        let (active, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.session.clone(),
                self.session_generation.load(Ordering::SeqCst),
            )
        };
        // 先完成本地内存与持久凭据撤销，避免远端网络耗时让旧会话继续持有动态信任。
        let clear_result = self.clear_local_session_if_generation(expected_gen).await;
        // 清理成功或在持久化失败前已经完成内存撤销时，本次注销恰好把代次推进了一次；
        // 后续远程等待期间若发生新登录，代次必然继续前进，旧注销必须放弃服务端清除。
        let logout_gen = expected_gen.wrapping_add(1);
        let may_clear_service = !matches!(&clear_result, Ok(false));
        if let Some(sess) = active {
            if let Some(ref svc) = self.service_host {
                let viewer_id = self.endpoint.local_endpoint_id();
                if let Err(err) = self
                    .api
                    .delete_device(&sess.server_url, &sess.token, viewer_id.as_str())
                    .await
                {
                    debug!(
                        "Failed to clean up the desktop controller-only node record on sign out (continuing sign out): {err}"
                    );
                }
                if may_clear_service {
                    // DELETE 可能跨越新登录。重新取得 `session_op_lock` 后再次核对代次，
                    // 并在整个 IPC 期间持锁，确保清除只作用于本次已撤销的旧会话。
                    let _op_guard = self.session_op_lock.lock().await;
                    if self.session_generation.load(Ordering::SeqCst) == logout_gen {
                        if let Err(err) = svc.clear_cloud_session().await {
                            debug!(
                                "Failed to tell the system service to clean up the cloud session (continuing sign out): {err}"
                            );
                        }
                    } else {
                        debug!(
                            "The account session switched while waiting for remote sign out; skipping server-side cleanup of the old session"
                        );
                    }
                }
            }
            if let Err(err) = self.api.logout(&sess.server_url, &sess.token).await {
                debug!(
                    "Failed to tell the server to revoke the token on sign out (local cleanup continues): {err}"
                );
            }
        }
        clear_result.map(|_| ())
    }

    /// 判断目标 `EndpointIdentity` 是否归属本机自身（桌面 `V` 或委派系统服务 `H`）。
    pub(crate) fn is_self_endpoint(&self, ep: &EndpointIdentity) -> bool {
        *ep == self.endpoint.local_endpoint_id()
            || self
                .service_host
                .as_ref()
                .is_some_and(|svc| svc.endpoint_id() == *ep)
    }

    /// 若当前处于服务委派模式，将最新账号会话 JSON 非阻塞同步到系统服务。
    pub(crate) fn push_current_session_to_service_host(&self) {
        let Some(ref svc) = self.service_host else {
            return;
        };
        let sess_json = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .as_ref()
            .and_then(|s| serde_json::to_string(s).ok());
        svc.push_account_session_async(sess_json);
    }

    /// 立即向服务端上报本机心跳并拉取同步账号设备列表，返回同步到的设备总数。
    pub async fn sync_devices(&self) -> Result<usize, String> {
        self.register_local_and_sync().await
    }

    /// 若当前处于登录态，将本地重命名/收藏变更异步同步到服务端（不阻断本地操作）。
    ///
    /// 安全约束：自动过滤占位设备名（如 `NNDesk-Host`、`Windows 设备`、`16552b…2ae7`），
    /// 绝不将未命名的本地占位名反向 `PATCH` 覆写云端已有的真实主机名。
    pub fn sync_device_patch_best_effort(
        self: &Arc<Self>,
        endpoint_id: String,
        name: Option<String>,
        favorite: Option<bool>,
    ) {
        let filtered_name = name.and_then(|raw| {
            let trimmed = raw.trim();
            if nndesk_application::is_placeholder_device_name(trimmed) {
                None
            } else {
                Some(trimmed.chars().take(64).collect())
            }
        });
        if filtered_name.is_none() && favorite.is_none() {
            return;
        }
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return;
        };
        let api = self.api.clone();
        self.runtime_handle.spawn(async move {
            let req = PatchDeviceRequest {
                name: filtered_name,
                favorite,
            };
            if let Err(err) = api
                .patch_device(&sess.server_url, &sess.token, &endpoint_id, &req)
                .await
            {
                debug!(%endpoint_id, "Failed to sync device property changes to the self-hosted server: {err}");
            }
        });
    }

    /// 若当前处于登录态，将本地设备删除同步到服务端。
    pub fn sync_device_delete_best_effort(self: &Arc<Self>, endpoint_id: String) {
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return;
        };
        let api = self.api.clone();
        self.runtime_handle.spawn(async move {
            if let Err(err) = api
                .delete_device(&sess.server_url, &sess.token, &endpoint_id)
                .await
            {
                debug!(%endpoint_id, "Failed to sync device removal to the self-hosted server: {err}");
            }
        });
    }

    /// 应用退出时停止 30s 后台心跳任务。
    pub async fn shutdown(&self) {
        if let Some(cancel) = self.heartbeat_cancel.lock().await.take() {
            cancel.cancel();
        }
    }
}
