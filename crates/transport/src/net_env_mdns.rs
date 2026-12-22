//! mDNS multi-NIC interface classification and address filtering.
//!
//! Design constraint: only explicit physical Ethernet/Wi-Fi or controlled LAN bridges are handed to
//! the multicast layer;
//! unknown adapters fail closed, tunnel/VPN markers take priority over bridge aliases, and pure
//! sampling functions allow deterministic cross-platform tests.
//!
//! @author kongweiguang

use std::net::{IpAddr, Ipv4Addr};

use crate::{
    net_env::{
        InterfaceAddrSample, is_tun_adapter_name, is_tun_fake_ipv4, is_virtual_adapter_name,
    },
    path_addr::is_cgnat_shared_ipv4,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MdnsInterfaceKind {
    Physical,
    LanBridge,
    Excluded,
}

/// Returns whether an IPv4 address belongs to the RFC 1918 ranges allowed to carry LAN mDNS.
const fn is_rfc1918_lan_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10 || (o[0] == 172 && o[1] >= 16 && o[1] <= 31) || (o[0] == 192 && o[1] == 168)
}

/// Only explicit private LAN addresses are accepted, excluding CGNAT, Fake-IP, link-local,
/// loopback, multicast and public addresses.
fn is_eligible_mdns_ipv4(ip: Ipv4Addr) -> bool {
    is_rfc1918_lan_ipv4(ip)
        && !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !is_cgnat_shared_ipv4(ip)
        && !is_tun_fake_ipv4(ip)
}

/// Recognizes tunnel/proxy interfaces that must be excluded from mDNS; the extra check covers
/// bridge aliases the existing classifier deliberately lets through.
fn is_mdns_tunnel_adapter_name(name: &str) -> bool {
    is_tun_adapter_name(name)
        || name.starts_with("optun")
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("wintun")
        || name.starts_with("wg")
        || [
            "openp2p",
            "wireguard",
            "tailscale",
            "zerotier",
            "openvpn",
            "anyconnect",
            "globalprotect",
            "fortinet",
            "f5vpn",
            "clash",
            "mihomo",
            "sing-box",
            "singtun",
            "surge",
            "nekobox",
            "nekoray",
            "cloudflarewarp",
            "cloudflare warp",
        ]
        .iter()
        .any(|marker| name.contains(marker))
        || name == "warp"
        || name == "meta"
        || name.starts_with("meta-")
        || name.starts_with("meta_")
        || name.contains("metatun")
        || name.contains("meta tun")
        || name.contains("vpn")
        || name.starts_with("ppp")
        || name.starts_with("ipsec")
        || name.starts_with("ike")
        || name.starts_with("sstp")
        || name.starts_with("l2tp")
        || name.starts_with("pptp")
        || name.contains("wwan")
        || name.contains("cellular")
        || name.contains("bluetooth")
}

/// Recognizes containers, virtual machines and adapters like Hyper-V/WSL that should not carry
/// mDNS.
fn is_additional_mdns_virtual_adapter_name(name: &str) -> bool {
    name.starts_with("podman")
        || name.contains("virtualbox")
        || name.contains("vmware")
        || name.contains("parallels")
        || name.contains("libvirt")
        || name.contains("lxc")
        || name.contains("lxd")
        || name.contains("virtual")
        || name.contains("pseudo")
        || name.contains("miniport")
        || name.contains("host-only")
        || name.contains("host only")
        || name.contains("wi-fi direct")
        || name.contains("hosted network")
        || name.starts_with("vlan")
        || name.starts_with("bond")
        || name.starts_with("team")
        || name.contains("macvlan")
        || name.contains("ipvlan")
}

/// Returns whether a common Windows physical NIC prefix is followed by a number or separator, so
/// names like `EthernetVPN` are not misjudged.
fn has_windows_physical_prefix(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.is_empty()
            || suffix.as_bytes().first().is_some_and(|byte| {
                byte.is_ascii_digit() || byte.is_ascii_whitespace() || matches!(byte, b'-' | b'_')
            })
    })
}

/// Returns whether a common POSIX physical NIC prefix is followed by a digit, keeping physical VLAN
/// subinterfaces like `eth0.100`.
fn has_numbered_physical_prefix(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_digit())
    })
}

/// Only common physical Ethernet/Wi-Fi names are recognized; unknown names would rather not
/// multicast than treat an unmodelled virtual adapter as a physical LAN.
fn is_physical_mdns_adapter_name(name: &str) -> bool {
    let windows_physical = [
        "ethernet",
        "wi-fi",
        "wifi",
        "wlan",
        "wireless",
        "local area connection",
        "wireless network connection",
        "以太网",
        "无线网络",
        "无线局域网",
    ];
    if windows_physical
        .iter()
        .any(|prefix| has_windows_physical_prefix(name, prefix))
    {
        return true;
    }
    if [
        "eth", "en", "enp", "eno", "ens", "wlan", "wlp", "lan", "em", "igb", "ix", "re", "bge",
    ]
    .iter()
    .any(|prefix| has_numbered_physical_prefix(name, prefix))
    {
        return true;
    }
    if ["enx", "wlx"].iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|suffix| {
            suffix.len() >= 12 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    }) {
        return true;
    }
    let vendor_named = [
        "intel", "realtek", "killer", "broadcom", "qualcomm", "marvell",
    ]
    .iter()
    .any(|vendor| name.contains(vendor));
    vendor_named
        && (name.contains("ethernet") || name.contains("wi-fi") || name.contains("wireless"))
}

/// Only explicitly named LAN bridges are used as a fallback; generic numbered aliases like
/// `br0`/`bridge0` are still excluded as virtual bridges.
fn is_lan_bridge_adapter_name(name: &str) -> bool {
    matches!(name, "br-lan" | "bridge-lan")
        || name
            .strip_prefix("br-lan")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
        || name
            .strip_prefix("bridge-lan")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// Classifies interfaces as physical, controlled LAN bridge or excluded; tunnels take priority, and
/// only explicit LAN bridges may bypass the generic virtual bridge exclusion.
fn classify_mdns_interface(raw_name: &str) -> MdnsInterfaceKind {
    let name = raw_name.trim().to_ascii_lowercase();
    if is_mdns_tunnel_adapter_name(&name) {
        return MdnsInterfaceKind::Excluded;
    }
    let is_lan_bridge = is_lan_bridge_adapter_name(&name);
    if !is_lan_bridge
        && (is_virtual_adapter_name(&name) || is_additional_mdns_virtual_adapter_name(&name))
    {
        return MdnsInterfaceKind::Excluded;
    }
    if is_lan_bridge {
        return MdnsInterfaceKind::LanBridge;
    }
    if !is_physical_mdns_adapter_name(&name) {
        MdnsInterfaceKind::Excluded
    } else {
        MdnsInterfaceKind::Physical
    }
}

/// Dedupes addresses by first appearance, keeping the physical NIC order given by the caller.
fn push_unique_mdns_ip(list: &mut Vec<Ipv4Addr>, ip: Ipv4Addr) {
    if !list.contains(&ip) {
        list.push(ip);
    }
}

/// Selects mDNS IPv4 from deterministic interface samples: physical private LAN first, using
/// controlled bridges only when there is no physical candidate.
///
/// This pure function queries no routes and touches no OS, so unit tests on every platform can
/// inject Windows/macOS/Linux topologies;
/// an address that also appears on an excluded interface is removed entirely, so multi-homed
/// aliases cannot bypass the interface filter.
#[doc(hidden)]
pub fn mdns_ipv4s_from_samples(samples: &[InterfaceAddrSample]) -> Vec<Ipv4Addr> {
    let mut physical = Vec::new();
    let mut bridges = Vec::new();
    let mut excluded_ips = Vec::new();
    for sample in samples {
        let IpAddr::V4(ip) = sample.ip else {
            continue;
        };
        if sample.is_loopback || !is_eligible_mdns_ipv4(ip) {
            continue;
        }
        match classify_mdns_interface(&sample.name) {
            MdnsInterfaceKind::Physical => push_unique_mdns_ip(&mut physical, ip),
            MdnsInterfaceKind::LanBridge => push_unique_mdns_ip(&mut bridges, ip),
            MdnsInterfaceKind::Excluded => push_unique_mdns_ip(&mut excluded_ips, ip),
        }
    }
    physical.retain(|ip| !excluded_ips.contains(ip));
    if !physical.is_empty() {
        return physical;
    }
    bridges.retain(|ip| !excluded_ips.contains(ip));
    bridges
}
