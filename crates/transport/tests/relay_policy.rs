//! Tests of Relay policy validation, identity consistency across hot updates, IP path
//! classification and mDNS/share ticket helpers.
//!
//! @author kongweiguang

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    str::FromStr,
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError,
    ports::transport::{DiscoveredLanPeer, LanDiscovery, PeerAddress, TransportEndpoint},
};
use nndesk_domain::{DeviceOs, EndpointIdentity, TransportPathKind};
use nndesk_transport::{
    CustomRelayHint, DEFAULT_QUIC_INITIAL_RTT, EndpointConfig, IrohTransportEndpoint,
    LanDiscoveryConfig, MdnsLanDiscovery, RelayConnectionSnapshot, RelayPolicy, ValidatedRelayMode,
    build_share_ticket, build_stun_binding_request, classify_ip_address_scope,
    classify_ip_path_kind, decode_mdns_user_data, diagnose_connect_failure, encode_mdns_user_data,
    has_lan_direct_addr, normalize_http_proxy_url, parse_share_ticket, parse_stun_binding_response,
    parse_windows_proxy_server, peer_address_to_endpoint_addr, select_cone_external_addr,
    should_probe_domestic_stun, validate_relay_policy,
};

/// Verifies parsing, dedup and illegal config blocking rules of the three-state `RelayPolicy`.
#[test]
fn relay_policy_validation_rejects_invalid_and_deduplicates_custom_urls()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        validate_relay_policy(&RelayPolicy::DefaultN0)?,
        ValidatedRelayMode::DefaultN0
    );
    assert_eq!(
        validate_relay_policy(&RelayPolicy::Disabled)?,
        ValidatedRelayMode::Disabled
    );

    // An empty custom list should be rejected.
    assert!(validate_relay_policy(&RelayPolicy::Custom(Vec::new())).is_err());
    assert!(validate_relay_policy(&RelayPolicy::Custom(vec!["   ".to_owned()])).is_err());

    // Non-http(s) schemes or malformed URLs should be rejected.
    assert!(
        validate_relay_policy(&RelayPolicy::Custom(vec![
            "ftp://relay.example.com".to_owned()
        ]))
        .is_err()
    );
    assert!(
        validate_relay_policy(&RelayPolicy::Custom(vec!["not-a-valid-url".to_owned()])).is_err()
    );

    // Supports comma/newline separators and automatic dedup.
    let validated = validate_relay_policy(&RelayPolicy::Custom(vec![
        "https://relay-a.example.com, https://relay-b.example.com".to_owned(),
        "https://relay-a.example.com".to_owned(),
    ]))?;
    match validated {
        ValidatedRelayMode::Custom(urls) => assert_eq!(urls.len(), 2),
        other => return Err(format!("期望 ValidatedRelayMode::Custom，实际 {other:?}").into()),
    }
    Ok(())
}

/// Verifies that hot updating `RelayPolicy` keeps `local_endpoint_id()` strictly unchanged, and
/// refusing an illegal policy does not break the current endpoint.
#[tokio::test]
async fn apply_relay_policy_preserves_identity_and_rejects_invalid_atomically()
-> Result<(), Box<dyn std::error::Error>> {
    let ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let initial_id = ep.local_endpoint_id();
    assert_eq!(ep.relay_policy(), RelayPolicy::Disabled);

    // Applying an illegal policy must fail, leaving the current endpoint's policy and availability
    // intact.
    let bad = ep
        .apply_relay_policy(RelayPolicy::Custom(vec!["ws://bad.invalid".to_owned()]))
        .await;
    assert!(bad.is_err());
    assert_eq!(ep.relay_policy(), RelayPolicy::Disabled);
    assert_eq!(ep.local_endpoint_id(), initial_id);

    // Switching to a valid custom relay (online_timeout=0 so it does not wait for the handshake
    // with an unreachable offline relay), the identity must stay strictly unchanged.
    let custom_policy = RelayPolicy::Custom(vec!["https://relay.private.internal".to_owned()]);
    ep.apply_relay_policy(custom_policy.clone()).await?;
    assert_eq!(ep.relay_policy(), custom_policy);
    assert_eq!(ep.local_endpoint_id(), initial_id);

    // Switch back to relay disabled, and check again that the identity is stable with zero N0
    // dependency.
    ep.apply_relay_policy(RelayPolicy::Disabled).await?;
    assert_eq!(ep.relay_policy(), RelayPolicy::Disabled);
    assert_eq!(ep.local_endpoint_id(), initial_id);

    // Applies a policy with a custom QAD port and extra certificate hints, verifying the hints take
    // effect, the identity is unchanged and switching away from Custom clears the hints
    // automatically.
    let relay_url = "https://relay.private.internal";
    let mut hinted = CustomRelayHint::default();
    hinted.set_qad_configured(relay_url, "relay.private.internal", 17_842);
    ep.apply_relay_policy_with_hint(custom_policy.clone(), hinted.clone())
        .await?;
    assert_eq!(ep.relay_policy(), custom_policy);
    assert_eq!(ep.custom_relay_hint(), hinted);
    assert_eq!(
        ep.custom_relay_hint().qad_state(relay_url),
        nndesk_transport::QadState::Configured {
            host: "relay.private.internal".to_owned(),
            port: 17_842,
        }
    );
    assert_eq!(ep.local_endpoint_id(), initial_id);

    ep.apply_relay_policy(RelayPolicy::Disabled).await?;
    assert_eq!(ep.custom_relay_hint(), CustomRelayHint::default());
    assert_eq!(ep.local_endpoint_id(), initial_id);

    ep.shutdown(Instant::now() + Duration::from_secs(5)).await?;
    Ok(())
}

/// Verifies IP path classification accurately tells LAN/loopback/private addresses from public
/// direct addresses.
#[test]
fn ip_path_classification_distinguishes_lan_and_wan() -> Result<(), Box<dyn std::error::Error>> {
    for lan_ip in [
        "127.0.0.1",
        "10.0.0.8",
        "172.16.12.4",
        "192.168.1.99",
        "169.254.1.2",
        "::1",
        "fd12:3456:789a::1",
        "fe80::1",
    ] {
        let parsed = IpAddr::from_str(lan_ip)?;
        assert_eq!(
            classify_ip_path_kind(parsed),
            TransportPathKind::DirectLan,
            "{lan_ip} 应归类为 DirectLan"
        );
    }

    // CGNAT shared addresses are not LAN; they must be recognized separately as CarrierGradeNat and
    // not given LAN priority.
    let cgnat: IpAddr = "100.64.0.10".parse()?;
    assert_eq!(
        classify_ip_address_scope(cgnat),
        nndesk_transport::IpAddressScope::CarrierGradeNat
    );
    assert!(nndesk_transport::is_cgnat_shared_ipv4(
        "100.127.255.254".parse()?
    ));
    assert!(!nndesk_transport::is_cgnat_shared_ipv4(
        "100.128.0.1".parse()?
    ));
    assert_eq!(classify_ip_path_kind(cgnat), TransportPathKind::DirectWan);
    assert!(!has_lan_direct_addr(&["100.64.0.10:9000".to_owned()]));
    for wan_ip in ["8.8.8.8", "1.1.1.1", "203.0.113.5", "2606:4700:4700::1111"] {
        let parsed = IpAddr::from_str(wan_ip)?;
        assert_eq!(
            classify_ip_path_kind(parsed),
            TransportPathKind::DirectWan,
            "{wan_ip} 应归类为 DirectWan"
        );
    }
    Ok(())
}

/// Verifies `nnd1:` share ticket building/parsing, relay URL removal under `Disabled`, and mDNS
/// `UserData` encoding/decoding with expiry filtering.
#[tokio::test]
async fn share_ticket_and_mdns_expiry_filtering_work_correctly()
-> Result<(), Box<dyn std::error::Error>> {
    let ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let mut local_addr = ep.local_peer_address()?;
    local_addr.relay_url = Some("https://relay.example.com".to_owned());

    // No RelayUrl should be injected when converting with relay disabled.
    let no_relay = peer_address_to_endpoint_addr(&local_addr, false)?;
    assert!(no_relay.relay_urls().next().is_none());
    let with_relay = peer_address_to_endpoint_addr(&local_addr, true)?;
    assert!(with_relay.relay_urls().next().is_some());

    // Full `nnd1:` share ticket round trip and compatible parsing of a bare EndpointId.
    let ticket_str = build_share_ticket(
        local_addr.clone(),
        Some("开发主力机".to_owned()),
        Some(DeviceOs::Windows),
    )?;
    let decoded = parse_share_ticket(&ticket_str)?;
    assert_eq!(decoded.address, local_addr);
    assert_eq!(decoded.device_name.as_deref(), Some("开发主力机"));
    assert_eq!(decoded.os, Some(DeviceOs::Windows));

    let bare_decoded = parse_share_ticket(ep.local_endpoint_id().as_str())?;
    assert_eq!(bare_decoded.address.endpoint_id, ep.local_endpoint_id());
    assert!(parse_share_ticket("nnd1:%%%invalid-base64%%%").is_err());

    // mDNS UserData encoding with safe truncation of very long Chinese device names on UTF-8
    // boundaries.
    let long_chinese_name = "超长中文工作站名称".repeat(30);
    let user_data = encode_mdns_user_data(&long_chinese_name, DeviceOs::Linux)?;
    let (decoded_name, decoded_os) =
        decode_mdns_user_data(user_data.as_ref()).ok_or("应成功解码 mDNS UserData")?;
    assert_eq!(decoded_os, DeviceOs::Linux);
    assert!(!decoded_name.is_empty());
    assert!(long_chinese_name.starts_with(&decoded_name));

    // Automatic cleanup of expired mDNS nodes and self-loop filtering.
    let discovery = MdnsLanDiscovery::in_memory(
        ep.local_endpoint_id(),
        LanDiscoveryConfig {
            peer_ttl: Duration::from_secs(10),
            ..LanDiscoveryConfig::default()
        },
    );
    let t0 = Instant::now();
    // The local machine itself should be filtered automatically.
    discovery.record_peer_at(
        DiscoveredLanPeer {
            endpoint_id: ep.local_endpoint_id(),
            device_name: "Self".to_owned(),
            os: DeviceOs::Windows,
            addresses: vec!["127.0.0.1:9999".to_owned()],
            discovered_at: Utc::now(),
        },
        t0,
    );
    assert!(discovery.discovered_peers_at(t0).is_empty());

    let peer_a_id = EndpointIdentity::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?;
    let peer_b_id = EndpointIdentity::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")?;
    discovery.record_peer_at(
        DiscoveredLanPeer {
            endpoint_id: peer_a_id.clone(),
            device_name: "Alpha-Host".to_owned(),
            os: DeviceOs::Windows,
            addresses: vec!["192.168.1.10:12345".to_owned()],
            discovered_at: Utc::now(),
        },
        t0,
    );
    discovery.record_peer_at(
        DiscoveredLanPeer {
            endpoint_id: peer_b_id.clone(),
            device_name: "Beta-Host".to_owned(),
            os: DeviceOs::MacOs,
            addresses: vec!["192.168.1.20:12345".to_owned()],
            discovered_at: Utc::now(),
        },
        t0 + Duration::from_secs(6),
    );

    // At t0 + 12s: peer_a has passed the 10s TTL and is filtered, while peer_b is still alive.
    let active = discovery.discovered_peers_at(t0 + Duration::from_secs(12));
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].endpoint_id, peer_b_id);

    // Confirms the `LanDiscovery` trait methods can also be called without errors in pure in-memory
    // mode.
    discovery
        .start_advertising("My-PC", DeviceOs::Windows)
        .await?;
    let _ = discovery.discovered_peers().await?;
    discovery.stop_advertising().await?;

    ep.shutdown(Instant::now() + Duration::from_secs(5)).await?;
    Ok(())
}

/// Verifies HTTP/HTTPS proxy normalization and parsing of the Windows per-protocol `ProxyServer`
/// registry string.
#[test]
fn http_proxy_normalization_and_windows_proxy_parsing() {
    assert_eq!(
        normalize_http_proxy_url("127.0.0.1:7890")
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("http://127.0.0.1:7890/")
    );
    assert_eq!(
        normalize_http_proxy_url("https://proxy.internal:8443")
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("https://proxy.internal:8443/")
    );
    assert!(normalize_http_proxy_url("socks5://127.0.0.1:1080").is_none());
    assert!(normalize_http_proxy_url("   ").is_none());

    // The Windows per-protocol mapping prefers `https=`, then `http=`, skipping `socks=`
    // automatically.
    assert_eq!(
        parse_windows_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7891;socks=127.0.0.1:7892")
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("http://127.0.0.1:7891/")
    );
    assert_eq!(
        parse_windows_proxy_server("http=127.0.0.1:7890;socks=127.0.0.1:7892")
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("http://127.0.0.1:7890/")
    );
    assert_eq!(
        parse_windows_proxy_server("127.0.0.1:7897")
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("http://127.0.0.1:7897/")
    );
    assert!(parse_windows_proxy_server("socks=127.0.0.1:1080").is_none());
}

/// Verifies the default non-fatal warm-up mode still starts normally with an unreachable relay and
/// reports not connected accurately, while strict mode fails fast on timeout.
#[tokio::test]
async fn non_fatal_online_warmup_survives_unreachable_relay_while_strict_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let unreachable = RelayPolicy::Custom(vec!["http://127.0.0.1:1".to_owned()]);

    let lenient_cfg = EndpointConfig::default()
        .with_relay_policy(unreachable.clone())
        .with_mdns(false)
        .with_online_timeout(Duration::from_millis(250));
    let ep = IrohTransportEndpoint::bind(lenient_cfg).await?;
    let snap = ep.relay_connection_snapshot();
    assert!(!snap.connected, "不可达中继不应被误报为已连通");
    ep.shutdown(Instant::now() + Duration::from_secs(3)).await?;

    let strict_cfg = EndpointConfig::default()
        .with_relay_policy(unreachable)
        .with_mdns(false)
        .with_online_timeout(Duration::from_millis(250))
        .with_strict_online_check(true);
    let err = match IrohTransportEndpoint::bind(strict_cfg).await {
        Ok(ep) => {
            let _ = ep.shutdown(Instant::now() + Duration::from_secs(2)).await;
            return Err("严格模式下不可达中继必须触发超时失败".into());
        }
        Err(err) => err,
    };
    assert!(matches!(err, AppError::Timeout(_)));
    Ok(())
}

/// Verifies connection failure root cause diagnosis covers the four core cases of relay disabled,
/// local relay not connected, relay reachable on both sides and ticket missing a relay.
#[test]
fn diagnose_connect_failure_covers_all_wan_root_causes() -> Result<(), Box<dyn std::error::Error>> {
    let peer_id = EndpointIdentity::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?;

    let disabled_msg = diagnose_connect_failure(
        &RelayPolicy::Disabled,
        &PeerAddress::from_endpoint(peer_id.clone()),
        &RelayConnectionSnapshot::default(),
        true,
        None,
    );
    assert!(disabled_msg.contains("the public relay is disabled"));

    let offline_msg = diagnose_connect_failure(
        &RelayPolicy::DefaultN0,
        &PeerAddress::from_endpoint(peer_id.clone()),
        &RelayConnectionSnapshot {
            connected: false,
            home_relay_url: Some("https://aps1-1.relay.n0.iroh.link/".to_owned()),
            last_error: Some("tls handshake timeout".to_owned()),
            observed_public_addrs: 0,
        },
        true,
        None,
    );
    assert!(offline_msg.contains("not connected to the"));
    assert!(offline_msg.contains("tls handshake timeout"));
    assert!(offline_msg.contains("nndesk-server"));

    let mut with_peer_relay = PeerAddress::from_endpoint(peer_id.clone());
    with_peer_relay.relay_url = Some("https://usw1-1.relay.n0.iroh.link/".to_owned());
    let both_relays_msg = diagnose_connect_failure(
        &RelayPolicy::DefaultN0,
        &with_peer_relay,
        &RelayConnectionSnapshot {
            connected: true,
            home_relay_url: Some("https://aps1-1.relay.n0.iroh.link/".to_owned()),
            last_error: None,
            observed_public_addrs: 1,
        },
        true,
        None,
    );
    assert!(both_relays_msg.contains("aps1-1.relay.n0.iroh.link"));
    assert!(both_relays_msg.contains("usw1-1.relay.n0.iroh.link"));

    let missing_relay_msg = diagnose_connect_failure(
        &RelayPolicy::DefaultN0,
        &PeerAddress::from_endpoint(peer_id),
        &RelayConnectionSnapshot {
            connected: true,
            home_relay_url: Some("https://aps1-1.relay.n0.iroh.link/".to_owned()),
            last_error: None,
            observed_public_addrs: 1,
        },
        true,
        None,
    );
    assert!(missing_relay_msg.contains("the target has no relay address"));
    assert!(missing_relay_msg.contains("nnd1:"));
    Ok(())
}

/// Verifies RFC 5389 STUN packet encoding/decoding, transaction ID checks and cone/symmetric NAT
/// candidate filtering.
#[test]
fn stun_rfc5389_request_response_and_cone_nat_selection() {
    let tx_id = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let req = build_stun_binding_request(tx_id);
    assert_eq!(&req[0..2], &[0x00, 0x01]);
    assert_eq!(&req[4..8], &0x2112_A442u32.to_be_bytes());
    assert_eq!(&req[8..20], &tx_id);

    // Builds a valid STUN Binding Success response containing XOR-MAPPED-ADDRESS
    // (61.183.115.203:51486).
    let ip = Ipv4Addr::new(61, 183, 115, 203);
    let port: u16 = 51_486;
    let x_port = port ^ 0x2112;
    let cookie = 0x2112_A442u32.to_be_bytes();
    let ip_bytes = ip.octets();
    let mut resp = Vec::new();
    resp.extend_from_slice(&0x0101u16.to_be_bytes());
    resp.extend_from_slice(&12u16.to_be_bytes());
    resp.extend_from_slice(&cookie);
    resp.extend_from_slice(&tx_id);
    // Attribute: XOR-MAPPED-ADDRESS (0x0020), len 8
    resp.extend_from_slice(&0x0020u16.to_be_bytes());
    resp.extend_from_slice(&8u16.to_be_bytes());
    resp.push(0x00);
    resp.push(0x01); // IPv4
    resp.extend_from_slice(&x_port.to_be_bytes());
    for i in 0..4 {
        resp.push(ip_bytes[i] ^ cookie[i]);
    }

    let expected = SocketAddr::new(IpAddr::V4(ip), port);
    assert_eq!(parse_stun_binding_response(&resp, &tx_id), Some(expected));
    let wrong_tx = [9u8; 12];
    assert_eq!(parse_stun_binding_response(&resp, &wrong_tx), None);

    // 1. Two STUN servers return exactly the same public IP:Port -> cone NAT confirmed (the hot
    //    mapping can be reused even if it differs from the local port).
    assert_eq!(
        select_cone_external_addr(40_000, &[expected, expected]),
        Some((expected, true))
    );
    // 2. A single response with 1:1 port preservation -> injection allowed.
    assert_eq!(
        select_cone_external_addr(port, &[expected]),
        Some((expected, false))
    );
    // 3. Two servers return different ports (symmetric NAT) -> injection refused so hole punching
    //    candidates are not polluted.
    let other_port = SocketAddr::new(IpAddr::V4(ip), 60_404);
    assert_eq!(
        select_cone_external_addr(port, &[expected, other_port]),
        None
    );
    // 4. Private/CGNAT addresses -> filtered and dropped.
    let cgnat = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 1, 2)), port);
    assert_eq!(select_cone_external_addr(port, &[cgnat, cgnat]), None);
}

/// Regression test: an mDNS discovery service attached through
/// `MdnsLanDiscovery::attach_to_transport`
/// automatically reattaches to the new endpoint and resumes broadcasting after a hot `RelayPolicy`
/// switch rebuilds the underlying `iroh::Endpoint`, never losing contact with the new endpoint.
#[tokio::test]
async fn mdns_attach_to_transport_survives_relay_policy_hot_swap()
-> Result<(), Box<dyn std::error::Error>> {
    let ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let discovery =
        MdnsLanDiscovery::attach_to_transport(&ep, LanDiscoveryConfig::default()).await?;
    discovery
        .start_advertising("HotSwap-Host", DeviceOs::Windows)
        .await?;

    // Hot switch to a Custom relay and back to Disabled (LAN-only mode); both rebuild the
    // underlying iroh::Endpoint.
    let custom = RelayPolicy::Custom(vec!["https://relay.private.internal".to_owned()]);
    ep.apply_relay_policy(custom).await?;
    ep.apply_relay_policy(RelayPolicy::Disabled).await?;

    // After the hot switch, discovery must stay usable and keep broadcasting and stopping without
    // returning an "endpoint closed" error.
    discovery
        .start_advertising("HotSwap-Host-After", DeviceOs::Windows)
        .await?;
    let _ = discovery.discovered_peers().await?;
    discovery.stop_advertising().await?;

    ep.shutdown(Instant::now() + Duration::from_secs(5)).await?;
    Ok(())
}

/// Regression test: the QUIC initial RTT keeps the RFC 9002 default of 333ms, preserving the QNT
/// ~4.13s hole punching window,
/// while both the `Custom` and `DefaultN0` relay policies enable domestic STUN pre-probing in
/// non-loopback mode.
#[test]
fn quic_initial_rtt_and_custom_relay_stun_probe_policy() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(DEFAULT_QUIC_INITIAL_RTT, Duration::from_millis(333));

    let cfg = EndpointConfig::default();
    let custom_mode = validate_relay_policy(&RelayPolicy::Custom(vec![
        "https://relay.example.com".to_owned(),
    ]))?;

    assert!(should_probe_domestic_stun(
        &ValidatedRelayMode::DefaultN0,
        &cfg
    ));
    assert!(should_probe_domestic_stun(&custom_mode, &cfg));
    assert!(!should_probe_domestic_stun(
        &ValidatedRelayMode::Disabled,
        &cfg
    ));

    let loopback_cfg = EndpointConfig::loopback();
    assert!(!should_probe_domestic_stun(&custom_mode, &loopback_cfg));

    let disabled_stun_cfg = EndpointConfig::default().with_domestic_stun_probe(false);
    assert!(!should_probe_domestic_stun(
        &custom_mode,
        &disabled_stun_cfg
    ));
    Ok(())
}
