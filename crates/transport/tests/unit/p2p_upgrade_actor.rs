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
