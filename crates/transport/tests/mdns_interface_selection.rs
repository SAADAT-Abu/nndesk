//! mDNS multi-NIC interface and address classification regression: physical LAN first, zero leakage
//! of virtual/VPN/WAN, and controlled bridge fallback.
//! @author kongweiguang

use std::net::{IpAddr, Ipv4Addr};

use nndesk_transport::{InterfaceAddrSample, mdns_ipv4s_from_samples};

/// Builds interface samples independent of the local network environment.
fn sample(name: &str, ip: impl Into<IpAddr>) -> InterfaceAddrSample {
    InterfaceAddrSample {
        name: name.to_owned(),
        ip: ip.into(),
        is_loopback: false,
    }
}

/// Builds samples with an explicit loopback flag, verifying that the OS flag and address
/// classification both take effect.
fn loopback_sample(name: &str, ip: Ipv4Addr) -> InterfaceAddrSample {
    InterfaceAddrSample {
        name: name.to_owned(),
        ip: IpAddr::V4(ip),
        is_loopback: true,
    }
}

/// Physical Ethernet/Wi-Fi keep their order, all other address categories and virtual interfaces
/// must not mix in, and bridges do not crowd out physical candidates.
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

/// Even if a tunnel/virtual adapter is assigned an RFC 1918 address, it must not enter the mDNS
/// multicast interface list.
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

/// Generic numbered bridges are excluded as virtual interfaces; only an explicit LAN bridge
/// fallback is allowed when there is no physical NIC.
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

/// Empty samples, public/special addresses only and virtual interfaces only all return an empty
/// list, left to the upstream default behaviour.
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

/// Addresses outside the RFC 1918 bounds must not get in through `is_private` or the route source.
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

/// Common physical Ethernet/Wi-Fi names pass, while unknown names and unmodelled WAN/virtual
/// adapters must fail closed.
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

/// If the same private address also sits on an excluded interface, it cannot bypass filtering
/// through a physical alias or bridge alias.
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
