//! 旁路直连收包续期与失活截止时间的边界回归。@author kongweiguang

use super::*;
use crate::{
    oob_punch_engine::OobPunchSuccess,
    oob_quic_sidecar::{
        DirectQuicSidecar, generate_ephemeral_sidecar_identity, sidecar_transport_config,
    },
};
use nndesk_protocol::PunchMode;
use std::{net::UdpSocket, time::Duration};

/// 短阈值保持原值快速回退；从 500ms 起按 RTT 放宽，但始终不超过 4 秒。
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

/// 仅 QUIC 入站计数增长时续期；裸 UDP 计数不变、租约撤销和倒退时间均不得延长存活。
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

/// 失活判定在阈值前一瞬保持存活，到达阈值时刻立即失效。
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

/// 绑定一对真实回环 UDP 套接字并完成双向 TLS 握手，避免依赖宿主机真实网络。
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

/// 真实套接字收到 QUIC 报文后刷新收包时刻，关闭撤销租约后读取不到旧时间。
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
