//! Integration tests for resisting Clash/Mihomo/Surge TUN Fake-IP pollution, zero false positives
//! on macOS `utun0..3`, physical NIC priority ordering,
//! the 8ms local proxy quick check, Cloudflare no-QAD recognition and four-server distinct-source
//! STUN topology classification.
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, TcpListener},
    str::FromStr,
    time::Duration,
};

use iroh::{RelayUrl, TransportAddr};
use nndesk_application::ports::transport::PeerAddress;
use nndesk_domain::{EndpointIdentity, NatTopologyKind, TransportPathKind};
use nndesk_transport::{
    CustomRelayHint, InterfaceAddrSample, StunNatTopology, StunServerObservation,
    build_custom_relay_config, build_share_ticket, classify_ip_path_kind, classify_stun_topology,
    classify_stun_topology_with_reachability, has_lan_direct_addr, inspect_interface_samples,
    is_cloudflare_no_qad_relay, is_native_global_ipv6, is_tun_fake_ipv4, is_tun_virtual_ip,
    is_tun_virtual_ipv6, is_unusable_direct_ip, net_env::inspect_interface_samples_with_route,
    parse_share_ticket, parse_stun_binding_response, peer_address_to_endpoint_addr,
    probe_proxy_ports_with_timeout, probe_stun_on_socket, rank_global_ipv6_from_samples,
    rank_private_ipv4_from_samples, sanitize_direct_socket_addrs, select_local_display_ip,
    select_local_display_ip_for_remote, smooth_rtt_jitter_ms,
};
use tokio::net::UdpSocket;

/// Fixes interface ownership, so the default route or a local VPN cannot affect regression results.
fn sample(name: &str, ip: impl Into<IpAddr>) -> InterfaceAddrSample {
    InterfaceAddrSample {
        name: name.to_owned(),
        ip: ip.into(),
        is_loopback: false,
    }
}

/// Custom labels of switches and bridges may contain VPN names; host address ownership should be
/// decided by the interface itself.
#[test]
fn host_bridge_can_own_the_only_global_ipv6() {
    let global: Ipv6Addr = "240e:390:abcd::1".parse().expect("global IPv6");
    for name in [
        "vEthernet (External-IPv6)",
        "vEthernet (WireGuard Lab)",
        "bridge0",
        "br0",
        "br-lan",
        "br-mihomo",
    ] {
        let samples = [sample(name, global)];
        let probe = inspect_interface_samples(&samples);
        assert!(probe.has_global_ipv6, "{name}");
        assert!(!probe.tun_detected, "{name}");
        assert_eq!(
            inspect_interface_samples_with_route(&samples, || panic!(
                "unexpected route lookup for {name}"
            )),
            probe
        );
        assert_eq!(
            rank_global_ipv6_from_samples(None, &samples),
            [global],
            "{name}"
        );
    }
}

/// The default route may only take priority within the same tier, and repeated enumeration cannot
/// let a bridge address crowd out a physical one.
#[test]
fn route_prefers_an_ipv6_within_its_interface_tier() {
    let physical: Ipv6Addr = "240e::1".parse().expect("physical");
    let first: Ipv6Addr = "240e::2".parse().expect("bridge");
    let routed: Ipv6Addr = "240e::3".parse().expect("route");
    for bridge in ["vEthernet (External-IPv6)", "br0"] {
        let samples = [
            sample(bridge, first),
            sample(bridge, routed),
            sample("WLAN", physical),
            sample(bridge, first),
        ];
        assert_eq!(
            rank_global_ipv6_from_samples(Some(routed), &samples),
            [physical, routed, first]
        );
        assert_eq!(
            rank_global_ipv6_from_samples(Some(routed), &samples[..2]),
            [routed, first]
        );
    }
}

/// An IPv6-only tunnel should also show the interface name, and neither routes nor bridge aliases
/// may turn it back into a direct candidate.
#[test]
fn tunnel_ipv6_cannot_reenter_through_alias_or_route() {
    for name in [
        "utun4",
        "wg0",
        "Mihomo",
        "aTrustVNIC",
        "CloudflareWARP",
        "cloudflarewarp",
        "Cloudflare WARP",
        "warp",
    ] {
        for address in ["2606:4700::1", "fd42::1", "fdfe:dcba:9876::1"] {
            let route: Ipv6Addr = address.parse().expect("route");
            let samples = [sample(name, route), sample("bridge0", route)];
            for interfaces in [&samples[..1], &samples[..]] {
                let probe = inspect_interface_samples(interfaces);
                assert!(!probe.has_global_ipv6, "{name} {route}");
                assert!(probe.tun_detected, "{name} {route}");
                assert_eq!(probe.tun_interface, Some(format!("{name} ({route})")));
                assert_eq!(
                    inspect_interface_samples_with_route(interfaces, || Some(route)),
                    probe
                );
                assert!(rank_global_ipv6_from_samples(Some(route), interfaces).is_empty());
            }
        }
    }
}

/// WARP is matched only by full name, so a user bridge containing the same word can still carry the
/// host's public address.
#[test]
fn warp_names_are_not_substring_matches() {
    let global: Ipv6Addr = "2606:4700::1".parse().expect("global");
    assert!(nndesk_transport::is_tun_adapter_name("CloudflareWARP"));
    for name in [
        "WarpSpeed Ethernet",
        "vEthernet (Warp)",
        "br-cloudflarewarp",
    ] {
        let samples = [sample(name, global)];
        let probe = inspect_interface_samples(&samples);
        assert!(probe.has_global_ipv6 && !probe.tun_detected, "{name}");
        assert_eq!(
            rank_global_ipv6_from_samples(Some(global), &samples),
            [global]
        );
    }
}

/// Each resample of the fast cache must fill in IPv4-only or empty Android samples, while still
/// reflecting route disappearance and switches to TUN.
#[test]
fn route_fills_missing_ipv6_with_or_without_interface_samples() {
    let samples = [sample("en0", Ipv4Addr::new(192, 168, 1, 10))];
    let global: Ipv6Addr = "240e::1".parse().expect("global");
    let tunnel: Ipv6Addr = "fdfe:dcba:9876::1".parse().expect("tunnel");
    for interfaces in [&samples[..], &[]] {
        let baseline = inspect_interface_samples(interfaces);
        assert!(!baseline.has_global_ipv6);
        let probe = inspect_interface_samples_with_route(interfaces, || Some(global));
        assert!(probe.has_global_ipv6 && !probe.tun_detected);
        assert_eq!(
            inspect_interface_samples_with_route(interfaces, || Some(global)),
            probe
        );
        assert_eq!(
            inspect_interface_samples_with_route(interfaces, || None),
            baseline
        );
        assert_eq!(
            rank_global_ipv6_from_samples(Some(global), interfaces),
            [global]
        );
        let probe = inspect_interface_samples_with_route(interfaces, || Some(tunnel));
        assert!(probe.tun_detected && !probe.has_global_ipv6);
        assert!(rank_global_ipv6_from_samples(Some(tunnel), interfaces).is_empty());
    }
}

/// Verifies that `198.18.0.0/15` (Fake-IP) and `fdfe:dcba:9876::/48` (TUN IPv6) are blocked across
/// the whole chain in path classification, ticket cleaning and endpoint dial conversion,
/// fully fixing the defect where `stats.rs` misjudged `198.18.0.1` as public `DirectWan`.
#[test]
fn fake_ip_and_tun_ipv6_are_filtered_across_stats_discovery_and_tickets() {
    let fake_v4_low = Ipv4Addr::new(198, 18, 0, 1);
    let fake_v4_high = Ipv4Addr::new(198, 19, 255, 254);
    let normal_public_v4 = Ipv4Addr::new(198, 20, 1, 1);
    let tun_v6 = Ipv6Addr::from_str("fdfe:dcba:9876::1").expect("tun v6");
    let global_v6 = Ipv6Addr::from_str("2408:8207:1800::88").expect("global v6");

    assert!(is_tun_fake_ipv4(fake_v4_low));
    assert!(is_tun_fake_ipv4(fake_v4_high));
    assert!(!is_tun_fake_ipv4(normal_public_v4));
    assert!(is_tun_virtual_ipv6(tun_v6));
    assert!(is_tun_virtual_ip(IpAddr::V4(fake_v4_low)));
    assert!(is_tun_virtual_ip(IpAddr::V6(tun_v6)));
    assert!(is_unusable_direct_ip(IpAddr::V4(fake_v4_low)));
    assert!(is_unusable_direct_ip(IpAddr::V6(tun_v6)));
    assert!(is_native_global_ipv6(global_v6));

    // Core regression assertion: 198.18.0.1 must never again be judged as public DirectWan, nor
    // counted as a valid LAN direct candidate.
    assert_eq!(
        classify_ip_path_kind(IpAddr::V4(fake_v4_low)),
        TransportPathKind::DirectLan
    );
    assert_eq!(
        classify_ip_path_kind(IpAddr::V4(fake_v4_high)),
        TransportPathKind::DirectLan
    );
    assert_eq!(
        classify_ip_path_kind(IpAddr::V6(tun_v6)),
        TransportPathKind::DirectLan
    );
    assert_eq!(
        classify_ip_path_kind(IpAddr::V4(normal_public_v4)),
        TransportPathKind::DirectWan
    );
    assert!(!has_lan_direct_addr(&[
        "198.18.0.1:9000".to_owned(),
        "[fdfe:dcba:9876::2]:9000".to_owned(),
    ]));
    assert!(has_lan_direct_addr(&["192.168.31.18:9000".to_owned()]));

    // sanitize_direct_socket_addrs: removes Fake-IP / TUN IPv6 / loopback, and guarantees public
    // IPv6 > public IPv4 > physical private IPv4.
    let cleaned = sanitize_direct_socket_addrs([
        SocketAddr::from_str("198.18.0.1:7000").expect("sa"),
        SocketAddr::from_str("[fdfe:dcba:9876::1]:7000").expect("sa"),
        SocketAddr::from_str("127.0.0.1:7000").expect("sa"),
        SocketAddr::from_str("192.168.10.5:7000").expect("sa"),
        SocketAddr::from_str("198.20.1.1:7000").expect("sa"),
        SocketAddr::from_str("[2408:8207:1800::88]:7000").expect("sa"),
    ]);
    assert_eq!(
        cleaned,
        vec![
            SocketAddr::from_str("[2408:8207:1800::88]:7000").expect("v6"),
            SocketAddr::from_str("198.20.1.1:7000").expect("wan v4"),
            SocketAddr::from_str("192.168.10.5:7000").expect("lan v4"),
        ]
    );

    // Share tickets and EndpointAddr clean Fake-IPs in both directions.
    let dummy_id =
        EndpointIdentity::parse("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
            .expect("valid id");
    let polluted_peer = PeerAddress {
        endpoint_id: dummy_id,
        relay_url: Some("https://relay.nndesk.example./".to_owned()),
        direct_addrs: vec![
            "198.18.0.1:8899".to_owned(),
            "[fdfe:dcba:9876::9]:8899".to_owned(),
            "192.168.50.8:8899".to_owned(),
        ],
    };
    let ticket = build_share_ticket(polluted_peer.clone(), None, None).expect("build ticket");
    let reparsed = parse_share_ticket(&ticket).expect("parse ticket");
    assert_eq!(
        reparsed.address.direct_addrs,
        vec!["192.168.50.8:8899".to_owned()]
    );

    let ep_addr = peer_address_to_endpoint_addr(&polluted_peer, true).expect("endpoint addr");
    let ip_list: Vec<SocketAddr> = ep_addr.ip_addrs().copied().collect();
    assert_eq!(
        ip_list,
        vec![SocketAddr::from_str("192.168.50.8:8899").expect("clean lan")]
    );
    assert!(
        ep_addr
            .addrs
            .iter()
            .any(|a| matches!(a, TransportAddr::Relay(_)))
    );
}

/// Verifies the same-subnet longest prefix match of `select_local_display_ip_for_remote` and the
/// RFC 3550 first-order smoothed jitter computation of `smooth_rtt_jitter_ms`.
#[test]
fn select_local_display_ip_longest_prefix_and_rtt_jitter_smoothing() {
    let local_candidates = vec![
        "127.0.0.1:5000".to_owned(),
        "198.18.0.1:5000".to_owned(),
        "192.168.1.25:5000".to_owned(),
        "192.168.50.42:5000".to_owned(),
        "[240e:390:aaaa::10]:5000".to_owned(),
        "[2408:8207:bbbb::20]:5000".to_owned(),
    ];

    assert_eq!(
        select_local_display_ip_for_remote(
            TransportPathKind::DirectLan,
            &local_candidates,
            Some("192.168.50.199:9000"),
        ),
        Some("192.168.50.42".to_owned())
    );
    assert_eq!(
        select_local_display_ip_for_remote(
            TransportPathKind::DirectWan,
            &local_candidates,
            Some("[2408:8207:bbbb::999]:9000"),
        ),
        Some("2408:8207:bbbb::20".to_owned())
    );
    // With no remote hint it likewise strictly skips 127.0.0.1 and 198.18.0.1.
    let fallback = select_local_display_ip(TransportPathKind::DirectLan, &local_candidates)
        .expect("non-fake ip");
    assert_ne!(fallback, "198.18.0.1");
    assert_ne!(fallback, "127.0.0.1");

    // RTT jitter sampling: stays 0 on the first frame when prev_rtt=0, then reflects a sudden jump
    // to 52ms precisely and converges smoothly per RFC 3550.
    let j0 = smooth_rtt_jitter_ms(0.0, 0.0, 20.0);
    assert_eq!(j0, 0.0);
    let j1 = smooth_rtt_jitter_ms(j0, 20.0, 52.0);
    assert!(j1 > 1.5, "spike must increase smoothed jitter: {j1}");
    let j2 = smooth_rtt_jitter_ms(j1, 52.0, 52.0);
    assert!(j2 < j1, "stable samples must decay jitter smoothly");
}

/// Verifies the OpenUU core rule: macOS system `utun0..3` carrying only `fe80::` link-local
/// addresses are never falsely reported as TUN;
/// when carrying Fake-IP / tunnel IPv4 / `fdfe:dcba:9876::/48` they are detected precisely, and
/// physical NICs sort before all virtual NICs.
#[test]
fn macos_utun_link_local_never_false_positives_and_physical_nics_rank_first() {
    let macos_clean = vec![
        InterfaceAddrSample {
            name: "en0".to_owned(),
            ip: IpAddr::from_str("192.168.3.15").expect("ip"),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "en0".to_owned(),
            ip: IpAddr::from_str("240e:3b0:1234::9").expect("v6"),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "utun0".to_owned(),
            ip: IpAddr::from_str("fe80::1").expect("ll"),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "utun1".to_owned(),
            ip: IpAddr::from_str("fe80::a1b2:c3d4").expect("ll"),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "utun2".to_owned(),
            ip: IpAddr::from_str("fe80::9988").expect("ll"),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "utun3".to_owned(),
            ip: IpAddr::from_str("fe80::7766").expect("ll"),
            is_loopback: false,
        },
    ];
    let clean_env = inspect_interface_samples(&macos_clean);
    assert!(
        !clean_env.tun_detected && clean_env.tun_interface.is_none(),
        "macOS system utun0..3 with only fe80:: must NEVER trigger TUN warning"
    );
    assert!(clean_env.has_global_ipv6);

    let mut clash_active = macos_clean;
    clash_active.push(InterfaceAddrSample {
        name: "utun4".to_owned(),
        ip: IpAddr::from_str("198.18.0.1").expect("fake ip"),
        is_loopback: false,
    });
    let clash_env = inspect_interface_samples(&clash_active);
    assert!(clash_env.tun_detected);
    assert_eq!(
        clash_env.tun_interface.as_deref(),
        Some("utun4 (198.18.0.1)")
    );

    // Even if the default route probe first hit a WSL/Docker/Wintun virtual private IP, the
    // physical NIC en0/WLAN must still come first.
    let mixed_nics = vec![
        InterfaceAddrSample {
            name: "vEthernet (WSL)".to_owned(),
            ip: IpAddr::V4(Ipv4Addr::new(172, 24, 16, 1)),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "docker0".to_owned(),
            ip: IpAddr::V4(Ipv4Addr::new(172, 17, 0, 1)),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "Mihomo".to_owned(),
            ip: IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)),
            is_loopback: false,
        },
        InterfaceAddrSample {
            name: "WLAN".to_owned(),
            ip: IpAddr::V4(Ipv4Addr::new(192, 168, 31, 88)),
            is_loopback: false,
        },
    ];
    let ranked = rank_private_ipv4_from_samples(
        &[Ipv4Addr::new(198, 18, 0, 1), Ipv4Addr::new(172, 24, 16, 1)],
        &mixed_nics,
    );
    assert_eq!(
        ranked.first().copied(),
        Some(Ipv4Addr::new(192, 168, 31, 88))
    );
    assert!(!ranked.contains(&Ipv4Addr::new(198, 18, 0, 1)));
}

/// Verifies the 8ms local proxy port quick check and that Cloudflare relays without UDP 7842 QAD
/// automatically turn off the QUIC QAD config.
#[test]
fn fast_local_proxy_probe_and_cloudflare_no_qad_relay_detection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral proxy mock");
    let port = listener.local_addr().expect("local addr").port();
    let hit = probe_proxy_ports_with_timeout(
        Ipv4Addr::LOCALHOST,
        &[(port, "MockClash")],
        Duration::from_millis(8),
    );
    assert_eq!(hit, Some(format!("MockClash (127.0.0.1:{port})")));
    drop(listener);

    let cf_worker = RelayUrl::from_str("https://nndesk-relay.team.workers.dev/").expect("url");
    let cf_tunnel = RelayUrl::from_str("https://demo-relay.trycloudflare.com/").expect("url");
    let custom_domain = RelayUrl::from_str("https://relay.mycompany.cn/").expect("url");

    assert!(is_cloudflare_no_qad_relay(&cf_worker, None, false));
    assert!(is_cloudflare_no_qad_relay(&cf_tunnel, None, false));
    assert!(!is_cloudflare_no_qad_relay(
        &custom_domain,
        Some("nginx"),
        false
    ));
    assert!(is_cloudflare_no_qad_relay(
        &custom_domain,
        Some("cloudflare"),
        false
    ));
    assert!(is_cloudflare_no_qad_relay(&custom_domain, None, true));

    // Cloudflare domains must disable QAD automatically under the default CustomRelayHint (quic =
    // None).
    let cf_cfg = build_custom_relay_config(cf_tunnel, &CustomRelayHint::default(), false);
    assert!(
        cf_cfg.quic.is_none(),
        "Cloudflare tunnel relay must disable UDP 7842 QAD automatically"
    );
    let self_hosted_cfg =
        build_custom_relay_config(custom_domain, &CustomRelayHint::default(), false);
    assert!(
        self_hosted_cfg.quic.is_some(),
        "direct self-hosted HTTPS relay keeps QAD enabled by default"
    );
}

/// Builds a STUN Binding Success Response packet with a standard RFC 5389 `XOR-MAPPED-ADDRESS`.
fn encode_mock_stun_xor_response(tx_id: [u8; 12], mapped: SocketAddrV4) -> Vec<u8> {
    let cookie: u32 = 0x2112_A442;
    let cookie_bytes = cookie.to_be_bytes();
    let xport = mapped.port() ^ ((cookie >> 16) as u16);
    let oct = mapped.ip().octets();
    let xip = [
        oct[0] ^ cookie_bytes[0],
        oct[1] ^ cookie_bytes[1],
        oct[2] ^ cookie_bytes[2],
        oct[3] ^ cookie_bytes[3],
    ];
    let mut pkt = Vec::with_capacity(32);
    pkt.extend_from_slice(&0x0101_u16.to_be_bytes());
    pkt.extend_from_slice(&12_u16.to_be_bytes());
    pkt.extend_from_slice(&cookie_bytes);
    pkt.extend_from_slice(&tx_id);
    pkt.extend_from_slice(&0x0020_u16.to_be_bytes());
    pkt.extend_from_slice(&8_u16.to_be_bytes());
    pkt.extend_from_slice(&[0x00, 0x01]);
    pkt.extend_from_slice(&xport.to_be_bytes());
    pkt.extend_from_slice(&xip);
    pkt
}

/// Verifies the four-server distinct-source STUN topology decision matrix (split proxies tolerated
/// as `Cone`, different ports on the same IP as `Symmetric`, same-source dedup, `UdpBlocked`)
/// and the `probe_stun_on_socket` zero-`drop`/zero-rebind in-place probe engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn four_server_stun_classifies_cone_symmetric_udp_blocked_without_rebinding_socket() {
    let tx = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let sample_pkt = encode_mock_stun_xor_response(
        tx,
        SocketAddrV4::new(Ipv4Addr::new(114, 114, 114, 1), 54321),
    );
    assert_eq!(
        parse_stun_binding_response(&sample_pkt, &tx),
        Some(SocketAddr::from_str("114.114.114.1:54321").expect("sa"))
    );

    // 1) Three domestic distinct-source servers agree on 221.216.10.5:41234 + one overseas split
    //    route returns the proxy exit 45.76.1.9:60001 -> Cone!
    let cone_obs = vec![
        StunServerObservation {
            server_ip: IpAddr::from_str("110.43.1.1").expect("s1"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41234").expect("m"),
        },
        StunServerObservation {
            server_ip: IpAddr::from_str("120.92.2.2").expect("s2"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41234").expect("m"),
        },
        StunServerObservation {
            server_ip: IpAddr::from_str("104.18.3.3").expect("s4"),
            mapped_addr: SocketAddr::from_str("45.76.1.9:60001").expect("proxy"),
        },
    ];
    let cone = classify_stun_topology(41200, &cone_obs);
    assert_eq!(cone.topology, StunNatTopology::Cone);
    assert_eq!(NatTopologyKind::from(cone.topology), NatTopologyKind::Cone);
    assert!(cone.confirmed_cone);
    assert_eq!(
        cone.external_addr,
        Some(SocketAddr::from_str("221.216.10.5:41234").expect("ext"))
    );

    // 2) Two different ports appear on the same public exit IP -> Symmetric, never producing an
    //    injectable cone candidate.
    let sym_obs = vec![
        StunServerObservation {
            server_ip: IpAddr::from_str("110.43.1.1").expect("s1"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41234").expect("m1"),
        },
        StunServerObservation {
            server_ip: IpAddr::from_str("120.92.2.2").expect("s2"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:41235").expect("m2"),
        },
    ];
    let sym = classify_stun_topology(41200, &sym_obs);
    assert_eq!(sym.topology, StunNatTopology::Symmetric);
    assert!(sym.to_cone_probe_result().is_none());

    // 3) Two packets repeated from the same server_ip cannot fake confirmed_cone;
    //    Fake-IP replies, zero packets sent or offline (public TCP unreachable) must never be
    //    reported falsely as UdpBlocked, and must return Unknown;
    //    only when STUN packets really sent to the public internet all time out and public TCP is
    //    confirmed reachable is it judged UdpBlocked.
    let dup_obs = vec![
        StunServerObservation {
            server_ip: IpAddr::from_str("110.43.1.1").expect("same"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:55555").expect("m"),
        },
        StunServerObservation {
            server_ip: IpAddr::from_str("110.43.1.1").expect("same"),
            mapped_addr: SocketAddr::from_str("221.216.10.5:55555").expect("m"),
        },
    ];
    assert!(!classify_stun_topology(40000, &dup_obs).confirmed_cone);
    let fake_only = vec![StunServerObservation {
        server_ip: IpAddr::from_str("110.43.1.1").expect("s1"),
        mapped_addr: SocketAddr::from_str("198.18.0.1:50000").expect("fake"),
    }];
    assert_eq!(
        classify_stun_topology(40000, &fake_only).topology,
        StunNatTopology::Unknown
    );
    assert_eq!(
        classify_stun_topology(40000, &[]).topology,
        StunNatTopology::Unknown
    );
    assert_eq!(
        classify_stun_topology_with_reachability(40000, &[], 0, true).topology,
        StunNatTopology::Unknown
    );
    assert_eq!(
        classify_stun_topology_with_reachability(40000, &[], 3, false).topology,
        StunNatTopology::Unknown
    );
    assert_eq!(
        classify_stun_topology_with_reachability(40000, &fake_only, 3, true).topology,
        StunNatTopology::Unknown
    );
    assert_eq!(
        classify_stun_topology_with_reachability(40000, &[], 3, true).topology,
        StunNatTopology::UdpBlocked
    );

    // 4) In-place probe on a live socket (no drop then bind): the port keeps the same fd/local_port
    //    strictly before and after the probe;
    //    when the target is a Fake-IP or a silent non-public address (no real public packets sent)
    //    it returns Unknown, fully removing offline/sandbox red dot false alarms.
    let dead_srv = UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind silent stun");
    let dead_addr = dead_srv.local_addr().expect("dead addr").to_string();
    let client_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
    let port_before = client_sock.local_addr().expect("addr").port();
    let fake_target_probe = probe_stun_on_socket(&client_sock, &["198.18.0.1:3478"]).await;
    assert_eq!(fake_target_probe.topology, StunNatTopology::Unknown);
    let loopback_probe = probe_stun_on_socket(&client_sock, &[dead_addr.as_str()]).await;
    let port_after = client_sock.local_addr().expect("addr").port();
    assert_eq!(port_before, port_after);
    assert_eq!(loopback_probe.local_port, port_before);
    assert_eq!(loopback_probe.topology, StunNatTopology::Unknown);
}
