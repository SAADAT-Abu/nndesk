//! 自建服务器本机设备注册、30s 周期心跳、中继自动切换与本地会话清理（`account_sync` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::ports::{
    storage::{SecretVault, SettingsStore},
    transport::{RelayPolicy, TransportEndpoint},
};
use nndesk_transport::CustomRelayHint;
use nndesk_ui::AccountSessionSnapshot;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::{
    ACCOUNT_SESSION_VAULT_KEY, AccountSyncManager, DiscoveredRelayInfo, HEARTBEAT_INTERVAL,
    StoredAccountSession, relay::hint_from_health,
};
use crate::{
    server_client::{
        HeartbeatDeviceRequest, RegisterDeviceRequest, ServerHealthResponse, device_os_to_api,
    },
    shared_peer::{current_device_os, resolve_effective_device_name},
};

impl AccountSyncManager {
    /// 启动恢复登录态后重新挂载发现提示。
    ///
    /// 设计原因：自建 STUN 站点与中继策略无关，纯 STUN 服务器（无 `relay_url`）也必须生效；
    /// QAD 端口与固定证书只由 `apply_relay_policy_with_hint` 在 `Custom` 下采用。
    pub(super) async fn reapply_matching_custom_relay_hint(&self) {
        let current = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        if matches!(current.relay_policy, RelayPolicy::Disabled) {
            return;
        }
        let hint = self.nat_discovery_hint_for(&current.relay_policy);
        if hint != CustomRelayHint::default()
            && let Err(err) = self
                .endpoint
                .apply_relay_policy_with_hint(current.relay_policy.clone(), hint)
                .await
        {
            warn!("启动恢复自建 STUN 站点与中继 QAD 提示失败：{err}");
        }
    }

    /// 把最新健康响应中的 STUN 站点与 QAD 提示实时推给端点。
    pub(super) async fn apply_health_hint(&self, health: &ServerHealthResponse) {
        let policy = self.endpoint.relay_policy();
        if matches!(policy, RelayPolicy::Disabled) {
            return;
        }
        let urls = match &policy {
            RelayPolicy::Custom(urls) => urls.clone(),
            RelayPolicy::DefaultN0 | RelayPolicy::Disabled => Vec::new(),
        };
        let hint = hint_from_health(&urls, &policy, health);
        if let Err(err) = self
            .endpoint
            .apply_relay_policy_with_hint(policy, hint)
            .await
        {
            warn!("应用自建 STUN 站点与中继 QAD 提示失败：{err}");
        }
    }

    /// 绑定本机节点并拉取当前账号受控主机与移动端白名单，合并入本地 SQLite 与同账号免 PIN 信任策略。
    pub(super) async fn register_local_and_sync(&self) -> Result<usize, String> {
        let _sync_guard = self.sync_lock.lock().await;
        let sess = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
            .ok_or_else(|| "请先登录自建服务器账号后再同步设备".to_owned())?;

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
        let raw_name = self
            .device_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let effective_name = resolve_effective_device_name(&raw_name);
        *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) = effective_name.clone();
        self.host_orchestrator.update_host_name(&effective_name);

        let reg_req = RegisterDeviceRequest {
            endpoint_id: local_id.as_str().to_owned(),
            name: effective_name,
            os: device_os_to_api(current_device_os()).to_owned(),
            // 系统服务委派模式下，桌面端以 `role = "controller"` 注册纯主控身份（不污染其他设备的主机列表，
            // 同时自动进入同账号 `controller_endpoint_ids` 免密白名单）；由系统服务独立以 `role = "host"` 注册。
            role: self.service_host.as_ref().map(|_| "controller".to_owned()),
            favorite: None,
            wol_mac: None,
            wol_broadcast: None,
            relay_url,
            direct_addrs,
        };
        self.api
            .register_device(&sess.server_url, &sess.token, &reg_req)
            .await?;

        let cloud_resp = self.api.list_devices(&sess.server_url, &sess.token).await?;
        self.merge_cloud_devices(&cloud_resp).await?;
        self.apply_effective_access_policy()?;
        Ok(cloud_resp.devices.len())
    }

    /// 重启 30s 周期心跳与设备/主控白名单拉取任务，先取消旧任务防重复并发。
    pub(super) async fn restart_heartbeat_task(self: &Arc<Self>) {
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
                        let (sess, expected_gen) = {
                            let guard = mgr
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            let Some(sess) = guard.session.clone() else {
                                break;
                            };
                            (sess, mgr.session_generation.load(Ordering::Acquire))
                        };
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
                        if let Err(err) = mgr
                            .api
                            .heartbeat_device(&sess.server_url, &sess.token, &hb_req)
                            .await
                        {
                            if err.contains("unauthorized") {
                                warn!("30s 心跳检测到账号会话令牌已失效，自动切回未登录态：{err}");
                                let _ = mgr.clear_local_session_if_generation(expected_gen).await;
                                break;
                            }
                            if err.contains("not_found") {
                                let _ = mgr.register_local_and_sync().await;
                                continue;
                            }
                            debug!("自建服务器 30s 心跳上报失败：{err}");
                            continue;
                        }

                        let _sync_guard = mgr.sync_lock.lock().await;
                        if let Ok(cloud_resp) = mgr
                            .api
                            .list_devices(&sess.server_url, &sess.token)
                            .await
                        {
                            let _ = mgr.merge_cloud_devices(&cloud_resp).await;
                            let _ = mgr.apply_effective_access_policy();
                        }
                    }
                }
            }
        });
    }

    /// 清理本地内存态、加密 Vault 会话、后台心跳与同账号信任白名单。
    pub(super) async fn clear_local_session(&self) -> Result<(), String> {
        self.clear_local_session_impl(None).await.map(|_| ())
    }

    /// 仅当当前登录会话代次仍等于 `expected_gen` 时执行本地清理，防止延迟 401 误杀新会话。
    pub(super) async fn clear_local_session_if_generation(
        &self,
        expected_gen: u64,
    ) -> Result<bool, String> {
        self.clear_local_session_impl(Some(expected_gen)).await
    }

    /// 在 `session_op_lock` 串行保护下原子核验代次、推进代次并清理所有会话状态。
    async fn clear_local_session_impl(&self, expected_gen: Option<u64>) -> Result<bool, String> {
        let _op_guard = self.session_op_lock.lock().await;
        if let Some(expected) = expected_gen
            && self.session_generation.load(Ordering::Acquire) != expected
        {
            return Ok(false);
        }
        self.session_generation.fetch_add(1, Ordering::AcqRel);
        // 在任何 await 前同步清除服务 desired，防止 401/登出期间轮询重新推送旧 Bearer。
        if let Some(ref svc) = self.service_host {
            svc.push_account_session_async(None);
        }
        self.shutdown().await;
        let _ = self.vault.delete_secret(ACCOUNT_SESSION_VAULT_KEY).await;
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.session = None;
            guard.last_synced_at = None;
            guard.last_synced_instant = None;
            guard.last_sync_count = 0;
            guard.peer_hints.clear();
            guard.synced_endpoints.clear();
            guard.controller_endpoints.clear();
        }
        self.apply_effective_access_policy()?;
        Ok(true)
    }

    /// 登录/注册成功后的公共落盘、中继发现与自动切换、设备同步与心跳启动流程。
    pub(super) async fn finish_auth_session(
        self: &Arc<Self>,
        server_url: String,
        username: String,
        token: String,
    ) -> Result<AccountSessionSnapshot, String> {
        let health_opt = self.api.health(&server_url).await.ok().map(|(h, _)| h);
        if let Some(health) = &health_opt {
            self.record_discovered_health(health);
        }
        let relay_url = health_opt.as_ref().and_then(|h| h.relay_url.clone());
        let relay_quic_port = health_opt.as_ref().and_then(|h| h.relay_quic_port);
        let relay_quic_cert_pem = health_opt
            .as_ref()
            .and_then(|h| h.relay_quic_cert_pem.clone());

        let stored = StoredAccountSession {
            server_url,
            username,
            token,
            relay_url: relay_url.clone(),
            relay_quic_port,
            relay_stun_ports: health_opt
                .as_ref()
                .and_then(|health| health.relay_stun_ports),
            relay_quic_cert_pem,
            nat_discovery: health_opt.as_ref().and_then(|h| h.nat_discovery.clone()),
        };
        let encoded =
            serde_json::to_vec(&stored).map_err(|err| format!("编码账号会话失败：{err}"))?;
        {
            let _op_guard = self.session_op_lock.lock().await;
            self.vault
                .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
                .await
                .map_err(|err| format!("写入加密 Vault 账号会话失败：{err}"))?;
            {
                let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                guard.session = Some(stored);
                self.session_generation.fetch_add(1, Ordering::AcqRel);
            }
            self.push_current_session_to_service_host();
        }

        if let Some(url) = &relay_url {
            self.auto_apply_advertised_relay(url).await;
        }
        // 纯 STUN 服务器（无 `relay_url`）也必须把自建 STUN 站点推给端点（审计 P0-02）。
        if let Some(health) = &health_opt {
            self.apply_health_hint(health).await;
        }

        let _ = self.register_local_and_sync().await?;
        self.restart_heartbeat_task().await;
        Ok(self.snapshot())
    }

    /// 缓存健康检查通告的中继地址、QAD 端口与固定证书 PEM。
    pub(super) fn record_discovered_health(&self, health: &ServerHealthResponse) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.discovered_relay = DiscoveredRelayInfo {
            relay_url: health.relay_url.clone(),
            relay_quic_port: health.relay_quic_port,
            relay_stun_ports: health.relay_stun_ports,
            relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
            nat_discovery: health.nat_discovery.clone(),
        };
    }

    /// 刷新已登录会话内存快照中的中继元信息；当 `relay_url`、`relay_quic_port` 或 `relay_quic_cert_pem`
    /// 较本地 Vault 缓存发生变化时同步加密写回 `EncryptedSecretVault`，确保下次冷启动直接使用最新 QAD 证书与端口。
    pub(super) async fn update_session_relay_metadata_and_persist(
        &self,
        health: &ServerHealthResponse,
    ) {
        let updated_to_persist = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(sess) = guard.session.as_mut() else {
                return;
            };
            let changed = sess.relay_url != health.relay_url
                || sess.relay_quic_port != health.relay_quic_port
                || sess.relay_stun_ports != health.relay_stun_ports
                || sess.relay_quic_cert_pem != health.relay_quic_cert_pem
                || sess.nat_discovery != health.nat_discovery;
            if !changed {
                return;
            }
            sess.relay_url = health.relay_url.clone();
            sess.relay_quic_port = health.relay_quic_port;
            sess.relay_stun_ports = health.relay_stun_ports;
            sess.relay_quic_cert_pem = health.relay_quic_cert_pem.clone();
            sess.nat_discovery = health.nat_discovery.clone();
            sess.clone()
        };
        match serde_json::to_vec(&updated_to_persist) {
            Ok(encoded) => {
                if let Err(err) = self
                    .vault
                    .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
                    .await
                {
                    warn!("持久化刷新后的自建中继 QAD 元信息至加密 Vault 失败：{err}");
                }
            }
            Err(err) => {
                warn!("编码刷新后的账号会话 JSON 失败：{err}");
            }
        }
    }

    /// 登录/注册发现自建中继后自动应用或挂载 QAD 提示（尊重用户显式自定义或禁用中继策略）。
    ///
    /// 设计原因（Codex M09 / P2-01）：若已注入 `settings_save_lock`，持锁后若可取得 `DesktopRuntime` 弱引用，
    /// 必须先调用 `drain_settings_save_queue_locked` 排空待落盘 GUI 设置队列，再读取最新磁盘设置与修订号，
    /// 避免并发 GUI 保存队列中的修订因 CAS 冲突而丢失，同时保留内存中已与 OS 对账的 `launch_on_startup`。
    pub(super) async fn auto_apply_advertised_relay(&self, relay_url: &str) {
        let _save_guard = match self.settings_save_lock.get() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        if let Some(rt) = self.runtime_weak.get().and_then(std::sync::Weak::upgrade) {
            rt.drain_settings_save_queue_locked().await;
        }
        let current = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        let urls = vec![relay_url.to_owned()];
        let hint = self.custom_relay_hint_for(&urls);

        match &current.relay_policy {
            RelayPolicy::DefaultN0 => {
                let mut next = current.clone();
                next.device_name = resolve_effective_device_name(&next.device_name);
                next.relay_policy = RelayPolicy::Custom(urls);
                if let Ok(saved) = self
                    .settings_store
                    .save_if_revision_matches(&next, current.revision)
                    .await
                {
                    *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) =
                        saved.device_name.clone();
                    self.host_orchestrator.update_host_name(&saved.device_name);
                    {
                        let mut cached = self
                            .cached_settings
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        let aligned_launch = cached.launch_on_startup;
                        let mut updated = saved.clone();
                        updated.launch_on_startup = aligned_launch;
                        *cached = updated;
                    }
                    let _ = self
                        .endpoint
                        .apply_relay_policy_with_hint(saved.relay_policy.clone(), hint)
                        .await;
                    if let Some(ref svc) = self.service_host {
                        svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                            relay_policy: Some(saved.relay_policy),
                            ..nndesk_infrastructure::HostServiceConfigPatch::default()
                        });
                    }
                    info!(%relay_url, "已从默认 N0 自动切换并持久化为自建中继");
                }
            }
            RelayPolicy::Custom(existing) if urls_contain_relay(existing, relay_url) => {
                let _ = self
                    .endpoint
                    .apply_relay_policy_with_hint(current.relay_policy.clone(), hint)
                    .await;
            }
            RelayPolicy::Disabled | RelayPolicy::Custom(_) => {}
        }
    }
}

/// 忽略首尾空白与尾部斜杠，判断自定义中继 URL 列表是否指向指定通告中继地址。
pub(super) fn urls_contain_relay(urls: &[String], advertised: &str) -> bool {
    let target = advertised.trim().trim_end_matches('/');
    if target.is_empty() {
        return false;
    }
    urls.iter().any(|entry| {
        entry
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case(target)
    })
}
