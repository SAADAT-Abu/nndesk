//! Uses real loopback UDP to verify port prediction, two-way evidence, QUIC identity and handle
//! handover.
//! @author kongweiguang

use std::{
    collections::HashSet,
    net::{Ipv4Addr, SocketAddr, UdpSocket as StdSocket},
    time::Duration,
};

use bytes::Bytes;
use nndesk_application::AppError;
use nndesk_domain::NatTopologyKind::{Cone, Symmetric, Unknown};
use nndesk_protocol::PunchMode::{self, BirthdaySpray, ConeDirect, LinearStride};
use nndesk_transport::{
    bind_resilient_udp_socket, oob_punch_engine::*, oob_punch_wire::*, oob_quic_sidecar::*,
    quic_adapter::QuicConn,
};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;

const NONCE: u64 = 0x0162_6384_8586_8788;

/// Fixed header vectors pin byte order, field widths and the coverage boundary of the truncated
/// MAC.
#[test]
fn authenticated_wire_contract() {
    let key = derive_punch_key(NONCE, "A", "B", &[1; 32], &[2; 32]);
    assert_eq!(key, derive_punch_key(NONCE, "B", "A", &[2; 32], &[1; 32]));
    assert_ne!(
        key,
        derive_punch_key(NONCE + 1, "A", "B", &[1; 32], &[2; 32])
    );
    assert_ne!(
        derive_punch_key(NONCE, "a", "bc", &[1; 32], &[2; 32]),
        derive_punch_key(NONCE, "ab", "c", &[1; 32], &[2; 32])
    );
    for kind in [PunchKind::Ping, PunchKind::Pong] {
        let bytes = encode_punch_packet(kind, 0xcafe, NONCE, &key);
        assert_eq!(bytes.len(), 28);
        assert_eq!(&bytes[..8], &[78, 78, 80, 49, kind as u8, 0, 0xca, 0xfe]);
        assert_eq!(&bytes[8..16], &NONCE.to_be_bytes());
        assert_eq!(
            &bytes[16..],
            &blake3::keyed_hash(&key, &bytes[..16]).as_bytes()[..12]
        );
        assert_eq!(
            decode_punch_packet(&bytes, NONCE, &key),
            Some(PunchPacket {
                kind,
                seq: 0xcafe,
                session_nonce: NONCE
            })
        );
        for index in 0..bytes.len() {
            let mut damaged = bytes;
            damaged[index] ^= 1;
            assert!(decode_punch_packet(&damaged, NONCE, &key).is_none());
        }
        assert!(decode_punch_packet(&bytes[..27], NONCE, &key).is_none());
        assert!(decode_punch_packet(&[bytes.as_slice(), &[0]].concat(), NONCE, &key).is_none());
        assert!(decode_punch_packet(&bytes, NONCE + 1, &key).is_none());
    }
}

/// Fixes every public input and changes only either side's encrypted exchange fingerprint,
/// verifying the receiver refuses authentication.
#[test]
fn punch_mac_requires_both_negotiated_certificates() {
    let key = derive_punch_key(NONCE, "A", "B", &[1; 32], &[2; 32]);
    let packet = encode_punch_packet(PunchKind::Ping, 7, NONCE, &key);
    for (local, remote) in [(1, 3), (3, 2)] {
        let other = derive_punch_key(NONCE, "A", "B", &[local; 32], &[remote; 32]);
        assert!(decode_punch_packet(&packet, NONCE, &other).is_none());
    }
}

/// The FIPS abc vector prevents mistakenly using BLAKE3 or the text of an encoded digest.
#[test]
fn standard_sha256_fingerprint() {
    assert_eq!(
        cert_sha256(b"abc"),
        [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad
        ]
    );
    let first = generate_ephemeral_sidecar_identity().unwrap();
    assert_eq!(first.cert_sha256, cert_sha256(&first.cert_der));
    assert_ne!(
        first.cert_sha256,
        generate_ephemeral_sidecar_identity().unwrap().cert_sha256
    );
}

/// Covers step direction, extremes and full-domain permutation, ensuring the range converges and
/// the budget is never used up by repeats.
#[test]
fn bounded_deterministic_plans() {
    for (local, ls, remote, rs, v6, expected) in [
        (Symmetric, None, Symmetric, None, true, ConeDirect),
        (Cone, None, Symmetric, Some(2), false, ConeDirect),
        (Symmetric, Some(-2), Unknown, None, false, LinearStride),
        (Symmetric, None, Symmetric, Some(1), false, LinearStride),
        (Symmetric, Some(0), Symmetric, None, false, BirthdaySpray),
    ] {
        assert_eq!(select_punch_mode(local, ls, remote, rs, v6), expected);
    }
    for (port, stride, expected) in [
        (1025, -2, 1024),
        (65534, 2, 65535),
        (4000, 1, 4024),
        (4000, 2, 4048),
        (4000, -2, 3952),
    ] {
        let base = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let targets = build_stride_targets(base, stride, 24);
        assert_eq!(targets[0], base);
        assert!(targets.iter().any(|addr| addr.port() == expected));
        assert!(targets.iter().all(|addr| addr.port() >= 1024));
        assert_eq!(targets.iter().collect::<HashSet<_>>().len(), targets.len());
        assert!(targets.len() <= 64);
    }
    let ports = build_birthday_target_ports(NONCE, usize::MAX);
    assert_eq!(ports.len(), 64512);
    assert_eq!(ports.iter().collect::<HashSet<_>>().len(), ports.len());
    assert!(ports.iter().all(|port| *port >= 1024));
    assert_eq!(ports[..256], build_birthday_target_ports(NONCE, 256));
}

/// Separate binding avoids contention over fixed ports between parallel tests.
async fn socket() -> UdpSocket {
    bind_resilient_udp_socket((Ipv4Addr::LOCALHOST, 0).into())
        .await
        .unwrap()
}

/// Like production signalling, both sides fill in identity and target lists for each other.
fn config(local: &str, remote: &str, target: SocketAddr, mode: PunchMode) -> OobPunchConfig {
    OobPunchConfig {
        session_nonce: NONCE,
        local_id: local.into(),
        remote_id: remote.into(),
        local_cert_sha256: if local == "A" { [1; 32] } else { [2; 32] },
        remote_cert_sha256: if remote == "A" { [1; 32] } else { [2; 32] },
        mode,
        remote_candidates: vec![target],
        allow_loopback: true,
        ..Default::default()
    }
}

/// Collects the two-way handover results and checks the real mirrored four-tuples.
async fn punch_pair(
    left: Vec<UdpSocket>,
    right: Vec<UdpSocket>,
    left_cfg: OobPunchConfig,
    right_cfg: OobPunchConfig,
) -> (OobPunchSuccess, OobPunchSuccess) {
    let (left, right) = tokio::join!(
        execute_oob_punch(left, left_cfg, CancellationToken::new()),
        execute_oob_punch(right, right_cfg, CancellationToken::new())
    );
    let (left, right) = (left.unwrap(), right.unwrap());
    assert_eq!(left.remote_addr, right.socket.local_addr().unwrap());
    assert_eq!(right.remote_addr, left.socket.local_addr().unwrap());
    assert!(left.rtt > Duration::ZERO && right.rtt > Duration::ZERO);
    (left, right)
}

/// Keeps the original port, verifying the handover from Tokio to the standard library.
async fn cone_pair() -> (OobPunchSuccess, OobPunchSuccess) {
    let left = socket().await;
    let right = socket().await;
    let local = left.local_addr().unwrap();
    let remote = right.local_addr().unwrap();
    let pair = punch_pair(
        vec![left],
        vec![right],
        config("A", "B", remote, ConeDirect),
        config("B", "A", local, ConeDirect),
    )
    .await;
    assert_eq!((pair.0.local_addr, pair.1.local_addr), (local, remote));
    pair
}

/// Rebinding is forbidden while alive, and the same address may be reused after drop.
#[tokio::test]
async fn exact_cone_socket_handoff() {
    let pair = cone_pair().await;
    let addr = pair.0.local_addr;
    assert!(StdSocket::bind(addr).is_err());
    drop(pair);
    assert!(StdSocket::bind(addr).is_ok());
}

/// The listener only knows unresponsive addresses, so success must first go through the fifth
/// prediction step and then probe back the measured source port.
#[tokio::test]
async fn stride_reaches_unannounced_port() {
    let listener = socket().await;
    let sink = socket().await;
    let addr = listener.local_addr().unwrap();
    let stride = if addr.port() > 1040 { 2 } else { -2 };
    let base = SocketAddr::new(addr.ip(), (i32::from(addr.port()) - 5 * stride) as u16);
    let mut scan = config("B", "A", base, LinearStride);
    scan.remote_port_stride = Some(stride);
    punch_pair(
        vec![listener],
        vec![socket().await],
        config("A", "B", sink.local_addr().unwrap(), LinearStride),
        scan,
    )
    .await;
}

/// Really binds to a port in the prediction table; neither side's published base candidates
/// respond.
#[tokio::test]
async fn birthday_collision_releases_other_sockets() {
    let sink = socket().await;
    let sink_addr = sink.local_addr().unwrap();
    let mut left = vec![socket().await, socket().await];
    for port in build_birthday_target_ports(NONCE, 32) {
        if let Ok(hit) = bind_resilient_udp_socket((Ipv4Addr::LOCALHOST, port).into()).await {
            left.push(hit);
            break;
        }
    }
    assert_eq!(left.len(), 3);
    let hit = left[2].local_addr().unwrap();
    let right = vec![socket().await, socket().await, socket().await];
    let bound: Vec<_> = left
        .iter()
        .chain(&right)
        .map(|socket| socket.local_addr().unwrap())
        .collect();
    let pair = punch_pair(
        left,
        right,
        config("A", "B", sink_addr, BirthdaySpray),
        config("B", "A", sink_addr, BirthdaySpray),
    )
    .await;
    assert_eq!(pair.0.local_addr, hit);
    for addr in bound {
        assert_eq!(
            StdSocket::bind(addr).is_ok(),
            addr != pair.0.local_addr && addr != pair.1.local_addr
        );
    }
}

/// Echoing the same valid Pong again cannot produce a second piece of RTT evidence, and timeout and
/// cancellation both release the whole pool.
#[tokio::test]
async fn duplicate_pong_timeout_and_cancel_release_pool() {
    let responder = socket().await;
    let key = derive_punch_key(NONCE, "A", "B", &[1; 32], &[2; 32]);
    let mut cfg = config("A", "B", responder.local_addr().unwrap(), ConeDirect);
    cfg.timeout = Duration::from_millis(250);
    let local = socket().await;
    let addr = local.local_addr().unwrap();
    let (result, ()) = tokio::join!(
        execute_oob_punch(vec![local], cfg, CancellationToken::new()),
        async {
            let mut bytes = [0; 28];
            let (_, peer) = responder.recv_from(&mut bytes).await.unwrap();
            let seq = decode_punch_packet(&bytes, NONCE, &key).unwrap().seq;
            let pong = encode_punch_packet(PunchKind::Pong, seq, NONCE, &key);
            for _ in 0..3 {
                responder.send_to(&pong, peer).await.unwrap();
            }
        }
    );
    assert!(matches!(result, Err(AppError::Timeout(_))));
    assert!(StdSocket::bind(addr).is_ok());
    let pool = bind_punch_sockets(BirthdaySpray, 4, false).await.unwrap();
    assert_eq!(pool.len(), 4);
    let addresses: Vec<_> = pool
        .iter()
        .map(|socket| socket.local_addr().unwrap())
        .collect();
    let cancel = CancellationToken::new();
    let mut limited = config("A", "B", responder.local_addr().unwrap(), BirthdaySpray);
    limited.max_packets_per_sec = 10;
    let (result, ()) = tokio::join!(execute_oob_punch(pool, limited, cancel.clone()), async {
        // Clears probes from the previous round still in the receive queue, using the first packet
        // of this round as the start of the rate limit window.
        let mut bytes = [0; 28];
        let peer = loop {
            let (_, peer) = responder.recv_from(&mut bytes).await.unwrap();
            if addresses.iter().any(|addr| addr.port() == peer.port()) {
                break peer;
            }
        };
        let ping = encode_punch_packet(PunchKind::Ping, 0x4001, NONCE, &key);
        for _ in 0..8 {
            responder.send_to(&ping, peer).await.unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(35), responder.recv_from(&mut bytes))
                .await
                .is_err()
        );
        cancel.cancel();
    });
    assert!(matches!(result, Err(AppError::Cancelled(_))));
    for addr in addresses {
        assert!(StdSocket::bind(addr).is_ok());
    }
}

/// Uses a real handshake to tell a server pinning failure from client credentials being refused.
async fn sidecars(
    bad_client_pin: bool,
    bad_server_pin: bool,
) -> (
    Result<DirectQuicSidecar, AppError>,
    Result<DirectQuicSidecar, AppError>,
) {
    let (left, right) = cone_pair().await;
    let client = generate_ephemeral_sidecar_identity().unwrap();
    let server = generate_ephemeral_sidecar_identity().unwrap();
    let timeout = Duration::from_secs(3);
    tokio::join!(
        DirectQuicSidecar::establish_client(
            left,
            &client,
            if bad_client_pin {
                [0; 32]
            } else {
                server.cert_sha256
            },
            sidecar_transport_config(),
            timeout
        ),
        DirectQuicSidecar::establish_server(
            right,
            &server,
            if bad_server_pin {
                [0; 32]
            } else {
                client.cert_sha256
            },
            sidecar_transport_config(),
            timeout
        )
    )
}

/// Confirms the connection adapter supports the three transport primitives, and the original UDP
/// port can still be released while clones and streams are held.
#[tokio::test]
async fn mtls_sidecar_planes_and_close() {
    let (client, server) = sidecars(false, false).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(client.remote_addr(), server.local_addr());
    assert!(client.rtt() > Duration::ZERO && server.rtt() > Duration::ZERO);
    let left = QuicConn::Noq(client.connection().clone());
    let right = QuicConn::Noq(server.connection().clone());
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut send = left.open_uni().await.unwrap();
        send.set_priority(1).unwrap();
        send.write_all(b"video").await.unwrap();
        send.finish().unwrap();
        let mut recv = right.accept_uni().await.unwrap();
        assert_eq!(send.stream_index(), recv.stream_index());
        assert_eq!(recv.read_to_end(5).await.unwrap(), b"video");
        let (mut tx, mut rx) = right.open_bi().await.unwrap();
        tx.write_all(b"?").await.unwrap();
        let (mut reply, mut request) = left.accept_bi().await.unwrap();
        let mut byte = [0];
        request.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte, *b"?");
        reply.write_all(b"!").await.unwrap();
        reply.finish().unwrap();
        assert_eq!(rx.read_to_end(1).await.unwrap(), b"!");
        assert!(left.max_datagram_size().unwrap() >= 4);
        left.send_datagram(Bytes::from_static(b"live")).unwrap();
        assert_eq!(right.read_datagram().await.unwrap().as_ref(), b"live");
        assert!(left.close_reason().is_none());
        tokio::join!(client.close(b"done"), server.close(b"done"));
        assert!(client.is_closed() && server.is_closed());
        assert!(StdSocket::bind(client.local_addr()).is_ok());
        assert!(StdSocket::bind(server.local_addr()).is_ok());
    })
    .await
    .unwrap();
}

/// Configures a wrong fingerprint on each side, confirming neither the private key handshake of the
/// peer certificate nor identity pinning can be skipped.
#[tokio::test]
async fn both_mtls_pins_are_mandatory() {
    for (client_pin, server_pin) in [(true, false), (false, true)] {
        let (client, server) = sidecars(client_pin, server_pin).await;
        assert!(matches!(client, Err(AppError::Transport(_))));
        assert!(matches!(server, Err(AppError::Transport(_))));
    }
}
