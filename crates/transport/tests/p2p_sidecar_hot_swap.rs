//! 真实双端点与临时双向 TLS 直连的四平面交接回归。@author kongweiguang

use nndesk_application::ports::transport::{PeerConnectionStats, PeerTransport};
use nndesk_domain::P2pUpgradePhase;
use nndesk_protocol::{
    BulkChannelKind, BulkFrame, ControlMessage, DatagramPacket, FrameFlags, KNOWN_FEATURE_BITS,
    PortForwardFrame, VideoFrameHeader, WireVideoCodec,
};
use nndesk_transport::{EndpointConfig, IrohPeerTransport, IrohTransportEndpoint};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
#[path = "support/punch_proxy.rs"]
mod punch_proxy;

/// 显式模拟中继才能在环回环境测试热切换。
fn relay_fixture() -> EndpointConfig {
    let mut config = EndpointConfig::loopback();
    config.oob_timing.exercise_loopback_relay = true;
    config
}

/// 仿照组合根按真实主控制帧驱动协商，业务帧通过单一接收器观察顺序。
fn pump(
    peer: Arc<IrohPeerTransport>,
    proxy: Option<Arc<punch_proxy::PunchProxy>>,
) -> mpsc::Receiver<u64> {
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        while let Ok(Some(msg)) = peer.recv_control().await {
            match msg {
                ControlMessage::P2pUpgradeSignal(mut signal) => {
                    if let Some(proxy) = &proxy {
                        proxy.redirect(&mut signal);
                    }
                    peer.handle_p2p_upgrade_signal(signal);
                }
                ControlMessage::PeerCapabilitiesExt { feature_bits, .. } => {
                    peer.configure_p2p_upgrade(feature_bits)
                }
                ControlMessage::Ping { seq, .. } => {
                    if tx.send(seq).await.is_err() {
                        break;
                    }
                }
                ControlMessage::ClipboardUpdate(nndesk_protocol::ClipboardPayload::Text(text)) => {
                    assert_eq!(text.len(), 2 * 1024 * 1024);
                    tx.send(u64::from(text.as_bytes()[0])).await.unwrap();
                }
                _ => panic!("意外控制帧"),
            }
        }
    });
    rx
}

/// 保留两个真实端点直到断言完成，避免端点析构与被测链路竞争。
async fn peers() -> (
    IrohTransportEndpoint,
    IrohTransportEndpoint,
    Arc<IrohPeerTransport>,
    Arc<IrohPeerTransport>,
) {
    let host = IrohTransportEndpoint::bind(relay_fixture()).await.unwrap();
    let viewer = IrohTransportEndpoint::bind(relay_fixture()).await.unwrap();
    let (client, server) = tokio::join!(
        viewer.connect_peer(
            host.local_peer_address().unwrap(),
            Instant::now() + Duration::from_secs(4)
        ),
        host.accept_peer()
    );
    let client = Arc::new(client.unwrap());
    let server = Arc::new(server.unwrap());
    client.configure_p2p_upgrade(KNOWN_FEATURE_BITS);
    server.configure_p2p_upgrade(KNOWN_FEATURE_BITS);
    (host, viewer, client, server)
}

/// 截住应答方的切换栅栏，保证主动端的视频路径停在零代，随后实际读取回退首帧。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asymmetric_failback_delivers_epoch_two_on_primary() {
    let (_host, _viewer, client, server) = peers().await;
    let _server_rx = pump(server.clone(), None);
    let resets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = resets.clone();
    client.set_on_recv_stream_reset(Arc::new(move || {
        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }));
    tokio::time::timeout(Duration::from_secs(4), async {
        assert!(client.trigger_p2p_upgrade());
        while let Some(ControlMessage::P2pUpgradeSignal(signal)) =
            client.recv_control().await.unwrap()
        {
            if matches!(
                signal,
                nndesk_protocol::P2pUpgradeMessage::DirectSwitchReady { .. }
            ) {
                break;
            }
            client.handle_p2p_upgrade_signal(signal);
        }
        while server.p2p_upgrade_phase() != P2pUpgradePhase::UpgradedDirect {
            tokio::task::yield_now().await;
        }
        assert_eq!(client.p2p_upgrade_phase(), P2pUpgradePhase::Probing);
        assert!(server.close_direct_path());
        tokio::time::timeout(Duration::from_millis(10), async {
            while server.p2p_upgrade_phase() != P2pUpgradePhase::Cooldown {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("显式关闭应直接唤醒回退，不等待心跳");
        for seq in 2..=4 {
            video(&server, &client, seq).await;
        }
        assert_eq!(resets.load(std::sync::atomic::Ordering::Relaxed), 0);
        video(&client, &server, 1).await;
    })
    .await
    .unwrap();
    for peer in [&client, &server] {
        peer.close("done", Instant::now() + Duration::from_secs(2))
            .await
            .unwrap();
    }
}

/// 单帧超过直连流接收窗口，让两侧同时写入并逐批核实交付顺序及路径。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_control_drains_bidirectionally_under_flow_control() {
    let (_host, _viewer, client, server) = peers().await;
    let mut client_rx = pump(client.clone(), None);
    let mut server_rx = pump(server.clone(), None);
    tokio::time::timeout(Duration::from_secs(8), async {
        assert!(client.trigger_p2p_upgrade());
        while [client.p2p_upgrade_phase(), server.p2p_upgrade_phase()]
            != [P2pUpgradePhase::UpgradedDirect; 2]
        {
            tokio::task::yield_now().await;
        }
        for round in 0..4 {
            for seq in 0..2 {
                let byte = b'A' + 2 * round + seq;
                for (peer, offset) in [(&client, 0), (&server, 16)] {
                    let text = char::from(byte + offset)
                        .to_string()
                        .repeat(2 * 1024 * 1024);
                    assert!(peer.try_enqueue_control(ControlMessage::ClipboardUpdate(
                        nndesk_protocol::ClipboardPayload::Text(text)
                    )));
                }
            }
            for seq in 0..2 {
                let expected = u64::from(b'A' + 2 * round + seq);
                assert_eq!(client_rx.recv().await, Some(expected + 16));
                assert_eq!(server_rx.recv().await, Some(expected));
            }
            assert_eq!(
                [client.p2p_upgrade_phase(), server.p2p_upgrade_phase()],
                [P2pUpgradePhase::UpgradedDirect; 2]
            );
        }
    })
    .await
    .unwrap();
    for peer in [&client, &server] {
        peer.close("done", Instant::now() + Duration::from_secs(2))
            .await
            .unwrap();
    }
}

/// 每次接收后再开下一 GoP，保证前置流编号实际推进。
async fn video(sender: &IrohPeerTransport, receiver: &IrohPeerTransport, seq: u64) {
    let header = VideoFrameHeader::new(
        seq,
        seq,
        1,
        WireVideoCodec::Hevc,
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        1,
    );
    sender.send_video_frame(&header, &[17]).await.unwrap();
    assert_eq!(
        receiver.recv_video_frame().await.unwrap().unwrap().header,
        header
    );
}

/// 对每个阶段实收一个完整无序报文，避免只验证发送 API。
async fn datagram(sender: &IrohPeerTransport, receiver: &IrohPeerTransport, seq: u64) {
    let packet = DatagramPacket::TelemetryPing {
        seq,
        client_ts_us: 0,
    };
    sender.send_datagram(&packet).await.unwrap();
    assert_eq!(receiver.recv_datagram().await.unwrap(), Some(packet));
}

/// 在显式关闭前留下未确认控制帧，以连续序号验证重放去重与顺序。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_planes_survive_switch_and_direct_loss() {
    let host = IrohTransportEndpoint::bind(relay_fixture()).await.unwrap();
    let viewer = IrohTransportEndpoint::bind(relay_fixture()).await.unwrap();
    let (client, server) = tokio::join!(
        viewer.connect_peer(
            host.local_peer_address().unwrap(),
            Instant::now() + Duration::from_secs(4)
        ),
        host.accept_peer()
    );
    let client = Arc::new(client.unwrap());
    let server = Arc::new(server.unwrap());
    let mut received = pump(server.clone(), None);
    let _other = pump(client.clone(), None);
    tokio::time::timeout(Duration::from_secs(2), async {
        let caps = ControlMessage::PeerCapabilitiesExt {
            feature_bits: KNOWN_FEATURE_BITS,
            hw_encode: false,
            capture_backend: String::new(),
        };
        client.send_control(&caps).await.unwrap();
        server.send_control(&caps).await.unwrap();
        for seq in 0..8 {
            video(&client, &server, seq).await;
        }
        datagram(&client, &server, 0).await;
        let old = client
            .open_bulk_stream(BulkChannelKind::PortForward)
            .await
            .unwrap();
        let (_, old_rx) = server.accept_bulk_stream().await.unwrap().unwrap();
        client
            .send_control(&ControlMessage::Ping {
                seq: 0,
                client_ts_us: 0,
            })
            .await
            .unwrap();
        assert_eq!(received.recv().await, Some(0));
        assert!(client.trigger_p2p_upgrade());
        assert!(!client.trigger_p2p_upgrade());
        assert!(!server.trigger_p2p_upgrade());
        for seq in 1..=10 {
            assert!(client.try_enqueue_control(ControlMessage::Ping {
                seq,
                client_ts_us: 0
            }));
        }
        while [client.p2p_upgrade_phase(), server.p2p_upgrade_phase()]
            != [P2pUpgradePhase::UpgradedDirect; 2]
        {
            tokio::task::yield_now().await;
        }
        video(&client, &server, 8).await;
        datagram(&client, &server, 1).await;
        let frame = BulkFrame::PortForward(PortForwardFrame::Data {
            stream_id: 1,
            payload: vec![23],
        });
        old.send_frame(&frame).await.unwrap();
        old.close().await.unwrap();
        assert_eq!(old_rx.recv_frame().await.unwrap(), Some(frame.clone()));
        assert!(old_rx.recv_frame().await.unwrap().is_none());
        let direct = client
            .open_bulk_stream(BulkChannelKind::PortForward)
            .await
            .unwrap();
        let (_, direct_rx) = server.accept_bulk_stream().await.unwrap().unwrap();
        direct.send_frame(&frame).await.unwrap();
        assert_eq!(direct_rx.recv_frame().await.unwrap(), Some(frame.clone()));
        for seq in 11..21 {
            client
                .send_control(&ControlMessage::Ping {
                    seq,
                    client_ts_us: 0,
                })
                .await
                .unwrap();
        }
        let start = Instant::now();
        assert!(client.close_direct_path());
        while [client.p2p_upgrade_phase(), server.p2p_upgrade_phase()]
            .contains(&P2pUpgradePhase::UpgradedDirect)
        {
            tokio::task::yield_now().await;
        }
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_millis(250), "{elapsed:?}");
        println!("双方主动关闭回退 {elapsed:?}");
        assert!(direct.send_frame(&frame).await.is_err());
        client
            .send_control(&ControlMessage::Ping {
                seq: 21,
                client_ts_us: 0,
            })
            .await
            .unwrap();
        for seq in 1..=21 {
            assert_eq!(received.recv().await, Some(seq));
        }
        video(&client, &server, 9).await;
        datagram(&client, &server, 2).await;
    })
    .await
    .expect("四平面未在两秒内完成");
    let deadline = Instant::now() + Duration::from_secs(3);
    client.close("done", deadline).await.unwrap();
    server.close("done", deadline).await.unwrap();
}

/// 以底层选路为采样前提，避免把建连或回退时短暂的候选路径当成已恢复的主路径。
async fn selected_primary_stats(peer: &IrohPeerTransport) -> PeerConnectionStats {
    tokio::time::timeout(Duration::from_secs(2), async {
        let primary = peer.connection();
        while !primary.paths().iter().any(|path| path.is_selected()) {
            tokio::task::yield_now().await;
        }
        peer.stats()
    })
    .await
    .expect("主连接未在时限内选定路径")
}

/// 在环回隔离模式快速推进中继触发条件，直接丢弃线上 UDP 包测量静默故障检测时延。
/// 校验升级前、升级后和回退后的完整文案，防止泄露地址或在回退后残留升级状态。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn automatic_round_survives_silent_udp_blackhole() {
    let mut config = EndpointConfig::loopback();
    config.oob_timing.exercise_loopback_relay = true;
    config.oob_timing.initial_delay = Duration::from_millis(35);
    config.oob_timing.direct_heartbeat_interval = Duration::from_millis(15);
    config.oob_timing.direct_blackhole_timeout = Duration::from_millis(75);
    let relay = std::env::var("NNDESK_TEST_RELAY_URL").ok();
    if let Some(url) = &relay {
        config.relay_policy =
            nndesk_application::ports::transport::RelayPolicy::Custom(vec![url.clone()]);
        config.custom_relay_hint.set_qad_disabled(url);
        config.online_timeout = Duration::from_secs(3);
        config.strict_online_check = true;
    }
    let viewer = IrohTransportEndpoint::bind(config.clone()).await.unwrap();
    let host = IrohTransportEndpoint::bind(config).await.unwrap();
    let (client, server) = tokio::join!(
        viewer.connect_peer(
            host.local_peer_address().unwrap(),
            Instant::now() + Duration::from_secs(4)
        ),
        host.accept_peer()
    );
    let client = Arc::new(client.unwrap());
    let server = Arc::new(server.unwrap());
    let proxy = punch_proxy::PunchProxy::start().await;
    let initial = selected_primary_stats(&client).await;
    assert_eq!(initial.p2p_upgrade_phase, P2pUpgradePhase::Unavailable);
    if relay.is_some() {
        assert_eq!(initial.path_kind, nndesk_domain::TransportPathKind::Relay);
        assert_eq!(initial.p2p_diagnostics, "中继 · 原生路径");
    } else {
        assert_eq!(initial.p2p_diagnostics, "局域网直连 · 原生路径");
    }
    let _client_rx = pump(client.clone(), Some(proxy.clone()));
    let mut host_rx = pump(server.clone(), Some(proxy.clone()));
    client.configure_p2p_upgrade(KNOWN_FEATURE_BITS);
    server.configure_p2p_upgrade(KNOWN_FEATURE_BITS);
    tokio::time::timeout(Duration::from_secs(2), async {
        while [client.p2p_upgrade_phase(), server.p2p_upgrade_phase()]
            != [P2pUpgradePhase::UpgradedDirect; 2]
        {
            tokio::task::yield_now().await;
        }
        datagram(&client, &server, 4).await;
        let upgraded = client.stats();
        assert_eq!(upgraded.p2p_upgrade_phase, P2pUpgradePhase::UpgradedDirect);
        assert_eq!(
            upgraded.path_kind,
            nndesk_domain::TransportPathKind::DirectLan
        );
        assert_eq!(upgraded.p2p_diagnostics, "局域网直连 · P2P 升级路径");
        let start = Instant::now();
        proxy.blackhole();
        client
            .send_control(&ControlMessage::Ping {
                seq: 33,
                client_ts_us: 0,
            })
            .await
            .unwrap();
        while [client.p2p_upgrade_phase(), server.p2p_upgrade_phase()]
            .contains(&P2pUpgradePhase::UpgradedDirect)
        {
            tokio::task::yield_now().await;
        }
        let elapsed = start.elapsed();
        // `direct_blackhole_timeout = 75ms` + `direct_heartbeat_interval = 15ms`，
        // 在共享 CI Runner（Windows 15.6ms 时钟粒度 / macOS 虚拟化调度抖动）下双端收敛常见 100~130ms，
        // 250ms 预算与上方 `four_planes_survive_switch_and_direct_loss` 对齐且远低于 20s QUIC 空闲超时。
        assert!(elapsed < Duration::from_millis(250), "{elapsed:?}");
        println!("双向 UDP 黑洞回退 {elapsed:?}");
        let restored = selected_primary_stats(&client).await;
        assert_ne!(restored.p2p_upgrade_phase, P2pUpgradePhase::UpgradedDirect);
        assert_eq!(restored.path_kind, initial.path_kind);
        assert_eq!(restored.p2p_diagnostics, initial.p2p_diagnostics);
        proxy.resume();
        assert_eq!(host_rx.recv().await, Some(33));
        video(&client, &server, 2).await;
        datagram(&client, &server, 5).await;
    })
    .await
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    client.close("done", deadline).await.unwrap();
    server.close("done", deadline).await.unwrap();
    let _released = std::net::UdpSocket::bind(proxy.viewer_addr()).unwrap();
}
