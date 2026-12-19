//! mDNS 多网卡接口分类与地址过滤。
//!
//! 设计约束：只把明确的物理 Ethernet/Wi-Fi 或受控 LAN 网桥交给组播层；
//! 未知适配器失败关闭，隧道/VPN 标记优先于网桥别名，纯采样函数便于跨平台确定性测试。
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

/// 判断 IPv4 是否属于允许承载 LAN mDNS 的 RFC 1918 地址段。
const fn is_rfc1918_lan_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10 || (o[0] == 172 && o[1] >= 16 && o[1] <= 31) || (o[0] == 192 && o[1] == 168)
}

/// 只接受明确的私网 LAN 地址，排除 CGNAT、Fake-IP、链路本地、环回、组播和公网地址。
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

/// 识别 mDNS 必须排除的隧道/代理接口；额外检查覆盖既有分类器故意放行的网桥别名。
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

/// 识别容器、虚拟机和 Hyper-V/WSL 等不应承载 mDNS 的适配器。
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

/// 判断常见 Windows 物理网卡前缀是否后接编号或分隔符，避免 `EthernetVPN` 等名称误判。
fn has_windows_physical_prefix(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.is_empty()
            || suffix.as_bytes().first().is_some_and(|byte| {
                byte.is_ascii_digit() || byte.is_ascii_whitespace() || matches!(byte, b'-' | b'_')
            })
    })
}

/// 判断常见 POSIX 物理网卡前缀是否后接数字，保留 `eth0.100` 等物理 VLAN 子接口。
fn has_numbered_physical_prefix(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_digit())
    })
}

/// 只承认常见物理 Ethernet/Wi-Fi 命名；未知名称宁可不组播，避免把未建模虚拟网卡当物理 LAN。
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

/// 仅把显式命名的 LAN 网桥作为后备；通用 `br0`/`bridge0` 等数字别名仍按虚拟网桥排除。
fn is_lan_bridge_adapter_name(name: &str) -> bool {
    matches!(name, "br-lan" | "bridge-lan")
        || name
            .strip_prefix("br-lan")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
        || name
            .strip_prefix("bridge-lan")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

/// 将接口分为物理、受控 LAN 网桥和排除项；隧道优先，只有显式 LAN 网桥可绕过通用虚拟网桥排除。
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

/// 将地址按首次出现去重，保留调用方给定的物理网卡顺序。
fn push_unique_mdns_ip(list: &mut Vec<Ipv4Addr>, ip: Ipv4Addr) {
    if !list.contains(&ip) {
        list.push(ip);
    }
}

/// 从确定性接口采样中选择 mDNS IPv4：物理私网 LAN 优先，仅在无物理候选时使用受控网桥。
///
/// 该纯函数不查询路由、不访问 OS，供全平台单测注入 Windows/macOS/Linux 拓扑；
/// 同一地址若同时出现在排除接口上会整条剔除，避免多宿主别名绕过接口过滤。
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
