//! 部署端通告和端点绑定之间的兼容性回归。@author kongweiguang

use nndesk_application::ports::transport::{PeerTransport, RelayPolicy};
use nndesk_desktop::account_sync::extract_startup_custom_relay_hint;
use nndesk_desktop::server_client::ServerHealthResponse;
use serde_json::json;

#[path = "../../transport/tests/support/punch_proxy.rs"]
mod punch_proxy;

/// 覆盖旧服缺省与双栈字面地址，防止使用中继 HTTP 端口代替 STUN 端口。
#[test]
fn advertised_ports_are_bound_to_the_relay_host() {
    for (url, host) in [
        ("https://192.0.2.1:9443", "192.0.2.1"),
        ("https://[2001:db8::7]:9443", "[2001:db8::7]"),
    ] {
        let mut health = json!({"status":"ok","version":"1","registration_mode":"open","embedded_relay_enabled":true,"relay_url":url});
        let old: ServerHealthResponse = serde_json::from_value(health.clone()).unwrap();
        assert_eq!(old.relay_stun_ports, None);
        health["relay_stun_ports"] = json!([3478, 3479]);
        let new: ServerHealthResponse = serde_json::from_value(health).unwrap();
        let stored=json!({"server_url":url,"username":"viewer","token":"fixture","relay_url":new.relay_url,"relay_stun_ports":new.relay_stun_ports}).to_string();
        let hint = extract_startup_custom_relay_hint(
            Some(&stored),
            &RelayPolicy::Custom(vec![url.into()]),
        );
        assert_eq!(
            hint.stun_addrs,
            [
                format!("{host}:3478").parse().unwrap(),
                format!("{host}:3479").parse().unwrap()
            ]
        );
    }
}

/// 使用桌面组合根的共享传输包装器与真实控制泵入口，覆盖能力握手先于媒体启动的情况。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn negotiated_signals_reach_both_session_roles() {
    exercise_closure(End::ForceRelay).await;
}

/// 生产配置必须允许短时断流后继续在同一 UDP 端口传送业务。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_gap_survives_and_close_releases_port() {
    exercise_closure(End::Close).await;
}

/// 加速配置用静默丢包验证看门狗，不能依赖显式关闭事件。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tight_watchdog_detects_silent_blackhole() {
    exercise_closure(End::Blackhole).await;
}

enum End {
    Close,
    ForceRelay,
    Blackhole,
}

/// 三种故障复用相同的真实端点、证书协商与 UDP 转发路径。
async fn exercise_closure(end: End) {
    use nndesk_desktop::{
        host_net_diag::build_host_peer_capabilities_ext, shared_peer::SharedPeerTransport,
    };
    use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    let mut config = EndpointConfig::loopback();
    config.oob_timing.exercise_loopback_relay = true;
    if matches!(end, End::Blackhole) {
        config.oob_timing.direct_heartbeat_interval = Duration::from_millis(15);
        config.oob_timing.direct_blackhole_timeout = Duration::from_millis(75);
    }
    let host = IrohTransportEndpoint::bind(config.clone()).await.unwrap();
    let viewer = IrohTransportEndpoint::bind(config).await.unwrap();
    let (viewer, host) = tokio::join!(
        viewer.connect_peer(
            host.local_peer_address().unwrap(),
            Instant::now() + Duration::from_secs(4)
        ),
        host.accept_peer()
    );
    let viewer = SharedPeerTransport::new(Arc::new(viewer.unwrap()));
    let host = SharedPeerTransport::new(Arc::new(host.unwrap()));
    let caps = build_host_peer_capabilities_ext(false, "test");
    assert_eq!(
        viewer.p2p_upgrade_phase(),
        nndesk_domain::P2pUpgradePhase::Unavailable
    );
    assert!(!viewer.trigger_p2p_upgrade());
    for (sender, receiver) in [(&viewer, &host), (&host, &viewer)] {
        sender.send_control(&caps).await.unwrap();
        assert!(!receiver.route_p2p_control(&receiver.recv_control().await.unwrap().unwrap()));
    }
    assert!(!host.trigger_p2p_upgrade());
    viewer.set_p2p_force_relay(true);
    assert!(!viewer.trigger_p2p_upgrade());
    viewer.set_p2p_force_relay(false);
    assert!(viewer.trigger_p2p_upgrade());
    let mut pumps = tokio::task::JoinSet::new();
    let proxy = punch_proxy::PunchProxy::start().await;
    for peer in [viewer.clone(), host.clone()] {
        let proxy = proxy.clone();
        pumps.spawn(async move {
            while let Ok(Some(mut msg)) = peer.recv_control().await {
                if let nndesk_protocol::ControlMessage::P2pUpgradeSignal(signal) = &mut msg {
                    proxy.redirect(signal);
                }
                assert!(peer.route_p2p_control(&msg));
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while [
            viewer.stats().p2p_upgrade_phase,
            host.stats().p2p_upgrade_phase,
        ] != [nndesk_domain::P2pUpgradePhase::UpgradedDirect; 2]
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    match end {
        End::ForceRelay => viewer.set_p2p_force_relay(true),
        End::Blackhole => proxy.blackhole(),
        End::Close => {
            proxy.blackhole();
            tokio::time::sleep(Duration::from_millis(150)).await;
            proxy.resume();
            let packet = nndesk_protocol::DatagramPacket::TelemetryPing {
                seq: 1,
                client_ts_us: 0,
            };
            viewer.send_datagram(&packet).await.unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), host.recv_datagram())
                    .await
                    .unwrap()
                    .unwrap(),
                Some(packet)
            );
            assert_eq!(
                [viewer.p2p_upgrade_phase(), host.p2p_upgrade_phase()],
                [nndesk_domain::P2pUpgradePhase::UpgradedDirect; 2]
            );
            viewer
                .close("done", Instant::now() + Duration::from_secs(2))
                .await
                .unwrap();
            let _released = std::net::UdpSocket::bind(proxy.viewer_addr()).unwrap();
        }
    }
    tokio::time::timeout(Duration::from_millis(250), async {
        while [viewer.p2p_upgrade_phase(), host.p2p_upgrade_phase()]
            .contains(&nndesk_domain::P2pUpgradePhase::UpgradedDirect)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

/// 纯 STUN 服务器（无 `relay_url`）的发现站点必须在 `DefaultN0` 下继续生效：
/// 旧实现一旦中继 URL 缺失就整体丢弃提示，自建 STUN 永远到不了传输层（审计 P0-02）。
#[test]
fn stun_only_server_discovery_survives_default_n0_without_relay_url() {
    let health: ServerHealthResponse = serde_json::from_value(json!({
        "status": "ok",
        "version": "0.1.27",
        "relay_url": null,
        "embedded_relay_enabled": false,
        "registration_mode": "open",
        "nat_discovery": {
            "version": 2,
            "stun_sites": [
                {"id": "edge", "host": "203.0.113.9", "ports": [3478, 3479], "supports_rfc5780": false}
            ],
            "qad": []
        }
    }))
    .expect("parse stun-only health");
    let stored = json!({
        "server_url": "https://dir.example",
        "username": "viewer",
        "token": "fixture",
        "relay_url": null,
        "nat_discovery": health.nat_discovery,
    })
    .to_string();

    let hint = extract_startup_custom_relay_hint(Some(&stored), &RelayPolicy::DefaultN0);
    assert_eq!(
        hint.stun_addrs,
        [
            "203.0.113.9:3478".parse().unwrap(),
            "203.0.113.9:3479".parse().unwrap()
        ],
        "纯 STUN 服务器在默认 N0 策略下也必须把站点交付端点"
    );
    assert!(
        hint.extra_root_certs_der.is_empty() && hint.qad_urls_needing_probe(&[]).is_empty(),
        "没有中继时不得携带任何中继级 QAD/证书提示"
    );

    // 纯局域网模式不探测 STUN，提示必须严格为空。
    assert_eq!(
        extract_startup_custom_relay_hint(Some(&stored), &RelayPolicy::Disabled),
        nndesk_transport::CustomRelayHint::default()
    );
}

/// 同一份发现信息里的逐中继 QAD 必须只作用于它通告的那条中继，且显式关闭不得被默认端口覆盖
/// （审计 P0-03 / P1-10）。
#[test]
fn per_relay_qad_is_scoped_and_explicit_disable_is_preserved() {
    let stored = json!({
        "server_url": "https://dir.example",
        "username": "viewer",
        "token": "fixture",
        "relay_url": "https://relay-a.example/relay",
        "nat_discovery": {
            "version": 2,
            "stun_sites": [],
            "qad": [
                {"relay_url": "https://relay-a.example/relay", "host": "relay-a.example", "port": 17842}
            ]
        }
    })
    .to_string();
    let policy = RelayPolicy::Custom(vec![
        "https://relay-a.example/relay".to_owned(),
        "https://relay-b.example/relay".to_owned(),
    ]);
    let hint = extract_startup_custom_relay_hint(Some(&stored), &policy);
    assert_eq!(
        hint.qad_state("https://relay-a.example/relay"),
        nndesk_transport::QadState::Configured {
            host: "relay-a.example".to_owned(),
            port: 17_842,
        }
    );
    assert_eq!(
        hint.qad_state("https://relay-b.example/relay"),
        nndesk_transport::QadState::Unknown,
        "另一条中继绝不能被邻居的 QAD 端口污染"
    );

    // v2 已声明、本条中继无 QAD 条目且无 legacy 端口 => 服务器显式关闭。
    let disabled = json!({
        "server_url": "https://dir.example",
        "username": "viewer",
        "token": "fixture",
        "relay_url": "https://relay-a.example/relay",
        "nat_discovery": {"version": 2, "stun_sites": [], "qad": []}
    })
    .to_string();
    let hint = extract_startup_custom_relay_hint(Some(&disabled), &policy);
    assert_eq!(
        hint.qad_state("https://relay-a.example/relay"),
        nndesk_transport::QadState::Disabled,
        "服务器显式关闭 QAD 时必须保留 Disabled 状态"
    );
}
