//! Helper module for `RelayPolicy` URL validation, Home Relay health snapshots, Cloudflare no-QAD
//! relay config assembly and connection failure diagnostics.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, net::IpAddr, str::FromStr, time::Duration};

use crate::{
    net_env::{is_cloudflare_no_qad_relay, is_unusable_direct_ip},
    stats::{IpAddressScope, classify_ip_address_scope},
};
use iroh::{Endpoint, RelayConfig, RelayUrl, Watcher as _};
use nndesk_application::{
    AppError,
    ports::transport::{PeerAddress, RelayPolicy},
};
use tracing::warn;

/// Strictly validated relay operating mode, ensuring `Custom` and `Disabled` never implicitly
/// connect to the public N0 infrastructure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ValidatedRelayMode {
    DefaultN0,
    Custom(Vec<RelayUrl>),
    Disabled,
}

impl ValidatedRelayMode {
    /// Returns whether the current policy allows using the relay forwarding path.
    pub fn allows_relay(&self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// Validates and parses `RelayPolicy`: rejects empty lists or malformed non-`http(s)://` addresses,
/// and dedupes valid URLs while keeping order.
pub fn validate_relay_policy(policy: &RelayPolicy) -> Result<ValidatedRelayMode, AppError> {
    match policy {
        RelayPolicy::DefaultN0 => Ok(ValidatedRelayMode::DefaultN0),
        RelayPolicy::Disabled => Ok(ValidatedRelayMode::Disabled),
        RelayPolicy::Custom(raw_urls) => {
            let parsed = parse_relay_policy_urls(raw_urls)?;
            if parsed.is_empty() {
                return Err(AppError::InvalidState(
                    "Custom relay mode needs at least one valid http(s):// relay address"
                        .to_owned(),
                ));
            }
            Ok(ValidatedRelayMode::Custom(parsed))
        }
    }
}

/// Parses multiple or separator-joined custom `iroh-relay` addresses, validating the scheme and
/// deduplicating.
pub fn parse_relay_policy_urls(raw_entries: &[String]) -> Result<Vec<RelayUrl>, AppError> {
    let mut urls = Vec::new();
    for entry in raw_entries {
        for piece in entry.split([',', ';', '\n', '\r']) {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            let url = RelayUrl::from_str(trimmed).map_err(|err| {
                AppError::InvalidState(format!("Invalid custom relay address `{trimmed}`: {err}"))
            })?;
            let scheme = url.scheme();
            if scheme != "https" && scheme != "http" {
                return Err(AppError::InvalidState(format!(
                    "Custom relay addresses must use the http:// or https:// scheme: `{trimmed}`"
                )));
            }
            if url.host_str().is_none() {
                return Err(AppError::InvalidState(format!(
                    "The custom relay address has no valid host name: `{trimmed}`"
                )));
            }
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    Ok(urls)
}

/// Extra connection hints for custom relays: per-relay QUIC QAD state, NAT discovery sites and
/// pinned certificates (DER) for self-hosted servers.
/// Hard caps on the number of DNS sites and resolved addresses, so malicious/abnormal service
/// announcements cannot slow endpoint startup.
const MAX_STUN_HOSTS: usize = 8;
const MAX_STUN_ADDRS: usize = 16;
/// DNS budget per round of sites: only unfinished queries are cancelled, and completed results must
/// stay in effect after the timeout.
const STUN_DNS_BUDGET: Duration = Duration::from_millis(350);

/// QUIC address discovery (QAD) state of a single relay URL.
///
/// Design: `relay_quic_port: Option<u16>` cannot distinguish "the server did not announce" from
/// "the server explicitly turned it off";
/// the former may keep Iroh's default 7842, while the latter must map to
/// `RelayConfig::new(url, None)`,
/// otherwise UDP 7842 probes would hit a server that explicitly turned off QAD (audit P1-10).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum QadState {
    /// The server announced no QAD information (old server or missing field), allowing Iroh's
    /// default port and the Cloudflare probe to take part in the decision.
    #[default]
    Unknown,
    /// The server explicitly turned off QAD: no default may ever turn it back on.
    Disabled,
    /// The server explicitly announced a QAD host and port; the port only applies to that
    /// normalized relay URL.
    Configured { host: String, port: u16 },
}

/// The normalized relay URL is the per-relay state key: case, leading/trailing whitespace and
/// trailing slashes are ignored.
pub fn normalize_relay_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Extracts the URL host (brackets removed, lowercased), to decide whether QAD is on the same host
/// as the relay.
fn normalized_host(host: &str) -> String {
    host.trim().trim_matches(['[', ']']).to_ascii_lowercase()
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomRelayHint {
    /// Domain names are only resolved during async binding, so no DNS I/O happens under the account
    /// state lock.
    pub stun_host: Option<(String, [u16; 2])>,
    /// NAT discovery v2 multi-site domain list; coexists with `stun_host` to keep deserialization
    /// of old sessions compatible.
    pub stun_hosts: Vec<(String, [u16; 2])>,
    /// Self-hosted STUN dual ports addressed directly, so cloud address discovery does not depend
    /// on public DNS.
    /// Always sorted and deduped, so the DNS completion order never changes the endpoint reuse
    /// comparison.
    pub stun_addrs: Vec<std::net::SocketAddr>,
    /// Normalized relay URL -> QAD state; `BTreeMap` keeps iteration order stable and relays
    /// isolated.
    qad: BTreeMap<String, QadState>,
    /// Extra trusted X.509 certificate DER bytes (merged with the built-in Mozilla roots; TLS
    /// validation is never skipped).
    pub extra_root_certs_der: Vec<Vec<u8>>,
}

impl CustomRelayHint {
    /// Records the QAD state of a relay; port 0 means the server explicitly turned it off.
    pub fn set_qad(&mut self, relay_url: &str, state: QadState) {
        let state = match state {
            QadState::Configured { port: 0, .. } => QadState::Disabled,
            other => other,
        };
        self.qad.insert(normalize_relay_key(relay_url), state);
    }

    /// Records an explicit QAD host and port for a relay.
    pub fn set_qad_configured(&mut self, relay_url: &str, host: &str, port: u16) {
        self.set_qad(
            relay_url,
            QadState::Configured {
                host: host.trim().to_owned(),
                port,
            },
        );
    }

    /// Records that a relay explicitly turned off QAD.
    pub fn set_qad_disabled(&mut self, relay_url: &str) {
        self.set_qad(relay_url, QadState::Disabled);
    }

    /// Returns a relay's QAD state; strictly `Unknown` when not announced.
    pub fn qad_state(&self, relay_url: &str) -> QadState {
        self.qad
            .get(&normalize_relay_key(relay_url))
            .cloned()
            .unwrap_or_default()
    }

    /// Returns the relays still needing the Cloudflare no-QAD sniff: only `Unknown` may be turned
    /// off by the probe result.
    pub fn qad_urls_needing_probe(&self, urls: &[RelayUrl]) -> Vec<RelayUrl> {
        urls.iter()
            .filter(|url| matches!(self.qad_state(url.as_str()), QadState::Unknown))
            .cloned()
            .collect()
    }

    /// Clears every per-relay QAD and certificate hint, keeping only relay-independent NAT
    /// discovery information.
    pub fn clear_relay_scoped(&mut self) {
        self.qad.clear();
        self.extra_root_certs_der.clear();
    }

    /// Literal addresses are usable immediately, and domain names are kept so DNS can be refreshed
    /// on rebind.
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

    /// Appends a NAT discovery site; IP literals are added directly, domain names kept for
    /// resolution at bind time, ignoring disabled ports and duplicates.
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

    /// Ignores disabled ports and duplicate records, keeping announcement order for step analysis.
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

    /// Writes resolution results into the site list: merges everything first, then sorts and
    /// dedupes by `(IP, port)` and truncates.
    ///
    /// Key constraint: results **must not** be truncated in completion order during the merge,
    /// otherwise the same set of addresses would give different subsets
    /// when DNS returns in a different order, triggering unnecessary endpoint rebuilds (audit
    /// P1-04).
    pub(crate) fn merge_resolved_stun_sites(&mut self, resolved: Vec<(Vec<IpAddr>, [u16; 2])>) {
        for (ips, ports) in resolved {
            for ip in ips {
                for port in ports {
                    let addr = std::net::SocketAddr::new(ip, port);
                    if port != 0 && !self.stun_addrs.contains(&addr) {
                        self.stun_addrs.push(addr);
                    }
                }
            }
        }
        self.stun_addrs.sort_unstable();
        self.stun_addrs.dedup();
        self.stun_addrs.truncate(MAX_STUN_ADDRS);
    }

    /// Applies a separate DNS budget to endpoint binding, keeping the domestic STUN fallback when
    /// offline; multi-site domains resolve concurrently under a total budget.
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
        let resolved = resolve_hosts_with_budget(entries, STUN_DNS_BUDGET, |host| async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0)).await.ok()?;
            Some(addrs.map(|addr| addr.ip()).collect::<Vec<_>>())
        })
        .await;
        self.merge_resolved_stun_sites(resolved);
    }
}

/// Resolves every site concurrently within the total budget and accumulates completed results
/// **outside** the timeout.
///
/// Design: putting the accumulator inside the `timeout` would let one hanging resolver discard all
/// the other successful results (audit P1-03),
/// so each completed query is written to the return value immediately, and only unfinished tasks
/// are cancelled at the deadline.
pub(crate) async fn resolve_hosts_with_budget<F, Fut>(
    entries: Vec<(String, [u16; 2])>,
    budget: Duration,
    lookup: F,
) -> Vec<(Vec<IpAddr>, [u16; 2])>
where
    F: Fn(String) -> Fut + Clone + Send + 'static,
    Fut: std::future::Future<Output = Option<Vec<IpAddr>>> + Send,
{
    let mut tasks = tokio::task::JoinSet::new();
    for (host, ports) in entries {
        let lookup = lookup.clone();
        tasks.spawn(async move { lookup(host).await.map(|ips| (ips, ports)) });
    }
    let deadline = tokio::time::Instant::now() + budget;
    let mut resolved = Vec::new();
    while !tasks.is_empty() {
        match tokio::time::timeout_at(deadline, tasks.join_next()).await {
            Ok(Some(Ok(Some(value)))) => resolved.push(value),
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }
    tasks.abort_all();
    resolved
}

/// Builds a single `RelayConfig` from the per-relay QAD state and the Cloudflare no-QAD detection
/// result.
///
/// Design: a QAD port only belongs to the relay that announced it; only `Unknown` allows Iroh's
/// default port,
/// `Disabled` must be fully off, and `Configured` is only applied when the host matches (Iroh 1.5's
/// `RelayQuicConfig`
/// only has a port field and cannot send QAD to a separate UDP domain, so with a split subdomain it
/// is better off than probing the wrong host).
pub fn build_custom_relay_config(
    url: RelayUrl,
    hint: &CustomRelayHint,
    probed_no_qad: bool,
) -> RelayConfig {
    let relay_host = url.host_str().map(normalized_host);
    match hint.qad_state(url.as_str()) {
        QadState::Disabled => RelayConfig::new(url, None),
        QadState::Configured { host, port } => {
            if port == 0 {
                // Port 0 means "no QAD" on every construction path, and Iroh must never send UDP
                // probes to port 0.
                return RelayConfig::new(url, None);
            }
            let advertised = normalized_host(&host);
            if !advertised.is_empty() && Some(&advertised) != relay_host.as_ref() {
                warn!(
                    relay = %url, qad_host = %advertised, port,
                    "QAD 主机与中继主机不一致，Iroh 无法为独立 UDP 域名寻址，已关闭该中继的 QAD 以避免错发"
                );
                return RelayConfig::new(url, None);
            }
            let mut cfg = RelayConfig::from(url);
            if let Some(quic) = cfg.quic.as_mut() {
                quic.port = port;
            }
            cfg
        }
        QadState::Unknown => {
            if probed_no_qad || is_cloudflare_no_qad_relay(&url, None, false) {
                RelayConfig::new(url, None)
            } else {
                RelayConfig::from(url)
            }
        }
    }
}

/// Real connection health snapshot of the local endpoint and Home Relay (for accurate status bar
/// display and root-cause diagnosis of connection failures).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RelayConnectionSnapshot {
    pub connected: bool,
    pub home_relay_url: Option<String>,
    pub last_error: Option<String>,
    pub observed_public_addrs: usize,
}

/// Reads the underlying `iroh::Endpoint`'s live Home Relay connection state and the real number of
/// public direct addresses (excluding TUN Fake-IP).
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

/// Produces a localized connection failure reason that directly guides troubleshooting, from the
/// local relay health, current policy and the target ticket's completeness.
pub fn diagnose_connect_failure(
    policy: &RelayPolicy,
    target: &PeerAddress,
    local_relay: &RelayConnectionSnapshot,
    timed_out: bool,
    raw_error: Option<&str>,
) -> String {
    let prefix = if timed_out {
        "Timed out connecting to the peer Iroh node"
    } else {
        "Failed to connect to the peer Iroh node"
    };
    let detail_suffix = raw_error
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" (underlying error: {s})"))
        .unwrap_or_default();

    if matches!(policy, RelayPolicy::Disabled) {
        return format!(
            "{prefix}: the public relay is disabled (LAN direct connections only). For cross-network connections enable the default N0 or a self-hosted relay in “Settings → Network”{detail_suffix}"
        );
    }

    if !local_relay.connected {
        let relay_kind = match policy {
            RelayPolicy::DefaultN0 => "default overseas N0 public relay",
            RelayPolicy::Custom(_) => "custom private relay",
            RelayPolicy::Disabled => "relay",
        };
        let err_hint = local_relay
            .last_error
            .as_deref()
            .map(|e| format!(": {e}"))
            .unwrap_or_default();
        return format!(
            "{prefix}: this computer is not connected to the {relay_kind} yet{err_hint}. Cross-network connections over the internet need both sides connected to the same relay set. Check the network/system proxy or deploy a self-hosted nndesk-server relay{detail_suffix}"
        );
    }

    let local_host = local_relay
        .home_relay_url
        .as_deref()
        .map(short_relay_host)
        .unwrap_or("connected");

    match target
        .relay_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(peer_relay) => {
            let peer_host = short_relay_host(peer_relay);
            format!(
                "{prefix} (local relay {local_host} connected, peer relay {peer_host}): make sure the peer has not closed the app, both sides use the same relay set and the peer network can reach that relay. If the overseas N0 relay drops packets or is limited, use a self-hosted nndesk-server relay instead{detail_suffix}"
            )
        }
        None => {
            format!(
                "{prefix} (local relay {local_host} connected, but the target has no relay address and the public Pkarr node lookup missed): ask the peer to refresh and copy the latest nnd1: share ticket again, or make sure both sides can reach dns.iroh.link / use a self-hosted relay instead{detail_suffix}"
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

#[cfg(test)]
#[path = "../tests/unit/relay_policy_utils.rs"]
mod tests;
