//! RFC 5389 STUN public mapping and NAT topology async probe engine, preferring domestic servers.
//!
//! Design and key constraints:
//! - self-hosted dual ports and domestic nodes come first; overseas nodes are only tried when the
//!   first round has zero valid observations.
//! - **Never falsely report `UdpBlocked` when offline/sandboxed/under Fake-IP**: DNS timeouts,
//!   resolution results that are all Fake-IP, `send_to` failing with no route, or replies that are
//!   all non-public addresses
//!   always return `StunNatTopology::Unknown`; only when STUN packets were really sent to real
//!   public IPs and all timed out, and a concurrent TCP public connectivity probe confirms the
//!   internet is reachable,
//!   is it judged as a firewall blocking outbound UDP (`StunNatTopology::UdpBlocked`);
//! - **Eliminates the port takeover race of `drop` then `bind`**: the core engine
//!   `probe_stun_on_socket` probes in place on the live `UdpSocket`
//!   the caller holds; the endpoint startup path keeps port ownership until right before
//!   `iroh::Endpoint::bind`.
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tracing::{debug, info};
use uuid::Uuid;

use crate::{
    net_env::is_unusable_direct_ip,
    stun_wire::{classify_distinct_stun_observations, is_valid_public_ipv4_mapping},
    udp_socket::{bind_resilient_udp_socket, is_transient_udp_recv_error},
};

pub use crate::stun_wire::{
    StunNatProbeResult, StunNatTopology, StunServerObservation, StunTopologyProbe,
    build_stun_binding_request, classify_stun_topology, classify_stun_topology_with_reachability,
    parse_stun_binding_response, select_cone_external_addr,
};

/// Domestic nodes are used to collect mappings under the same routing policy.
pub const DEFAULT_DOMESTIC_STUN_SERVERS: [&str; 2] =
    ["stun.miwifi.com:3478", "stun.chat.bilibili.com:3478"];
/// Overseas resolution may go through a proxy exit, so it is only used when neither domestic nor
/// self-hosted nodes give a valid observation.
pub const FALLBACK_OVERSEAS_STUN_SERVERS: [&str; 1] = ["stun.cloudflare.com:3478"];

const DEFAULT_STUN_DNS_BUDGET: Duration = Duration::from_millis(320);
const DEFAULT_STUN_PROBE_BUDGET: Duration = Duration::from_millis(620);
const SECOND_OBSERVATION_SETTLE_BUDGET: Duration = Duration::from_millis(110);
const DEFAULT_WAN_TCP_CHECK_BUDGET: Duration = Duration::from_millis(350);

/// Probes distinct-source STUN nodes concurrently directly on the `UdpSocket` the caller has bound
/// and keeps holding:
/// **zero `drop`, zero rebinding** throughout, automatically combining public TCP connectivity to
/// tell offline `Unknown` from real `UdpBlocked`.
pub async fn probe_stun_on_socket(socket: &UdpSocket, servers: &[&str]) -> StunTopologyProbe {
    probe_stun_on_socket_with_extra(socket, servers, &[]).await
}

/// Runs distinct-source STUN probes on a live `UdpSocket`, letting callers/tests explicitly inject
/// the TCP probe endpoints used to double-check internet reachability.
pub async fn probe_stun_on_socket_with_tcp_targets(
    socket: &UdpSocket,
    servers: &[&str],
    custom_tcp_targets: Option<&[SocketAddr]>,
) -> StunTopologyProbe {
    probe_round(socket, servers, &[], custom_tcp_targets).await
}

/// Sends the self-hosted port probes first on the given socket, with domain resolution running
/// concurrently with those transactions.
pub async fn probe_stun_on_socket_with_extra(
    socket: &UdpSocket,
    servers: &[&str],
    extra_stun_addrs: &[SocketAddr],
) -> StunTopologyProbe {
    probe_round(socket, servers, extra_stun_addrs, None).await
}

/// Both stages share the same source port; overseas exits only take part when the whole round has
/// no valid mapping.
pub(crate) async fn probe_preferred_routes(
    socket: &UdpSocket,
    extra_stun_addrs: &[SocketAddr],
) -> StunTopologyProbe {
    probe_routes(
        socket,
        &DEFAULT_DOMESTIC_STUN_SERVERS,
        extra_stun_addrs,
        &FALLBACK_OVERSEAS_STUN_SERVERS,
    )
    .await
}

/// Injects two groups of STUN routes, to verify the overseas fallback on the same real socket.
async fn probe_routes(
    socket: &UdpSocket,
    domestic: &[&str],
    extra_stun_addrs: &[SocketAddr],
    overseas: &[&str],
) -> StunTopologyProbe {
    let primary = probe_stun_on_socket_with_extra(socket, domestic, extra_stun_addrs).await;
    if primary.external_addr.is_some() {
        return primary;
    }
    let fallback = probe_stun_on_socket(socket, overseas).await;
    if fallback.external_addr.is_none() && fallback.topology == StunNatTopology::Unknown {
        primary
    } else {
        fallback
    }
}

#[cfg(test)]
#[path = "../tests/unit/stun_fallback.rs"]
mod tests;

/// Each successful send corresponds to a separate transaction; send order is kept for NAT port
/// allocation prediction.
async fn send_probe(
    socket: &UdpSocket,
    target: SocketAddr,
    sent: &mut Vec<(SocketAddr, [u8; 12])>,
) {
    let mut tx_id = [0u8; 12];
    tx_id.copy_from_slice(&Uuid::new_v4().as_bytes()[..12]);
    if socket
        .send_to(&build_stun_binding_request(tx_id), target)
        .await
        .is_ok()
    {
        sent.push((target, tx_id));
    }
}

/// Self-hosted endpoints are deduped by full address, while domain names are still deduped by IP so
/// the same DNS exit cannot fake consensus.
async fn probe_round(
    socket: &UdpSocket,
    servers: &[&str],
    extra_stun_addrs: &[SocketAddr],
    custom_tcp_targets: Option<&[SocketAddr]>,
) -> StunTopologyProbe {
    let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    let mut dns_tasks = tokio::task::JoinSet::new();
    for &host in servers {
        let owned = host.to_owned();
        dns_tasks.spawn(async move {
            lookup_host(owned).await.ok().and_then(|addrs| {
                addrs
                    .into_iter()
                    .find(|sa| sa.is_ipv4() && !is_unusable_direct_ip(sa.ip()))
            })
        });
    }

    let dns_deadline = tokio::time::Instant::now() + DEFAULT_STUN_DNS_BUDGET;
    let mut sent_targets: Vec<(SocketAddr, [u8; 12])> = Vec::with_capacity(servers.len());
    for &target in extra_stun_addrs {
        if target.is_ipv4()
            && target.port() != 0
            && !is_unusable_direct_ip(target.ip())
            && !sent_targets.iter().any(|(addr, _)| *addr == target)
        {
            send_probe(socket, target, &mut sent_targets).await;
        }
    }
    while !dns_tasks.is_empty() {
        let remaining = dns_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, dns_tasks.join_next()).await {
            Ok(Some(Ok(Some(target)))) => {
                if sent_targets
                    .iter()
                    .any(|(existing, _)| existing.ip() == target.ip())
                {
                    continue;
                }
                send_probe(socket, target, &mut sent_targets).await;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    dns_tasks.abort_all();

    if sent_targets.is_empty() {
        return unknown_probe(local_port);
    }

    let real_public_ips: Vec<IpAddr> = sent_targets
        .iter()
        .map(|(sa, _)| sa.ip())
        .filter(|ip| is_valid_public_ipv4_mapping(SocketAddr::new(*ip, 3478)))
        .collect();

    let mut ordered = vec![None; sent_targets.len()];
    let mut seen_tx_ids: Vec<[u8; 12]> = Vec::with_capacity(sent_targets.len());
    let mut had_non_public_response = false;
    let overall_deadline = tokio::time::Instant::now() + DEFAULT_STUN_PROBE_BUDGET;
    let mut settle_deadline: Option<tokio::time::Instant> = None;
    let mut buf = [0u8; 256];

    while seen_tx_ids.len() < sent_targets.len() {
        let active_deadline = match settle_deadline {
            Some(d) if d < overall_deadline => d,
            _ => overall_deadline,
        };
        let now = tokio::time::Instant::now();
        if now >= active_deadline {
            break;
        }
        let (len, source) =
            match tokio::time::timeout_at(active_deadline, socket.recv_from(&mut buf)).await {
                Ok(Ok(packet)) => packet,
                Ok(Err(err)) if is_transient_udp_recv_error(&err) => continue,
                _ => break,
            };
        let packet = &buf[..len];
        for (index, (server_addr, tx_id)) in sent_targets.iter().enumerate() {
            if *server_addr != source || seen_tx_ids.contains(tx_id) {
                continue;
            }
            if let Some(mapped) = parse_stun_binding_response(packet, tx_id) {
                seen_tx_ids.push(*tx_id);
                if is_valid_public_ipv4_mapping(mapped) {
                    ordered[index] = Some(StunServerObservation {
                        server_ip: server_addr.ip(),
                        mapped_addr: mapped,
                    });
                    if ordered.iter().flatten().count() >= 2 && settle_deadline.is_none() {
                        settle_deadline =
                            Some(tokio::time::Instant::now() + SECOND_OBSERVATION_SETTLE_BUDGET);
                    }
                } else {
                    had_non_public_response = true;
                }
                break;
            }
        }
    }

    let observations: Vec<_> = ordered.into_iter().flatten().collect();
    let report = if !observations.is_empty() {
        classify_distinct_stun_observations(local_port, observations)
    } else if had_non_public_response || real_public_ips.is_empty() {
        unknown_probe(local_port)
    } else {
        let wan_tcp_ok = match custom_tcp_targets {
            Some(targets) => confirm_wan_tcp_reachable(targets, DEFAULT_WAN_TCP_CHECK_BUDGET).await,
            None => {
                let default_targets = build_default_wan_tcp_targets(&real_public_ips);
                confirm_wan_tcp_reachable(&default_targets, DEFAULT_WAN_TCP_CHECK_BUDGET).await
            }
        };
        classify_stun_topology_with_reachability(
            local_port,
            &observations,
            real_public_ips.len(),
            wan_tcp_ok,
        )
    };

    debug!(
        local_port,
        topology = report.topology.as_code(),
        external_addr = ?report.external_addr,
        observation_count = report.observations.len(),
        "STUN 拓扑探测完成"
    );
    report
}

/// Helper building an `Unknown` topology report.
fn unknown_probe(local_port: u16) -> StunTopologyProbe {
    StunTopologyProbe {
        local_port,
        ..Default::default()
    }
}

/// Assembles the public TCP double-check targets: port 443 of the public STUN nodes actually probed
/// this time plus highly available public anycast HTTPS ports at home and abroad.
fn build_default_wan_tcp_targets(public_stun_ips: &[IpAddr]) -> Vec<SocketAddr> {
    let mut targets = Vec::with_capacity(public_stun_ips.len() + 2);
    for &ip in public_stun_ips.iter().take(2) {
        targets.push(SocketAddr::new(ip, 443));
    }
    targets.push(SocketAddr::from((Ipv4Addr::new(223, 5, 5, 5), 443)));
    targets.push(SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 443)));
    targets
}

/// Starts lightweight TCP three-way handshake probes concurrently; any target connecting within the
/// budget proves this machine has a basic outbound internet route (aborting the remaining probes
/// immediately).
async fn confirm_wan_tcp_reachable(targets: &[SocketAddr], budget: Duration) -> bool {
    if targets.is_empty() || budget.is_zero() {
        return false;
    }
    let mut set = tokio::task::JoinSet::new();
    for &addr in targets {
        set.spawn(async move { TcpStream::connect(addr).await.is_ok() });
    }
    let deadline = tokio::time::Instant::now() + budget;
    let mut reachable = false;
    while !set.is_empty() {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, set.join_next()).await {
            Ok(Some(Ok(true))) => {
                reachable = true;
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    set.abort_all();
    reachable
}

/// Probes the local NAT topology against the given distinct-source STUN list with a separate
/// temporary UDP socket (no port rebinding involved).
pub async fn probe_stun_topology_with_servers(servers: &[&str]) -> StunTopologyProbe {
    let Ok(socket) =
        bind_resilient_udp_socket(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into()).await
    else {
        return StunTopologyProbe::default();
    };
    probe_stun_on_socket(&socket, servers).await
}

/// Diagnostics and endpoint binding share the domestic-first policy, so the two never report
/// different exits.
pub async fn probe_stun_topology() -> StunTopologyProbe {
    probe_stun_holding_socket_with_custom(&[])
        .await
        .map(|(_, probe)| probe)
        .unwrap_or_default()
}

/// Binds an IPv4 UDP socket, runs the domestic-first probe and returns it together with the live
/// socket,
/// so the caller keeps port ownership until all endpoint configuration is complete, eliminating
/// port takeover during the construction window.
pub async fn probe_stun_holding_socket_with_custom(
    extra_stun_addrs: &[SocketAddr],
) -> Option<(UdpSocket, StunTopologyProbe)> {
    let socket = bind_resilient_udp_socket(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
        .await
        .ok()?;
    let probe = probe_preferred_routes(&socket, extra_stun_addrs).await;
    if probe.local_port == 0 {
        return None;
    }
    Some((socket, probe))
}

/// Reuses the domestic-first policy to provide older callers with a cone mapping usable on the
/// original port.
pub async fn probe_domestic_stun_mapping() -> Option<StunNatProbeResult> {
    let report = probe_stun_topology().await;
    let result = report.to_cone_probe_result();
    if let Some(ref res) = result {
        info!(
            local_port = res.local_port,
            external_addr = %res.external_addr,
            confirmed_cone = res.confirmed_cone,
            "STUN 获得锥形 NAT 公网直连候选"
        );
    }
    result
}
