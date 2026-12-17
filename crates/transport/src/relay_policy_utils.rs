//! `RelayPolicy` URL 校验、Home Relay 健康度快照、Cloudflare 无 QAD 中继配置组装与建链失败诊断辅助模块。
//!
//! @author kongweiguang

use std::str::FromStr;

use crate::{
    net_env::{is_cloudflare_no_qad_relay, is_unusable_direct_ip},
    stats::{IpAddressScope, classify_ip_address_scope},
};
use iroh::{Endpoint, RelayConfig, RelayUrl, Watcher as _};
use nndesk_application::{
    AppError,
    ports::transport::{PeerAddress, RelayPolicy},
};

/// 经严格校验后的中继运行模式，确保 `Custom` 与 `Disabled` 绝不隐式连接公共 N0 基础设施。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ValidatedRelayMode {
    DefaultN0,
    Custom(Vec<RelayUrl>),
    Disabled,
}

impl ValidatedRelayMode {
    /// 判断当前策略是否允许使用中继转发路径。
    pub fn allows_relay(&self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// 校验并解析 `RelayPolicy`：拒绝空列表或非 `http(s)://` 畸形地址，对合法 URL 保序去重。
pub fn validate_relay_policy(policy: &RelayPolicy) -> Result<ValidatedRelayMode, AppError> {
    match policy {
        RelayPolicy::DefaultN0 => Ok(ValidatedRelayMode::DefaultN0),
        RelayPolicy::Disabled => Ok(ValidatedRelayMode::Disabled),
        RelayPolicy::Custom(raw_urls) => {
            let parsed = parse_relay_policy_urls(raw_urls)?;
            if parsed.is_empty() {
                return Err(AppError::InvalidState(
                    "自定义中继模式至少需要提供一个合法的 http(s):// 中继地址".to_owned(),
                ));
            }
            Ok(ValidatedRelayMode::Custom(parsed))
        }
    }
}

/// 解析多条或分隔符拼接的自定义 `iroh-relay` 地址并执行协议头校验与去重。
pub fn parse_relay_policy_urls(raw_entries: &[String]) -> Result<Vec<RelayUrl>, AppError> {
    let mut urls = Vec::new();
    for entry in raw_entries {
        for piece in entry.split([',', ';', '\n', '\r']) {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            let url = RelayUrl::from_str(trimmed).map_err(|err| {
                AppError::InvalidState(format!("非法自定义中继地址 `{trimmed}`：{err}"))
            })?;
            let scheme = url.scheme();
            if scheme != "https" && scheme != "http" {
                return Err(AppError::InvalidState(format!(
                    "自定义中继地址必须使用 http:// 或 https:// 协议：`{trimmed}`"
                )));
            }
            if url.host_str().is_none() {
                return Err(AppError::InvalidState(format!(
                    "自定义中继地址缺少有效主机名：`{trimmed}`"
                )));
            }
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    Ok(urls)
}

/// 自定义中继附加连接提示：指定非默认 QUIC QAD UDP 端口及自建服下发的精确固定证书（DER）。
/// DNS 站点数与解析后地址数硬上限，避免恶意/异常服务通告拖慢端点启动。
const MAX_STUN_HOSTS: usize = 8;
const MAX_STUN_ADDRS: usize = 16;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomRelayHint {
    /// 域名只在异步绑定时解析，避免账号状态锁内发生 DNS I/O。
    pub stun_host: Option<(String, [u16; 2])>,
    /// NAT 发现 v2 多站点域名列表；与 `stun_host` 共存以保持旧会话反序列化兼容。
    pub stun_hosts: Vec<(String, [u16; 2])>,
    /// 自建 STUN 双端口直接寻址，避免云端地址发现依赖公共 DNS。
    pub stun_addrs: Vec<std::net::SocketAddr>,
    /// 自定义 QUIC 地址发现（QAD）UDP 端口；`None` 时沿用默认端口 `7842`（`Some(0)` 显式关闭 QAD）。
    pub quic_port: Option<u16>,
    /// 额外信任的 X.509 证书 DER 字节列表（与内置 Mozilla 根证书合并，绝不跳过 TLS 校验）。
    pub extra_root_certs_der: Vec<Vec<u8>>,
}

impl CustomRelayHint {
    /// 字面地址立即可用，保留域名以便在重新绑定时刷新 DNS。
    pub fn from_stun_ports(url: Option<&str>, ports: Option<[u16; 2]>) -> Self {
        let mut hint = Self::default();
        if let (Some(url), Some(ports)) = (url.and_then(|url| url.parse::<RelayUrl>().ok()), ports)
            && let Some(host) = url.host_str()
        {
            let host = host.trim_matches(['[', ']']);
            if let Ok(ip) = host.parse() {
                hint.add_ports(ip, ports);
            } else {
                hint.stun_host = Some((host.into(), ports));
            }
        }
        hint
    }

    /// 追加一个 NAT 发现站点；IP 字面量直接入列，域名保留待绑定时解析，忽略禁用端口与重复项。
    pub fn add_stun_site(&mut self, host: &str, ports: [u16; 2]) {
        let host = host.trim().trim_matches(['[', ']']);
        if host.is_empty() || ports.iter().all(|port| *port == 0) {
            return;
        }
        if let Ok(ip) = host.parse() {
            self.add_ports(ip, ports);
            return;
        }
        let entry = (host.to_owned(), ports);
        if self.stun_hosts.len() < MAX_STUN_HOSTS && !self.stun_hosts.contains(&entry) {
            self.stun_hosts.push(entry);
        }
    }

    /// 忽略禁用端口与重复记录，保留通告顺序供步长分析。
    fn add_ports(&mut self, ip: std::net::IpAddr, ports: [u16; 2]) {
        for port in ports {
            let addr = std::net::SocketAddr::new(ip, port);
            if port != 0
                && self.stun_addrs.len() < MAX_STUN_ADDRS
                && !self.stun_addrs.contains(&addr)
            {
                self.stun_addrs.push(addr);
            }
        }
    }

    /// 对端点绑定施加独立 DNS 预算，离线时沿用国内 STUN 回退；多站点域名并发解析并使用总预算。
    pub(crate) async fn resolve_stun_host(&mut self) {
        let mut entries = self.stun_hosts.clone();
        if let Some(legacy) = self.stun_host.clone()
            && !entries.contains(&legacy)
            && entries.len() < MAX_STUN_HOSTS
        {
            entries.push(legacy);
        }
        if entries.is_empty() {
            return;
        }
        let mut tasks = tokio::task::JoinSet::new();
        for (host, ports) in entries {
            tasks.spawn(async move {
                let addrs = tokio::net::lookup_host((host.as_str(), 0)).await.ok()?;
                Some((addrs.map(|addr| addr.ip()).collect::<Vec<_>>(), ports))
            });
        }
        let resolved = tokio::time::timeout(std::time::Duration::from_millis(350), async {
            let mut resolved = Vec::new();
            while let Some(result) = tasks.join_next().await {
                if let Ok(Some(value)) = result {
                    resolved.push(value);
                }
            }
            resolved
        })
        .await
        .unwrap_or_default();
        tasks.abort_all();
        for (ips, ports) in resolved {
            for ip in ips {
                self.add_ports(ip, ports);
            }
        }
    }
}

/// 按 Cloudflare 无 QAD 识别结果与 `CustomRelayHint` 构造单条 `RelayConfig`。
pub fn build_custom_relay_config(
    url: RelayUrl,
    hint: &CustomRelayHint,
    probed_no_qad: bool,
) -> RelayConfig {
    let disable_qad = probed_no_qad
        || hint.quic_port == Some(0)
        || (hint.quic_port.is_none() && is_cloudflare_no_qad_relay(&url, None, false));
    if disable_qad {
        RelayConfig::new(url, None)
    } else {
        let mut cfg = RelayConfig::from(url);
        if let Some(port) = hint.quic_port
            && let Some(quic) = cfg.quic.as_mut()
        {
            quic.port = port;
        }
        cfg
    }
}

/// 本地端点与 Home Relay 的真实连接健康快照（用于状态栏准确呈现与建链失败根因诊断）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RelayConnectionSnapshot {
    pub connected: bool,
    pub home_relay_url: Option<String>,
    pub last_error: Option<String>,
    pub observed_public_addrs: usize,
}

/// 读取底层 `iroh::Endpoint` 的实时 Home Relay 连接状态与真实公网直连地址数量（剔除 TUN Fake-IP）。
pub fn inspect_relay_connection(endpoint: &Endpoint) -> RelayConnectionSnapshot {
    let statuses = endpoint.home_relay_status().get();
    let connected_relay = statuses
        .iter()
        .find(|status| status.is_connected())
        .map(|status| status.url().to_string());
    let fallback_relay = statuses.first().map(|status| status.url().to_string());
    let last_error = if connected_relay.is_some() {
        None
    } else {
        statuses
            .iter()
            .find_map(|status| status.last_error().map(|err| format!("{err:#}")))
    };
    let addr = endpoint.addr();
    let observed_public_addrs = addr
        .ip_addrs()
        .filter(|sock| {
            !is_unusable_direct_ip(sock.ip())
                && matches!(
                    classify_ip_address_scope(sock.ip()),
                    IpAddressScope::GlobalUnicast
                )
        })
        .count();
    let home_relay_url = connected_relay
        .clone()
        .or(fallback_relay)
        .or_else(|| addr.relay_urls().next().map(ToString::to_string));

    RelayConnectionSnapshot {
        connected: connected_relay.is_some(),
        home_relay_url,
        last_error,
        observed_public_addrs,
    }
}

/// 根据本机中继健康度、当前策略与目标票据完整度，生成可直接指导排查的中文建链失败原因。
pub fn diagnose_connect_failure(
    policy: &RelayPolicy,
    target: &PeerAddress,
    local_relay: &RelayConnectionSnapshot,
    timed_out: bool,
    raw_error: Option<&str>,
) -> String {
    let prefix = if timed_out {
        "连接对端 Iroh 节点超时"
    } else {
        "连接对端 Iroh 节点失败"
    };
    let detail_suffix = raw_error
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("（底层错误：{s}）"))
        .unwrap_or_default();

    if matches!(policy, RelayPolicy::Disabled) {
        return format!(
            "{prefix}：当前已禁用公网中继（仅允许局域网直连），跨网连接请在「设置 → 网络」启用默认 N0 或自建中继{detail_suffix}"
        );
    }

    if !local_relay.connected {
        let relay_kind = match policy {
            RelayPolicy::DefaultN0 => "海外默认 N0 公共中继",
            RelayPolicy::Custom(_) => "自定义私有中继",
            RelayPolicy::Disabled => "中继",
        };
        let err_hint = local_relay
            .last_error
            .as_deref()
            .map(|e| format!("：{e}"))
            .unwrap_or_default();
        return format!(
            "{prefix}：本机尚未连通{relay_kind}{err_hint}。公网跨家庭网连接需双方均连通同一套中继，请检查网络/系统代理或部署国内自建 nndesk-server 中继{detail_suffix}"
        );
    }

    let local_host = local_relay
        .home_relay_url
        .as_deref()
        .map(short_relay_host)
        .unwrap_or("已连通");

    match target
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(peer_relay) => {
            let peer_host = short_relay_host(peer_relay);
            format!(
                "{prefix}（本机中继 {local_host} 已连通，对端中继 {peer_host}）：请确认对端未关闭程序、双方使用同一套中继且对端网络可访问该中继；国内跨家庭网若海外 N0 丢包/受限，建议改用自建 nndesk-server 中继{detail_suffix}"
            )
        }
        None => {
            format!(
                "{prefix}（本机中继 {local_host} 已连通，但目标未附带中继地址且公网 Pkarr 节点查询未命中）：请让对端刷新并重新复制最新 nnd1: 分享票据，或确认双方均可访问 dns.iroh.link / 改用自建中继{detail_suffix}"
            )
        }
    }
}

fn short_relay_host(url: &str) -> &str {
    let stripped = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or(url.trim());
    stripped.trim_end_matches('/').trim_end_matches('.')
}
