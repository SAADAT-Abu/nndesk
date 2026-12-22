//! Integration tests of forward-compatible tolerant decoding of unknown extended `ControlMessage`
//! control frames and the `SetForceRelay` single `Endpoint` lock.
//!
//! @author kongweiguang

use std::{
    net::SocketAddr,
    str::FromStr,
    time::{Duration, Instant},
};

use iroh::{Endpoint, RelayMode, TransportAddr, endpoint::presets::Minimal};
use nndesk_application::ports::transport::{
    PeerAddress, PeerTransport, RelayPolicy, TransportEndpoint,
};
use nndesk_protocol::{
    ControlMessage, MAX_CONTROL_FRAME_BYTES, MAX_CONTROL_MESSAGE_DISCRIMINANT, PROTOCOL_ALPN,
    encode_control_frame,
};
use nndesk_transport::{
    ControlFrameDecode, EndpointConfig, IrohPeerTransport, IrohTransportEndpoint,
    PeerConnectOptions, VideoQueueConfig, build_force_relay_connect_options,
    build_force_relay_endpoint_addr, build_force_relay_quic_transport_config,
    decode_control_frame_tolerant, decode_varint_u32, encode_varint_u32,
    known_control_variant_count, resolve_force_relay_url,
};

/// Builds an unknown high-discriminant extended control frame with a 4B big-endian length prefix
/// (simulating a `ControlMessage` variant added by a newer peer version).
fn build_unknown_future_control_frame(discriminant: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = encode_varint_u32(discriminant);
    body.extend_from_slice(payload);
    let len = u32::try_from(body.len()).expect("frame len fits u32");
    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(&body);
    framed
}

/// Verifies that `decode_control_frame_tolerant` returns `UnknownVariant` for unknown single-byte
/// and multi-byte LEB128 extended variants,
/// while corrupted payloads of known variants and extra trailing bytes still strictly return
/// protocol errors.
#[test]
fn tolerant_decoder_distinguishes_unknown_future_variants_from_corrupt_known_frames() {
    assert_eq!(
        known_control_variant_count(),
        MAX_CONTROL_MESSAGE_DISCRIMINANT + 1
    );
    for sample in [0_u32, 27, 28, 127, 128, 300, 16_384] {
        let encoded = encode_varint_u32(sample);
        assert_eq!(decode_varint_u32(&encoded), Some(sample));
    }

    let next_tag = MAX_CONTROL_MESSAGE_DISCRIMINANT + 1;
    let future_single_byte =
        build_unknown_future_control_frame(next_tag, &[0xde, 0xad, 0xbe, 0xef]);
    match decode_control_frame_tolerant(&future_single_byte).expect("unknown variant must skip") {
        ControlFrameDecode::UnknownVariant(tag) => assert_eq!(tag, next_tag),
        ControlFrameDecode::Known(msg) => panic!("unexpected known decode: {msg:?}"),
    }

    let future_multibyte = build_unknown_future_control_frame(321, &[1, 2, 3, 4, 5, 6]);
    match decode_control_frame_tolerant(&future_multibyte).expect("multibyte unknown must skip") {
        ControlFrameDecode::UnknownVariant(tag) => assert_eq!(tag, 321),
        ControlFrameDecode::Known(msg) => panic!("unexpected known decode: {msg:?}"),
    }

    let valid_ping = encode_control_frame(&ControlMessage::Ping {
        seq: 42,
        client_ts_us: 123_456,
    })
    .expect("encode ping");
    match decode_control_frame_tolerant(&valid_ping).expect("known ping must decode") {
        ControlFrameDecode::Known(ControlMessage::Ping { seq, client_ts_us }) => {
            assert_eq!(seq, 42);
            assert_eq!(client_ts_us, 123_456);
        }
        other => panic!("unexpected decode: {other:?}"),
    }

    // Known variant tag=0 (ClientHello) but later fields truncated and corrupted: never swallowed
    // silently, it must report an error.
    let mut corrupt_known = Vec::new();
    corrupt_known.extend_from_slice(&2_u32.to_be_bytes());
    corrupt_known.extend_from_slice(&[0x00, 0xff]);
    assert!(
        decode_control_frame_tolerant(&corrupt_known).is_err(),
        "malformed known variant must still return error"
    );

    // Declared frame length smaller than the total buffer (unconsumed trailing bytes exist): must
    // be rejected.
    let mut trailing = valid_ping;
    trailing.push(0x99);
    assert!(
        decode_control_frame_tolerant(&trailing).is_err(),
        "trailing garbage must be rejected"
    );
}

/// Verifies on a real QUIC Plane 0 stream that when the peer sends unknown newer control frames
/// back to back, `IrohPeerTransport::recv_control`
/// logs a warning and skips them losslessly, with later valid `Ping` and `Goodbye` delivered as
/// usual; an over-limit frame length still errors and blocks, and stream EOF returns `Ok(None)`
/// normally.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plane0_live_quic_stream_skips_unknown_control_frames_and_rejects_oversized_frame() {
    let server_ep = Endpoint::builder(Minimal)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![PROTOCOL_ALPN.to_vec()])
        .bind()
        .await
        .expect("bind raw server endpoint");
    let client_ep = Endpoint::builder(Minimal)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .expect("bind raw client endpoint");

    let server_addr = server_ep.addr();
    let accept_task = tokio::spawn(async move {
        let incoming = server_ep.accept().await.expect("incoming");
        let conn = incoming.await.expect("accept conn");
        let peer = IrohPeerTransport::from_acceptor(conn, VideoQueueConfig::default())
            .expect("wrap server transport");
        (server_ep, peer)
    });

    let client_conn = client_ep
        .connect(server_addr, PROTOCOL_ALPN)
        .await
        .expect("client connect");
    let (mut raw_send, _raw_recv) = client_conn.open_bi().await.expect("open plane 0 bi-stream");
    // First byte 0x00 declares the Plane 0 control stream.
    raw_send
        .write_all(&[0x00])
        .await
        .expect("write control stream tag");

    let (_server_ep, server_peer) = accept_task.await.expect("server ready");

    // Inject two newer extended control messages back to back (single-byte varint + two-byte
    // varint), followed immediately by a valid Ping.
    let unknown_a =
        build_unknown_future_control_frame(MAX_CONTROL_MESSAGE_DISCRIMINANT + 3, b"future-ext-a");
    let unknown_b = build_unknown_future_control_frame(260, &[0x10, 0x20, 0x30, 0x40, 0x50]);
    let valid_ping = encode_control_frame(&ControlMessage::Ping {
        seq: 77,
        client_ts_us: 999_888,
    })
    .expect("encode ping");

    raw_send.write_all(&unknown_a).await.expect("write ext a");
    raw_send.write_all(&unknown_b).await.expect("write ext b");
    raw_send.write_all(&valid_ping).await.expect("write ping");

    let received = tokio::time::timeout(Duration::from_secs(3), server_peer.recv_control())
        .await
        .expect("recv_control timeout")
        .expect("recv_control must not error on unknown variants")
        .expect("recv_control must not return EOF");
    assert_eq!(
        received,
        ControlMessage::Ping {
            seq: 77,
            client_ts_us: 999_888,
        }
    );

    // Then inject one unknown frame + one UnsubscribeDisplay, proving the state machine cursor
    // stays fully aligned and keeps working.
    let unknown_c =
        build_unknown_future_control_frame(MAX_CONTROL_MESSAGE_DISCRIMINANT + 99, &[0xaa; 64]);
    let valid_unsub = encode_control_frame(&ControlMessage::UnsubscribeDisplay { display_id: 2 })
        .expect("encode unsub");
    raw_send.write_all(&unknown_c).await.expect("write ext c");
    raw_send.write_all(&valid_unsub).await.expect("write unsub");

    let second = tokio::time::timeout(Duration::from_secs(3), server_peer.recv_control())
        .await
        .expect("second recv timeout")
        .expect("second recv ok")
        .expect("second msg");
    assert_eq!(second, ControlMessage::UnsubscribeDisplay { display_id: 2 });

    // Inject an illegal frame header beyond MAX_CONTROL_FRAME_BYTES: it must error and disconnect
    // immediately, never allocating huge memory.
    let oversized_len = u32::try_from(MAX_CONTROL_FRAME_BYTES + 1).expect("u32");
    raw_send
        .write_all(&oversized_len.to_be_bytes())
        .await
        .expect("write oversized header");
    let oversized_res = tokio::time::timeout(Duration::from_secs(3), server_peer.recv_control())
        .await
        .expect("oversized recv timeout");
    assert!(
        oversized_res.is_err(),
        "frame exceeding MAX_CONTROL_FRAME_BYTES must fail with error"
    );

    let _ = server_peer
        .close("done", Instant::now() + Duration::from_secs(1))
        .await;
    client_ep.close().await;
}

/// Verifies that the Plane 0 control stream still returns `Ok(None)` per the original contract when
/// it ends cleanly with EOF.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plane0_clean_stream_eof_still_returns_ok_none() {
    let server_ep = Endpoint::builder(Minimal)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![PROTOCOL_ALPN.to_vec()])
        .bind()
        .await
        .expect("bind server");
    let client_ep = Endpoint::builder(Minimal)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .expect("bind client");
    let addr = server_ep.addr();

    let server_task = tokio::spawn(async move {
        let conn = server_ep
            .accept()
            .await
            .expect("incoming")
            .await
            .expect("conn");
        let peer =
            IrohPeerTransport::from_acceptor(conn, VideoQueueConfig::default()).expect("peer");
        (server_ep, peer)
    });

    let conn = client_ep
        .connect(addr, PROTOCOL_ALPN)
        .await
        .expect("connect");
    let (mut send, _recv) = conn.open_bi().await.expect("open_bi");
    send.write_all(&[0x00]).await.expect("write tag");
    send.finish().expect("finish clean EOF");

    let (_server_ep, peer) = server_task.await.expect("join");
    let eof = tokio::time::timeout(Duration::from_secs(3), peer.recv_control())
        .await
        .expect("eof timeout")
        .expect("clean EOF must return Ok(None)");
    assert!(eof.is_none());
    let _ = peer
        .close("eof", Instant::now() + Duration::from_secs(1))
        .await;
    client_ep.close().await;
}

/// Verifies the `SetForceRelay` addressing lock and the single `Endpoint` no-self-kick constraint:
/// - `build_force_relay_endpoint_addr` strips every direct IP, keeping only a single
///   `TransportAddr::Relay`;
/// - when the target has no `relay_url` it falls back to the local active Home Relay, and to the
///   custom relay on a `RelayPolicy::Custom` cold start;
/// - under `RelayPolicy::Disabled` or with no usable relay at all it errors immediately, never
///   silently degrading back to direct;
/// - `IrohTransportEndpoint::set_force_relay` switches the connection-level `ConnectOptions` in
///   place, never creating a second `Endpoint` that changes or takes over the identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_relay_strips_direct_addrs_falls_back_to_home_relay_and_keeps_single_endpoint() {
    let _quic_cfg = build_force_relay_quic_transport_config();
    let _conn_opts = build_force_relay_connect_options();
    assert!(PeerConnectOptions::force_relay().force_relay);
    assert!(!PeerConnectOptions::new(false).force_relay);

    let ep = IrohTransportEndpoint::bind(EndpointConfig::loopback().with_force_relay(false))
        .await
        .expect("bind test endpoint");
    let id_before = ep.local_endpoint_id();
    assert!(!ep.is_force_relay());

    ep.set_force_relay(true);
    assert!(ep.is_force_relay());
    assert_eq!(
        ep.local_endpoint_id(),
        id_before,
        "set_force_relay must never recreate a second Endpoint"
    );

    let target_with_directs = PeerAddress {
        endpoint_id: id_before.clone(),
        relay_url: Some("https://relay-explicit.nndesk.example./".to_owned()),
        direct_addrs: vec![
            "192.168.1.20:9001".to_owned(),
            "[240e:390:100::8]:9001".to_owned(),
        ],
    };
    let default_policy = RelayPolicy::default();
    let locked_addr = build_force_relay_endpoint_addr(
        &target_with_directs,
        &default_policy,
        Some("https://relay-home.nndesk.example./"),
    )
    .expect("build locked relay EndpointAddr");
    assert_eq!(
        locked_addr.ip_addrs().count(),
        0,
        "force_relay EndpointAddr must strip 100% of direct IP addresses"
    );
    let relay_urls: Vec<String> = locked_addr
        .addrs
        .iter()
        .filter_map(|addr| match addr {
            TransportAddr::Relay(url) => Some(url.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        relay_urls,
        vec!["https://relay-explicit.nndesk.example./".to_owned()]
    );

    // When the target carries no explicit relay_url it falls back to the local active Home Relay.
    let target_without_relay = PeerAddress {
        endpoint_id: id_before.clone(),
        relay_url: None,
        direct_addrs: vec![
            SocketAddr::from_str("10.0.0.9:7777")
                .expect("addr")
                .to_string(),
        ],
    };
    let home_fallback = resolve_force_relay_url(
        &target_without_relay,
        &default_policy,
        Some("https://home-active.nndesk.example./"),
    )
    .expect("fallback to local active home relay");
    assert_eq!(
        home_fallback.as_str(),
        "https://home-active.nndesk.example./"
    );

    // When the Custom policy cold-starts without a home_relay yet, it falls back to the first
    // validated custom relay.
    let custom_policy = RelayPolicy::Custom(vec!["http://127.0.0.1:18340".to_owned()]);
    let custom_fallback = resolve_force_relay_url(&target_without_relay, &custom_policy, None)
        .expect("fallback to custom relay policy url");
    assert_eq!(custom_fallback.as_str(), "http://127.0.0.1:18340/");

    // Under RelayPolicy::Disabled a forced relay request must be refused explicitly (including real
    // connect_peer_with_options calls).
    assert!(
        resolve_force_relay_url(
            &target_with_directs,
            &RelayPolicy::Disabled,
            Some("https://home-active.nndesk.example./"),
        )
        .is_err()
    );
    let connect_err = ep
        .connect_peer_with_options(
            target_with_directs,
            PeerConnectOptions::force_relay(),
            Instant::now() + Duration::from_secs(1),
        )
        .await;
    assert!(
        connect_err.is_err(),
        "force_relay connect on RelayPolicy::Disabled endpoint must fail closed"
    );

    ep.shutdown(Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown");
}

/// Forced relay path decision: only the relay path meets the contract, a direct backup path is
/// reported as degraded, and direct business traffic must fail closed.
#[test]
fn force_relay_path_classifier_never_accepts_business_direct_paths() {
    use nndesk_transport::{
        ForceRelayPathSample, ForceRelayPathVerdict, classify_force_relay_paths,
    };

    let relay = ForceRelayPathSample {
        is_relay: true,
        selected: true,
        datagrams_sent: 9_000,
    };
    assert_eq!(
        classify_force_relay_paths(&[relay]),
        ForceRelayPathVerdict::RelayOnly
    );
    assert_eq!(
        classify_force_relay_paths(&[]),
        ForceRelayPathVerdict::RelayOnly,
        "尚未建立路径不能当作违约"
    );
    let backup_ip = ForceRelayPathSample {
        is_relay: false,
        selected: false,
        datagrams_sent: 0,
    };
    assert_eq!(
        classify_force_relay_paths(&[relay, backup_ip]),
        ForceRelayPathVerdict::BackupIpPath,
        "仅存在备用 IP 路径时必须如实降级而不是声称纯净中转"
    );
    let selected_direct = ForceRelayPathSample {
        is_relay: false,
        selected: true,
        datagrams_sent: 0,
    };
    assert_eq!(
        classify_force_relay_paths(&[relay, selected_direct]),
        ForceRelayPathVerdict::DirectInUse
    );
    let carried_direct = ForceRelayPathSample {
        is_relay: false,
        selected: false,
        datagrams_sent: 1,
    };
    assert_eq!(
        classify_force_relay_paths(&[relay, carried_direct]),
        ForceRelayPathVerdict::DirectInUse,
        "备用路径一旦真的承载过报文，就说明业务已直连"
    );
}

/// The forced relay guard must cut the business path on a real loopback direct link: it never
/// silently runs direct (audit P0-01).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_only_guard_tears_down_direct_business_path() {
    use nndesk_transport::{
        ForceRelayPathVerdict, RelayOnlyGuard, RelayOnlyState, classify_force_relay_connection,
    };

    let server_ep = Endpoint::builder(Minimal)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![PROTOCOL_ALPN.to_vec()])
        .bind()
        .await
        .expect("bind raw server endpoint");
    let client_ep = Endpoint::builder(Minimal)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .expect("bind raw client endpoint");
    let addr = server_ep.addr();
    let accept_task = tokio::spawn(async move {
        server_ep
            .accept()
            .await
            .expect("incoming")
            .await
            .expect("accepted")
    });

    let conn = client_ep
        .connect(addr, PROTOCOL_ALPN)
        .await
        .expect("client connect");
    let _server_conn = accept_task.await.expect("server accept");

    // The loopback endpoint has no relay at all, so the business path is necessarily direct: first
    // confirm the decider sees real direct evidence.
    let deadline = Instant::now() + Duration::from_secs(3);
    while classify_force_relay_connection(&conn) != ForceRelayPathVerdict::DirectInUse {
        assert!(
            Instant::now() < deadline,
            "环回直连连接必须被判定为 DirectInUse"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let guard = RelayOnlyGuard::spawn(conn.clone());
    tokio::time::timeout(Duration::from_secs(3), conn.closed())
        .await
        .expect("强制中转守卫必须在时限内断开直连业务");
    assert_eq!(guard.state(), RelayOnlyState::Violated);
    client_ep.close().await;
}

/// First establish a native direct link, then request a forced relay for the same identity: it must
/// never return a transport running on the direct link
/// (the key reproduction case of audit P0-01).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn force_relay_after_prior_direct_connection_never_returns_direct_transport() {
    let host = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("bind host endpoint");
    let viewer = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("bind viewer endpoint");
    let target = host.local_peer_address().expect("host address");

    let deadline = Instant::now() + Duration::from_secs(3);
    let (direct, accepted) = tokio::join!(
        viewer.connect_peer(target.clone(), deadline),
        host.accept_peer()
    );
    let direct = direct.expect("原生直连建立失败");
    let accepted = accepted.expect("宿主接受失败");
    assert_eq!(
        direct.stats().path_kind,
        nndesk_domain::TransportPathKind::DirectLan,
        "回归前提：先确有一条真实直连"
    );

    // Forced relay on the same identity: there is no usable relay locally, so it must fail closed
    // rather than fall back to direct.
    let err = viewer
        .connect_peer_with_options(
            target,
            PeerConnectOptions::force_relay(),
            Instant::now() + Duration::from_secs(1),
        )
        .await
        .err()
        .expect("无中继时强制中转必须失败关闭");
    let message = err.to_string();
    assert!(
        message.contains("relay") || message.contains("强制安全中转"),
        "失败原因必须向用户说明中继不可用：{message}"
    );

    let _ = direct
        .close("done", Instant::now() + Duration::from_secs(1))
        .await;
    let _ = accepted
        .close("done", Instant::now() + Duration::from_secs(1))
        .await;
    viewer
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await
        .expect("viewer shutdown");
    host.shutdown(Instant::now() + Duration::from_secs(2))
        .await
        .expect("host shutdown");
}
