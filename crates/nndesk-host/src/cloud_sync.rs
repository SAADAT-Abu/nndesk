//! 无头与系统服务被控端自建云端同步器（`HostCloudSyncManager`）：
//! 复用 `nndesk_infrastructure::cloud::server_client::ServerApiClient`，负责在 `nnDesk.exe` 未打开
//! 或电脑重启停留在 Windows 登录界面时，维持本机 `role = "host"` 的 30s 在线心跳、自建中继 QAD 挂载
//! 以及同账号免 PIN 信任白名单（含入站握手前按需刷新）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    HostSessionOrchestrator,
    ports::{
        storage::SecretVault,
        transport::{RelayPolicy, TransportEndpoint},
    },
};
use nndesk_domain::{AccessMode, AccessPolicy, EndpointIdentity, TrustRecord};
use nndesk_infrastructure::{
    EncryptedSecretVault,
    cloud::server_client::{
        HeartbeatDeviceRequest, RegisterDeviceRequest, ServerApiClient, ServerDevicesListResponse,
        device_os_to_api, is_controller_device_view,
    },
};
use nndesk_transport::{CustomRelayHint, IrohTransportEndpoint};
#[path = "cloud_sync_session.rs"]
mod session;
pub use session::{StoredHostAccountSession, extract_startup_custom_relay_hint};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::shared_peer::{current_device_os, resolve_effective_device_name};

/// 与桌面端共用的加密 Vault 账号会话存储键名，确保身份移交后可直接恢复登录态。
pub const HOST_ACCOUNT_SESSION_VAULT_KEY: &str = "nndesk/account/session/v1";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const PRE_HANDSHAKE_SYNC_TIMEOUT: Duration = Duration::from_millis(1_800);
const UNKNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(300);
const KNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Default)]
struct CloudSyncState {
    session: Option<StoredHostAccountSession>,
    last_synced_instant: Option<Instant>,
    synced_endpoints: Vec<EndpointIdentity>,
    controller_endpoints: Vec<EndpointIdentity>,
}

/// 系统服务 / 无头宿主云端心跳与同账号免密白名单管理器。
pub struct HostCloudSyncManager {
    api: ServerApiClient,
    runtime_handle: tokio::runtime::Handle,
    vault: Arc<EncryptedSecretVault>,
    endpoint: Arc<IrohTransportEndpoint>,
    orchestrator: Arc<HostSessionOrchestrator>,
    state: Mutex<CloudSyncState>,
    base_policy: Mutex<AccessPolicy>,
    allow_same_account: Mutex<bool>,
    device_name: Mutex<String>,
    sync_lock: AsyncMutex<()>,
    heartbeat_cancel: AsyncMutex<Option<CancellationToken>>,
}

impl HostCloudSyncManager {
    /// 构造云端同步器（尚未发起网络请求，调用 `restore_saved_session` 或 `apply_session` 启动心跳）。
    pub fn new(
        runtime_handle: tokio::runtime::Handle,
        vault: Arc<EncryptedSecretVault>,
        endpoint: Arc<IrohTransportEndpoint>,
        orchestrator: Arc<HostSessionOrchestrator>,
        initial_policy: AccessPolicy,
        allow_same_account: bool,
        device_name: String,
    ) -> Result<Arc<Self>, String> {
        let clean_name = resolve_effective_device_name(&device_name);
        orchestrator.update_host_name(&clean_name);
        Ok(Arc::new(Self {
            api: ServerApiClient::new()?,
            runtime_handle,
            vault,
            endpoint,
            orchestrator,
            state: Mutex::new(CloudSyncState::default()),
            base_policy: Mutex::new(initial_policy),
            allow_same_account: Mutex::new(allow_same_account),
            device_name: Mutex::new(clean_name),
            sync_lock: AsyncMutex::new(()),
            heartbeat_cancel: AsyncMutex::new(None),
        }))
    }

    /// 仅将最新云端账号会话加密落盘并写入内存态（不立即上报注册），供调用方在完成中继策略/端点热切换后再统一触发上线注册，
    /// 避免在端点重绑定前把旧 UDP 监听端口误上报给服务端。
    pub async fn store_session_without_sync(
        &self,
        stored: StoredHostAccountSession,
    ) -> Result<(), String> {
        let encoded =
            serde_json::to_vec(&stored).map_err(|err| format!("编码服务账号会话失败：{err}"))?;
        self.vault
            .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &encoded)
            .await
            .map_err(|err| format!("写入服务加密 Vault 账号会话失败：{err}"))?;
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.session = Some(stored);
        }
        Ok(())
    }

    /// 判断当前是否已持有登录态云端会话。
    pub fn has_session(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .is_some()
    }

    /// 在中继策略与端点热切换就绪后立即执行一次本机设备注册/云端同步并重启 30s 心跳。
    pub async fn sync_and_restart_heartbeat(self: &Arc<Self>) {
        if !self.has_session() {
            return;
        }
        let _ = self.register_and_sync_once().await;
        self.restart_heartbeat_task().await;
    }

    /// 接收来自桌面端控制管道同步的最新云端账号会话：先加密落盘并按当前策略挂载匹配中继提示，再立即上报最新端点地址上线。
    pub async fn apply_session(
        self: &Arc<Self>,
        session: Option<StoredHostAccountSession>,
    ) -> Result<(), String> {
        let Some(stored) = session else {
            return self.clear_session().await;
        };
        self.store_session_without_sync(stored).await?;
        self.apply_relay_policy_with_matching_hint(&self.endpoint.relay_policy())
            .await;
        self.sync_and_restart_heartbeat().await;
        Ok(())
    }

    /// 清空本地内存与 Vault 中的云端会话，停止后台心跳并立即剔除同账号免密白名单（不主动调用服务端 `/logout`，避免与桌面端竞态）。
    pub async fn clear_session(&self) -> Result<(), String> {
        self.shutdown().await;
        let _ = self
            .vault
            .delete_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await;
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.session = None;
            guard.last_synced_instant = None;
            guard.synced_endpoints.clear();
            guard.controller_endpoints.clear();
        }
        self.apply_effective_access_policy()
    }

    /// 更新基础访问策略、可选同账号免密开关（`None` 时保留现有设置）与设备名称，并即时重算有效白名单。
    pub fn update_policy_and_name(
        self: &Arc<Self>,
        policy: AccessPolicy,
        allow_same_account: Option<bool>,
        device_name: String,
    ) -> Result<(), String> {
        let effective = resolve_effective_device_name(&device_name);
        *self.base_policy.lock().unwrap_or_else(|p| p.into_inner()) = policy;
        if let Some(allow) = allow_same_account {
            *self
                .allow_same_account
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = allow;
        }
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = effective.clone();
        self.orchestrator.update_host_name(&effective);
        self.apply_effective_access_policy()?;
        let signed_in = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .is_some();
        if signed_in {
            let mgr = Arc::clone(self);
            self.runtime_handle.spawn(async move {
                let _ = mgr.register_and_sync_once().await;
            });
        }
        Ok(())
    }

    /// 返回当前是否允许同账号免密控制本机（供控制面与测试校验）。
    pub fn allow_same_account(&self) -> bool {
        *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 应用中继策略并按已保存云端会话自动匹配挂载自建 STUN 站点与逐中继 QAD 提示。
    pub async fn apply_relay_policy_with_matching_hint(&self, policy: &RelayPolicy) {
        let hint = if matches!(policy, RelayPolicy::Disabled) {
            CustomRelayHint::default()
        } else {
            // STUN 站点与中继无关，纯 STUN 服务器（无 `relay_url`）也必须生效。
            self.nat_discovery_hint_for(policy)
        };
        if let Err(err) = self
            .endpoint
            .apply_relay_policy_with_hint(policy.clone(), hint)
            .await
        {
            debug!("服务应用中继策略与 QAD 提示失败：{err}");
        }
    }

    /// 入站连接握手前按需短超时刷新同账号信任白名单（兼顾新登录秒连与退出即时吊销）。
    pub async fn refresh_trust_for_incoming_peer(&self, peer: &EndpointIdentity) {
        if *peer == self.endpoint.local_endpoint_id() {
            return;
        }
        if !*self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            return;
        }
        if self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .trusted_peers
            .iter()
            .any(|tp| &tp.peer_endpoint == peer && !tp.revoked)
        {
            return;
        }
        let Ok(_sync_guard) =
            tokio::time::timeout(PRE_HANDSHAKE_SYNC_TIMEOUT, self.sync_lock.lock()).await
        else {
            return;
        };
        let sess = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(sess) = guard.session.clone() else {
                return;
            };
            let known =
                guard.synced_endpoints.contains(peer) || guard.controller_endpoints.contains(peer);
            let debounce = if known {
                KNOWN_PEER_SYNC_DEBOUNCE
            } else {
                UNKNOWN_PEER_SYNC_DEBOUNCE
            };
            if guard
                .last_synced_instant
                .is_some_and(|ts| ts.elapsed() < debounce)
            {
                return;
            }
            sess
        };
        match tokio::time::timeout(
            PRE_HANDSHAKE_SYNC_TIMEOUT,
            self.api.list_devices(&sess.server_url, &sess.token),
        )
        .await
        {
            Ok(Ok(list)) => {
                self.update_cloud_endpoints(&list);
                let _ = self.apply_effective_access_policy();
            }
            Ok(Err(err)) if err.contains("unauthorized") => {
                drop(_sync_guard);
                let _ = self.clear_session().await;
            }
            Ok(Err(err)) => debug!("服务握手前刷新云端白名单暂不可用：{err}"),
            Err(_) => debug!("服务握手前刷新云端白名单超时，沿用最近缓存"),
        }
    }

    /// 停止后台 30s 心跳任务。
    pub async fn shutdown(&self) {
        if let Some(cancel) = self.heartbeat_cancel.lock().await.take() {
            cancel.cancel();
        }
    }

    async fn register_and_sync_once(&self) -> Result<usize, String> {
        let _guard = self.sync_lock.lock().await;
        let sess = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
            .ok_or_else(|| "服务未配置云端会话".to_owned())?;

        let local_id = self.endpoint.local_endpoint_id();
        let local_addr = self.endpoint.local_peer_address().ok();
        let direct_addrs = local_addr
            .as_ref()
            .map(|a| a.direct_addrs.clone())
            .unwrap_or_default();
        let relay_url = local_addr
            .as_ref()
            .and_then(|a| a.relay_url.clone())
            .or_else(|| sess.relay_url.clone());
        let name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        let reg_req = RegisterDeviceRequest {
            endpoint_id: local_id.as_str().to_owned(),
            name,
            os: device_os_to_api(current_device_os()).to_owned(),
            role: Some("host".to_owned()),
            favorite: None,
            wol_mac: None,
            wol_broadcast: None,
            relay_url,
            direct_addrs,
        };
        self.api
            .register_device(&sess.server_url, &sess.token, &reg_req)
            .await?;
        let list = self.api.list_devices(&sess.server_url, &sess.token).await?;
        self.update_cloud_endpoints(&list);
        self.apply_effective_access_policy()?;
        Ok(list.devices.len())
    }

    async fn restart_heartbeat_task(self: &Arc<Self>) {
        let next_cancel = CancellationToken::new();
        {
            let mut guard = self.heartbeat_cancel.lock().await;
            if let Some(old) = guard.replace(next_cancel.clone()) {
                old.cancel();
            }
        }
        let mgr = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = next_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let sess = mgr
                            .state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .session
                            .clone();
                        let Some(sess) = sess else { break; };
                        let local_id = mgr.endpoint.local_endpoint_id();
                        let local_addr = mgr.endpoint.local_peer_address().ok();
                        let hb_req = HeartbeatDeviceRequest {
                            endpoint_id: local_id.as_str().to_owned(),
                            relay_url: local_addr
                                .as_ref()
                                .and_then(|a| a.relay_url.clone())
                                .or_else(|| sess.relay_url.clone()),
                            direct_addrs: local_addr
                                .map(|a| a.direct_addrs)
                                .unwrap_or_default(),
                        };
                        match mgr.api.heartbeat_device(&sess.server_url, &sess.token, &hb_req).await {
                            Ok(_) => {}
                            Err(err) if err.contains("unauthorized") => {
                                warn!("服务 30s 心跳检测到账号令牌失效，清理会话：{err}");
                                let _ = mgr.clear_session().await;
                                break;
                            }
                            Err(err) if err.contains("not_found") => {
                                let _ = mgr.register_and_sync_once().await;
                                continue;
                            }
                            Err(err) => {
                                debug!("服务 30s 心跳上报失败：{err}");
                                continue;
                            }
                        }
                        let _guard = mgr.sync_lock.lock().await;
                        if let Ok(list) = mgr.api.list_devices(&sess.server_url, &sess.token).await {
                            mgr.update_cloud_endpoints(&list);
                            let _ = mgr.apply_effective_access_policy();
                        }
                    }
                }
            }
        });
    }

    fn update_cloud_endpoints(&self, cloud: &ServerDevicesListResponse) {
        let local_id = self.endpoint.local_endpoint_id();
        let mut controller_eps = Vec::new();
        for raw in &cloud.controller_endpoint_ids {
            if let Ok(ep) = EndpointIdentity::parse(raw)
                && ep != local_id
                && !controller_eps.contains(&ep)
            {
                controller_eps.push(ep);
            }
        }
        let mut synced_eps = Vec::new();
        for item in &cloud.devices {
            let Ok(ep) = EndpointIdentity::parse(&item.endpoint_id) else {
                continue;
            };
            if ep == local_id {
                continue;
            }
            if is_controller_device_view(item) {
                if !controller_eps.contains(&ep) {
                    controller_eps.push(ep);
                }
            } else if !synced_eps.contains(&ep) {
                synced_eps.push(ep);
            }
        }
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.synced_endpoints = synced_eps;
        guard.controller_endpoints = controller_eps;
        guard.last_synced_instant = Some(Instant::now());
    }

    fn apply_effective_access_policy(&self) -> Result<(), String> {
        let mut policy = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let local_id = self.endpoint.local_endpoint_id();
        let (signed_in, synced_eps, controller_eps) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.session.is_some(),
                guard.synced_endpoints.clone(),
                guard.controller_endpoints.clone(),
            )
        };
        if signed_in && allow_same {
            let now = Utc::now();
            for (ep, label) in synced_eps
                .into_iter()
                .map(|ep| (ep, "同账号信任设备"))
                .chain(
                    controller_eps
                        .into_iter()
                        .map(|ep| (ep, "同账号信任主控端")),
                )
            {
                if ep == local_id {
                    continue;
                }
                if !policy
                    .trusted_peers
                    .iter()
                    .any(|tp| tp.peer_endpoint == ep && !tp.revoked)
                {
                    policy.trusted_peers.push(TrustRecord {
                        peer_endpoint: ep,
                        display_name: label.to_owned(),
                        granted_mode: AccessMode::FullControl,
                        trusted_at: now,
                        expires_at: None,
                        revoked: false,
                    });
                }
            }
        }
        self.orchestrator
            .update_access_policy(policy)
            .map_err(|err| format!("更新服务被控端访问策略失败：{err}"))
    }
}
