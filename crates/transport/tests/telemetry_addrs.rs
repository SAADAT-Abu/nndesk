//! Regression tests of transport layer path address normalization and local controller IP matching.
//!
//! @author kongweiguang

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use nndesk_domain::TransportPathKind;
use nndesk_transport::{format_display_ip, select_local_display_ip};

#[test]
fn format_display_ip_unmaps_ipv4_mapped_ipv6_and_preserves_native_addrs() {
    let mapped = IpAddr::V6(Ipv4Addr::new(192, 168, 1, 50).to_ipv6_mapped());
    assert_eq!(format_display_ip(mapped), "192.168.1.50");

    let v4 = IpAddr::V4(Ipv4Addr::new(42, 228, 230, 99));
    assert_eq!(format_display_ip(v4), "42.228.230.99");

    let v6 = IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1));
    assert_eq!(format_display_ip(v6), "2001:db8::1");
}

#[test]
fn select_local_display_ip_matches_active_transport_path_scope() {
    let candidates = vec![
        "0.0.0.0:0".to_owned(),
        "127.0.0.1:45678".to_owned(),
        "192.168.31.18:54321".to_owned(),
        "[::ffff:61.183.115.202]:54321".to_owned(),
        "not-an-addr".to_owned(),
    ];

    assert_eq!(
        select_local_display_ip(TransportPathKind::DirectLan, &candidates).as_deref(),
        Some("192.168.31.18")
    );
    assert_eq!(
        select_local_display_ip(TransportPathKind::DirectWan, &candidates).as_deref(),
        Some("61.183.115.202")
    );
    assert_eq!(
        select_local_display_ip(TransportPathKind::Relay, &candidates).as_deref(),
        Some("61.183.115.202")
    );
    assert_eq!(
        select_local_display_ip(TransportPathKind::Connecting, &candidates),
        None
    );

    // With only LAN addresses, relay/WAN can still gracefully fall back to showing the local
    // private IP, neither empty nor falling back to 0.0.0.0
    let lan_only = vec!["127.0.0.1:1000".to_owned(), "10.0.0.5:2000".to_owned()];
    assert_eq!(
        select_local_display_ip(TransportPathKind::Relay, &lan_only).as_deref(),
        Some("10.0.0.5")
    );
}
