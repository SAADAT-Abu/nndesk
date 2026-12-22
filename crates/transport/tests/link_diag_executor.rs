//! End-to-end integration tests of the 1.5s unobtrusive two-way link diagnostics executor
//! (`xorshift64` compression-resistant up/down speed test + `LinkDiagReport`).
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::ports::transport::{PeerTransport, TransportEndpoint};
use nndesk_domain::{LinkPathMode, NatTopologyKind, PeerNetEnvSnapshot, diagnose_link};
use nndesk_transport::{
    DiagProbeRouter, EndpointConfig, IrohTransportEndpoint, LinkDiagExecConfig,
    build_diag_probe_response, build_peer_address_from_endpoint, run_live_session_diagnostics,
    run_standalone_link_diagnostics,
};

/// Verifies that on a real two-sided `IrohTransportEndpoint` loopback session the 1.5s unobtrusive
/// two-way link diagnostics executor:
/// - completes the three measurement stages of RTT/jitter, `xorshift64` upload burst and download
///   burst strictly within the 1.5s budget;
/// - produces real non-zero up/down throughput (Mbps) and the remote `PeerNetEnvSnapshot`, closing
///   the loop seamlessly with the domain layer's `diagnose_link`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_disruptive_bidirectional_diagnostics_completes_within_budget_and_feeds_domain_engine()
{
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("bind host");
    let client_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("bind client");

    let host_target = build_peer_address_from_endpoint(&host_ep.current_endpoint().expect("raw"))
        .expect("host peer address");

    let host_task = tokio::spawn(async move {
        let host_peer = host_ep.accept_peer().await.expect("host accept");
        let host_env = PeerNetEnvSnapshot {
            nat_kind: NatTopologyKind::Symmetric,
            has_global_ipv6: false,
            tun_interface: Some("Mihomo (198.18.0.1)".to_owned()),
            proxy_detected: true,
            hw_encode: true,
            capture_backend: "dxgi".to_owned(),
            missing_permissions: Vec::new(),
        };
        while let Ok(Some(msg)) = host_peer.recv_control().await {
            if let nndesk_protocol::ControlMessage::DiagProbeRequest {
                probe_id,
                client_send_us,
                echo_bytes,
                ..
            } = msg
            {
                let resp = build_diag_probe_response(
                    probe_id,
                    client_send_us,
                    echo_bytes,
                    host_env.clone(),
                );
                let _ = host_peer.send_control(&resp).await;
            }
        }
        (host_ep, host_peer)
    });

    let client_peer: Arc<dyn PeerTransport> = Arc::new(
        client_ep
            .connect_peer(host_target, Instant::now() + Duration::from_secs(5))
            .await
            .expect("client connect"),
    );

    let cfg = LinkDiagExecConfig {
        total_budget: Duration::from_millis(1_500),
        rtt_probe_count: 5,
        rtt_probe_spacing: Duration::from_millis(10),
        uplink_chunks: 3,
        uplink_chunk_bytes: 32 * 1024,
        downlink_chunks: 3,
        downlink_chunk_bytes: 48 * 1024,
        local_env: Some(PeerNetEnvSnapshot {
            nat_kind: NatTopologyKind::Cone,
            has_global_ipv6: true,
            tun_interface: None,
            proxy_detected: false,
            hw_encode: true,
            capture_backend: "client".to_owned(),
            missing_permissions: Vec::new(),
        }),
        probe_local_stun: false,
        mdns_discovered_peer: false,
        peer_direct_addrs: Vec::new(),
    };

    let started = Instant::now();
    let report = run_standalone_link_diagnostics(Arc::clone(&client_peer), cfg.clone())
        .await
        .expect("standalone link diagnostics");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(1_500),
        "diagnostics must finish well within 1.5s budget, took {elapsed:?}"
    );
    assert_eq!(report.path_mode, LinkPathMode::Lan);
    assert!(report.rtt_avg_ms >= 1);
    assert!(
        report.uplink_mbps > 0.1,
        "uplink_mbps={}",
        report.uplink_mbps
    );
    assert!(
        report.downlink_mbps > 0.1,
        "downlink_mbps={}",
        report.downlink_mbps
    );
    assert_eq!(
        report.remote_env.tun_interface.as_deref(),
        Some("Mihomo (198.18.0.1)")
    );

    // Also verifies the reuse path of run_live_session_diagnostics + DiagProbeRouter for the case
    // with an existing control receive pump.
    let router = DiagProbeRouter::new();
    let pump_router = router.clone();
    let pump_peer = Arc::clone(&client_peer);
    let pump = tokio::spawn(async move {
        while let Ok(Some(msg)) = pump_peer.recv_control().await {
            let _ = pump_router.deliver_control_message(&msg);
        }
    });
    let live_report = run_live_session_diagnostics(client_peer.as_ref(), &router, cfg)
        .await
        .expect("live session diagnostics");
    assert!(live_report.uplink_mbps > 0.1 && live_report.downlink_mbps > 0.1);

    let verdict = diagnose_link(&live_report);
    assert!(
        !verdict.headline.is_empty() && !verdict.detail.is_empty(),
        "domain diagnose_link must produce non-empty diagnosis from assembled report"
    );

    pump.abort();
    let _ = client_peer
        .close("diag-done", Instant::now() + Duration::from_secs(1))
        .await;
    let (host_ep, _host_peer) = host_task.await.expect("host join");
    host_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown host");
    client_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown client");
}
