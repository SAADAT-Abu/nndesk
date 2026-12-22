//! 服务端账号会话恢复及其自建中继提示。
//!
//! @author kongweiguang

use super::{HOST_ACCOUNT_SESSION_VAULT_KEY, HostCloudSyncManager};
use nndesk_application::ports::{storage::SecretVault, transport::RelayPolicy};
use nndesk_infrastructure::cloud::server_client::parse_pem_certs_to_der;
use nndesk_transport::CustomRelayHint;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, atomic::Ordering};
use tracing::{info, warn};

/// 与桌面端共享 Vault 格式，旧会话可以缺少自建中继发现信息。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredHostAccountSession {
    pub server_url: String,
    pub username: String,
    pub token: String,
    pub relay_url: Option<String>,
    #[serde(default)]
    pub relay_quic_port: Option<u16>,
    #[serde(default)]
    pub relay_stun_ports: Option<[u16; 2]>,
    #[serde(default)]
    pub relay_quic_cert_pem: Option<String>,
    #[serde(default)]
    pub nat_discovery: Option<nndesk_infrastructure::cloud::server_client::NatDiscovery>,
}

impl StoredHostAccountSession {
    /// 组装连接提示：STUN 站点与中继无关地生效，QAD 与证书只绑定到匹配的中继地址。
    ///
    /// 设计原因（审计 P0-02 / P0-03 / P1-10）：
    /// - 纯 STUN 服务器根本没有 `relay_url`，旧实现直接返回空提示，使自建 STUN 完全失效；
    /// - 逐中继 QAD 必须保留原始 `relay_url`，不能折成一条全局端口；
    /// - 服务器显式无 QAD 时必须记为关闭，否则 Iroh 默认 7842 会重新打开。
    fn relay_hint(&self, urls: &[String], policy: &RelayPolicy) -> CustomRelayHint {
        if matches!(policy, RelayPolicy::Disabled) {
            return CustomRelayHint::default();
        }
        let mut hint = CustomRelayHint::default();
        let discovery = self
            .nat_discovery
            .as_ref()
            .filter(|discovery| discovery.is_v2());
        if let Some(discovery) = discovery {
            for site in discovery.stun_sites.iter().take(8) {
                hint.add_stun_site(&site.host, site.ports);
            }
        }

        let target = self
            .relay_url
            .as_deref()
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/');
        if target.is_empty()
            || !urls.iter().any(|url| {
                url.trim()
                    .trim_end_matches('/')
                    .eq_ignore_ascii_case(target)
            })
        {
            return hint;
        }
        let advertised = self.relay_url.as_deref().unwrap_or_default();
        if hint.stun_addrs.is_empty() && hint.stun_hosts.is_empty() {
            hint =
                CustomRelayHint::from_stun_ports(self.relay_url.as_deref(), self.relay_stun_ports);
        }
        hint.extra_root_certs_der = parse_pem_certs_to_der(self.relay_quic_cert_pem.as_deref());
        if let Some(entry) = discovery.and_then(|discovery| discovery.qad_for_relay(advertised)) {
            hint.set_qad_configured(&entry.relay_url, &entry.host, entry.port);
            return hint;
        }
        if self.nat_discovery.is_some() && discovery.is_some() && self.relay_quic_port.is_none() {
            hint.set_qad_disabled(advertised);
            return hint;
        }
        if let Some(port) = self.relay_quic_port {
            hint.set_qad_configured(advertised, advertised, port);
        }
        hint
    }
}

/// 首次绑定前即恢复匹配的证书与 STUN 站点，避免换绑期间上报旧的 UDP 端口。
pub fn extract_startup_custom_relay_hint(
    raw_session_bytes: Option<&[u8]>,
    policy: &RelayPolicy,
) -> CustomRelayHint {
    if matches!(policy, RelayPolicy::Disabled) {
        return CustomRelayHint::default();
    }
    let urls = match policy {
        RelayPolicy::Custom(urls) => urls.clone(),
        RelayPolicy::DefaultN0 | RelayPolicy::Disabled => Vec::new(),
    };
    raw_session_bytes
        .and_then(|raw| serde_json::from_slice::<StoredHostAccountSession>(raw).ok())
        .map(|stored| stored.relay_hint(&urls, policy))
        .unwrap_or_default()
}

impl HostCloudSyncManager {
    /// 策略切换使用与冷启动相同的匹配规则，避免信任其他服务的证书。
    pub fn custom_relay_hint_for(&self, urls: &[String]) -> CustomRelayHint {
        let policy = RelayPolicy::Custom(urls.to_vec());
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .as_ref()
            .map(|sess| sess.relay_hint(urls, &policy))
            .unwrap_or_default()
    }

    /// 按当前策略返回与中继无关的 NAT 发现提示（纯 STUN 服务器部署，审计 P0-02）。
    pub fn nat_discovery_hint_for(&self, policy: &RelayPolicy) -> CustomRelayHint {
        let urls = match policy {
            RelayPolicy::Custom(urls) => urls.clone(),
            RelayPolicy::DefaultN0 | RelayPolicy::Disabled => Vec::new(),
        };
        let stored = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone();
        stored
            .map(|sess| sess.relay_hint(&urls, policy))
            .unwrap_or_default()
    }

    /// 先刷新并恢复中继提示再注册设备，确保首次心跳上报最终绑定的端口；
    /// `health()` 放在 `session_op_lock` 之外避免阻塞并发注销，其余 Vault 读写、内存提交与重启心跳均在锁内核对 `session_generation`（DEFECT-08 / Codex M02）。
    pub async fn restore_saved_session(self: &Arc<Self>) {
        let initial_gen;
        let mut stored = {
            let _op_guard = self.session_op_lock.lock().await;
            initial_gen = self.session_generation.load(Ordering::SeqCst);
            if initial_gen != 0 {
                return;
            }
            let Ok(Some(raw)) = self.vault.load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY).await else {
                return;
            };
            if self.session_generation.load(Ordering::SeqCst) != initial_gen {
                return;
            }
            let Ok(parsed) = serde_json::from_slice::<StoredHostAccountSession>(&raw) else {
                warn!(
                    "The cloud account session JSON in the service Vault is corrupted and was ignored"
                );
                return;
            };
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != initial_gen {
                return;
            }
            guard.session = Some(parsed.clone());
            parsed
        };
        if let Ok((health, _)) = self.api.health(&stored.server_url).await {
            let changed = stored.relay_url != health.relay_url
                || stored.relay_quic_port != health.relay_quic_port
                || stored.relay_stun_ports != health.relay_stun_ports
                || stored.relay_quic_cert_pem != health.relay_quic_cert_pem
                || stored.nat_discovery != health.nat_discovery;
            if changed {
                stored.relay_url = health.relay_url;
                stored.relay_quic_port = health.relay_quic_port;
                stored.relay_stun_ports = health.relay_stun_ports;
                stored.relay_quic_cert_pem = health.relay_quic_cert_pem;
                stored.nat_discovery = health.nat_discovery.clone();
                let _op_guard = self.session_op_lock.lock().await;
                if self.session_generation.load(Ordering::SeqCst) != initial_gen {
                    return;
                }
                {
                    let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    if self.session_generation.load(Ordering::SeqCst) != initial_gen {
                        return;
                    }
                    guard.session = Some(stored.clone());
                }
                match serde_json::to_vec(&stored) {
                    Ok(encoded) => {
                        if let Err(err) = self
                            .vault
                            .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &encoded)
                            .await
                        {
                            warn!(
                                "Failed to write the refreshed service relay QAD metadata back to the encrypted Vault: {err}"
                            );
                        }
                    }
                    Err(err) => {
                        warn!("Failed to encode the refreshed service account session: {err}")
                    }
                }
            }
        }
        if self.session_generation.load(Ordering::SeqCst) != initial_gen {
            return;
        }
        self.apply_relay_policy_with_matching_hint(&self.endpoint.relay_policy())
            .await;
        if self.session_generation.load(Ordering::SeqCst) != initial_gen {
            return;
        }
        match self.register_and_sync_once().await {
            Ok(count) => {
                info!(username = %stored.username, devices = count, "The system service restored the cloud account sign-in and finished registering this computer online")
            }
            Err(err) if err.contains("unauthorized") => {
                warn!(
                    "The service's saved cloud token is invalid; clearing it automatically: {err}"
                );
                let _ = self.clear_session_if_generation(initial_gen).await;
                return;
            }
            Err(err) => warn!(
                "The cloud is temporarily unreachable during service startup sync; the session is kept and the 30s background heartbeat reconnects automatically: {err}"
            ),
        }
        let _op_guard = self.session_op_lock.lock().await;
        if self.session_generation.load(Ordering::SeqCst) != initial_gen {
            return;
        }
        self.restart_heartbeat_task().await;
    }
}
