//! RFC 5389 国内优先的 STUN 公网映射与 NAT 拓扑异步探测引擎。
//!
//! 设计原因与关键约束：
//! - 自建双端口与国内节点优先，只有首轮零有效观测时才尝试海外节点。
//! - **严防离线/沙箱/Fake-IP 误报 `UdpBlocked`**：DNS 超时、解析结果全为 Fake-IP、`send_to` 无路由失败或回包全为非公网地址时
//!   一律返回 `StunNatTopology::Unknown`；仅当确已向真实公网 IP 发出 STUN 包全超时、且并发 TCP 公网连通性探针证实外网可达时，
//!   才判定为防火墙封禁 UDP 出站（`StunNatTopology::UdpBlocked`）；
//! - **消除 `drop` 再 `bind` 端口抢占竞态**：核心引擎 `probe_stun_on_socket` 直接在调用方持有的存活 `UdpSocket`
//!   上原位完成探测；端点启动路径持续持有端口所有权至 `iroh::Endpoint::bind` 前一刻。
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

/// 国内节点用于采集同一路由策略下的映射。
pub const DEFAULT_DOMESTIC_STUN_SERVERS: [&str; 2] =
    ["stun.miwifi.com:3478", "stun.chat.bilibili.com:3478"];
/// 海外解析可能走代理出口，仅用于国内与自建节点均无有效观测时。
pub const FALLBACK_OVERSEAS_STUN_SERVERS: [&str; 1] = ["stun.cloudflare.com:3478"];

const DEFAULT_STUN_DNS_BUDGET: Duration = Duration::from_millis(320);
const DEFAULT_STUN_PROBE_BUDGET: Duration = Duration::from_millis(620);
const SECOND_OBSERVATION_SETTLE_BUDGET: Duration = Duration::from_millis(110);
const DEFAULT_WAN_TCP_CHECK_BUDGET: Duration = Duration::from_millis(350);

/// 直接在调用方已绑定且持续持有的 `UdpSocket` 上向异源 STUN 节点并发发起探测：
/// 全程**零 `drop`、零重绑**，且自动结合公网 TCP 连通性区分离线 `Unknown` 与真实 `UdpBlocked`。
pub async fn probe_stun_on_socket(socket: &UdpSocket, servers: &[&str]) -> StunTopologyProbe {
    probe_stun_on_socket_with_extra(socket, servers, &[]).await
}

/// 在存活 `UdpSocket` 上执行异源 STUN 探测，并允许调用方/测试显式注入用于二次确认外网可达性的 TCP 探测端点。
pub async fn probe_stun_on_socket_with_tcp_targets(
    socket: &UdpSocket,
    servers: &[&str],
    custom_tcp_targets: Option<&[SocketAddr]>,
) -> StunTopologyProbe {
    probe_round(socket, servers, &[], custom_tcp_targets).await
}

/// 在指定套接字上优先发送自建端口探测，域名解析与这些事务并发执行。
pub async fn probe_stun_on_socket_with_extra(
    socket: &UdpSocket,
    servers: &[&str],
    extra_stun_addrs: &[SocketAddr],
) -> StunTopologyProbe {
    probe_round(socket, servers, extra_stun_addrs, None).await
}

/// 两阶段共用同一源端口，海外出口仅在整轮没有有效映射时参与。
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

/// 注入两组 STUN 路由，以便在同一个真实套接字上验证海外回退。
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

/// 一次成功发送对应一条独立事务；保留发包顺序供 NAT 端口分配预测使用。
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

/// 自建端点按完整地址去重，域名仍按 IP 去重以免同一 DNS 出口伪造共识。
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

/// 构造 `Unknown` 拓扑报告辅助函数。
fn unknown_probe(local_port: u16) -> StunTopologyProbe {
    StunTopologyProbe {
        local_port,
        ..Default::default()
    }
}

/// 组装公网 TCP 二次确认目标：结合本次实际发包的公网 STUN 节点 443 端口与国内外双高可用公共任播 HTTPS 端口。
fn build_default_wan_tcp_targets(public_stun_ips: &[IpAddr]) -> Vec<SocketAddr> {
    let mut targets = Vec::with_capacity(public_stun_ips.len() + 2);
    for &ip in public_stun_ips.iter().take(2) {
        targets.push(SocketAddr::new(ip, 443));
    }
    targets.push(SocketAddr::from((Ipv4Addr::new(223, 5, 5, 5), 443)));
    targets.push(SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 443)));
    targets
}

/// 并发发起轻量 TCP 三次握手探测，任一目标在预算内连通即证实本机具备基础外网出站路由（立即中止其余探测）。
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

/// 使用独立临时 UDP 套接字向给定异源 STUN 列表探测本机 NAT 拓扑（不涉任何端口重绑）。
pub async fn probe_stun_topology_with_servers(servers: &[&str]) -> StunTopologyProbe {
    let Ok(socket) =
        bind_resilient_udp_socket(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into()).await
    else {
        return StunTopologyProbe::default();
    };
    probe_stun_on_socket(&socket, servers).await
}

/// 诊断与端点绑定共用国内优先策略，避免二者报告不同出口。
pub async fn probe_stun_topology() -> StunTopologyProbe {
    probe_stun_holding_socket_with_custom(&[])
        .await
        .map(|(_, probe)| probe)
        .unwrap_or_default()
}

/// 绑定 IPv4 UDP 套接字执行国内优先探测并连同存活套接字一并返回，
/// 使调用方在完成全部端点配置前持续持有端口所有权，消除构造窗口内的端口抢占。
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

/// 复用国内优先策略，向旧调用方提供可在原端口使用的锥形映射。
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
