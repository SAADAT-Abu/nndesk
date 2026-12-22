//! Precise local network environment sniffing, Clash/Mihomo/Surge TUN Fake-IP cleaning, Android
//! sandbox-safe NIC probing
//! and automatic detection of Cloudflare relays without UDP 7842 QAD.
//!
//! Design and platform constraints:
//! - **TUN virtual addresses removed end to end**: Clash / Mihomo / Surge / Sing-box TUN often
//!   inject `198.18.0.0/15` (RFC 2544 Fake-IP)
//!   and `fdfe:dcba:9876::/48` (TUN IPv6); without removing them, tickets announce fake direct
//!   candidates and the HUD wrongly reports public `DirectWan`;
//! - **Zero false positives for macOS system `utun0..3`**: macOS iCloud / IDS / Continuity create
//!   `utun0..3` interfaces carrying only `fe80::/10` link-local IPv6
//!   by default; a virtual tunnel interface counts as an active proxy/VPN TUN only when it has a
//!   valid IPv4 or `fdfe:dcba:9876::/48` address;
//! - **Android 11+ SELinux sandbox isolation**: Android forbids ordinary apps from calling
//!   `NETLINK_ROUTE` `getifaddrs`, so `if-addrs`
//!   is only compiled and called under `#[cfg(not(target_os = "android"))]`, and Android falls back
//!   to unprivileged UDP route table probing;
//! - **Physical NICs first on desktop**: dual-stack/multi-NIC enumeration puts physical
//!   Ethernet/Wi-Fi before `wintun`/`utun`/`clash`/`mihomo`/
//!   `docker`/`veth`/`wsl` virtual adapters, so virtual bridges cannot take over direct binding and
//!   candidate priority.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use serde::{Deserialize, Serialize};

pub use crate::net_env_probe::{
    collect_os_interface_samples, detect_local_interface_env, detect_local_network_env,
    detect_local_proxy_listener, is_cloudflare_no_qad_relay, local_global_ipv6s,
    local_private_ipv4s, local_routable_ipv4s, mdns_ipv4s_from_samples,
    probe_proxy_ports_with_timeout, probe_relay_disables_qad, shares_ipv4_lan_subnet,
};

/// Common local proxy software listen ports and their names (for the 8ms fast sniff).
pub const COMMON_LOCAL_PROXY_PORTS: &[(u16, &str)] = &[
    (7897, "Clash Verge / Mihomo"),
    (7890, "Clash / Mihomo"),
    (10808, "v2rayN / Xray"),
    (6152, "Surge"),
    (2080, "Sing-box / NekoBox"),
    (10809, "v2rayN HTTP"),
    (1087, "V2Ray / Shadowsocks"),
];

/// Default micro-timeout of the local proxy port TCP probe (8ms: local loopback connects in <1ms
/// when listening, and RSTs immediately when not).
pub const LOCAL_PROXY_PROBE_TIMEOUT: Duration = Duration::from_millis(8);

/// NIC address sample (decoupled from the OS, so cross-platform unit tests can deterministically
/// inject Windows/macOS/Linux NIC topologies).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceAddrSample {
    pub name: String,
    pub ip: IpAddr,
    pub is_loopback: bool,
}

/// Local network environment sniff snapshot (shared by transparent link diagnostics, WebRTC host
/// bridging and settings page troubleshooting).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalNetEnvProbe {
    /// Whether the host has native public IPv6 (including bridges carrying host addresses,
    /// excluding TUN).
    pub has_global_ipv6: bool,
    /// Whether an actively hijacking TUN / VPN virtual adapter was detected (exempting macOS system
    /// `utun0..3` that only carry `fe80::`).
    pub tun_detected: bool,
    /// Description of the matched active TUN adapter (formatted like `Mihomo (198.18.0.1)` or
    /// `utun4 (198.18.0.1)`).
    pub tun_interface: Option<String>,
    /// Whether environment variables, a system proxy or a common local proxy port actively
    /// listening were detected.
    pub proxy_detected: bool,
    /// Details of the matched proxy (e.g. `Clash Verge / Mihomo (127.0.0.1:7897)`).
    pub proxy_detail: Option<String>,
}

/// Returns whether an IPv4 address belongs to the Clash / Mihomo / Surge / Sing-box TUN Fake-IP
/// range (`198.18.0.0/15`).
pub const fn is_tun_fake_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 198 && (o[1] == 18 || o[1] == 19)
}

/// Returns whether an IPv6 address belongs to the Clash / Mihomo / Sing-box TUN virtual IPv6 range
/// (`fdfe:dcba:9876::/48`)
/// or is an IPv4-mapped `198.18.0.0/15` Fake-IP.
pub const fn is_tun_virtual_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_tun_fake_ipv4(v4);
    }
    let seg = ip.segments();
    seg[0] == 0xfdfe && seg[1] == 0xdcba && seg[2] == 0x9876
}

/// Returns whether any IP address is a TUN Fake-IP / virtual tunnel address injected by proxy
/// software.
pub const fn is_tun_virtual_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_tun_fake_ipv4(v4),
        IpAddr::V6(v6) => is_tun_virtual_ipv6(v6),
    }
}

/// Returns whether an IP address is an invalid/link-local/multicast/reserved/TUN virtual address
/// unusable as a P2P direct candidate.
///
/// Notes:
/// - loopback addresses (`127.0.0.1` / `::1`) are not considered unusable, for compatibility with
///   local loopback integration tests (production tickets strip loopback automatically when
///   non-loopback addresses exist);
/// - RFC 5737/3849 documentation example addresses (e.g. `203.0.113.5`) are kept so test fixtures
///   across layers are not broken, while real runtime
///   `198.18.0.0/15` (Fake-IP), `fdfe:dcba:9876::/48` (TUN IPv6), `169.254.0.0/16`, `fe80::/10`,
///   unspecified and multicast addresses are strictly blocked.
pub fn is_unusable_direct_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_unspecified()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || o[0] == 0
                || o[0] >= 240
                || is_tun_fake_ipv4(v4)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_unusable_direct_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_unspecified()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
                || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0)
                || is_tun_virtual_ipv6(v6)
        }
    }
}

/// Returns whether an IPv6 address is native carrier-assigned global unicast public IPv6
/// (`2000::/3`, excluding 6to4 `2002::/16`, Teredo `2001:0000::/32` and the documentation range
/// `2001:db8::/32`).
pub fn is_native_global_ipv6(v6: Ipv6Addr) -> bool {
    if v6.to_ipv4_mapped().is_some() || is_unusable_direct_ip(IpAddr::V6(v6)) || v6.is_loopback() {
        return false;
    }
    let seg = v6.segments();
    (seg[0] & 0xe000) == 0x2000
        && seg[0] != 0x2002
        && !(seg[0] == 0x2001 && seg[1] == 0x0000)
        && !(seg[0] == 0x2001 && seg[1] == 0x0db8)
}

/// Ranks direct candidate IPs by cross-network/LAN connectivity quality (lower value means higher
/// priority):
/// `0` = native public IPv6 (the fastest direct path across CGNAT on major carriers), `1` = public
/// IPv4,
/// `2` = RFC1918 physical private IPv4, `3` = CGNAT / ULA / transition tunnels, `4` = loopback or
/// unusable addresses.
pub fn direct_addr_priority(ip: IpAddr) -> u8 {
    if is_unusable_direct_ip(ip) {
        return 4;
    }
    match ip {
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return direct_addr_priority(IpAddr::V4(v4));
            }
            if v6.is_loopback() {
                4
            } else if is_native_global_ipv6(v6) {
                0
            } else {
                3
            }
        }
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback() {
                4
            } else if o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000 {
                3
            } else if v4.is_private() {
                2
            } else {
                1
            }
        }
    }
}

/// Cleans and sorts a list of direct `SocketAddr`s: removes TUN Fake-IP / link-local / reserved
/// ranges,
/// strips `127.0.0.1` / `::1` automatically when non-loopback addresses exist, and stably sorts and
/// dedupes by `direct_addr_priority`.
pub fn sanitize_direct_socket_addrs(
    addrs: impl IntoIterator<Item = SocketAddr>,
) -> Vec<SocketAddr> {
    let mut cleaned: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|sa| sa.port() > 0 && !is_unusable_direct_ip(sa.ip()))
        .collect();
    if cleaned.iter().any(|sa| !sa.ip().is_loopback()) {
        cleaned.retain(|sa| !sa.ip().is_loopback());
    }
    cleaned.sort_by_key(|sa| direct_addr_priority(sa.ip()));
    let mut deduped = Vec::with_capacity(cleaned.len());
    for sa in cleaned {
        if !deduped.contains(&sa) {
            deduped.push(sa);
        }
    }
    deduped
}

/// Removes enterprise tunnels by interface ownership; even addresses that look like ordinary public
/// addresses cannot be used as physical candidates.
pub fn collect_tun_adapter_ips(samples: &[InterfaceAddrSample]) -> HashSet<IpAddr> {
    samples
        .iter()
        .filter(|sample| is_tun_adapter_name(&sample.name))
        .map(|sample| sample.ip)
        .collect()
}

/// Re-enumerates every round to follow VPNs going up and down.
pub fn detect_local_tun_ips() -> HashSet<IpAddr> {
    collect_tun_adapter_ips(&collect_os_interface_samples())
}

/// Tunnels are removed before sorting, so tunnel candidates cannot push out usable physical
/// addresses.
pub fn sanitize_direct_socket_addrs_excluding(
    addrs: impl IntoIterator<Item = SocketAddr>,
    excluded_ips: &HashSet<IpAddr>,
) -> Vec<SocketAddr> {
    sanitize_direct_socket_addrs(
        addrs
            .into_iter()
            .filter(|addr| !excluded_ips.contains(&addr.ip())),
    )
}

/// Recognizes VPNs by interface name. Custom labels on host bridges may contain VPN brands, and
/// WARP only matches the full name.
pub fn is_tun_adapter_name(raw_name: &str) -> bool {
    let name = raw_name.trim().to_ascii_lowercase();
    if (name.starts_with("vethernet (") && name.ends_with(')')) || name.starts_with("br-") {
        return false;
    }
    name.starts_with("utun")
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("wintun")
        || name.starts_with("wg")
        || matches!(name.as_str(), "warp" | "cloudflarewarp" | "cloudflare warp")
        || name.contains("clash")
        || name.contains("mihomo")
        || name.contains("sing-box")
        || name.contains("singtun")
        || name.contains("surge")
        || name.contains("wireguard")
        || name.contains("tailscale")
        || name.contains("zerotier")
        || name.contains("nekobox")
        || name.contains("nekoray")
        || [
            "atrust",
            "sangfor",
            "easyconnect",
            "openvpn",
            "anyconnect",
            "globalprotect",
            "fortinet",
            "f5vpn",
            "vnic",
        ]
        .iter()
        .any(|marker| name.contains(marker))
}

/// Bridges (including numbered interfaces like Linux br0) should sort after physical NICs but may
/// still carry host addresses.
pub fn is_virtual_adapter_name(raw_name: &str) -> bool {
    if is_tun_adapter_name(raw_name) {
        return true;
    }
    let name = raw_name.trim().to_ascii_lowercase();
    name.starts_with("docker")
        || name.starts_with("veth")
        || name.starts_with("virbr")
        || name.starts_with("br-")
        || name.strip_prefix("br").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
        || name.starts_with("bridge")
        || name.starts_with("vmnet")
        || name.starts_with("vboxnet")
        || name.starts_with("vethernet")
        || name.starts_with("awdl")
        || name.starts_with("llw")
        || name.contains("wsl")
        || name.contains("hyper-v")
        || name.contains("docker")
}

/// Host addresses may sit on a physical NIC or an external bridge; only tunnel and loopback
/// addresses cannot serve as evidence of public IPv6.
///
/// Key constraint: macOS system-level `utun0..3` only carry `fe80::` link-local IPv6, and this
/// function strictly skips `fe80::` so it never reports false positives;
/// a non-link-local IPv6 unicast address on a tunnel also proves the tunnel is up, even with no
/// IPv4 configured.
pub fn inspect_interface_samples(samples: &[InterfaceAddrSample]) -> LocalNetEnvProbe {
    let mut probe = LocalNetEnvProbe::default();
    let excluded = excluded_ipv6_sources(samples);
    let mut picked_fake_ip = false;

    for sample in samples {
        if sample.is_loopback {
            continue;
        }
        let name_raw = sample.name.trim();
        let is_tun_name = is_tun_adapter_name(name_raw);

        match sample.ip {
            IpAddr::V4(v4) => {
                if v4.is_loopback() || v4.is_unspecified() || v4.is_link_local() {
                    continue;
                }
                let is_fake = is_tun_fake_ipv4(v4);
                if is_fake || is_tun_name {
                    probe.tun_detected = true;
                    if probe.tun_interface.is_none() || (is_fake && !picked_fake_ip) {
                        probe.tun_interface = Some(format!("{name_raw} ({v4})"));
                        picked_fake_ip = is_fake;
                    }
                }
            }
            IpAddr::V6(v6) => {
                if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                    if is_tun_fake_ipv4(mapped_v4) {
                        probe.tun_detected = true;
                        if probe.tun_interface.is_none() || !picked_fake_ip {
                            probe.tun_interface = Some(format!("{name_raw} ({mapped_v4})"));
                            picked_fake_ip = true;
                        }
                    }
                    continue;
                }
                if v6.is_loopback() || v6.is_unspecified() || v6.is_unicast_link_local() {
                    continue;
                }
                if is_tun_virtual_ipv6(v6) || (is_tun_name && !v6.is_multicast()) {
                    probe.tun_detected = true;
                    if probe.tun_interface.is_none() {
                        probe.tun_interface = Some(format!("{name_raw} ({v6})"));
                    }
                } else if eligible_global_ipv6(v6, &excluded) {
                    probe.has_global_ipv6 = true;
                }
            }
        }
    }
    probe
}

/// The same address may appear in several places; excluding tunnel and loopback interfaces by
/// address prevents the default route or aliases from bypassing the check.
fn excluded_ipv6_sources(samples: &[InterfaceAddrSample]) -> HashSet<IpAddr> {
    let mut excluded = collect_tun_adapter_ips(samples);
    excluded.extend(
        samples
            .iter()
            .filter(|sample| sample.is_loopback)
            .map(|sample| sample.ip),
    );
    excluded
}

/// An address prefix cannot prove NIC ownership, so enumeration and route probing must both check
/// the two conditions.
fn eligible_global_ipv6(ip: Ipv6Addr, excluded: &HashSet<IpAddr>) -> bool {
    is_native_global_ipv6(ip) && !excluded.contains(&IpAddr::V6(ip))
}

/// Physical NICs first, and within the same tier the source address the kernel selected is
/// preferred; route addresses not found by enumeration are only a fallback.
pub fn rank_global_ipv6_from_samples(
    route_probed: Option<Ipv6Addr>,
    samples: &[InterfaceAddrSample],
) -> Vec<Ipv6Addr> {
    let excluded = excluded_ipv6_sources(samples);
    let mut candidates = Vec::new();
    for sample in samples {
        if let IpAddr::V6(ip) = sample.ip
            && eligible_global_ipv6(ip, &excluded)
        {
            candidates.push((is_virtual_adapter_name(&sample.name), ip));
        }
    }
    candidates.sort_by_key(|&(is_virtual, ip)| (is_virtual, Some(ip) != route_probed));
    let mut ordered = Vec::new();
    for (_, ip) in candidates {
        if !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    if let Some(ip) = route_probed
        && eligible_global_ipv6(ip, &excluded)
        && !ordered.contains(&ip)
    {
        ordered.push(ip);
    }
    ordered
}

/// The fast cache and the full diagnostics share this decision; the kernel is queried for the
/// source address only once when enumeration lacks public IPv6.
pub fn inspect_interface_samples_with_route(
    samples: &[InterfaceAddrSample],
    probe_route: impl FnOnce() -> Option<Ipv6Addr>,
) -> LocalNetEnvProbe {
    let mut probe = inspect_interface_samples(samples);
    if probe.has_global_ipv6 {
        return probe;
    }
    let Some(route) = probe_route() else {
        return probe;
    };
    if is_tun_virtual_ipv6(route) {
        probe.tun_detected = true;
        probe
            .tun_interface
            .get_or_insert_with(|| format!("route-tun ({route})"));
    } else if eligible_global_ipv6(route, &excluded_ipv6_sources(samples)) {
        probe.has_global_ipv6 = true;
    }
    probe
}

/// Combines the default route probe and NIC enumeration into a local private IPv4 list sorted as
/// "active physical NIC -> other physical NICs -> virtual adapters".
pub fn rank_private_ipv4_from_samples(
    route_probed: &[Ipv4Addr],
    samples: &[InterfaceAddrSample],
) -> Vec<Ipv4Addr> {
    let mut physical = Vec::new();
    let mut virtual_secondary = Vec::new();

    for sample in samples {
        if sample.is_loopback {
            continue;
        }
        let IpAddr::V4(ip) = sample.ip else {
            continue;
        };
        if !ip.is_private() || is_unusable_direct_ip(IpAddr::V4(ip)) {
            continue;
        }
        if is_virtual_adapter_name(&sample.name) {
            if !virtual_secondary.contains(&ip) && !physical.contains(&ip) {
                virtual_secondary.push(ip);
            }
        } else {
            virtual_secondary.retain(|existing| *existing != ip);
            if !physical.contains(&ip) {
                physical.push(ip);
            }
        }
    }

    let mut ordered = Vec::with_capacity(physical.len() + virtual_secondary.len() + 2);
    for &probed in route_probed {
        if !probed.is_private() || is_unusable_direct_ip(IpAddr::V4(probed)) {
            continue;
        }
        let known_virtual_only = virtual_secondary.contains(&probed) && !physical.contains(&probed);
        if !known_virtual_only && !ordered.contains(&probed) {
            ordered.push(probed);
        }
    }
    for ip in physical {
        if !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    for &probed in route_probed {
        if probed.is_private()
            && !is_unusable_direct_ip(IpAddr::V4(probed))
            && !ordered.contains(&probed)
        {
            ordered.push(probed);
        }
    }
    for ip in virtual_secondary {
        if !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    ordered
}
