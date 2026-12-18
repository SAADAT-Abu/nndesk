//! 升级许可代次与撤销竞争回归。@author kongweiguang

use super::*;
use nndesk_protocol::FEAT_OOB_P2P_UPGRADE;

/// 排队中的切换许可在强制中继或能力撤销后立即失效，即使随后恢复也不能放行旧轮次。
#[test]
fn cutover_permit_rejects_revoked_or_restored_generation() {
    let (policy, receiver) = tokio::sync::watch::channel(UpgradePolicy {
        local_force_relay: false,
        remote_bits: FEAT_OOB_P2P_UPGRADE,
        revocation: 0,
    });
    let permit = CutoverPermit {
        policy: receiver.clone(),
        revocation: 0,
    };
    assert_eq!(permit.if_current(|| 42), Some(42));

    policy
        .send(UpgradePolicy {
            local_force_relay: true,
            remote_bits: FEAT_OOB_P2P_UPGRADE,
            revocation: 1,
        })
        .unwrap();
    assert_eq!(permit.if_current(|| 42), None);

    // 取消后又恢复资格：代次继续前进，旧许可保持失效。
    policy
        .send(UpgradePolicy {
            local_force_relay: false,
            remote_bits: FEAT_OOB_P2P_UPGRADE,
            revocation: 1,
        })
        .unwrap();
    assert_eq!(permit.if_current(|| 42), None);

    let (policy, receiver) = tokio::sync::watch::channel(UpgradePolicy {
        local_force_relay: false,
        remote_bits: FEAT_OOB_P2P_UPGRADE,
        revocation: 2,
    });
    let permit = CutoverPermit {
        policy: receiver,
        revocation: 2,
    };
    policy
        .send(UpgradePolicy {
            local_force_relay: false,
            remote_bits: 0,
            revocation: 3,
        })
        .unwrap();
    assert_eq!(permit.if_current(|| ()), None);
}

/// 原生直连接管必须提升撤销代次：已排队的 `WriteOp::Cutover` 拿到旧代次许可后不得再安装直连写端
/// （pre-release 审计 P1-09）。
#[test]
fn native_takeover_revocation_invalidates_queued_cutover_permit() {
    let (policy, receiver) = tokio::sync::watch::channel(UpgradePolicy {
        local_force_relay: false,
        remote_bits: FEAT_OOB_P2P_UPGRADE,
        revocation: 7,
    });
    let queued = CutoverPermit {
        policy: receiver.clone(),
        revocation: 7,
    };
    assert_eq!(queued.if_current(|| ()), Some(()), "排队瞬间许可仍然有效");

    // 模拟 actor 在原生直连接管分支里执行撤销。
    revoke_pending_cutover(&policy);

    let current = *policy.borrow();
    assert_eq!(current.revocation, 8);
    assert!(
        current.enabled(),
        "撤销只提升代次，不得把自动升级能力一并关掉"
    );
    assert_eq!(
        queued.if_current(|| ()),
        None,
        "已排队的切换许可必须立即失效"
    );
}

/// 未选中任何路径时，即使连接上已出现直连候选，也必须归约为 `Connecting`，
/// 避免 P2P 升级状态机提前把候选路径当成原生直连而取消/接管轮次。
#[test]
fn unselected_candidate_path_is_treated_as_connecting() {
    use crate::stats::active_path_kind_for_selection;
    use nndesk_domain::TransportPathKind;

    for candidate in [
        TransportPathKind::DirectLan,
        TransportPathKind::DirectWan,
        TransportPathKind::Relay,
    ] {
        assert_eq!(
            active_path_kind_for_selection(false, candidate),
            TransportPathKind::Connecting
        );
        assert_eq!(active_path_kind_for_selection(true, candidate), candidate);
    }
}

/// 原生直连接管属于成功收敛：必须清零连续失败预算且不发送 `Abort`，
/// 这样后续回退到 Relay 再探测失败时仍从第一级快速退避重试。
#[test]
fn native_direct_takeover_resets_failure_budget_without_abort() {
    let mut failures = 3usize;
    let settled = settle_round_result(Ok(RoundCompletion::NativeDirect), &mut failures, true);
    assert_eq!(failures, 0, "原生直连接管必须清零失败预算");
    assert_eq!(settled.reason, "原生直连接管");
    assert!(settled.started_direct);
    assert!(!settled.send_abort, "成功收敛不得发送 Abort");
    assert!(settled.reset_trigger, "下一次维护轮次应重置为自动首试");

    let next = settle_round_result(
        Err(AppError::Transport("probe failed".into())),
        &mut failures,
        true,
    );
    assert_eq!(failures, 1, "回退后首次失败只累计一级预算");
    assert_eq!(next.reason, "传输验证失败");
    assert!(!next.started_direct);
    assert!(next.send_abort);
    assert!(!next.reset_trigger);
}

/// 区分已选中直连、已选中中继与 `Connecting`：未选路阶段绝不能被当成原生直连接管成功。
#[test]
fn connecting_path_is_never_classified_as_native_direct() {
    use nndesk_domain::TransportPathKind;

    assert_eq!(
        classify_active_path_kind(TransportPathKind::Connecting, false),
        ActivePathClass::Connecting
    );
    assert_eq!(
        classify_active_path_kind(TransportPathKind::Relay, false),
        ActivePathClass::Relay
    );
    assert_eq!(
        classify_active_path_kind(TransportPathKind::DirectLan, false),
        ActivePathClass::Direct
    );
    assert_eq!(
        classify_active_path_kind(TransportPathKind::DirectWan, false),
        ActivePathClass::Direct
    );
    assert_eq!(
        classify_active_path_kind(TransportPathKind::Connecting, true),
        ActivePathClass::Relay,
        "隔离环回演练固定按中继语义运行"
    );

    assert_eq!(
        evaluate_activation_checkpoint(ActivePathClass::Relay).unwrap(),
        None
    );
    assert!(!matches!(
        evaluate_activation_checkpoint(ActivePathClass::Connecting),
        Ok(Some(RoundCompletion::NativeDirect))
    ));

    // Connecting 取消属于失败路径：累加失败预算并发送 Abort，绝不能借 NativeDirect 清零。
    let mut failures = 4usize;
    let connecting_result = match evaluate_activation_checkpoint(ActivePathClass::Connecting) {
        Ok(completion) => panic!("Connecting 不得产出成功收敛: {completion:?}"),
        Err(err) => Err(err),
    };
    let settled = settle_round_result(connecting_result, &mut failures, true);
    assert_eq!(failures, 5);
    assert!(settled.send_abort);
    assert!(!settled.reset_trigger);
    assert!(!settled.started_direct);
}

/// `activate()` 两处切换栅栏检查点发现已选直连时都必须走同一成功收敛结算：
/// 清零非零失败预算、不发送 Abort、重置自动首试触发标记。
#[test]
fn native_direct_takeover_at_both_activation_checkpoints_resets_failure_budget() {
    for checkpoint in ["切换栅栏写入前", "切换代次核验后"] {
        let mut failures = 6usize;
        let outcome = evaluate_activation_checkpoint(ActivePathClass::Direct)
            .unwrap()
            .unwrap_or_else(|| panic!("{checkpoint} 应判定为原生直连接管"));
        let settled = settle_round_result(Ok(outcome), &mut failures, true);
        assert_eq!(failures, 0, "{checkpoint} 接管后必须清零失败预算");
        assert_eq!(settled.reason, "原生直连接管");
        assert!(settled.started_direct);
        assert!(!settled.send_abort);
        assert!(settled.reset_trigger);
    }
}

/// 策略撤销导致的轮次取消不增加失败预算，但仍须向对端发送中止信令，
/// 保留 `force_relay` 与能力撤销的即时阻断语义。
#[test]
fn revoked_failure_preserves_budget_and_sends_abort() {
    let mut failures = 2usize;
    let settled = settle_round_result(
        Err(AppError::Cancelled("升级许可已撤销".into())),
        &mut failures,
        false,
    );
    assert_eq!(failures, 2, "策略撤销不得累加失败预算");
    assert_eq!(settled.reason, "策略撤销");
    assert!(!settled.started_direct);
    assert!(settled.send_abort);
    assert!(!settled.reset_trigger);
}

/// 网络变化必须有最小冷却，且等效重复通知不得重置维护节拍（审计 P1-08）。
#[test]
fn network_change_notifications_are_coalesced_by_cooldown() {
    let now = Instant::now();
    assert!(network_change_allowed(None, now), "首次变化必须立即生效");
    assert!(network_change_allowed(
        Some(now - NETWORK_CHANGE_MIN_COOLDOWN),
        now
    ));
    assert!(
        !network_change_allowed(Some(now - Duration::from_secs(1)), now),
        "冷却期内的抖动必须被合并"
    );
}

/// 地址集合签名只对真实差异敏感：顺序变化或完全重复的通知不算网络变化。
#[test]
fn address_signature_only_changes_with_effective_address_sets() {
    let id = iroh::SecretKey::generate().public();
    let base = iroh::EndpointAddr::from_parts(
        id,
        [
            iroh::TransportAddr::Ip("192.168.1.20:9000".parse().unwrap()),
            iroh::TransportAddr::Ip("61.183.115.203:40000".parse().unwrap()),
        ],
    );
    let reordered = iroh::EndpointAddr::from_parts(
        id,
        [
            iroh::TransportAddr::Ip("61.183.115.203:40000".parse().unwrap()),
            iroh::TransportAddr::Ip("192.168.1.20:9000".parse().unwrap()),
            iroh::TransportAddr::Ip("192.168.1.20:9000".parse().unwrap()),
        ],
    );
    let changed = iroh::EndpointAddr::from_parts(
        id,
        [iroh::TransportAddr::Ip(
            "61.183.115.203:40008".parse().unwrap(),
        )],
    );
    assert_eq!(address_signature(&base), address_signature(&reordered));
    assert_ne!(address_signature(&base), address_signature(&changed));
}
