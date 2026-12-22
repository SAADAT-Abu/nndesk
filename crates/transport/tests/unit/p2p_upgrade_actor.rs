//! Regression of upgrade permit generations and revocation races. @author kongweiguang

use super::*;
use nndesk_protocol::FEAT_OOB_P2P_UPGRADE;

/// A queued switch permit becomes invalid immediately after a forced relay or capability
/// revocation, and even if things recover afterwards the old round cannot be let through.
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

    // Eligibility restored after cancellation: the generation keeps advancing and the old permit
    // stays invalid.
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

/// A native direct takeover must raise the revocation generation: a queued `WriteOp::Cutover`
/// holding an old generation permit must not install the direct writer any more
/// (pre-release audit P1-09).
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

    // Simulates the actor performing the revocation in the native direct takeover branch.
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

/// When no path is selected, even if direct candidates already appear on the connection, it must
/// reduce to `Connecting`,
/// so the P2P upgrade state machine does not take a candidate path for native direct early and
/// cancel/take over the round.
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

/// A native direct takeover is a successful convergence: it must clear the consecutive failure
/// budget and send no `Abort`,
/// so that after a later fallback to Relay and a failed probe, retries still start from the first
/// fast backoff level.
#[test]
fn native_direct_takeover_resets_failure_budget_without_abort() {
    let mut failures = 3usize;
    let settled = settle_round_result(Ok(RoundCompletion::NativeDirect), &mut failures, true);
    assert_eq!(failures, 0, "原生直连接管必须清零失败预算");
    assert_eq!(settled.reason, "Native direct took over");
    assert!(settled.started_direct);
    assert!(!settled.send_abort, "成功收敛不得发送 Abort");
    assert!(settled.reset_trigger, "下一次维护轮次应重置为自动首试");

    let next = settle_round_result(
        Err(AppError::Transport("probe failed".into())),
        &mut failures,
        true,
    );
    assert_eq!(failures, 1, "回退后首次失败只累计一级预算");
    assert_eq!(next.reason, "Transport verification failed");
    assert!(!next.started_direct);
    assert!(next.send_abort);
    assert!(!next.reset_trigger);
}

/// Distinguishes selected direct, selected relay and `Connecting`: the unselected stage must never
/// be counted as a successful native direct takeover.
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

    // A Connecting cancellation is a failure path: it adds to the failure budget and sends Abort,
    // never using NativeDirect to clear it.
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

/// When either of the two switch barrier checkpoints in `activate()` finds direct already selected,
/// both must go through the same successful convergence settlement:
/// clearing a non-zero failure budget, sending no Abort, and resetting the automatic first-try
/// trigger flag.
#[test]
fn native_direct_takeover_at_both_activation_checkpoints_resets_failure_budget() {
    for checkpoint in ["切换栅栏写入前", "切换代次核验后"] {
        let mut failures = 6usize;
        let outcome = evaluate_activation_checkpoint(ActivePathClass::Direct)
            .unwrap()
            .unwrap_or_else(|| panic!("{checkpoint} 应判定为原生直连接管"));
        let settled = settle_round_result(Ok(outcome), &mut failures, true);
        assert_eq!(failures, 0, "{checkpoint} 接管后必须清零失败预算");
        assert_eq!(settled.reason, "Native direct took over");
        assert!(settled.started_direct);
        assert!(!settled.send_abort);
        assert!(settled.reset_trigger);
    }
}

/// A round cancelled by policy revocation does not add to the failure budget, but must still send
/// the abort signal to the peer,
/// keeping the immediate blocking semantics of `force_relay` and capability revocation.
#[test]
fn revoked_failure_preserves_budget_and_sends_abort() {
    let mut failures = 2usize;
    let settled = settle_round_result(
        Err(AppError::Cancelled("The upgrade permit was revoked".into())),
        &mut failures,
        false,
    );
    assert_eq!(failures, 2, "策略撤销不得累加失败预算");
    assert_eq!(settled.reason, "Policy revoked");
    assert!(!settled.started_direct);
    assert!(settled.send_abort);
    assert!(!settled.reset_trigger);
}

/// Network changes must have a minimum cooldown, and equivalent repeated notifications must not
/// reset the maintenance beat (audit P1-08).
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

/// A native direct takeover during the Idle / Cooldown wait must uniformly clear the failure count
/// and backoff beat,
/// so a future fallback to Relay starts again from the automatic first try; Relay / Connecting must
/// not clear the budget wrongly, and an Active round does not consume wait-period evidence.
#[test]
fn native_direct_during_idle_or_cooldown_resets_failure_budget_and_backoff() {
    let now = Instant::now();
    let initial_delay = Duration::from_millis(120);
    for stage in [Stage::Idle, Stage::Cooldown] {
        let mut tracker = WaitingPathTracker::default();
        let mut failures = 4usize;
        let mut trigger: &'static str = "Maintenance retry";
        let mut next = now + Duration::from_secs(90);

        assert_eq!(
            reconcile_waiting_path(
                stage,
                &mut tracker,
                ActivePathClass::Relay,
                WaitingRetryBudget {
                    failures: &mut failures,
                    trigger: &mut trigger,
                    next: &mut next,
                },
                now,
                initial_delay,
            ),
            WaitingPathOutcome::Unchanged
        );
        assert_eq!(failures, 4);
        assert_eq!(next, now + Duration::from_secs(90));

        let outcome = reconcile_waiting_path(
            stage,
            &mut tracker,
            ActivePathClass::Direct,
            WaitingRetryBudget {
                failures: &mut failures,
                trigger: &mut trigger,
                next: &mut next,
            },
            now,
            initial_delay,
        );
        assert_eq!(outcome, WaitingPathOutcome::NativeDirect);
        assert_eq!(
            outcome.diagnostic(),
            Some("Native direct took over; waiting for the fallback automatic maintenance")
        );
        assert_eq!(failures, 0, "原生直连接管必须清零历史失败计数");
        assert_eq!(trigger, "Automatic first try");
        assert_eq!(
            next,
            now + initial_delay,
            "长退避窗口必须收敛回自动首试节拍"
        );
    }

    let mut tracker = WaitingPathTracker::default();
    let mut failures = 3usize;
    let mut trigger: &'static str = "Maintenance retry";
    let mut next = now + Duration::from_secs(90);
    assert_eq!(
        reconcile_waiting_path(
            Stage::Probing,
            &mut tracker,
            ActivePathClass::Direct,
            WaitingRetryBudget {
                failures: &mut failures,
                trigger: &mut trigger,
                next: &mut next,
            },
            now,
            initial_delay,
        ),
        WaitingPathOutcome::Unchanged
    );
    assert_eq!(
        failures, 3,
        "Active round 必须由轮次结算处理，不得被等待期逻辑重复消费"
    );
    assert_eq!(next, now + Duration::from_secs(90));
}

/// A quick Direct fallback to Relay must also trigger convergence: wait-period path evidence must
/// not be lost to a transient Connecting or a single snapshot.
#[test]
fn direct_fallback_to_relay_during_wait_converges_retry_budget() {
    let now = Instant::now();
    let initial_delay = Duration::from_millis(120);
    let mut tracker = WaitingPathTracker::default();
    assert_eq!(
        tracker.observe(ActivePathClass::Direct),
        WaitingPathOutcome::NativeDirect
    );

    let mut failures = 5usize;
    let mut trigger: &'static str = "Maintenance retry";
    let mut next = now + Duration::from_secs(90);
    assert_eq!(
        reconcile_waiting_path(
            Stage::Cooldown,
            &mut tracker,
            ActivePathClass::Connecting,
            WaitingRetryBudget {
                failures: &mut failures,
                trigger: &mut trigger,
                next: &mut next,
            },
            now,
            initial_delay,
        ),
        WaitingPathOutcome::Unchanged
    );
    assert_eq!(failures, 5, "Connecting 瞬态不得清除 Direct 历史证据");

    let outcome = reconcile_waiting_path(
        Stage::Cooldown,
        &mut tracker,
        ActivePathClass::Relay,
        WaitingRetryBudget {
            failures: &mut failures,
            trigger: &mut trigger,
            next: &mut next,
        },
        now,
        initial_delay,
    );
    assert_eq!(outcome, WaitingPathOutcome::ReturnedToRelay);
    assert_eq!(
        outcome.diagnostic(),
        Some("Direct fell back to relay; waiting for automatic maintenance"),
        "回落中继必须使用准确文案，绝不能误报原生直连接管"
    );
    assert_eq!(failures, 0, "Direct 回落到 Relay 必须清零历史退避预算");
    assert_eq!(trigger, "Automatic first try");
    assert_eq!(next, now + initial_delay);

    // Once converged to Relay, staying on Relay must not reset the beat repeatedly.
    let mut steady_failures = 2usize;
    let mut steady_trigger: &'static str = "Maintenance retry";
    let mut steady_next = now + Duration::from_secs(30);
    assert_eq!(
        reconcile_waiting_path(
            Stage::Cooldown,
            &mut tracker,
            ActivePathClass::Relay,
            WaitingRetryBudget {
                failures: &mut steady_failures,
                trigger: &mut steady_trigger,
                next: &mut steady_next,
            },
            now,
            initial_delay,
        ),
        WaitingPathOutcome::Unchanged
    );
    assert_eq!(steady_failures, 2);
    assert_eq!(steady_next, now + Duration::from_secs(30));
}

/// A notification branch that is Ready immediately on every poll must not starve the due inspection
/// interval:
/// the wait-period select must use tokio's default fair scheduling and must not go back to
/// `biased;`.
#[tokio::test]
async fn ready_notification_branch_does_not_starve_reconcile_interval() {
    let mut tick = waiting_path_reconcile_interval();
    // Consumes the interval's first immediate tick, then counts only periodic ticks that are really
    // due.
    tick.tick().await;

    let mut ticks = 0usize;
    let mut ready_polls = 0usize;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            tokio::select! {
                _ = std::future::ready(()), if ready_polls < usize::MAX => {
                    ready_polls += 1;
                }
                _ = tick.tick() => {
                    ticks += 1;
                    if ticks >= 2 {
                        break;
                    }
                }
            }
            // Lets the runtime advance time and schedule the timer; if select is changed back to
            // biased, the always-Ready branch starves the tick and this times out and fails.
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("持续就绪的通知分支不得饿死巡检 interval");

    assert!(ready_polls > 0, "测试必须真实执行了持续就绪分支");
    assert_eq!(ticks, 2, "巡检 interval 必须公平获得两次到期调度");
}

/// The address set signature is sensitive only to real differences: order changes or exactly
/// repeated notifications do not count as network changes.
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
