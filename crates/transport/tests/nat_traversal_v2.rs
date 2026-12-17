//! 确定性 NAT 模拟回归：快速锥形直探、预测步长、非对称生日统计、认证 peer-reflexive 与跨网信令。
//!
//! @author kongweiguang

#[path = "support/nat_sim.rs"]
mod nat_sim;

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use nat_sim::{Gateway, NatKind};
use nndesk_domain::{
    FilteringBehavior, MappingBehavior, NatProfile, PortAllocation, PunchRole, TraversalPlan,
    TraversalStrategy, plan_traversal, predicted_ports_for_peer,
};
use nndesk_protocol::PunchMode;
use nndesk_transport::{
    StunServerObservation, bind_resilient_udp_socket, classify_stun_topology,
    oob_punch_engine::{
        OobPunchConfig, OobPunchSuccess, PunchSchedule, execute_oob_punch_with_sender,
    },
    oob_punch_wire::build_birthday_target_ports,
    oob_quic_sidecar::{
        DirectQuicSidecar, EphemeralSidecarIdentity, generate_ephemeral_sidecar_identity,
        sidecar_transport_config,
    },
    quic_adapter::QuicConn,
};
use tokio::{net::UdpSocket, time::timeout};
use tokio_util::sync::CancellationToken;

async fn client_socket() -> UdpSocket {
    bind_resilient_udp_socket(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap()
}

fn identities() -> (EphemeralSidecarIdentity, EphemeralSidecarIdentity) {
    (
        generate_ephemeral_sidecar_identity().unwrap(),
        generate_ephemeral_sidecar_identity().unwrap(),
    )
}

fn config(
    nonce: u64,
    local: usize,
    remote: &Gateway,
    id: &EphemeralSidecarIdentity,
    peer_id: &EphemeralSidecarIdentity,
    mode: PunchMode,
) -> OobPunchConfig {
    OobPunchConfig {
        session_nonce: nonce,
        local_id: local.to_string(),
        remote_id: (1 - local).to_string(),
        local_cert_sha256: id.cert_sha256,
        remote_cert_sha256: peer_id.cert_sha256,
        mode,
        remote_candidates: vec![remote.advertised()],
        timeout: Duration::from_secs(2),
        max_packets_per_sec: 80,
        allow_loopback: true,
        ..Default::default()
    }
}

/// 完成真实打洞后的双向模拟 NAT 转发与 QUIC 证书握手。
async fn sidecar_roundtrip(
    left: Arc<Gateway>,
    right: Arc<Gateway>,
    punches: [OobPunchSuccess; 2],
    ids: (EphemeralSidecarIdentity, EphemeralSidecarIdentity),
    timeout_budget: Duration,
) -> Result<(), String> {
    let [client, server] = punches;
    let client_local = client.local_addr;
    let client_remote = client.remote_addr;
    let server_local = server.local_addr;
    let server_remote = server.remote_addr;
    let budget = timeout_budget;
    tokio::select! {
        _ = left.forward_loop(&right, client_local, client_remote) => unreachable!(),
        _ = right.forward_loop(&left, server_local, server_remote) => unreachable!(),
        result = async {
            let (client, server) = tokio::try_join!(
                DirectQuicSidecar::establish_client(
                    client,
                    &ids.0,
                    ids.1.cert_sha256,
                    sidecar_transport_config(),
                    budget,
                ),
                DirectQuicSidecar::establish_server(
                    server,
                    &ids.1,
                    ids.0.cert_sha256,
                    sidecar_transport_config(),
                    budget,
                )
            )
            .map_err(|err| err.to_string())?;
            let left = QuicConn::Noq(client.connection().clone());
            let right = QuicConn::Noq(server.connection().clone());
            let (mut send, mut recv) = left.open_bi().await.map_err(|e| e.to_string())?;
            send.write_all(b"nat-ok").await.map_err(|e| e.to_string())?;
            send.finish().map_err(|e| e.to_string())?;
            let (mut reply, mut request) = right.accept_bi().await.map_err(|e| e.to_string())?;
            let mut payload = [0_u8; 6];
            request.read_exact(&mut payload).await.map_err(|e| e.to_string())?;
            if &payload != b"nat-ok" {
                return Err("回显载荷错误".to_owned());
            }
            reply.write_all(b"ack").await.map_err(|e| e.to_string())?;
            reply.finish().map_err(|e| e.to_string())?;
            let mut ack = [0_u8; 3];
            recv.read_exact(&mut ack).await.map_err(|e| e.to_string())?;
            if &ack != b"ack" {
                return Err("确认载荷错误".to_owned());
            }
            tokio::join!(client.close(b"done"), server.close(b"done"));
            Ok::<(), String>(())
        } => result,
    }
}

async fn run_punch(
    left_gateway: Arc<Gateway>,
    right_gateway: Arc<Gateway>,
    left_sockets: Vec<UdpSocket>,
    right_sockets: Vec<UdpSocket>,
    left_cfg: OobPunchConfig,
    right_cfg: OobPunchConfig,
) -> (
    Result<OobPunchSuccess, nndesk_application::AppError>,
    Result<OobPunchSuccess, nndesk_application::AppError>,
) {
    let lg = left_gateway.clone();
    let rg = right_gateway.clone();
    let lg2 = left_gateway.clone();
    let rg2 = right_gateway.clone();
    tokio::join!(
        execute_oob_punch_with_sender(
            left_sockets,
            left_cfg,
            CancellationToken::new(),
            move |_index, source, bytes, dest| lg.send_sync(&rg, source, bytes, dest),
        ),
        execute_oob_punch_with_sender(
            right_sockets,
            right_cfg,
            CancellationToken::new(),
            move |_index, source, bytes, dest| rg2.send_sync(&lg2, source, bytes, dest),
        )
    )
}

/// Cone-to-Cone 走直接候选快速优先级（<1.5s），并通过真实侧车 QUIC 往返。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cone_to_cone_is_fast_and_completes_quic_handshake() {
    let left = Arc::new(Gateway::new(NatKind::Full, 1).await);
    let right = Arc::new(Gateway::new(NatKind::Full, 2).await);
    let ids = identities();
    let left_cfg = config(11, 0, &right, &ids.0, &ids.1, PunchMode::ConeDirect);
    let right_cfg = config(11, 1, &left, &ids.1, &ids.0, PunchMode::ConeDirect);
    let started = Instant::now();
    let (l, r) = run_punch(
        left.clone(),
        right.clone(),
        vec![client_socket().await],
        vec![client_socket().await],
        left_cfg,
        right_cfg,
    )
    .await;
    let (l, r) = (l.unwrap(), r.unwrap());
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1500),
        "圆锥直探耗时 {elapsed:?}"
    );
    assert_eq!(l.mode, PunchMode::ConeDirect);
    assert_eq!(r.mode, PunchMode::ConeDirect);
    timeout(
        Duration::from_secs(5),
        sidecar_roundtrip(left, right, [l, r], ids, Duration::from_secs(4)),
    )
    .await
    .unwrap()
    .unwrap();
}

/// 修正后的观测：只有异源一致才是 EIM；同 IP 多端口绝不升级为稳定端。
#[test]
fn stun_profile_separates_mapping_from_filtering_and_detects_jittered_strides() {
    let mapped = |port: u16| SocketAddr::from(([61, 183, 115, 203], port));
    let observations: Vec<StunServerObservation> = [40_000_u16, 40_002, 40_003, 40_006, 40_008]
        .into_iter()
        .enumerate()
        .map(|(index, port)| StunServerObservation {
            server_ip: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1 + index as u8)),
            mapped_addr: mapped(port),
        })
        .collect();
    let probe = classify_stun_topology(40_000, &observations);
    assert_eq!(probe.topology, nndesk_transport::StunNatTopology::Symmetric);
    assert_eq!(
        probe.mapping,
        MappingBehavior::AddressPortDependent,
        "同目的 IP 多端口不能伪装 EIM"
    );
    assert_eq!(probe.filtering, FilteringBehavior::Unknown);
    assert!(matches!(
        probe.allocation,
        PortAllocation::Sequential { stride: 2, .. }
    ));

    let observations: Vec<StunServerObservation> = [50_000_i32, 50_017, 50_031, 50_050, 50_063]
        .into_iter()
        .enumerate()
        .map(|(index, port)| StunServerObservation {
            server_ip: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11 + index as u8)),
            mapped_addr: mapped(port as u16),
        })
        .collect();
    let probe = classify_stun_topology(50_000, &observations);
    assert!(matches!(
        probe.allocation,
        PortAllocation::Sequential { stride: 16, .. }
    ));
    assert_eq!(probe.filtering, FilteringBehavior::Unknown);

    let singles = [
        StunServerObservation {
            server_ip: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 31)),
            mapped_addr: mapped(41_000),
        },
        StunServerObservation {
            server_ip: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 31)),
            mapped_addr: mapped(41_444),
        },
    ];
    let probe = classify_stun_topology(41_000, &singles);
    assert_eq!(probe.topology, nndesk_transport::StunNatTopology::Symmetric);
    assert_eq!(probe.mapping, MappingBehavior::AddressPortDependent);
    let one = classify_stun_topology(41_000, &singles[..1]);
    assert_eq!(one.topology, nndesk_transport::StunNatTopology::Unknown);
    assert!(!one.confirmed_cone);
    assert_eq!(one.mapping, MappingBehavior::Unknown);
    assert!(!one.to_cone_probe_result().unwrap().confirmed_cone);
}

/// EIM ↔ 可预测 APDM：真实串联网关 + 预测窗口 + QUIC 往返，覆盖 +2/+16 与 ±1/±2 抖动。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn predictable_apdm_strides_succeed_against_stable_eim() {
    for (case, stride, jitter) in [(0_u64, 2_i32, 1_u16), (1, 16, 2)] {
        let base = 40_000_u16 + case as u16 * 1000;
        let left = Arc::new(Gateway::new(NatKind::Full, 100 + case).await);
        let right = Arc::new(
            Gateway::new(
                NatKind::ApdmStride {
                    base,
                    stride,
                    jitter,
                },
                200 + case,
            )
            .await,
        );
        // 先占用模拟的 4 次 STUN 观测映射，再用分类器识别步长并形成预测窗口。
        right.reserve_observations(4);
        let observed: Vec<u16> = (0..4).map(|index| right.planned_port(index)).collect();
        let observations: Vec<StunServerObservation> = observed
            .iter()
            .enumerate()
            .map(|(index, port)| StunServerObservation {
                server_ip: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 101 + index as u8)),
                mapped_addr: SocketAddr::from(([61, 183, 115, 203], *port)),
            })
            .collect();
        let detected = classify_stun_topology(observed[0], &observations);
        assert_eq!(
            detected.port_stride,
            Some(stride),
            "case {case} ports={observed:?}"
        );
        let difficult_profile = NatProfile {
            mapping: MappingBehavior::AddressPortDependent,
            allocation: detected.allocation,
            observed_public_addrs: observed
                .iter()
                .map(|port| SocketAddr::new(IpAddr::V4(right.public_ip()), *port))
                .collect(),
            ipv4_udp_reachable: true,
            confidence: detected.confidence,
            ..Default::default()
        };
        let stable_profile = NatProfile {
            mapping: MappingBehavior::EndpointIndependent,
            allocation: PortAllocation::Preserved,
            observed_public_addrs: vec![left.advertised()],
            ipv4_udp_reachable: true,
            confidence: 90,
            ..Default::default()
        };
        let plan = plan_traversal(&stable_profile, &difficult_profile, 0);
        assert_eq!(plan.strategy, TraversalStrategy::PredictableStride);
        let predicted = predicted_ports_for_peer(&difficult_profile, 64, 2);
        assert!(!predicted.is_empty() && predicted.len() <= 64);

        let ids = identities();
        let mut left_cfg = config(
            300 + case,
            0,
            &right,
            &ids.0,
            &ids.1,
            PunchMode::LinearStride,
        );
        left_cfg.remote_candidates = vec![right.advertised()];
        left_cfg.plan = Some(plan.clone());
        left_cfg.role = Some(plan.role_for(true));
        left_cfg.remote_predicted_ports = predicted;
        left_cfg.remote_public_ipv4 = vec![right.public_ip()];
        left_cfg.timeout = Duration::from_millis(plan.duration_ms.into());

        let mut right_cfg = config(
            300 + case,
            1,
            &left,
            &ids.1,
            &ids.0,
            PunchMode::LinearStride,
        );
        right_cfg.remote_candidates = vec![left.advertised()];
        right_cfg.plan = Some(plan.clone());
        right_cfg.role = Some(plan.role_for(false));
        right_cfg.remote_public_ipv4 = vec![left.public_ip()];
        right_cfg.timeout = Duration::from_millis(plan.duration_ms.into());

        let right_sockets: Vec<UdpSocket> =
            futures_len(usize::from(plan.difficult_socket_count)).await;
        let (l, r) = run_punch(
            left.clone(),
            right.clone(),
            vec![client_socket().await],
            right_sockets,
            left_cfg,
            right_cfg,
        )
        .await;
        let (l, r) = (
            l.unwrap_or_else(|err| panic!("case {case} 稳定侧失败：{err}")),
            r.unwrap_or_else(|err| panic!("case {case} 困难侧失败：{err}")),
        );
        timeout(
            Duration::from_secs(5),
            sidecar_roundtrip(left, right, [l, r], ids, Duration::from_secs(4)),
        )
        .await
        .unwrap_or_else(|_| panic!("case {case} QUIC 握手超时"))
        .unwrap_or_else(|err| panic!("case {case} QUIC 握手失败：{err}"));
    }
}

async fn futures_len(count: usize) -> Vec<UdpSocket> {
    let mut sockets = Vec::with_capacity(count);
    for _ in 0..count {
        sockets.push(client_socket().await);
    }
    sockets
}

/// 认证的新来源可跨 IP 修复映射；错误 MAC 与未经挑战验证的源绝不被接受。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_peer_reflexive_alias_and_forgery_are_isolated() {
    let left = Arc::new(Gateway::new(NatKind::Full, 501).await);
    let right = Arc::new(Gateway::new(NatKind::Alias, 500).await);
    let ids = identities();
    let left_cfg = config(55, 0, &right, &ids.0, &ids.1, PunchMode::ConeDirect);
    let right_cfg = config(55, 1, &left, &ids.1, &ids.0, PunchMode::ConeDirect);
    let left_socket = client_socket().await;
    let left_internal = left_socket.local_addr().unwrap();
    let attacker = client_socket().await;
    let forged = nndesk_transport::oob_punch_wire::encode_punch_packet(
        nndesk_transport::oob_punch_wire::PunchKind::Ping,
        0x4001,
        55,
        &[9; 32],
    );
    attacker.send_to(&forged, left_internal).await.unwrap();
    let (l, r) = run_punch(
        left.clone(),
        right.clone(),
        vec![left_socket],
        vec![client_socket().await],
        left_cfg,
        right_cfg,
    )
    .await;
    let (l, r) = (l.unwrap(), r.unwrap());
    assert_eq!(l.remote_addr.ip(), IpAddr::V4(right.public_ip()));
    assert_eq!(r.remote_addr.ip(), IpAddr::V4(left.public_ip()));
    assert_ne!(right.advertised().ip(), IpAddr::V4(right.public_ip()));
    let mut buf = [0_u8; 32];
    assert_eq!(
        attacker.try_recv_from(&mut buf).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(l.remote_addr.port() != 0 && r.remote_addr.port() != 0);
}

/// 非对称生日调度：独立种子下稳定端猜测端口命中困难端池映射的统计成功率显著高于旧 0.4%。
#[test]
fn asymmetric_birthday_schedule_collision_rate_beats_legacy_baseline() {
    let trials = 512_u64;
    let mut collisions = 0_u64;
    for seed in 1..=trials {
        let difficult_ports = random_mapping_ports(seed, 96);
        let guesses = build_birthday_target_ports(seed ^ 0xa54f_f53a, 256);
        if guesses.iter().any(|port| difficult_ports.contains(port)) {
            collisions += 1;
        }
    }
    let rate = collisions as f64 / trials as f64;
    eprintln!(
        "非对称生日统计：种子={trials} 命中={collisions} 碰撞率={:.2}% 旧基线≈0.40%",
        rate * 100.0
    );
    assert!(
        rate > 0.10,
        "{trials} 种子碰撞率={:.2}%（{} / {}）；应显著高于旧约 0.4%",
        rate * 100.0,
        collisions,
        trials
    );
}

/// 困难端随机 APDM 映射端口推导，与真实网关分配同源分布。
fn random_mapping_ports(seed: u64, count: usize) -> Vec<u16> {
    (0..count)
        .map(|index| {
            let mut value = seed
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .wrapping_add((index as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9));
            value ^= value >> 30;
            value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            value ^= value >> 27;
            (1024 + (value % 64_512)) as u16
        })
        .collect()
}

/// 真实双端 NAT 模拟：随机 APDM 困难端 + 稳定 EIM 的有界生日策略可打洞并完成 QUIC 往返。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asymmetric_birthday_engine_succeeds_on_collision_seed() {
    let left = Arc::new(Gateway::new(NatKind::Full, 700).await);
    let right = Arc::new(Gateway::new(NatKind::ApdmRandom, 701).await);
    let right_ports: Vec<u16> = (1..=64).map(|index| right.planned_port(index)).collect();
    let mut selected = None;
    for nonce in 1..=100_000_u64 {
        let guesses = build_birthday_target_ports(nonce, 192);
        if let Some((position, port)) = guesses.iter().enumerate().find(|(position, port)| {
            right_ports
                .iter()
                .position(|planned| planned == *port)
                .is_some_and(|socket_index| *position >= socket_index)
        }) {
            selected = Some((nonce, position, port.to_owned()));
            break;
        }
    }
    let (nonce, position, port) = selected.expect("确定性种子应能命中可预测碰撞窗口");
    let stable_profile = NatProfile {
        mapping: MappingBehavior::EndpointIndependent,
        allocation: PortAllocation::Preserved,
        observed_public_addrs: vec![left.advertised()],
        ipv4_udp_reachable: true,
        confidence: 90,
        ..Default::default()
    };
    let difficult_profile = NatProfile {
        mapping: MappingBehavior::AddressPortDependent,
        allocation: PortAllocation::Randomized,
        observed_public_addrs: vec![right.advertised()],
        ipv4_udp_reachable: true,
        confidence: 60,
        ..Default::default()
    };
    let plan = plan_traversal(&stable_profile, &difficult_profile, 0);
    assert_eq!(plan.strategy, TraversalStrategy::AsymmetricBirthday);
    assert_eq!(plan.role_for(true), PunchRole::Stable);
    assert_eq!(plan.difficult_socket_count, 64);
    let ids = identities();
    let mut left_cfg = config(nonce, 0, &right, &ids.0, &ids.1, PunchMode::BirthdaySpray);
    left_cfg.plan = Some(plan.clone());
    left_cfg.role = Some(plan.role_for(true));
    left_cfg.remote_public_ipv4 = vec![right.public_ip()];
    left_cfg.timeout = Duration::from_millis(plan.duration_ms.into());
    left_cfg.max_packets_per_sec = u32::from(plan.max_packets_per_sec);
    let mut right_cfg = config(nonce, 1, &left, &ids.1, &ids.0, PunchMode::BirthdaySpray);
    right_cfg.plan = Some(plan.clone());
    right_cfg.role = Some(plan.role_for(false));
    right_cfg.remote_public_ipv4 = vec![left.public_ip()];
    right_cfg.timeout = Duration::from_millis(plan.duration_ms.into());
    right_cfg.max_packets_per_sec = u32::from(plan.max_packets_per_sec);
    let right_sockets = bind_many(plan.difficult_socket_count.into()).await;
    let started = Instant::now();
    let (l, r) = run_punch(
        left.clone(),
        right.clone(),
        vec![client_socket().await],
        right_sockets,
        left_cfg,
        right_cfg,
    )
    .await;
    let (l, r) = (
        l.unwrap_or_else(|err| panic!("稳定侧失败：{err}")),
        r.unwrap_or_else(|err| panic!("困难侧失败：{err}")),
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(4),
        "生日碰撞 seed={nonce} position={position} port={port} elapsed={elapsed:?}"
    );
    assert!(left.sent_count() > 0 && left.delivered_count() > 0);
    assert!(right.sent_count() > 0 && right.delivered_count() > 0);
    eprintln!(
        "非对称生日引擎：seed={nonce} 猜测位={position} 命中端口={port} 用时={}ms left_sent={} left_delivered={}",
        elapsed.as_millis(),
        left.sent_count(),
        left.delivered_count()
    );
    timeout(
        Duration::from_secs(5),
        sidecar_roundtrip(left, right, [l, r], ids, Duration::from_secs(4)),
    )
    .await
    .unwrap()
    .unwrap();
}

/// 过滤矩阵：地址限制与端口限制的 EIM 均能通过直接候选完成真实打洞与侧车绑定。
async fn bind_many(count: usize) -> Vec<UdpSocket> {
    let mut sockets = Vec::with_capacity(count);
    for _ in 0..count {
        sockets.push(client_socket().await);
    }
    sockets
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restricted_cone_filters_complete_direct_punch() {
    for (case, kinds) in [
        (NatKind::AddressRestricted, NatKind::AddressRestricted),
        (NatKind::PortRestricted, NatKind::PortRestricted),
        (NatKind::Full, NatKind::PortRestricted),
    ]
    .into_iter()
    .enumerate()
    {
        let left = Arc::new(Gateway::new(kinds.0, 800 + case as u64 * 2).await);
        let right = Arc::new(Gateway::new(kinds.1, 801 + case as u64 * 2).await);
        let ids = identities();
        let left_cfg = config(
            90 + case as u64,
            0,
            &right,
            &ids.0,
            &ids.1,
            PunchMode::ConeDirect,
        );
        let right_cfg = config(
            90 + case as u64,
            1,
            &left,
            &ids.1,
            &ids.0,
            PunchMode::ConeDirect,
        );
        let (l, r) = run_punch(
            left.clone(),
            right.clone(),
            vec![client_socket().await],
            vec![client_socket().await],
            left_cfg,
            right_cfg,
        )
        .await;
        assert!(l.is_ok() && r.is_ok(), "case {case}");
        let _adm = Gateway::new(NatKind::Adm, 900 + case as u64).await;
        assert_ne!(_adm.planned_port(1), 0);
    }
}

/// 调度器只对公网 IPv4 扩张；LAN/IPv6/环回默认不产生任何预测或生日扩张。
#[test]
fn scheduler_never_expands_lan_ipv6_or_loopback_without_opt_in() {
    let public_ip = IpAddr::V4(Ipv4Addr::new(61, 183, 115, 203));
    let lan_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20));
    let v6_ip = IpAddr::V6("240e::1".parse().unwrap());
    let mut config = OobPunchConfig {
        session_nonce: 7,
        local_id: "a".into(),
        remote_id: "b".into(),
        local_cert_sha256: [1; 32],
        remote_cert_sha256: [2; 32],
        mode: PunchMode::LinearStride,
        remote_candidates: vec![
            SocketAddr::new(lan_ip, 4000),
            SocketAddr::new(v6_ip, 4001),
            SocketAddr::new(public_ip, 4002),
        ],
        ..Default::default()
    };
    let schedule = PunchSchedule::new(&config, &[false]);
    assert!(
        schedule
            .sequence()
            .iter()
            .all(|(_, addr)| addr.port() >= 1024
                || addr.port() == 4000
                || addr.port() == 4001
                || addr.port() == 4002)
    );
    config.remote_public_ipv4 = vec![Ipv4Addr::new(61, 183, 115, 203)];
    config.plan = Some(TraversalPlan {
        strategy: TraversalStrategy::AsymmetricBirthday,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Difficult,
        stable_guess_count: 192,
        difficult_socket_count: 64,
        max_packets_per_sec: 60,
        duration_ms: 4000,
        max_predicted_targets: 0,
    });
    let schedule = PunchSchedule::new(&config, &[false]);
    let expanded: Vec<_> = schedule
        .sequence()
        .iter()
        .filter(|(_, addr)| addr.port() != 4000 && addr.port() != 4001 && addr.port() != 4002)
        .collect();
    assert!(!expanded.is_empty());
    assert!(
        expanded
            .iter()
            .all(|(_, addr)| addr.ip() == public_ip && addr.port() >= 1024)
    );
    assert!(expanded.len() <= 320);
}

/// 配置默认行为：低 TTL 预热关闭，速率与超时处于生产安全范围。
#[test]
fn punch_defaults_disable_unconditional_prewarm_and_bound_rate() {
    let config = OobPunchConfig::default();
    assert!(!config.enable_low_ttl_prewarm);
    assert!(config.max_packets_per_sec <= 80);
    assert_eq!(config.timeout, Duration::from_secs(3));
    assert_eq!(PunchSchedule::new(&config, &[]).sequence().len(), 0);
}

/// 双侧可预测对称 NAT（APDM + 严格端口过滤）必须按「一步一条映射」协同收敛。
///
/// 复现审计 P0-04：旧调度在预测步骤之前先向直连候选发包，每多一个目的地址就多消耗一条
/// NAT 顺手分配，使后续所有预测端口与对端预测整体错位，双方即使步长估计完美也会全部落空。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dual_predictable_apdm_converges_with_equal_and_unequal_strides() {
    for (case, stride_a, stride_b) in [(0_u64, 8_i32, 8_i32), (1, 8, 16)] {
        // 基址必须落在 Windows 临时端口（49152–65535）之外，否则模拟出口套接字可能与系统套接字冲突。
        let base_a = 40_000_u16 + case as u16 * 1_000;
        let base_b = 44_000_u16 + case as u16 * 1_000;
        let left = Arc::new(
            Gateway::new(
                NatKind::ApdmStride {
                    base: base_a,
                    stride: stride_a,
                    jitter: 0,
                },
                610 + case,
            )
            .await,
        );
        let right = Arc::new(
            Gateway::new(
                NatKind::ApdmStride {
                    base: base_b,
                    stride: stride_b,
                    jitter: 0,
                },
                620 + case,
            )
            .await,
        );
        // 用 4 次 STUN 观测作为预测锚点：下一次分配严格等于「最后观测 + 步长」。
        left.reserve_observations(4);
        right.reserve_observations(4);
        let left_profile = stride_profile(&left, stride_a);
        let right_profile = stride_profile(&right, stride_b);
        let plan = plan_traversal(&left_profile, &right_profile, 0);
        assert_eq!(
            plan.strategy,
            TraversalStrategy::DualPredictable,
            "双侧可预测必须选择协同预测策略"
        );

        let ids = identities();
        let mut left_cfg = config(
            700 + case,
            0,
            &right,
            &ids.0,
            &ids.1,
            PunchMode::LinearStride,
        );
        left_cfg.plan = Some(plan.clone());
        left_cfg.role = Some(plan.role_for(true));
        left_cfg.remote_predicted_ports = predicted_ports_for_peer(&right_profile, 64, 0);
        left_cfg.remote_public_ipv4 = vec![right.public_ip()];
        left_cfg.timeout = Duration::from_millis(plan.duration_ms.into());
        left_cfg.max_packets_per_sec = u32::from(plan.max_packets_per_sec);

        let mut right_cfg = config(
            700 + case,
            1,
            &left,
            &ids.1,
            &ids.0,
            PunchMode::LinearStride,
        );
        right_cfg.plan = Some(plan.clone());
        right_cfg.role = Some(plan.role_for(false));
        right_cfg.remote_predicted_ports = predicted_ports_for_peer(&left_profile, 64, 0);
        right_cfg.remote_public_ipv4 = vec![left.public_ip()];
        right_cfg.timeout = Duration::from_millis(plan.duration_ms.into());
        right_cfg.max_packets_per_sec = u32::from(plan.max_packets_per_sec);

        // 每条侧都按生产布局给两条 IPv4 套接字：第一条走预测序列，第二条留给直连候选。
        let (l, r) = run_punch(
            left.clone(),
            right.clone(),
            bind_many(2).await,
            bind_many(2).await,
            left_cfg,
            right_cfg,
        )
        .await;
        let (l, r) = (
            l.unwrap_or_else(|err| {
                panic!(
                    "case {case} 发起侧协同预测失败：{err}（left sent={} delivered={} · right sent={} delivered={}）",
                    left.sent_count(),
                    left.delivered_count(),
                    right.sent_count(),
                    right.delivered_count()
                )
            }),
            r.unwrap_or_else(|err| {
                panic!(
                    "case {case} 应答侧协同预测失败：{err}（left sent={} delivered={} · right sent={} delivered={}）",
                    left.sent_count(),
                    left.delivered_count(),
                    right.sent_count(),
                    right.delivered_count()
                )
            }),
        );
        timeout(
            Duration::from_secs(5),
            sidecar_roundtrip(left, right, [l, r], ids, Duration::from_secs(4)),
        )
        .await
        .unwrap_or_else(|_| panic!("case {case} QUIC 握手超时"))
        .unwrap_or_else(|err| panic!("case {case} QUIC 握手失败：{err}"));
    }
}

/// 以 4 次历史观测构造可预测 APDM 档案（与真实网关分配序号完全一致）。
fn stride_profile(gateway: &Gateway, stride: i32) -> NatProfile {
    NatProfile {
        mapping: MappingBehavior::AddressPortDependent,
        allocation: PortAllocation::Sequential {
            stride,
            confidence: 85,
            deviation: 0,
        },
        observed_public_addrs: (0..4)
            .map(|index| {
                SocketAddr::new(IpAddr::V4(gateway.public_ip()), gateway.planned_port(index))
            })
            .collect(),
        ipv4_udp_reachable: true,
        confidence: 85,
        ..Default::default()
    }
}

/// 提名 Pong 丢包时双方必须仍然收敛：失败方不得在发送单个未确认 Pong 后立刻离场
/// （pre-release 审计 P1-06）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nomination_pong_loss_still_converges_on_both_peers() {
    let left = Arc::new(Gateway::new(NatKind::Full, 910).await);
    let right = Arc::new(Gateway::new(NatKind::Full, 911).await);
    let ids = identities();
    let nonce = 912_u64;
    let left_cfg = config(nonce, 0, &right, &ids.0, &ids.1, PunchMode::ConeDirect);
    let right_cfg = config(nonce, 1, &left, &ids.1, &ids.0, PunchMode::ConeDirect);
    // 失败方 = local_id 较大的一侧；丢弃它发出的第一个提名 Pong，等价于单次下行丢包。
    let follower_is_left = left_cfg.local_id > left_cfg.remote_id;
    let key = nndesk_transport::oob_punch_wire::derive_punch_key(
        nonce,
        &left_cfg.local_id,
        &left_cfg.remote_id,
        &left_cfg.local_cert_sha256,
        &left_cfg.remote_cert_sha256,
    );
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dropped_left = dropped.clone();
    let dropped_right = dropped.clone();
    let lg = left.clone();
    let rg = right.clone();
    let rg2 = right.clone();
    let lg2 = left.clone();
    let (l, r) = tokio::join!(
        execute_oob_punch_with_sender(
            vec![client_socket().await],
            left_cfg,
            CancellationToken::new(),
            move |_index, source, bytes, dest| {
                if follower_is_left
                    && !dropped_left.swap(true, std::sync::atomic::Ordering::AcqRel)
                    && is_nominated_pong(bytes, nonce, &key)
                {
                    return Ok(bytes.len());
                }
                lg.send_sync(&rg, source, bytes, dest)
            },
        ),
        execute_oob_punch_with_sender(
            vec![client_socket().await],
            right_cfg,
            CancellationToken::new(),
            move |_index, source, bytes, dest| {
                if !follower_is_left
                    && !dropped_right.swap(true, std::sync::atomic::Ordering::AcqRel)
                    && is_nominated_pong(bytes, nonce, &key)
                {
                    return Ok(bytes.len());
                }
                rg2.send_sync(&lg2, source, bytes, dest)
            },
        )
    );
    let (l, r) = (
        l.unwrap_or_else(|err| panic!("发起侧打洞失败：{err}")),
        r.unwrap_or_else(|err| panic!("应答侧打洞失败：{err}")),
    );
    assert!(
        dropped.load(std::sync::atomic::Ordering::Acquire),
        "回归前提：必须真实丢弃过一个提名 Pong"
    );
    assert_eq!(l.remote_addr.ip(), IpAddr::V4(right.public_ip()));
    assert_eq!(r.remote_addr.ip(), IpAddr::V4(left.public_ip()));
    timeout(
        Duration::from_secs(5),
        sidecar_roundtrip(left, right, [l, r], ids, Duration::from_secs(4)),
    )
    .await
    .unwrap()
    .unwrap();
}

/// 判断报文是否为带提名标记的 Pong。
fn is_nominated_pong(bytes: &[u8], nonce: u64, key: &[u8; 32]) -> bool {
    use nndesk_transport::oob_punch_wire::{PunchKind, decode_punch_packet};
    decode_punch_packet(bytes, nonce, key)
        .is_some_and(|packet| packet.kind == PunchKind::Pong && packet.seq & 0x8000 != 0)
}
