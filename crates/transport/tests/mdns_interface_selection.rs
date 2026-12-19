//! mDNS 多网卡接口与地址分类回归：物理 LAN 优先、虚拟/VPN/WAN 零泄漏及受控网桥回退。
//! @author kongweiguang

use std::net::{IpAddr, Ipv4Addr};

use nndesk_transport::{InterfaceAddrSample, mdns_ipv4s_from_samples};

/// 构造不依赖本机网络环境的接口采样。
fn sample(name: &str, ip: impl Into<IpAddr>) -> InterfaceAddrSample {
    InterfaceAddrSample {
        name: name.to_owned(),
        ip: ip.into(),
        is_loopback: false,
    }
}

/// 构造带显式环回标记的采样，验证 OS 标记和地址分类同时生效。
fn loopback_sample(name: &str, ip: Ipv4Addr) -> InterfaceAddrSample {
    InterfaceAddrSample {
        name: name.to_owned(),
        ip: IpAddr::V4(ip),
        is_loopback: true,
    }
}

/// 物理 Ethernet/Wi-Fi 保留顺序，其他所有地址类别和虚拟接口不得混入，网桥也不抢占物理候选。
#[test]
fn physical_lan_order_and_address_filter_are_exact() {
    let samples = vec![
        sample(
            "vEthernet (WSL)",
            "172.26.192.1".parse::<Ipv4Addr>().unwrap(),
        ),
        sample("optun0", "10.2.3.25".parse::<Ipv4Addr>().unwrap()),
        sample("WireGuard", "10.0.0.2".parse::<Ipv4Addr>().unwrap()),
        sample("docker0", "172.17.0.1".parse::<Ipv4Addr>().unwrap()),
        sample("podman0", "10.88.0.1".parse::<Ipv4Addr>().unwrap()),
        sample("br0", "192.168.50.1".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "192.168.1.25".parse::<Ipv4Addr>().unwrap()),
        sample("Wi-Fi", "192.168.1.26".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "203.0.113.10".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "100.64.0.1".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "198.18.0.1".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "169.254.1.1".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "127.0.0.1".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "224.0.0.251".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "0.0.0.0".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "255.255.255.255".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "fe80::1".parse::<IpAddr>().unwrap()),
        loopback_sample("Ethernet", "192.168.1.27".parse().unwrap()),
    ];

    assert_eq!(
        mdns_ipv4s_from_samples(&samples),
        vec![
            "192.168.1.25".parse::<Ipv4Addr>().unwrap(),
            "192.168.1.26".parse::<Ipv4Addr>().unwrap(),
        ]
    );
}

/// 即使隧道/虚拟适配器分配了 RFC 1918 地址，也不能进入 mDNS 组播接口列表。
#[test]
fn virtual_tunnel_and_container_names_never_leak_private_addresses() {
    for name in [
        "WSL",
        "vEthernet (WSL)",
        "Hyper-V Virtual Ethernet",
        "WireGuard",
        "wg0",
        "Tailscale",
        "tailscale0",
        "ZeroTier",
        "OpenVPN",
        "Clash",
        "Mihomo",
        "Meta",
        "MetaTUN",
        "Sing-box",
        "singTUN",
        "tun0",
        "tap0",
        "optun0",
        "OpenP2P",
        "Docker",
        "docker0",
        "Podman",
        "VirtualBox Host-Only",
        "VMware Network Adapter",
        "veth0",
        "virbr0",
        "br-mihomo",
        "vEthernet (WireGuard Lab)",
    ] {
        let samples = [sample(name, "10.23.45.67".parse::<Ipv4Addr>().unwrap())];
        assert!(
            mdns_ipv4s_from_samples(&samples).is_empty(),
            "虚拟/隧道接口不得泄漏：{name}"
        );
    }
}

/// 通用数字网桥按虚拟接口排除；没有物理网卡时只允许明确的 LAN 网桥回退。
#[test]
fn bridge_fallback_is_controlled_and_physical_always_wins() {
    for name in ["br0", "br123", "bridge0", "bridge123"] {
        let samples = [sample(name, "192.168.50.1".parse::<Ipv4Addr>().unwrap())];
        assert!(
            mdns_ipv4s_from_samples(&samples).is_empty(),
            "通用数字网桥不得进入 mDNS：{name}"
        );
    }

    let bridges = vec![
        sample("br-lan", "192.168.50.3".parse::<Ipv4Addr>().unwrap()),
        sample("bridge-lan", "192.168.50.4".parse::<Ipv4Addr>().unwrap()),
        sample("bridge-lan0", "192.168.50.5".parse::<Ipv4Addr>().unwrap()),
        sample("br-12345678", "172.30.0.1".parse::<Ipv4Addr>().unwrap()),
        sample(
            "vEthernet (External)",
            "172.31.0.1".parse::<Ipv4Addr>().unwrap(),
        ),
    ];
    assert_eq!(
        mdns_ipv4s_from_samples(&bridges),
        vec![
            "192.168.50.3".parse::<Ipv4Addr>().unwrap(),
            "192.168.50.4".parse::<Ipv4Addr>().unwrap(),
            "192.168.50.5".parse::<Ipv4Addr>().unwrap(),
        ]
    );

    let mut with_physical = bridges.clone();
    with_physical.push(sample(
        "Ethernet",
        "192.168.1.25".parse::<Ipv4Addr>().unwrap(),
    ));
    assert_eq!(
        mdns_ipv4s_from_samples(&with_physical),
        vec!["192.168.1.25".parse::<Ipv4Addr>().unwrap()]
    );
}

/// 空采样、纯公网/特殊地址和纯虚拟接口都返回空列表，交由上游默认行为处理。
#[test]
fn empty_and_ineligible_samples_have_empty_fallback() {
    assert!(mdns_ipv4s_from_samples(&[]).is_empty());
    let samples = vec![
        sample("Ethernet", "8.8.8.8".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "100.127.255.254".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "198.19.255.254".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "169.254.10.10".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "127.0.0.1".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "224.0.0.251".parse::<Ipv4Addr>().unwrap()),
        sample("Ethernet", "2001:db8::1".parse::<IpAddr>().unwrap()),
        sample("optun0", "10.0.0.1".parse::<Ipv4Addr>().unwrap()),
    ];
    assert!(mdns_ipv4s_from_samples(&samples).is_empty());
}

/// RFC 1918 边界之外的地址不能因 `is_private` 或路由来源而误入。
#[test]
fn rfc1918_boundaries_and_special_use_ranges_are_enforced() {
    for accepted in [
        "10.0.0.1",
        "10.255.255.254",
        "172.16.0.1",
        "172.31.255.254",
        "192.168.0.1",
        "192.168.255.254",
    ] {
        let ip = accepted.parse::<Ipv4Addr>().unwrap();
        assert_eq!(mdns_ipv4s_from_samples(&[sample("Ethernet", ip)]), vec![ip]);
    }
    for rejected in [
        "11.0.0.1",
        "172.15.0.1",
        "172.32.0.1",
        "192.169.0.1",
        "100.64.0.1",
        "100.127.255.254",
        "100.128.0.1",
        "198.18.0.1",
        "198.19.255.254",
        "198.20.0.1",
    ] {
        let ip = rejected.parse::<Ipv4Addr>().unwrap();
        assert!(
            mdns_ipv4s_from_samples(&[sample("Ethernet", ip)]).is_empty(),
            "非 LAN 地址不得进入：{rejected}"
        );
    }
}

/// 常见物理 Ethernet/Wi-Fi 名称可通行，未知名称和未建模 WAN/虚拟适配器必须失败关闭。
#[test]
fn physical_name_allowlist_is_cross_platform_and_unknown_names_fail_closed() {
    let ip = "192.168.1.40".parse::<Ipv4Addr>().unwrap();
    for name in [
        "Ethernet 2",
        "Wi-Fi 2",
        "WLAN 4",
        "以太网",
        "eth0",
        "enp3s0",
        "eno1",
        "ens3",
        "wlp2s0",
        "en0",
        "lan0",
        "Intel(R) Ethernet Connection",
    ] {
        assert_eq!(
            mdns_ipv4s_from_samples(&[sample(name, ip)]),
            vec![ip],
            "常见物理网卡不得被误剔除：{name}"
        );
    }
    for name in [
        "VPN",
        "PPTP",
        "L2TP",
        "IPsec",
        "IKEv2",
        "SSTP",
        "ppp0",
        "WWAN",
        "Cellular",
        "Bluetooth",
        "UnknownVirtualAdapter",
        "RandomAdapter",
        "vlan10",
        "bond0",
        "team0",
        "Local Area Connection* 2",
        "Wi-Fi Direct Virtual Adapter",
        "EthernetVPN",
    ] {
        assert!(
            mdns_ipv4s_from_samples(&[sample(name, ip)]).is_empty(),
            "未知/WAN/虚拟网卡不得被默认视为物理 LAN：{name}"
        );
    }
}

/// 同一私网地址若同时挂在排除接口上，不能通过物理别名或网桥别名绕过过滤。
#[test]
fn duplicate_address_on_excluded_interface_is_rejected() {
    let ip = "192.168.1.25".parse::<Ipv4Addr>().unwrap();
    let samples = [
        sample("Ethernet", ip),
        sample("optun0", ip),
        sample("br0", ip),
    ];
    assert!(mdns_ipv4s_from_samples(&samples).is_empty());
}
