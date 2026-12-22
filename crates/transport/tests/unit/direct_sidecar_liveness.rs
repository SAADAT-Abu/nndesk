//! Boundary regression of sidecar direct receive renewal and the inactivity deadline. @author
//! kongweiguang

use super::*;
use crate::{
    oob_punch_engine::OobPunchSuccess,
    oob_quic_sidecar::{
        DirectQuicSidecar, generate_ephemeral_sidecar_identity, sidecar_transport_config,
    },
};
use nndesk_protocol::PunchMode;
use std::{net::UdpSocket, time::Duration};

/// Short thresholds keep the original value for fast fallback; from 500ms they widen by RTT, but
/// never beyond 4 seconds.
#[test]
fn inactivity_timeout_boundaries() {
    assert_eq!(
        direct_inactivity_timeout(Duration::from_millis(499), Duration::from_secs(9)),
        Duration::from_millis(499)
    );
    assert_eq!(
        direct_inactivity_timeout(Duration::from_millis(500), Duration::ZERO),
        Duration::from_millis(500)
    );
    assert_eq!(
        direct_inactivity_timeout(Duration::from_millis(500), Duration::from_millis(200)),
        Duration::from_millis(800)
    );
    assert_eq!(
        direct_inactivity_timeout(Duration::from_millis(500), Duration::from_secs(2)),
        Duration::from_secs(4)
    );
    assert_eq!(
        direct_inactivity_timeout(Duration::from_secs(3), Duration::from_millis(250)),
        Duration::from_secs(3)
    );
    assert_eq!(
        direct_inactivity_timeout(Duration::from_secs(10), Duration::ZERO),
        Duration::from_secs(4)
    );
    assert_eq!(
        direct_inactivity_timeout(Duration::from_millis(500), Duration::MAX),
        Duration::from_secs(4)
    );
}

/// Renews only when the QUIC inbound count grows; an unchanged raw UDP count, a revoked lease and
/// backwards time must not extend liveness.
#[tokio::test]
async fn renewal_requires_growth_and_never_regresses() {
    let base = tokio::time::Instant::now();
    let later = base + Duration::from_millis(80);
    let earlier = base - Duration::from_millis(20);

    assert_eq!(renew_direct_last_seen(base, 7, 7, Some(later)), Some(base));
    assert_eq!(renew_direct_last_seen(base, 7, 8, None), None);
    assert_eq!(renew_direct_last_seen(base, 7, 8, Some(later)), Some(later));
    assert_eq!(
        renew_direct_last_seen(base, 7, 8, Some(earlier)),
        Some(base)
    );
}

/// The inactivity decision stays alive just before the threshold and becomes invalid at the
/// threshold instant.
#[tokio::test]
async fn inactivity_deadline_exact_boundary() {
    let base = tokio::time::Instant::now();
    let timeout = Duration::from_millis(1500);
    assert!(!direct_inactivity_reached(
        base,
        timeout,
        base + timeout - Duration::from_nanos(1)
    ));
    assert!(direct_inactivity_reached(base, timeout, base + timeout));
    assert!(direct_inactivity_reached(
        base,
        timeout,
        base + timeout + Duration::from_millis(1)
    ));
    assert!(direct_inactivity_reached(base, Duration::ZERO, base));
}

/// Binds a pair of real loopback UDP sockets and completes a mutual TLS handshake, avoiding a
/// dependency on the host's real network.
async fn sidecar_pair() -> (DirectQuicSidecar, DirectQuicSidecar) {
    let bind = || {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        socket
    };
    let client_socket = bind();
    let server_socket = bind();
    let client_addr = client_socket.local_addr().unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let punched = |socket, local_addr, remote_addr| OobPunchSuccess {
        socket,
        local_addr,
        remote_addr,
        rtt: Duration::from_millis(1),
        mode: PunchMode::ConeDirect,
    };
    let client_id = generate_ephemeral_sidecar_identity().unwrap();
    let server_id = generate_ephemeral_sidecar_identity().unwrap();
    let timeout = Duration::from_secs(3);
    let (client, server) = tokio::join!(
        DirectQuicSidecar::establish_client(
            punched(client_socket, client_addr, server_addr),
            &client_id,
            server_id.cert_sha256,
            sidecar_transport_config(),
            timeout,
        ),
        DirectQuicSidecar::establish_server(
            punched(server_socket, server_addr, client_addr),
            &server_id,
            client_id.cert_sha256,
            sidecar_transport_config(),
            timeout,
        )
    );
    (client.unwrap(), server.unwrap())
}

/// The real socket refreshes the receive time after a QUIC packet arrives, and the old time can no
/// longer be read after close revokes the lease.
#[tokio::test]
async fn sidecar_receive_timestamp_tracks_real_socket_and_clears_on_close() {
    let (client, server) = sidecar_pair().await;
    let initial = client.last_receive().expect("租约存活时应记录收包时刻");
    tokio::time::sleep(Duration::from_millis(20)).await;
    server
        .connection()
        .send_datagram(bytes::Bytes::from_static(b"renew"))
        .unwrap();
    let datagram =
        tokio::time::timeout(Duration::from_secs(2), client.connection().read_datagram())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(datagram.as_ref(), b"renew");
    let renewed = client.last_receive().expect("读取收包后租约仍应存活");
    assert!(
        renewed > initial,
        "真实收包应推进时间戳: {initial:?} -> {renewed:?}"
    );
    tokio::join!(client.close(b"done"), server.close(b"done"));
    assert!(client.last_receive().is_none());
    assert!(server.last_receive().is_none());
}
