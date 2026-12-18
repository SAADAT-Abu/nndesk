//! 将桌面会话保存或发现的中继发现信息整理为传输层连接提示。
//!
//! 设计原因（pre-release 审计 P0-02 / P0-03 / P1-10）：
//! - **STUN 站点与中继解耦**：`nat_discovery.stun_sites` 由服务器独立通告，只要服务器启用了
//!   自建 STUN 就必须生效，即使它没有通告任何 `relay_url`（纯 STUN 服务器）或客户端仍在使用
//!   `DefaultN0`；旧实现一旦 URL 不匹配就整体丢弃，导致自建 STUN 完全失效；
//! - **QAD 与证书严格逐中继**：`{ relay_url, host, port }` 只作用于匹配的那一条中继，
//!   绝不再折成一个全局端口污染其它中继；
//! - **显式 Disabled 优先**：服务器明确通告「不使用 QAD」时必须映射为关闭状态，
//!   否则 Iroh `RelayConfig::from(url)` 的默认 7842 会把它重新打开。
//!
//! @author kongweiguang

use super::{AccountSyncManager, StoredAccountSession, tasks::urls_contain_relay};
use crate::server_client::{NatDiscovery, ServerHealthResponse, parse_pem_certs_to_der};
use nndesk_application::ports::transport::RelayPolicy;
use nndesk_transport::CustomRelayHint;

/// 组装一次发现结果对应的连接提示。
///
/// `urls` 为当前 `Custom` 中继列表；`advertised` 为服务器通告的中继 URL。
/// STUN 站点只受 `Disabled` 纯局域网模式限制，与是否通告中继 URL 无关；QAD 与证书只在策略为
/// `Custom` 且通告 URL 属于该策略时生效。
pub(super) fn discovery_hint(
    urls: &[String],
    policy: &RelayPolicy,
    advertised: Option<&str>,
    legacy_quic_port: Option<u16>,
    legacy_stun_ports: Option<[u16; 2]>,
    pem: Option<&str>,
    nat_discovery: Option<&NatDiscovery>,
) -> CustomRelayHint {
    if matches!(policy, RelayPolicy::Disabled) {
        return CustomRelayHint::default();
    }
    let mut hint = CustomRelayHint::default();
    let discovery = nat_discovery.filter(|discovery| discovery.is_v2());
    if let Some(discovery) = discovery {
        for site in discovery.stun_sites.iter().take(8) {
            hint.add_stun_site(&site.host, site.ports);
        }
    }

    let Some(advertised) = advertised.map(str::trim).filter(|url| !url.is_empty()) else {
        // 纯 STUN-only 服务器：没有中继 URL 时仍把自建 STUN 站点交付端点。
        return hint;
    };
    let relay_matched =
        matches!(policy, RelayPolicy::Custom(_)) && urls_contain_relay(urls, advertised);

    // 旧服务器没有 v2 STUN 站点时，按中继主机回退 legacy 双端口（要求中继地址匹配）。
    if relay_matched && hint.stun_addrs.is_empty() && hint.stun_hosts.is_empty() {
        hint = CustomRelayHint::from_stun_ports(Some(advertised), legacy_stun_ports);
    }
    if !relay_matched {
        return hint;
    }

    hint.extra_root_certs_der = parse_pem_certs_to_der(pem);
    if let Some(entry) = nat_discovery.and_then(|discovery| discovery.qad_for_relay(advertised)) {
        hint.set_qad_configured(&entry.relay_url, &entry.host, entry.port);
        return hint;
    }
    if discovery.is_some() && legacy_quic_port.is_none() {
        // v2 契约已声明、本条中继没有 QAD 条目且无 legacy 端口 = 服务器显式关闭 QAD。
        hint.set_qad_disabled(advertised);
        return hint;
    }
    if let Some(port) = legacy_quic_port {
        hint.set_qad_configured(advertised, advertised, port);
    }
    hint
}

/// 从健康响应组装提示（供登录/心跳刷新复用）。
pub(super) fn hint_from_health(
    urls: &[String],
    policy: &RelayPolicy,
    health: &ServerHealthResponse,
) -> CustomRelayHint {
    discovery_hint(
        urls,
        policy,
        health.relay_url.as_deref(),
        health.relay_quic_port,
        health.relay_stun_ports,
        health.relay_quic_cert_pem.as_deref(),
        health.nat_discovery.as_ref(),
    )
}

/// 首次绑定前即恢复匹配的固定证书与 STUN 站点，避免先绑定再热切换引入端口变化。
pub fn extract_startup_custom_relay_hint(
    saved_session_json: Option<&str>,
    policy: &RelayPolicy,
) -> CustomRelayHint {
    let Some(stored) =
        saved_session_json.and_then(|raw| serde_json::from_str::<StoredAccountSession>(raw).ok())
    else {
        return CustomRelayHint::default();
    };
    let urls = match policy {
        RelayPolicy::Custom(urls) => urls.clone(),
        RelayPolicy::DefaultN0 | RelayPolicy::Disabled => Vec::new(),
    };
    discovery_hint(
        &urls,
        policy,
        stored.relay_url.as_deref(),
        stored.relay_quic_port,
        stored.relay_stun_ports,
        stored.relay_quic_cert_pem.as_deref(),
        stored.nat_discovery.as_ref(),
    )
}

impl AccountSyncManager {
    /// 优先取在线发现的中继信息，尚未完成发现时才使用保存的会话（固定按自定义中继策略解析）。
    pub fn custom_relay_hint_for(&self, urls: &[String]) -> CustomRelayHint {
        self.hint_for_policy(urls, &RelayPolicy::Custom(urls.to_vec()))
    }

    /// 按当前策略返回 NAT 发现提示：即使服务器没有通告中继 URL，
    /// 自建 STUN 站点也必须进入端点（纯 STUN 服务器部署，审计 P0-02）；
    /// 当策略为 `RelayPolicy::Disabled`（纯局域网）时严格返回空提示，不泄漏自建 STUN。
    pub fn nat_discovery_hint_for(&self, policy: &RelayPolicy) -> CustomRelayHint {
        if matches!(policy, RelayPolicy::Disabled) {
            return CustomRelayHint::default();
        }
        let urls = match policy {
            RelayPolicy::Custom(urls) => urls.as_slice(),
            RelayPolicy::DefaultN0 | RelayPolicy::Disabled => &[],
        };
        self.hint_for_policy(urls, policy)
    }

    /// 使用调用方真实 `RelayPolicy` 组装发现提示，避免 `Disabled` / `DefaultN0` 被误伪装为 `Custom([])`。
    fn hint_for_policy(&self, urls: &[String], policy: &RelayPolicy) -> CustomRelayHint {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let discovered = &guard.discovered_relay;
        if discovered.relay_url.is_some() || discovered.nat_discovery.is_some() {
            discovery_hint(
                urls,
                policy,
                discovered.relay_url.as_deref(),
                discovered.relay_quic_port,
                discovered.relay_stun_ports,
                discovered.relay_quic_cert_pem.as_deref(),
                discovered.nat_discovery.as_ref(),
            )
        } else if let Some(session) = &guard.session {
            discovery_hint(
                urls,
                policy,
                session.relay_url.as_deref(),
                session.relay_quic_port,
                session.relay_stun_ports,
                session.relay_quic_cert_pem.as_deref(),
                session.nat_discovery.as_ref(),
            )
        } else {
            CustomRelayHint::default()
        }
    }
}
