//! Regression of hot updates and wire candidate budgets. @author kongweiguang
use super::*;

/// The same round reader must reflect hot updates of the endpoint maintainer and relay port.
#[tokio::test]
async fn rounds_read_current_endpoint_state() {
    let endpoint = crate::IrohTransportEndpoint::bind(crate::EndpointConfig::loopback())
        .await
        .unwrap();
    let context = RoundContext {
        local: String::new(),
        remote: String::new(),
        endpoint: endpoint.state.clone(),
        remote_nat: Default::default(),
        loopback: true,
    };
    let before = context.environment();
    let new_stun = "127.0.0.1:31478".parse().unwrap();
    {
        let mut active = endpoint.state.write().unwrap();
        active.relay_hint.stun_addrs = vec![new_stun];
        active.stun = crate::external_addr_maintainer::ExternalAddrMaintainer::new(
            &active.endpoint,
            StunTopologyProbe {
                port_stride: Some(7),
                ..Default::default()
            },
            &[],
            false,
        );
    }
    let after = context.environment();
    assert_ne!(before.stun, after.stun);
    assert_eq!(after.stun, [new_stun]);
    assert_eq!(after.cached.port_stride, Some(7));
}

/// After the IPv4 prediction slots are full, two IPv6 candidates with really bound ports should
/// still be announced.
#[test]
fn full_ipv4_predictions_reserve_ipv6() {
    let limit = nndesk_protocol::MAX_P2P_UPGRADE_CANDIDATES;
    let mut candidates = (0..limit)
        .map(|index| format!("192.0.2.1:{}", 4000 + index))
        .collect();
    append_ipv6(
        &mut candidates,
        &[
            "2606:4700::1".parse().unwrap(),
            "2606:4700::2".parse().unwrap(),
        ],
        5000,
    );
    assert_eq!(candidates.len(), limit);
    assert_eq!(
        &candidates[limit - 2..],
        ["[2606:4700::1]:5000", "[2606:4700::2]:5000"]
    );
}

/// The old protocol (no V2 plan) can only schedule single-socket guesses, and must not prebind the
/// 127 sockets of the birthday pool any more (audit P1-05).
#[test]
fn legacy_and_planned_socket_budgets_match_actual_scheduling() {
    assert_eq!(
        desired_extra_sockets(None, PunchRole::Stable),
        0,
        "旧协议稳定端只用一个 IPv4 套接字"
    );
    assert_eq!(
        desired_extra_sockets(None, PunchRole::Difficult),
        0,
        "旧协议根本没有困难端角色，不应额外扩张"
    );

    let birthday = TraversalPlan {
        strategy: TraversalStrategy::AsymmetricBirthday,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Difficult,
        stable_guess_count: 192,
        difficult_socket_count: 64,
        max_packets_per_sec: 60,
        duration_ms: 4_000,
        max_predicted_targets: 0,
    };
    assert_eq!(desired_extra_sockets(Some(&birthday), PunchRole::Stable), 0);
    assert_eq!(
        desired_extra_sockets(Some(&birthday), PunchRole::Difficult),
        63,
        "困难端按预算扩容到 64 条"
    );

    let dual = TraversalPlan {
        strategy: TraversalStrategy::DualPredictable,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        stable_guess_count: 64,
        difficult_socket_count: 1,
        max_packets_per_sec: 60,
        duration_ms: 1_400,
        max_predicted_targets: 64,
    };
    assert_eq!(
        desired_extra_sockets(Some(&dual), PunchRole::Stable),
        1,
        "双侧可预测需要一条备用套接字隔离直连候选"
    );
}
