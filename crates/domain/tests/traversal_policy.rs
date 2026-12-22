//! Regression for deterministic budgets, roles and fast-path priority from two-ended observations
//! to the plan.
//!
//! @author kongweiguang

use nndesk_domain::{
    MappingBehavior, NatProfile, PortAllocation, PunchRole, TraversalStrategy, plan_traversal,
    predicted_ports_for_peer,
};
use std::net::SocketAddr;

fn profile(
    mapping: MappingBehavior,
    allocation: PortAllocation,
    observed: Vec<SocketAddr>,
) -> NatProfile {
    NatProfile {
        mapping,
        allocation,
        observed_public_addrs: observed,
        ipv4_udp_reachable: true,
        confidence: 80,
        ..Default::default()
    }
}

/// Stable/hard sides are decided only by the exchanged observations, and the birthday budget grows
/// boundedly with the failure tier.
#[test]
fn asymmetric_birthday_roles_and_budgets_are_bounded() {
    let stable = profile(
        MappingBehavior::EndpointIndependent,
        PortAllocation::Preserved,
        vec!["61.183.115.203:40000".parse().unwrap()],
    );
    let difficult = profile(
        MappingBehavior::AddressPortDependent,
        PortAllocation::Randomized,
        vec!["61.183.115.204:50000".parse().unwrap()],
    );
    for (attempt, guesses, sockets, pps, duration) in [
        (0, 192, 64, 60, 4000),
        (1, 256, 64, 80, 4000),
        (2, 320, 96, 80, 5000),
    ] {
        let plan = plan_traversal(&stable, &difficult, attempt);
        assert_eq!(plan.strategy, TraversalStrategy::AsymmetricBirthday);
        assert_eq!(plan.initiator_role, PunchRole::Stable);
        assert_eq!(plan.responder_role, PunchRole::Difficult);
        assert_eq!(plan.stable_guess_count, guesses, "attempt {attempt}");
        assert_eq!(plan.difficult_socket_count, sockets, "attempt {attempt}");
        assert_eq!(plan.max_packets_per_sec, pps, "attempt {attempt}");
        assert_eq!(plan.duration_ms, duration, "attempt {attempt}");
        plan.validate().unwrap();
    }
    // After swapping initiator/responder order, roles still follow each side's own observations
    // rather than always following the initiator.
    let plan = plan_traversal(&difficult, &stable, 0);
    assert_eq!(plan.initiator_role, PunchRole::Difficult);
    assert_eq!(plan.responder_role, PunchRole::Stable);
    assert_eq!(plan.role_for(false), PunchRole::Stable);
}

/// Two-ended predictable uses the <1.5s fast path; double random only does bounded maintenance
/// direct probes, never guessing or expanding.
#[test]
fn predictable_and_dual_random_plans_keep_fast_and_conservative_branches() {
    let first_observations: Vec<SocketAddr> = vec!["61.183.115.203:40000".parse().unwrap()];
    let second_observations: Vec<SocketAddr> = vec!["61.183.115.204:50000".parse().unwrap()];
    let predictable = PortAllocation::Sequential {
        stride: 16,
        confidence: 80,
        deviation: 2,
    };
    let dual = plan_traversal(
        &profile(
            MappingBehavior::AddressPortDependent,
            predictable,
            first_observations.clone(),
        ),
        &profile(
            MappingBehavior::AddressPortDependent,
            predictable,
            second_observations.clone(),
        ),
        0,
    );
    assert_eq!(dual.strategy, TraversalStrategy::DualPredictable);
    assert!(dual.duration_ms < 1500, "双可预测应走快速优先级");
    assert_eq!(dual.max_predicted_targets, 64);
    dual.validate().unwrap();

    let simulated = plan_traversal(
        &profile(
            MappingBehavior::AddressPortDependent,
            PortAllocation::Randomized,
            first_observations,
        ),
        &profile(
            MappingBehavior::AddressPortDependent,
            PortAllocation::Randomized,
            second_observations,
        ),
        0,
    );
    assert_eq!(simulated.strategy, TraversalStrategy::RelayMaintenance);
    assert_eq!(simulated.stable_guess_count, 0);
    assert_eq!(simulated.initiator_role, PunchRole::Stable);
    assert_eq!(simulated.responder_role, PunchRole::Stable);
    assert!(simulated.duration_ms < 1500);
    simulated.validate().unwrap();
}

/// The prediction window is limited to 64 targets and keeps stride neighbours to absorb ±1/±2
/// jitter.
#[test]
fn predicted_ports_cover_stride_neighbors_within_cap() {
    let difficult = NatProfile {
        mapping: MappingBehavior::AddressPortDependent,
        allocation: PortAllocation::Sequential {
            stride: 16,
            confidence: 80,
            deviation: 2,
        },
        observed_public_addrs: vec!["61.183.115.204:50000".parse().unwrap()],
        ..Default::default()
    };
    let ports = predicted_ports_for_peer(&difficult, 64, 2);
    assert!(!ports.is_empty() && ports.len() <= 64);
    assert!(ports.contains(&50016), "主步长第一跳必须覆盖");
    assert!(
        ports.contains(&50014) && ports.contains(&50018),
        "邻居 ±2 必须覆盖"
    );

    let mut dirty = difficult;
    dirty.observed_public_addrs = vec![
        "0.0.0.0:1".parse().unwrap(),
        "255.255.255.255:2".parse().unwrap(),
        "61.183.115.204:50000".parse().unwrap(),
        "61.183.115.204:50001".parse().unwrap(),
        "61.183.115.204:50002".parse().unwrap(),
        "61.183.115.204:50003".parse().unwrap(),
    ];
    dirty.sanitize();
    assert_eq!(dirty.observed_public_addrs.len(), 4);
    assert!(
        !dirty
            .observed_public_addrs
            .iter()
            .any(|addr| addr.ip().is_unspecified() || addr.port() == 0)
    );
}

/// The observation window must keep the **most recent** four: port stride prediction is based on
/// the latest allocation, and keeping the earliest ones would misalign systematically
/// (pre-release audit P1-02).
#[test]
fn sanitize_keeps_most_recent_observations_as_prediction_base() {
    let observed: Vec<SocketAddr> = (0..6_u16)
        .map(|index| SocketAddr::from(([61, 183, 115, 203], 40_000 + index * 8)))
        .collect();
    let mut profile = profile(
        MappingBehavior::AddressPortDependent,
        PortAllocation::Sequential {
            stride: 8,
            confidence: 85,
            deviation: 0,
        },
        observed,
    );
    profile.sanitize();
    assert_eq!(profile.observed_public_addrs.len(), 4);
    assert_eq!(
        profile.latest_ipv4_port(),
        Some(40_040),
        "预测基准必须是最后一次分配到的端口"
    );
    assert_eq!(
        profile.predicted_ports(1, 0, 1),
        vec![40_048],
        "下一预测端口必须紧跟最新观测而不是第四个旧观测"
    );
}
