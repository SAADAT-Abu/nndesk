//! Verifies the safety boundaries of split exits, sequential mappings, Windows single-target ICMP
//! errors and periodic announcements.
//!
//! @author kongweiguang

use nndesk_domain::{MappingBehavior, PortAllocation};
use nndesk_transport::{
    StunNatTopology, StunServerObservation, StunTopologyProbe, classify_stun_topology,
    external_addr_maintainer::{
        run_external_addr_maintainer, run_external_addr_maintainer_tracked,
    },
    probe_stun_on_socket, probe_stun_on_socket_with_extra,
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

/// Uses a separate server for each observation, so same-source dedup cannot hide exit divergence.
fn classify(ports: &[u16], outlier: bool) -> StunTopologyProbe {
    let mut samples: Vec<_> = ports
        .iter()
        .enumerate()
        .map(|(index, port)| StunServerObservation {
            server_ip: Ipv4Addr::new(127, 0, 0, 1 + index as u8).into(),
            mapped_addr: SocketAddr::from(([61, 183, 115, 203], *port)),
        })
        .collect();
    if outlier {
        samples.push(StunServerObservation {
            server_ip: Ipv4Addr::new(1, 1, 1, 1).into(),
            mapped_addr: "209.95.133.75:13301".parse().unwrap(),
        });
    }
    classify_stun_topology(45000, &samples)
}

/// Domestic distinct-source consensus comes first, and a single translated mapping can still
/// provide a candidate for the original socket.
#[test]
fn split_route_consensus_survives_overseas_outlier() {
    let probe = classify(&[59781, 59781], true);
    let addr = "61.183.115.203:59781".parse().unwrap();
    assert_eq!(probe.topology, StunNatTopology::Cone);
    assert!(probe.confirmed_cone);
    assert_eq!(probe.external_addr, Some(addr));
    assert_eq!(probe.predicted_external_addrs(), vec![addr]);
    let mut mixed = probe.observations;
    mixed.push(StunServerObservation {
        server_ip: Ipv4Addr::new(1, 0, 0, 1).into(),
        mapped_addr: "209.95.133.75:13309".parse().unwrap(),
    });
    assert_eq!(
        classify_stun_topology(45000, &mixed).predicted_external_addrs(),
        vec![addr]
    );
    let single = classify(&[59781], false);
    assert!(!single.port_preserved && !single.confirmed_cone);
    assert_eq!(single.to_cone_probe_result().unwrap().external_addr, addr);
}

/// Positive and negative steps are based on the last packet sent; mixed exits, nonlinear and
/// out-of-range ports cannot produce fake candidates.
#[test]
fn symmetric_predictions_require_consistent_small_deltas() {
    for (ports, stride, expected) in [
        ([42, 43, 44], 1, vec![44, 45, 46]),
        ([42, 44, 46], 2, vec![46, 48, 50]),
        ([44, 43, 42], -1, vec![42, 41, 40]),
        ([3, 2, 1], -1, vec![1]),
        ([65532, 65533, 65534], 1, vec![65534, 65535]),
    ] {
        let probe = classify(&ports, false);
        assert_eq!(probe.topology, StunNatTopology::Symmetric);
        assert_eq!(probe.port_stride, Some(stride));
        assert_eq!(
            probe.predicted_external_addrs(),
            expected
                .into_iter()
                .map(|port| SocketAddr::from(([61, 183, 115, 203], port)))
                .collect::<Vec<_>>()
        );
    }
    for probe in [
        classify(&[40, 42, 43], false),
        classify(&[40, 50], false),
        classify(&[40, 41], true),
    ] {
        assert_eq!(probe.port_stride, None);
        assert!(probe.predicted_external_addrs().is_empty());
    }
}

/// Two ports share one IP and respond in reverse order on purpose, verifying the step uses send
/// order rather than reply order.
#[tokio::test]
async fn custom_dual_port_keeps_send_order_and_ignores_duplicate_target() {
    let first = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let second = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let targets = [
        first.local_addr().unwrap(),
        second.local_addr().unwrap(),
        first.local_addr().unwrap(),
    ];
    let responder = async {
        for (socket, port) in [(&second, 41002_u16), (&first, 41000_u16)] {
            let mut packet = [0_u8; 32];
            let (_, source) = socket.recv_from(&mut packet).await.unwrap();
            packet[..4].copy_from_slice(&[1, 1, 0, 12]);
            packet[20..].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0, 0, 61, 183, 115, 203]);
            packet[26..28].copy_from_slice(&port.to_be_bytes());
            socket.send_to(&packet, source).await.unwrap();
        }
    };
    let (probe, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            probe_stun_on_socket_with_extra(&client, &[], &targets),
            responder
        )
    })
    .await
    .unwrap();
    assert_eq!(probe.observations.len(), 2);
    assert_eq!(probe.port_stride, Some(2));
    assert_eq!(probe.external_addr.unwrap().port(), 41002);
}

/// Enables Windows ICMP error reporting explicitly, so the test really covers a caller passing a
/// socket without the resilience options configured.
#[cfg(windows)]
fn enable_reset(socket: &UdpSocket) {
    use std::{os::windows::io::AsRawSocket, ptr};
    use windows_sys::Win32::Networking::WinSock::{SIO_UDP_CONNRESET, WSAIoctl};
    let enabled = 1_i32;
    let mut returned = 0;
    assert_eq!(
        unsafe {
            WSAIoctl(
                socket.as_raw_socket() as _,
                SIO_UDP_CONNRESET,
                ptr::from_ref(&enabled).cast(),
                size_of_val(&enabled) as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
                None,
            )
        },
        0
    );
}

/// First send to a closed port, then let the same client receive a valid transaction; a single bad
/// target cannot end the whole probe round.
#[tokio::test]
async fn closed_loopback_target_does_not_hide_valid_reply() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server.local_addr().unwrap().to_string();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    #[cfg(windows)]
    enable_reset(&client);
    let closed = UdpSocket::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    client.send_to(b"icmp", closed).await.unwrap();
    let responder = async {
        let mut bytes = [0_u8; 32];
        let (_, peer) = server.recv_from(&mut bytes).await.unwrap();
        bytes[..4].copy_from_slice(&[1, 1, 0, 12]);
        bytes[20..].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0x12, 0x34, 61, 183, 115, 203]);
        server.send_to(&bytes, peer).await.unwrap();
    };
    let servers = [server_addr.as_str()];
    let (probe, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(probe_stun_on_socket(&client, &servers), responder)
    })
    .await
    .unwrap();
    assert_eq!(
        probe.external_addr,
        Some(SocketAddr::from(([61, 183, 115, 203], 0x1234)))
    );
}

/// Real Iroh endpoint: observations from temporary sockets never inject new mappings, and stale
/// announcements are removed and cancellation stopped only when the real public IP changes.
#[tokio::test]
async fn maintainer_never_synthesizes_ephemeral_mapping_and_removes_stale_on_change() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .bind()
        .await
        .unwrap();
    let bound = endpoint.bound_sockets()[0].port();
    let initial = classify_stun_topology(
        bound,
        &[StunServerObservation {
            server_ip: Ipv4Addr::LOCALHOST.into(),
            mapped_addr: SocketAddr::from(([61, 183, 115, 203], bound)),
        }],
    );
    let old = initial.external_addr.unwrap();
    endpoint.add_external_addr(old).await;
    let (cache, mut observer) = watch::channel(initial);
    let cancel = CancellationToken::new();
    let (submit, samples) = mpsc::channel(1);
    let samples = std::sync::Arc::new(tokio::sync::Mutex::new(samples));
    let (started, mut starts) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_external_addr_maintainer(
        endpoint.clone(),
        cache,
        Duration::from_millis(1),
        cancel.clone(),
        move || {
            let samples = samples.clone();
            started.send(()).unwrap();
            async move { samples.lock().await.recv().await.unwrap() }
        },
    ));
    let rotated_ip = Ipv4Addr::new(61, 183, 115, 204);
    let rotated = SocketAddr::new(rotated_ip.into(), bound);
    let ephemeral_port = if bound == 49000 { 49001 } else { 49000 };
    for (sample_index, (mapped, preserved)) in [
        (SocketAddr::new(rotated_ip.into(), ephemeral_port), true),
        ("209.95.133.75:13301".parse().unwrap(), false),
    ]
    .into_iter()
    .enumerate()
    {
        timeout(Duration::from_secs(2), starts.recv())
            .await
            .unwrap()
            .unwrap();
        let probe = classify_stun_topology(
            ephemeral_port,
            &[StunServerObservation {
                server_ip: Ipv4Addr::LOCALHOST.into(),
                mapped_addr: mapped,
            }],
        );
        assert_eq!(probe.port_preserved, preserved);
        submit.send(probe.clone()).await.unwrap();
        timeout(Duration::from_secs(2), observer.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*observer.borrow_and_update(), probe);
        // A new IP/port from a temporary observation socket is never synthesized into a transport
        // candidate.
        assert!(!endpoint.remove_external_addr(&mapped).await);
        assert!(!endpoint.remove_external_addr(&rotated).await);
        if sample_index == 0 {
            // After the real public IP changes, the old same-socket candidate is invalid and
            // removed.
            assert!(!endpoint.remove_external_addr(&old).await);
        }
    }
    timeout(Duration::from_secs(2), starts.recv())
        .await
        .unwrap()
        .unwrap();
    cancel.cancel();
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(observer.changed().await.is_err());
    endpoint.close().await;
}

/// When the real public IP changes the generation increments to trigger immediate session
/// maintenance, while repeating the same address does not jitter.
#[tokio::test]
async fn maintainer_generation_triggers_on_public_ip_change_only() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .bind()
        .await
        .unwrap();
    let bound = endpoint.bound_sockets()[0].port();
    let initial = classify_stun_topology(
        bound,
        &[StunServerObservation {
            server_ip: Ipv4Addr::LOCALHOST.into(),
            mapped_addr: SocketAddr::from(([61, 183, 115, 203], bound)),
        }],
    );
    let (cache_tx, _cache_rx) = watch::channel(initial);
    let (generation_tx, mut generation_rx) = watch::channel(0_u64);
    let cancel = CancellationToken::new();
    let (submit, samples) = mpsc::channel(1);
    let samples = std::sync::Arc::new(tokio::sync::Mutex::new(samples));
    let (started, mut starts) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_external_addr_maintainer_tracked(
        endpoint.clone(),
        cache_tx,
        generation_tx,
        Duration::from_millis(1),
        cancel.clone(),
        move || {
            let samples = samples.clone();
            started.send(()).unwrap();
            async move { samples.lock().await.recv().await.unwrap() }
        },
    ));
    timeout(Duration::from_secs(2), starts.recv())
        .await
        .unwrap()
        .unwrap();
    let rotated_ip = Ipv4Addr::new(61, 183, 115, 204);
    let rotated = classify_stun_topology(
        bound,
        &[StunServerObservation {
            server_ip: Ipv4Addr::LOCALHOST.into(),
            mapped_addr: SocketAddr::new(rotated_ip.into(), bound),
        }],
    );
    submit.send(rotated.clone()).await.unwrap();
    timeout(Duration::from_secs(2), generation_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*generation_rx.borrow_and_update(), 1);
    // Submitting the same public IP in the next round must not keep incrementing the generation and
    // cause maintenance retry jitter.
    timeout(Duration::from_secs(2), starts.recv())
        .await
        .unwrap()
        .unwrap();
    submit.send(rotated).await.unwrap();
    timeout(Duration::from_secs(2), starts.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*generation_rx.borrow_and_update(), 1);
    cancel.cancel();
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    endpoint.close().await;
}

/// When a single self-hosted dual-port STUN echoes **exactly the same** external IP:port on both
/// ports, it must never be judged symmetric NAT.
///
/// The old implementation fell into Symmetric + Randomized just from
/// `observations.len() >= 2 && single_external_ip`,
/// mislabelling a stable NAT as address and port dependent and making both sides pick
/// `RelayMaintenance` (pre-release audit P1-01).
#[test]
fn identical_mapping_from_one_dual_port_stun_site_stays_unknown() {
    let mapped: SocketAddr = "61.183.115.203:40400".parse().unwrap();
    let dual_port = [
        StunServerObservation {
            server_ip: Ipv4Addr::new(203, 0, 113, 7).into(),
            mapped_addr: mapped,
        },
        StunServerObservation {
            server_ip: Ipv4Addr::new(203, 0, 113, 7).into(),
            mapped_addr: mapped,
        },
    ];
    let probe = classify_stun_topology(40400, &dual_port);
    assert_eq!(probe.topology, StunNatTopology::Unknown);
    assert_eq!(probe.mapping, MappingBehavior::Unknown);
    assert_eq!(probe.allocation, PortAllocation::Unknown);
    assert!(!probe.confirmed_cone);
    assert_eq!(
        probe.external_addr,
        Some(mapped),
        "仍须保留实测 Reflexive 候选，走谨慎直连优先"
    );
    assert!(
        probe.predicted_external_addrs().is_empty(),
        "没有分歧证据时不得生成端口预测"
    );

    // Same external IP but the ports really diverge: this is APDM evidence and should still be
    // judged symmetric.
    let diverging = [
        StunServerObservation {
            server_ip: Ipv4Addr::new(203, 0, 113, 7).into(),
            mapped_addr: mapped,
        },
        StunServerObservation {
            server_ip: Ipv4Addr::new(203, 0, 113, 7).into(),
            mapped_addr: "61.183.115.203:40408".parse().unwrap(),
        },
    ];
    let probe = classify_stun_topology(40400, &diverging);
    assert_eq!(probe.topology, StunNatTopology::Symmetric);
    assert_eq!(probe.mapping, MappingBehavior::AddressPortDependent);
}
