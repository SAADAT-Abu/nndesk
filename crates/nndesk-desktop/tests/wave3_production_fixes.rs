//! Wave 3 桌面端三项真机手测缺陷根因回归测试：
//! 1. **Bug 2A (`SelfLoopbackPeerTransport`)**：生产态 `0.0.0.0:0`（仅上报网卡局域网 IP、无 `127.0.0.1`）自回环票据前置 `127.0.0.1:<port>` 并以 `bind_loopback_only: false` 毫秒级建链，失败提示绝不误报 `"当前已禁用公网中继"`；
//! 2. **Bug 2B (`我的设备` 自过滤 & 真实计算机名默认解析)**：`devices.sqlite` 残留本机 `EndpointId` 时在启动与刷新全路径严格过滤，默认 `"NNDesk-Host"` 自动解析为真实 OS 主机名且保留用户自定义设备名；
//! 3. **Bug 2C (`最近连接` 按节点公钥去重)**：同一节点不同临时端口的多枚 `nnd1:` 票据及裸 `EndpointId` 在保存与启动加载时均保序去重（保留最新首条）。
//!
//! @author kongweiguang

use std::{
    fs,
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    ControlMessage, ShareTicket, ShutdownDeadline,
    ports::{
        storage::{DeviceRepository, SettingsStore},
        transport::{PeerAddress, PeerTransport, RelayPolicy, TransportEndpoint},
    },
};
use nndesk_desktop::{
    desktop_prefs::{DesktopPrefsManager, deduplicate_recent_assist_targets},
    runtime::DesktopRuntime,
    shared_peer::{
        SelfLoopbackPeerTransport, build_self_loopback_target, detect_os_hostname,
        resolve_effective_device_name,
    },
};
use nndesk_domain::{Device, DeviceOs, EndpointIdentity};
use nndesk_infrastructure::{DataDirLayout, TomlSettingsStore};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};

#[test]
fn self_loopback_target_prepends_127_0_0_1_ahead_of_lan_ips_and_strips_relay() {
    let ep =
        EndpointIdentity::parse("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
            .expect("valid endpoint id");
    let ticket_target = PeerAddress {
        endpoint_id: ep.clone(),
        relay_url: Some("https://relay.example.com".to_owned()),
        direct_addrs: vec![
            "172.16.10.25:51066".to_owned(),
            "[fe80::1234]:51067".to_owned(),
        ],
    };
    let local_addr = PeerAddress {
        endpoint_id: ep,
        relay_url: Some("https://relay.example.com".to_owned()),
        direct_addrs: vec![
            "192.168.56.1:51066".to_owned(),
            "172.16.10.25:51066".to_owned(),
        ],
    };

    let rewritten = build_self_loopback_target(ticket_target, Some(local_addr));
    assert_eq!(rewritten.relay_url, None, "自回环连接必须剥离公网中继 URL");
    assert_eq!(
        rewritten.direct_addrs.first().map(String::as_str),
        Some("127.0.0.1:51066"),
        "必须将 127.0.0.1:<port> 置于候选地址首位：{:?}",
        rewritten.direct_addrs
    );
    assert!(
        rewritten.direct_addrs.iter().any(|a| a == "[::1]:51067"),
        "IPv6 监听端口应包含 [::1]:<port> 回环候选"
    );
    assert!(
        rewritten
            .direct_addrs
            .iter()
            .any(|a| a == "172.16.10.25:51066"),
        "原始局域网候选地址应保序保留在回环地址之后作为兜底"
    );
    let dup_count = rewritten
        .direct_addrs
        .iter()
        .filter(|a| a.as_str() == "172.16.10.25:51066")
        .count();
    assert_eq!(dup_count, 1, "重复候选地址必须去重");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_loopback_connects_fast_against_non_loopback_0_0_0_0_server_ticket() {
    let mut server_cfg = EndpointConfig::loopback();
    server_cfg.bind_loopback_only = false;
    server_cfg.relay_policy = RelayPolicy::Disabled;
    server_cfg.enable_mdns = false;
    server_cfg.online_timeout = Duration::ZERO;
    server_cfg.enable_domestic_stun_probe = false;

    let server = IrohTransportEndpoint::bind(server_cfg)
        .await
        .expect("bind 0.0.0.0:0 production-like endpoint");
    let server_addr = server
        .local_peer_address()
        .expect("read server peer address");

    // 模拟用户复制主控台生成的 `nnd1:` 分享码（其中 direct_addrs 仅含网卡 LAN IP，不含 127.0.0.1）。
    let encoded_ticket = ShareTicket {
        address: server_addr,
        device_name: Some("SelfHost".to_owned()),
        os: Some(DeviceOs::Windows),
    }
    .encode()
    .expect("encode share ticket");
    let parsed_ticket = ShareTicket::decode(&encoded_ticket).expect("decode share ticket");

    let (pong_seen_tx, pong_seen_rx) = tokio::sync::oneshot::channel::<()>();
    let (accept_res, connect_res) = tokio::join!(
        async {
            let peer = server.accept_peer().await.expect("accept loopback peer");
            let msg = peer
                .recv_control()
                .await
                .expect("recv ping")
                .expect("control frame");
            if let ControlMessage::Ping { seq, client_ts_us } = msg {
                peer.send_control(&ControlMessage::Pong {
                    seq,
                    client_ts_us,
                    host_rx_us: client_ts_us + 10,
                })
                .await
                .expect("send pong");
            } else {
                panic!("expected Ping, got {msg:?}");
            }
            // 等待客户端确认读到 Pong 后再释放服务端 peer，避免提前 Drop 触发 QUIC 关闭竞态导致客户端读到 None。
            let _ = pong_seen_rx.await;
        },
        async {
            let started = Instant::now();
            let deadline = started + Duration::from_secs(3);
            let (client_transport, _raw_peer) = SelfLoopbackPeerTransport::connect_to_local(
                &server,
                parsed_ticket.address,
                deadline,
            )
            .await
            .expect("self loopback connect should succeed via 127.0.0.1");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "本机自回环连接耗时异常偏慢：{:?}",
                started.elapsed()
            );
            client_transport
                .send_control(&ControlMessage::Ping {
                    seq: 7,
                    client_ts_us: 123_456,
                })
                .await
                .expect("client send ping");
            let reply = client_transport
                .recv_control()
                .await
                .expect("client recv pong")
                .expect("pong message");
            assert!(matches!(reply, ControlMessage::Pong { seq: 7, .. }));
            let _ = pong_seen_tx.send(());
            client_transport
                .close("test complete", Instant::now() + Duration::from_secs(2))
                .await
                .expect("close client loopback transport");
        }
    );
    let _ = (accept_res, connect_res);
    server
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await
        .expect("shutdown server");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_loopback_failure_message_never_blames_disabled_public_relay() {
    let server = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("bind loopback endpoint");
    let mut unreachable_target = server.local_peer_address().expect("local peer address");
    server
        .shutdown(Instant::now() + Duration::from_secs(1))
        .await
        .expect("shutdown server before connect");
    unreachable_target.direct_addrs = vec!["127.0.0.1:9".to_owned()];

    let err = match SelfLoopbackPeerTransport::connect_to_local(
        &server,
        unreachable_target,
        Instant::now() + Duration::from_millis(350),
    )
    .await
    {
        Ok(_) => panic!("connecting to closed self endpoint must fail"),
        Err(err) => err.to_string(),
    };
    assert!(
        err.contains("Failed to connect the local loopback session"),
        "错误信息应明确指出本机自回环失败：{err}"
    );
    assert!(
        !err.contains("当前已禁用公网中继"),
        "自回环失败严禁误报“当前已禁用公网中继”：{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_runtime_filters_self_device_and_resolves_real_hostname_while_preserving_custom() {
    assert_eq!(
        resolve_effective_device_name("办公室主力机"),
        "办公室主力机",
        "用户显式自定义的设备名称必须原样保留"
    );
    let resolved_default = resolve_effective_device_name("NNDesk-Host");
    if let Some(os_host) = detect_os_hostname() {
        assert_eq!(resolved_default, os_host);
    }

    let tmp = tempfile::tempdir().expect("create tempdir");
    let layout = DataDirLayout::from_root(tmp.path()).expect("create layout");

    let handle = tokio::runtime::Handle::current();
    let rt = DesktopRuntime::start(handle.clone(), layout.clone(), true)
        .await
        .expect("start desktop runtime");
    assert_eq!(
        rt.cached_settings().device_name,
        resolved_default,
        "首次启动默认 NNDesk-Host 应自动解析为本机真实计算机名"
    );

    let self_ep = rt.endpoint.local_endpoint_id();
    let remote_ep =
        EndpointIdentity::parse("fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210")
            .expect("valid remote endpoint");

    let stale_self = Device::new(
        "NNDesk-Host",
        self_ep.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("build stale self device");
    let remote_dev = Device::new(
        "远端开发工作站",
        remote_ep.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("build remote device");
    rt.device_repo
        .save_device(&stale_self)
        .await
        .expect("persist stale self device");
    rt.device_repo
        .save_device(&remote_dev)
        .await
        .expect("persist remote device");

    let bridge = rt.ui_bridge();
    let listed = tokio::task::spawn_blocking(move || bridge.devices())
        .await
        .expect("join devices call");
    assert_eq!(listed.len(), 1, "本机自身节点必须从「我的设备」中严格剔除");
    assert_eq!(listed[0].endpoint_id, remote_ep);
    assert_eq!(listed[0].name, "远端开发工作站");

    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3)))
        .await
        .expect("shutdown first runtime");

    // 写入自定义设备名后二次启动，验证：（1）启动初始加载同样剔除 SQLite 中的本机脏记录；（2）自定义设备名不被覆盖。
    let settings_store = TomlSettingsStore::from_layout(&layout);
    let mut custom = settings_store.load().await.expect("load settings");
    custom.device_name = "自定义控制台主机".to_owned();
    settings_store
        .save_if_revision_matches(&custom, custom.revision)
        .await
        .expect("save custom device name");

    let rt2 = DesktopRuntime::start(handle, layout, true)
        .await
        .expect("restart desktop runtime");
    assert_eq!(rt2.cached_settings().device_name, "自定义控制台主机");
    let startup_cached = rt2.cached_devices();
    assert_eq!(startup_cached.len(), 1);
    assert_eq!(startup_cached[0].endpoint_id, remote_ep);
    assert!(startup_cached.iter().all(|d| d.endpoint_id != self_ep));

    rt2.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3)))
        .await
        .expect("shutdown second runtime");
}

#[test]
fn recent_assist_targets_deduplicate_by_endpoint_identity_across_ports_on_save_and_load() {
    let ep_a =
        EndpointIdentity::parse("1111111111111111111111111111111111111111111111111111111111111111")
            .expect("ep_a");
    let ep_b =
        EndpointIdentity::parse("2222222222222222222222222222222222222222222222222222222222222222")
            .expect("ep_b");

    let ticket_a_old = ShareTicket {
        address: PeerAddress {
            endpoint_id: ep_a.clone(),
            relay_url: None,
            direct_addrs: vec!["172.16.1.10:51066".to_owned()],
        },
        device_name: Some("Peer-A".to_owned()),
        os: Some(DeviceOs::Windows),
    }
    .encode()
    .expect("encode ticket_a_old");

    let ticket_a_new = ShareTicket {
        address: PeerAddress {
            endpoint_id: ep_a.clone(),
            relay_url: None,
            direct_addrs: vec!["172.16.1.10:65356".to_owned()],
        },
        device_name: Some("Peer-A".to_owned()),
        os: Some(DeviceOs::Windows),
    }
    .encode()
    .expect("encode ticket_a_new");

    let ticket_b = ShareTicket {
        address: PeerAddress {
            endpoint_id: ep_b,
            relay_url: None,
            direct_addrs: vec!["172.16.1.20:52000".to_owned()],
        },
        device_name: Some("Peer-B".to_owned()),
        os: Some(DeviceOs::MacOs),
    }
    .encode()
    .expect("encode ticket_b");

    let deduped = deduplicate_recent_assist_targets(vec![
        ticket_a_new.clone(),
        ticket_b.clone(),
        ticket_a_old.clone(),
        ep_a.as_str().to_owned(),
    ]);
    assert_eq!(
        deduped,
        vec![ticket_a_new.clone(), ticket_b.clone()],
        "同一 EndpointId 的新旧端口票据与裸 ID 必须保序去重并保留首条最新记录"
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let prefs = DesktopPrefsManager::load_with_isolation(tmp.path(), true);
    prefs
        .save_recent_assist_targets(vec![
            ticket_a_new.clone(),
            ticket_a_old.clone(),
            ticket_b.clone(),
        ])
        .expect("save recent assist targets");
    assert_eq!(
        prefs.recent_assist_targets(),
        vec![ticket_a_new, ticket_b.clone()]
    );

    // 模拟旧版本遗留磁盘 JSON 含重复节点不同端口票据，验证启动加载自动去重清洗。
    let raw_legacy = serde_json::to_vec(&vec![
        ticket_a_old.clone(),
        format!("  {}  ", ep_a.as_str()),
        ticket_b.clone(),
    ])
    .expect("serialize legacy json");
    fs::write(tmp.path().join("recent_assist.json"), raw_legacy)
        .expect("write legacy recent_assist.json");

    let reloaded = DesktopPrefsManager::load_with_isolation(tmp.path(), true);
    assert_eq!(
        reloaded.recent_assist_targets(),
        vec![ticket_a_old, ticket_b]
    );
}
