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
