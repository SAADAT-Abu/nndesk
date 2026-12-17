//! 服务端账号会话恢复及其自建中继提示。
//!
//! @author kongweiguang

use super::{HOST_ACCOUNT_SESSION_VAULT_KEY, HostCloudSyncManager};
use nndesk_application::ports::{storage::SecretVault, transport::RelayPolicy};
use nndesk_infrastructure::cloud::server_client::parse_pem_certs_to_der;
use nndesk_transport::CustomRelayHint;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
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
    /// 将固定证书绑定到匹配的中继地址，旧会话没有自建 STUN 提示时使用国内节点。
    fn relay_hint(&self, urls: &[String]) -> CustomRelayHint {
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
            return CustomRelayHint::default();
        }
        let advertised = self.relay_url.as_deref().unwrap_or_default();
        let mut hint = CustomRelayHint {
            quic_port: self
                .nat_discovery
                .as_ref()
                .and_then(|discovery| discovery.qad_for_relay(advertised))
                .map(|entry| entry.port)
                .or(self.relay_quic_port),
            extra_root_certs_der: parse_pem_certs_to_der(self.relay_quic_cert_pem.as_deref()),
            ..Default::default()
        };
        if let Some(discovery) = self
            .nat_discovery
            .as_ref()
            .filter(|discovery| discovery.is_v2())
        {
            for site in discovery.stun_sites.iter().take(8) {
                hint.add_stun_site(&site.host, site.ports);
            }
        }
        if hint.stun_addrs.is_empty() && hint.stun_hosts.is_empty() {
            hint = CustomRelayHint {
                ..CustomRelayHint::from_stun_ports(self.relay_url.as_deref(), self.relay_stun_ports)
            };
            hint.quic_port = self
                .nat_discovery
                .as_ref()
                .and_then(|discovery| discovery.qad_for_relay(advertised))
                .map(|entry| entry.port)
                .or(self.relay_quic_port);
            hint.extra_root_certs_der = parse_pem_certs_to_der(self.relay_quic_cert_pem.as_deref());
        }
        hint
    }
}

/// 首次绑定前即恢复匹配的证书，避免换绑期间上报旧的 UDP 端口。
pub fn extract_startup_custom_relay_hint(
    raw_session_bytes: Option<&[u8]>,
    policy: &RelayPolicy,
) -> CustomRelayHint {
    let RelayPolicy::Custom(urls) = policy else {
        return CustomRelayHint::default();
    };
    raw_session_bytes
        .and_then(|raw| serde_json::from_slice::<StoredHostAccountSession>(raw).ok())
        .map(|stored| stored.relay_hint(urls))
        .unwrap_or_default()
}

impl HostCloudSyncManager {
    /// 策略切换使用与冷启动相同的匹配规则，避免信任其他服务的证书。
    pub fn custom_relay_hint_for(&self, urls: &[String]) -> CustomRelayHint {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .as_ref()
            .map(|sess| sess.relay_hint(urls))
            .unwrap_or_default()
    }

    /// 先刷新并恢复中继提示再注册设备，确保首次心跳上报最终绑定的端口。
    pub async fn restore_saved_session(self: &Arc<Self>) {
        let Ok(Some(raw)) = self.vault.load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY).await else {
            return;
        };
        let Ok(mut stored) = serde_json::from_slice::<StoredHostAccountSession>(&raw) else {
            warn!("服务 Vault 中的云端账号会话 JSON 损坏，已忽略");
            return;
        };
        self.state.lock().unwrap_or_else(|p| p.into_inner()).session = Some(stored.clone());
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
                self.state.lock().unwrap_or_else(|p| p.into_inner()).session = Some(stored.clone());
                match serde_json::to_vec(&stored) {
                    Ok(encoded) => {
                        if let Err(err) = self
                            .vault
                            .store_secret(HOST_ACCOUNT_SESSION_VAULT_KEY, &encoded)
                            .await
                        {
                            warn!("回写刷新后的服务中继 QAD 元信息至加密 Vault 失败：{err}");
                        }
                    }
                    Err(err) => warn!("编码刷新后的服务账号会话失败：{err}"),
                }
            }
        }
        self.apply_relay_policy_with_matching_hint(&self.endpoint.relay_policy())
            .await;
        match self.register_and_sync_once().await {
            Ok(count) => {
                info!(username = %stored.username, devices = count, "系统服务已恢复云端账号登录态并完成本机上线注册")
            }
            Err(err) if err.contains("unauthorized") => {
                warn!("服务已保存的云端令牌失效，自动清理：{err}");
                let _ = self.clear_session().await;
                return;
            }
            Err(err) => warn!("服务启动同步云端暂不可达，已保留会话由后台 30s 心跳自动重连：{err}"),
        }
        self.restart_heartbeat_task().await;
    }
}
