//! Transport path address classification and local display IP selection: LAN/public decisions (with
//! TUN Fake-IP removal),
//! IPv4-mapped unwrapping, and selecting the local NIC IP carrying the session by longest prefix
//! match on the same subnet as the peer address.
//!
//! @author kongweiguang

use std::net::{IpAddr, Ipv4Addr};

use nndesk_domain::TransportPathKind;

use crate::net_env::{
    is_tun_fake_ipv4, is_tun_virtual_ip, is_tun_virtual_ipv6, is_unusable_direct_ip,
};

/// Returns whether a list of candidate direct addresses contains at least one really usable
/// LAN/loopback direct address (removing invalid TUN addresses like `198.18.0.0/15`):
/// when a real LAN direct address exists, dialing need not block waiting for an overseas/public
/// relay to come online first and can start millisecond direct connects concurrently right away.
pub fn has_lan_direct_addr(direct_addrs: &[String]) -> bool {
    direct_addrs.iter().any(|raw| {
        raw.trim()
            .parse::<std::net::SocketAddr>()
            .is_ok_and(|sock| {
                !is_unusable_direct_ip(sock.ip())
                    && classify_ip_path_kind(sock.ip()) == TransportPathKind::DirectLan
            })
    })
}

/// Address scope classification: separates the CGNAT shared address range from LAN, so it is not
/// mistaken for a reachable LAN candidate.
///
/// Hard boundary: carrier-grade NAT (`100.64.0.0/10`) is not directly routable from the internet,
/// but it is not a local layer-2 LAN either;
/// its reachability still depends on mappings and hole punching, and treating it as LAN would
/// mislead the HUD, priorities and direct candidate filtering.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum IpAddressScope {
    Loopback,
    TunnelFake,
    LinkLocal,
    PrivateLan,
    CarrierGradeNat,
    GlobalUnicast,
}

/// Returns whether an IPv4 address belongs to the RFC 6598 carrier-grade shared address space
/// `100.64.0.0/10`.
pub const fn is_cgnat_shared_ipv4(addr: Ipv4Addr) -> bool {
    let octets = addr.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000
}

/// Classifies the scope of a single IP by RFC semantics, shared by candidate filtering and LAN
/// decisions.
pub fn classify_ip_address_scope(ip: IpAddr) -> IpAddressScope {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                IpAddressScope::Loopback
            } else if is_tun_fake_ipv4(v4) {
                IpAddressScope::TunnelFake
            } else if v4.is_link_local() {
                IpAddressScope::LinkLocal
            } else if is_cgnat_shared_ipv4(v4) {
                IpAddressScope::CarrierGradeNat
            } else if v4.is_private() {
                IpAddressScope::PrivateLan
            } else if v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.octets()[0] == 0
                || v4.octets()[0] >= 240
            {
                IpAddressScope::TunnelFake
            } else {
                IpAddressScope::GlobalUnicast
            }
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return classify_ip_address_scope(IpAddr::V4(mapped));
            }
            let segments = v6.segments();
            if v6.is_loopback() {
                IpAddressScope::Loopback
            } else if is_tun_virtual_ipv6(v6) {
                IpAddressScope::TunnelFake
            } else if v6.is_unicast_link_local() {
                IpAddressScope::LinkLocal
            } else if (segments[0] & 0xfe00) == 0xfc00 {
                IpAddressScope::PrivateLan
            } else if v6.is_unspecified()
                || v6.is_multicast()
                || (segments[0] == 0x0100
                    && segments[1] == 0
                    && segments[2] == 0
                    && segments[3] == 0)
            {
                IpAddressScope::TunnelFake
            } else {
                IpAddressScope::GlobalUnicast
            }
        }
    }
}

/// Returns whether an IP address belongs to LAN/private/virtual tunnel ranges (loopback, RFC1918,
/// link-local, ULA, TUN Fake-IP).
/// CGNAT shared addresses are not LAN; by their hole punching properties they fall into the
/// wide-area direct path category while keeping their own scope classification.
pub fn classify_ip_path_kind(ip: IpAddr) -> TransportPathKind {
    match classify_ip_address_scope(ip) {
        IpAddressScope::Loopback
        | IpAddressScope::TunnelFake
        | IpAddressScope::LinkLocal
        | IpAddressScope::PrivateLan => TransportPathKind::DirectLan,
        IpAddressScope::CarrierGradeNat | IpAddressScope::GlobalUnicast => {
            TransportPathKind::DirectWan
        }
    }
}

/// Normalizes an `IpAddr` into clear display text: dual-stack `::ffff:x.x.x.x` produced by sockets
/// is unwrapped to standard IPv4 automatically.
pub fn format_display_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => v6.to_string(),
        },
    }
}

/// Picks the best matching viewer IP from the locally observed address candidates by the current
/// active transport path type (`DirectLan` / `DirectWan` / `Relay`):
/// - `DirectLan`: non-loopback LAN IPv4 first, then LAN IPv6, then loopback;
/// - `DirectWan` / `Relay`: public IPv4 found by STUN/QAD first, then public IPv6, finally falling
///   back to non-loopback LAN IPv4;
/// - TUN Fake-IP (`198.18.0.0/15`) and TUN IPv6 (`fdfe:dcba:9876::/48`) virtual addresses are
///   always removed;
/// - `Connecting` or empty candidates: returns `None`, never inventing an address.
pub fn select_local_display_ip(
    path_kind: TransportPathKind,
    direct_addrs: &[String],
) -> Option<String> {
    select_local_display_ip_for_remote(path_kind, direct_addrs, None)
}

/// Parses candidate address text (`IP:Port` or a bare IP) and unwraps IPv4-mapped IPv6, filtering
/// unspecified, link-local and TUN virtual addresses.
fn parse_candidate_ip(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    let ip = trimmed
        .parse::<std::net::SocketAddr>()
        .map(|sock| sock.ip())
        .or_else(|_| trimmed.parse::<IpAddr>())
        .ok()?;
    let normalized = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    };
    if normalized.is_unspecified()
        || is_tun_virtual_ip(normalized)
        || is_unusable_direct_ip(normalized)
    {
        return None;
    }
    Some(normalized)
}

/// Computes the number of common prefix bits of two IPs of the same family (0 for different
/// families), for same-subnet longest prefix matching.
pub fn common_prefix_bits(a: IpAddr, b: IpAddr) -> u32 {
    match (a, b) {
        (IpAddr::V4(x), IpAddr::V4(y)) => (u32::from(x) ^ u32::from(y)).leading_zeros(),
        (IpAddr::V6(x), IpAddr::V6(y)) => (u128::from(x) ^ u128::from(y)).leading_zeros(),
        _ => 0,
    }
}

/// Returns the minimum common prefix bits needed to consider an address "in the same private
/// block/address domain" as the peer, so addresses across private ranges, or public and private
/// ones that happen to share high bits, do not match.
fn min_matching_prefix_bits(remote: IpAddr) -> u32 {
    match remote {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback() || o[0] == 10 {
                8
            } else if o[0] == 172 && (16..=31).contains(&o[1]) {
                12
            } else if o[0] == 192 && o[1] == 168 {
                16
            } else if is_cgnat_shared_ipv4(v4) {
                10
            } else {
                1
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                128
            } else if (v6.segments()[0] & 0xfe00) == 0xfc00 {
                7
            } else {
                3
            }
        }
    }
}

/// Building on `select_local_display_ip`, when the peer's active path IP (`remote_addr`) is known,
/// prefers the local address with the **same path scope, same address family and longest common
/// subnet prefix** as the peer (hitting the physical NIC carrying the session exactly on
/// multi-NIC/multi-subnet hosts).
pub fn select_local_display_ip_for_remote(
    path_kind: TransportPathKind,
    direct_addrs: &[String],
    remote_addr: Option<&str>,
) -> Option<String> {
    if path_kind == TransportPathKind::Connecting {
        return None;
    }
    let remote_ip = match path_kind {
        TransportPathKind::DirectLan | TransportPathKind::DirectWan => {
            remote_addr.and_then(parse_candidate_ip)
        }
        _ => None,
    };
    if let Some(remote) = remote_ip {
        let remote_scope = classify_ip_path_kind(remote);
        let min_bits = min_matching_prefix_bits(remote);
        let mut best: Option<(u32, IpAddr)> = None;
        for raw in direct_addrs {
            let Some(ip) = parse_candidate_ip(raw) else {
                continue;
            };
            if ip.is_ipv4() != remote.is_ipv4()
                || classify_ip_path_kind(ip) != remote_scope
                || (ip.is_loopback() && !remote.is_loopback())
            {
                continue;
            }
            let bits = common_prefix_bits(ip, remote);
            if bits >= min_bits && best.is_none_or(|(best_bits, _)| bits > best_bits) {
                best = Some((bits, ip));
            }
        }
        if let Some((_, ip)) = best {
            return Some(format_display_ip(ip));
        }
    }

    let mut lan_v4: Option<IpAddr> = None;
    let mut lan_v6: Option<IpAddr> = None;
    let mut wan_v4: Option<IpAddr> = None;
    let mut wan_v6: Option<IpAddr> = None;
    let mut loopback: Option<IpAddr> = None;

    for raw in direct_addrs {
        let Some(normalized) = parse_candidate_ip(raw) else {
            continue;
        };
        if normalized.is_loopback() {
            loopback.get_or_insert(normalized);
            continue;
        }
        match (classify_ip_path_kind(normalized), normalized) {
            (TransportPathKind::DirectLan, IpAddr::V4(_)) => {
                lan_v4.get_or_insert(normalized);
            }
            (TransportPathKind::DirectLan, IpAddr::V6(_)) => {
                lan_v6.get_or_insert(normalized);
            }
            (TransportPathKind::DirectWan, IpAddr::V4(_)) => {
                wan_v4.get_or_insert(normalized);
            }
            (TransportPathKind::DirectWan, IpAddr::V6(_)) => {
                wan_v6.get_or_insert(normalized);
            }
            _ => {}
        }
    }

    let chosen = match path_kind {
        TransportPathKind::DirectLan => lan_v4.or(lan_v6).or(loopback).or(wan_v4).or(wan_v6),
        TransportPathKind::DirectWan | TransportPathKind::Relay => {
            wan_v4.or(wan_v6).or(lan_v4).or(lan_v6).or(loopback)
        }
        TransportPathKind::Connecting => None,
    };
    chosen.map(format_display_ip)
}
