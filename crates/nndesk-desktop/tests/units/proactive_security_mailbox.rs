//! 桌面内嵌被控端主动安全状态推送邮箱单元测试。
//!
//! @author kongweiguang

use super::*;

/// 测试辅助：直接向邮箱注入显式快照（生产路径由 request_sample 脏代次驱动采样）。
fn publish_for_test(mailbox: &ProactiveSecurityMailbox, snapshot: ProactiveSecuritySnapshot) {
    *mailbox.pending.lock().unwrap_or_else(|p| p.into_inner()) = Some(PendingPush {
        snapshot,
        privacy_sent: false,
        input_sent: false,
        privacy_generation: 0,
        input_lock_generation: 0,
    });
    mailbox.notify.notify_one();
}

/// 拥塞期间发生重新开启/锁定等新状态时，保留的最新状态必须是新事件，
/// 且进度标志必须重置以便两条权威推送都按最新状态重新发送。
#[test]
fn congestion_interleaving_reopen_and_lock_is_not_overwritten_by_inflight_old_snapshot() {
    let mailbox = ProactiveSecurityMailbox::default();
    let old_snapshot = ProactiveSecuritySnapshot {
        effective_privacy_mode: PrivacyScreenMode::Off,
        input_locked: false,
        privacy_recovery_pending: false,
        input_lock_recovery_pending: false,
    };
    publish_for_test(&mailbox, old_snapshot);
    let (mut in_flight, _) = mailbox
        .take_or_sample(|| panic!("已有显式快照时不应重复采样"))
        .expect("旧状态应进入发送流程");
    in_flight.privacy_sent = true;
    in_flight.input_sent = false;

    let reopened_and_locked = ProactiveSecuritySnapshot {
        effective_privacy_mode: PrivacyScreenMode::MonitorPowerOff,
        input_locked: true,
        privacy_recovery_pending: false,
        input_lock_recovery_pending: false,
    };
    publish_for_test(&mailbox, reopened_and_locked);
    mailbox.retain_if_empty(in_flight);
    let (latest, _) = mailbox
        .take_or_sample(|| panic!("新事件快照已入队，不应回退采样"))
        .expect("拥塞补发必须取得最新状态");
    assert_eq!(latest.snapshot, reopened_and_locked);
    assert!(!latest.privacy_sent && !latest.input_sent);
    assert!(
        mailbox
            .take_or_sample(|| panic!("邮箱已空且无脏代次"))
            .is_none()
    );
}

/// 正常带序号 ACK 成功发送后刷新邮箱快照并清除对应 action 的陈旧脏标记，
/// 防止拥塞重试再以序号 0 发送早于正常 ACK 的旧状态。
#[test]
fn tracked_ack_success_refreshes_snapshot_and_clears_stale_dirty_flag() {
    let mailbox = ProactiveSecurityMailbox::default();
    let old_snapshot = ProactiveSecuritySnapshot {
        effective_privacy_mode: PrivacyScreenMode::BlackoutCurtain,
        input_locked: true,
        privacy_recovery_pending: false,
        input_lock_recovery_pending: false,
    };
    publish_for_test(&mailbox, old_snapshot);
    let (mut pending, _) = mailbox
        .take_or_sample(|| panic!("已有显式快照"))
        .expect("旧状态应存在");
    pending.input_sent = true;
    mailbox.retain_if_empty(pending);

    let fresh_snapshot = ProactiveSecuritySnapshot {
        effective_privacy_mode: PrivacyScreenMode::Off,
        input_locked: false,
        privacy_recovery_pending: false,
        input_lock_recovery_pending: false,
    };
    mailbox.request_sample();
    let observed = mailbox.sample_generation_for(SystemControlKind::PrivacyScreen);
    mailbox.acknowledge_tracked_ack(SystemControlKind::PrivacyScreen, fresh_snapshot, observed);
    let (latest, generations) = mailbox
        .take_or_sample(|| panic!("ACK 已清理旧脏代次，不应再采样"))
        .expect("邮箱应保留最新快照");
    assert_eq!(latest.snapshot, fresh_snapshot);
    assert!(latest.privacy_sent);
    assert!(!latest.input_sent);
    mailbox.confirm_sample_served(generations);
    assert!(mailbox.take_or_sample(|| panic!("empty")).is_none());
}

/// 正常 ACK 发送期间新到的事件代次不得被 ACK 成功清理，主动推送仍须重新采样发送。
#[test]
fn event_after_ack_sampling_remains_dirty_after_ack_success() {
    let mailbox = ProactiveSecurityMailbox::default();
    mailbox.request_sample();
    let observed_before_ack = mailbox.sample_generation_for(SystemControlKind::PrivacyScreen);
    let ack_snapshot = ProactiveSecuritySnapshot {
        effective_privacy_mode: PrivacyScreenMode::BlackoutCurtain,
        input_locked: false,
        privacy_recovery_pending: false,
        input_lock_recovery_pending: false,
    };
    // ACK 采样后状态再次变化并推进事件代次。
    mailbox.request_sample();
    mailbox.acknowledge_tracked_ack(
        SystemControlKind::PrivacyScreen,
        ack_snapshot,
        observed_before_ack,
    );
    let new_snapshot = ProactiveSecuritySnapshot {
        effective_privacy_mode: PrivacyScreenMode::Off,
        input_locked: false,
        privacy_recovery_pending: false,
        input_lock_recovery_pending: false,
    };
    let (pending, generation) = mailbox
        .take_or_sample(|| new_snapshot)
        .expect("发送期间新事件必须保留为待采样脏代次");
    assert_eq!(pending.snapshot, new_snapshot);
    assert!(generation.0 > observed_before_ack);
    mailbox.confirm_sample_served(generation);
    assert!(
        mailbox
            .take_or_sample(|| panic!("已确认服务后无新事件"))
            .is_none()
    );
}

/// 隐私屏正常 ACK 只推进隐私 served 代次，同时发生的键鼠解锁主动推送必须完整保留发送。
#[test]
fn privacy_ack_preserves_input_lock_dirty_generation_for_proactive_push() {
    let mailbox = ProactiveSecurityMailbox::default();
    mailbox.request_sample();
    let snapshot = ProactiveSecuritySnapshot {
        effective_privacy_mode: PrivacyScreenMode::Off,
        input_locked: false,
        privacy_recovery_pending: false,
        input_lock_recovery_pending: false,
    };
    let observed = mailbox.sample_generation_for(SystemControlKind::PrivacyScreen);
    mailbox.acknowledge_tracked_ack(SystemControlKind::PrivacyScreen, snapshot, observed);
    let (pending, generations) = mailbox
        .take_or_sample(|| snapshot)
        .expect("键鼠解锁主动推送仍应保留");
    assert_eq!(generations, (1, 1));
    assert!(pending.privacy_sent);
    assert!(!pending.input_sent);
    assert_eq!(pending.snapshot, snapshot);
    mailbox.confirm_sample_served(generations);
    assert!(mailbox.take_or_sample(|| panic!("all served")).is_none());
}

/// 拓扑同步失败进入 `recovery_pending = true` 时立即推送告警状态，
/// 重试自愈清除后再次推送 `recovery_pending = false`，绝不丢失状态翻转。
#[test]
fn recovery_pending_transition_pushes_true_then_false_authoritatively() {
    let mailbox = ProactiveSecurityMailbox::default();
    mailbox.request_sample();
    let pending_snapshot = ProactiveSecuritySnapshot {
        effective_privacy_mode: PrivacyScreenMode::BlackoutCurtain,
        input_locked: false,
        privacy_recovery_pending: true,
        input_lock_recovery_pending: false,
    };
    let (first, gen1) = mailbox
        .take_or_sample(|| pending_snapshot)
        .expect("进入恢复待确认时必须采样主动推送");
    assert_eq!(first.snapshot, pending_snapshot);
    assert!(!first.privacy_sent);
    mailbox.confirm_sample_served(gen1);

    mailbox.request_sample();
    let recovered_snapshot = ProactiveSecuritySnapshot {
        effective_privacy_mode: PrivacyScreenMode::BlackoutCurtain,
        input_locked: false,
        privacy_recovery_pending: false,
        input_lock_recovery_pending: false,
    };
    let (second, gen2) = mailbox
        .take_or_sample(|| recovered_snapshot)
        .expect("恢复清除后必须再次采样推送清除 recovery_pending");
    assert_eq!(second.snapshot, recovered_snapshot);
    assert!(!second.privacy_sent);
    assert!(gen2.0 > gen1.0);
    mailbox.confirm_sample_served(gen2);
    assert!(mailbox.take_or_sample(|| panic!("all served")).is_none());
}
