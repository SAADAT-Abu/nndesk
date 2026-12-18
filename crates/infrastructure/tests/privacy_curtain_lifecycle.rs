//! 防窥真熄屏接管释放失败保留状态与重试成功回归测试。
//!
//! 设计原因：物理接管释放失败时若提前清旗标，后续 `Off` 会误判为未接管而跳过释放，
//! 造成虚拟屏/物理黑屏永久残留；此处锁定“仅成功才清旗标、失败上抛且可重试”不变量。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_domain::PrivacyScreenMode;
use nndesk_infrastructure::{
    DisplayTopologyEntry, DisplayTopologySnapshot, InfraError, PRIVACY_TRANSITION_TIMEOUT,
    PhysicalDisplayRecovery, PrivacyCompletionDecision, PrivacyLifecycleController,
    PrivacyLifecyclePhase, PrivacyResource, PrivacyStatePushRegistration,
    advance_physical_display_release_state, can_disarm_ccd_watchdog,
    classify_physical_display_recovery, execute_emergency_privacy_exit_sequence,
    mac_privacy_command_revoked, notify_privacy_state_push_callbacks, release_takeover_with,
};

/// 释放失败必须保留活动标志并传播错误，第二次 `Off` 重试成功后才清除标志。
#[test]
fn failed_takeover_release_retains_active_flag_and_retry_off_succeeds() {
    let active = AtomicBool::new(true);

    let err = release_takeover_with(&active, || {
        Err(InfraError::SystemControl {
            action: "privacy_screen",
            reason: "模拟 CCD 恢复失败".to_owned(),
        })
    })
    .expect_err("释放失败必须向上层传播错误");
    assert!(err.to_string().contains("模拟 CCD 恢复失败"));
    assert!(
        active.load(Ordering::SeqCst),
        "释放失败后必须保留 PRIVACY_TAKEOVER_ACTIVE == true 供下一次 Off 重试"
    );

    release_takeover_with(&active, || Ok(())).expect("重试 Off 必须能够真正重跑释放并成功");
    assert!(
        !active.load(Ordering::SeqCst),
        "释放成功后才允许清除活动标志"
    );

    // 已释放后再次调用保持幂等，不再执行底层释放动作。
    let mut called = false;
    release_takeover_with(&active, || {
        called = true;
        Ok(())
    })
    .expect("已释放状态应幂等成功");
    assert!(!called, "未激活时不得重复调用底层释放");
}

/// 未激活状态直接返回成功，绝不调用底层释放。
#[test]
fn inactive_takeover_release_is_idempotent_noop() {
    let active = AtomicBool::new(false);
    let mut called = false;
    release_takeover_with(&active, || {
        called = true;
        Err(InfraError::SystemControl {
            action: "privacy_screen",
            reason: "不应被调用".to_owned(),
        })
    })
    .expect("未激活时直接成功");
    assert!(!called);
    assert!(!active.load(Ordering::SeqCst));
}

/// 统一生命周期显式状态机：迟到/撤权完成必须补偿 Off，资源未确认恢复时不得提前回到 Off。
#[test]
fn lifecycle_compensates_stale_generation_and_requires_confirmed_recovery() {
    let t0 = Instant::now();
    let mut controller = PrivacyLifecycleController::new();
    assert_eq!(controller.phase(), PrivacyLifecyclePhase::Off);
    assert!(!controller.recovery_pending());

    let token = controller.begin(PrivacyScreenMode::MonitorPowerOff, t0);
    assert_eq!(controller.phase(), PrivacyLifecyclePhase::Enabling);
    assert_eq!(controller.target(), PrivacyScreenMode::MonitorPowerOff);
    for resource in [
        PrivacyResource::CurtainWindows,
        PrivacyResource::PhysicalDisplayTakeover,
        PrivacyResource::VirtualDisplaySlot,
        PrivacyResource::CcdWatchdog,
        PrivacyResource::InputLockReference,
    ] {
        controller.activate_resource(resource);
    }

    let applied = controller.complete(token, Ok(PrivacyScreenMode::MonitorPowerOff), t0);
    assert!(matches!(
        applied,
        PrivacyCompletionDecision::Applied {
            phase: PrivacyLifecyclePhase::Active,
            effective: PrivacyScreenMode::MonitorPowerOff
        }
    ));
    assert_eq!(
        controller.effective_mode(),
        PrivacyScreenMode::MonitorPowerOff
    );
    assert!(
        !controller.recovery_pending(),
        "正常 Active 持有资源期间 recovery_pending 必须为 false"
    );
    assert!(controller.ledger().has_active());
    assert!(!controller.ledger().has_recovery());

    let stale = controller.begin(PrivacyScreenMode::BlackoutCurtain, t0);
    let off_token = controller.force_target_off("超时撤销", t0);
    assert_eq!(off_token.requested, PrivacyScreenMode::Off);
    assert_eq!(controller.phase(), PrivacyLifecyclePhase::RecoveryPending);
    assert_eq!(controller.target(), PrivacyScreenMode::Off);
    assert!(controller.recovery_pending());

    let late = controller.complete(stale, Ok(PrivacyScreenMode::BlackoutCurtain), t0);
    assert!(matches!(
        late,
        PrivacyCompletionDecision::CompensateOff { .. }
    ));
    assert_eq!(controller.target(), PrivacyScreenMode::Off);
    assert_eq!(controller.phase(), PrivacyLifecyclePhase::RecoveryPending);
    assert!(controller.ledger().has_recovery());

    let recorded = [
        PrivacyResource::CurtainWindows,
        PrivacyResource::PhysicalDisplayTakeover,
        PrivacyResource::VirtualDisplaySlot,
        PrivacyResource::CcdWatchdog,
        PrivacyResource::InputLockReference,
    ];
    for resource in recorded {
        assert!(
            controller
                .ledger()
                .pending_recovery_resources()
                .contains(&resource),
            "首次副作用前登记的资源责任不得被超时清除：{resource:?}"
        );
    }

    assert_eq!(
        controller.note_recovery_attempt(Err("部分恢复失败".to_owned()), t0),
        PrivacyLifecyclePhase::RecoveryPending
    );
    for resource in recorded {
        controller.confirm_resource_recovered(resource);
    }
    assert!(!controller.ledger().has_recovery());
    assert_eq!(
        controller.phase(),
        PrivacyLifecyclePhase::RecoveryPending,
        "资源已清仍须经恢复巡检确认才可离开 RecoveryPending"
    );
    assert_eq!(
        controller.note_recovery_attempt(Ok(()), t0),
        PrivacyLifecyclePhase::Off
    );
    assert!(!controller.recovery_pending());
    assert_eq!(controller.effective_mode(), PrivacyScreenMode::Off);
}

/// 过期票据在产生 OS 副作用前中止时必须恢复先前稳定态，绝不写入 RecoveryPending。
#[test]
fn abort_uncommitted_restores_active_state_without_recovery_pending() {
    let t0 = Instant::now();
    let mut controller = PrivacyLifecycleController::new();
    let active_token = controller.begin(PrivacyScreenMode::BlackoutCurtain, t0);
    controller.activate_resource(PrivacyResource::CurtainWindows);
    let decision = controller.complete(
        active_token,
        Ok(PrivacyScreenMode::BlackoutCurtain),
        t0 + Duration::from_millis(1),
    );
    assert!(matches!(
        decision,
        PrivacyCompletionDecision::Applied {
            phase: PrivacyLifecyclePhase::Active,
            effective: PrivacyScreenMode::BlackoutCurtain,
        }
    ));
    let stale_begin = controller.begin(PrivacyScreenMode::Off, t0 + Duration::from_millis(2));
    controller.abort_uncommitted(stale_begin);
    assert_eq!(controller.phase(), PrivacyLifecyclePhase::Active);
    assert_eq!(controller.target(), PrivacyScreenMode::BlackoutCurtain);
    assert_eq!(
        controller.effective_mode(),
        PrivacyScreenMode::BlackoutCurtain
    );
    assert!(!controller.recovery_pending());
    assert!(controller.has_active_resource(PrivacyResource::CurtainWindows));

    let mut off = PrivacyLifecycleController::new();
    let off_token = off.begin(PrivacyScreenMode::Off, t0);
    off.abort_uncommitted(off_token);
    assert_eq!(off.phase(), PrivacyLifecyclePhase::Off);
    assert!(!off.recovery_pending());
}

/// 已创建原生资源的回滚失败必须保留在 RecoveryPending 账本中供巡检兜底，绝不直接丢弃。
#[test]
fn failed_cleanup_after_resource_creation_keeps_recovery_pending() {
    let t0 = Instant::now();
    let mut controller = PrivacyLifecycleController::new();
    let token = controller.begin(PrivacyScreenMode::BlackoutCurtain, t0);
    controller.activate_resource(PrivacyResource::CurtainWindows);
    let decision = controller.complete(token, Err("destroy failed".to_owned()), t0);
    assert!(matches!(decision, PrivacyCompletionDecision::Failed { .. }));
    assert_eq!(controller.phase(), PrivacyLifecyclePhase::RecoveryPending);
    assert!(controller.recovery_pending());
    assert!(controller.ledger().has_recovery());
}

/// 多屏拓扑换代失败必须如实进入 RecoveryPending，撤权后不得再提交或改写实际模式。
#[test]
fn layout_failure_and_revoked_target_keep_recovery_pending_without_fake_commit() {
    let t0 = Instant::now();
    let mut controller = PrivacyLifecycleController::new();
    let token = controller.begin(PrivacyScreenMode::MonitorPowerOff, t0);
    assert!(controller.layout_commit_allowed());
    controller.activate_resource(PrivacyResource::CurtainWindows);
    assert!(matches!(
        controller.complete(token, Ok(PrivacyScreenMode::MonitorPowerOff), t0),
        PrivacyCompletionDecision::Applied {
            phase: PrivacyLifecyclePhase::Active,
            ..
        }
    ));

    controller.note_layout_failure("屏幕拓扑换代失败", t0);
    assert_eq!(controller.phase(), PrivacyLifecyclePhase::RecoveryPending);
    assert!(controller.ledger().has_recovery());
    assert_eq!(controller.last_error(), Some("屏幕拓扑换代失败"));
    assert_eq!(controller.target(), PrivacyScreenMode::MonitorPowerOff);

    let _ = controller.force_target_off("目标切回 Off", t0);
    assert!(!controller.layout_commit_allowed());
    controller.note_layout_committed(PrivacyScreenMode::BlackoutCurtain, t0);
    assert_eq!(
        controller.effective_mode(),
        PrivacyScreenMode::MonitorPowerOff,
        "目标已撤销后迟到布局提交不得改写实际模式"
    );
    assert_eq!(controller.target(), PrivacyScreenMode::Off);
}

/// 物理屏恢复结果分类：仅实时拓扑确认至少一块活跃物理屏在线才可为 ConfirmedOnline，
/// 零物理屏与读取失败一律保持 PendingConfirmation，绝不解除 CCD watchdog。
#[test]
fn physical_display_recovery_classifies_only_confirmed_active_physical_screen() {
    let entry = DisplayTopologyEntry {
        device_name: "\\\\.\\DISPLAY1".to_owned(),
        active: true,
        primary: true,
        width: 1920,
        height: 1080,
        ..DisplayTopologyEntry::default()
    };
    let online = DisplayTopologySnapshot {
        entries: vec![entry],
    };
    assert_eq!(
        classify_physical_display_recovery(Ok(&online)),
        PhysicalDisplayRecovery::ConfirmedOnline
    );
    let empty = DisplayTopologySnapshot::default();
    assert!(matches!(
        classify_physical_display_recovery(Ok(&empty)),
        PhysicalDisplayRecovery::PendingConfirmation(_)
    ));
    assert!(matches!(
        classify_physical_display_recovery(Err("读取实时显示拓扑失败")),
        PhysicalDisplayRecovery::PendingConfirmation(_)
    ));
}

/// 首次从真实 Off 开启在显影前目标仍非 Off，不得因实际模式槽仍为 Off 而被误判撤销。
#[test]
fn first_macos_privacy_enable_from_off_is_not_treated_as_revoked() {
    let mut controller = PrivacyLifecycleController::new();
    let t0 = Instant::now();
    assert_eq!(controller.effective_mode(), PrivacyScreenMode::Off);
    let token = controller.begin(PrivacyScreenMode::MonitorPowerOff, t0);
    assert!(!mac_privacy_command_revoked(&controller, token));
    let _off_token = controller.force_target_off("测试撤销", t0);
    assert!(mac_privacy_command_revoked(&controller, token));
}

/// 连续两轮释放成功但拓扑为空/读取失败时始终待确认；只有后续真实拓扑确认在线才允许撤 CCD watchdog。
#[test]
fn release_pending_survives_consecutive_ok_empty_and_read_failure_until_online_confirmed() {
    let mut pending = true;
    let empty = DisplayTopologySnapshot::default();
    let first = advance_physical_display_release_state(&mut pending, Ok(&empty));
    assert!(matches!(
        first,
        PhysicalDisplayRecovery::PendingConfirmation(_)
    ));
    assert!(pending);
    assert!(!can_disarm_ccd_watchdog(pending, &first));

    let second = advance_physical_display_release_state(&mut pending, Ok(&empty));
    assert!(matches!(
        second,
        PhysicalDisplayRecovery::PendingConfirmation(_)
    ));
    assert!(pending, "第二轮释放成功也不得清待确认标记");
    assert!(!can_disarm_ccd_watchdog(pending, &second));

    let failed = advance_physical_display_release_state(&mut pending, Err("拓扑读取失败"));
    assert!(matches!(
        failed,
        PhysicalDisplayRecovery::PendingConfirmation(_)
    ));
    assert!(pending);

    let online = DisplayTopologySnapshot {
        entries: vec![DisplayTopologyEntry {
            device_name: "\\\\.\\DISPLAY1".to_owned(),
            active: true,
            primary: true,
            width: 1920,
            height: 1080,
            ..DisplayTopologyEntry::default()
        }],
    };
    let confirmed = advance_physical_display_release_state(&mut pending, Ok(&online));
    assert_eq!(confirmed, PhysicalDisplayRecovery::ConfirmedOnline);
    assert!(!pending);
    assert!(can_disarm_ccd_watchdog(pending, &confirmed));
}

/// 物理紧急退出：物理屏未确认在线或恢复报错时，必须中止锁屏/撤幕并返回错误保留恢复责任。
#[test]
fn emergency_exit_stops_before_lock_and_teardown_when_display_not_confirmed() {
    let mut unlocked = 0usize;
    let mut cursor_restored = 0usize;
    let mut locked = 0usize;
    let mut teardown = 0usize;
    let err = execute_emergency_privacy_exit_sequence(
        || unlocked += 1,
        || Ok(false),
        || cursor_restored += 1,
        || {
            locked += 1;
            Ok(())
        },
        || teardown += 1,
    )
    .expect_err("物理屏未确认在线时必须中止紧急退出并保留恢复责任");
    assert!(err.to_string().contains("未确认点亮"));
    assert_eq!(unlocked, 1);
    assert_eq!(cursor_restored, 1);
    assert_eq!(locked, 0, "未确认物理屏点亮前不得执行锁屏");
    assert_eq!(teardown, 0, "未确认物理屏点亮前不得撤除防窥幕");

    let mut locked_after_err = 0usize;
    let mut teardown_after_err = 0usize;
    let err = execute_emergency_privacy_exit_sequence(
        || {},
        || {
            Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "模拟物理屏恢复读取失败".to_owned(),
            })
        },
        || {},
        || {
            locked_after_err += 1;
            Ok(())
        },
        || teardown_after_err += 1,
    )
    .expect_err("恢复报错必须上抛");
    assert!(err.to_string().contains("模拟物理屏恢复读取失败"));
    assert_eq!(locked_after_err, 0);
    assert_eq!(teardown_after_err, 0);
}

/// 主动安全状态推送回调：通知触发全部回调，RAII 守卫退出后立即注销不再收到推送。
#[test]
fn privacy_state_push_registration_notifies_and_unregisters_on_drop() {
    let hits = Arc::new(AtomicUsize::new(0));
    let guard = PrivacyStatePushRegistration::new(Arc::new({
        let hits = Arc::clone(&hits);
        move || {
            hits.fetch_add(1, Ordering::SeqCst);
        }
    }));
    notify_privacy_state_push_callbacks();
    assert!(hits.load(Ordering::SeqCst) >= 1);
    drop(guard);
    let before = hits.load(Ordering::SeqCst);
    notify_privacy_state_push_callbacks();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before,
        "注销后不得再收到主动安全状态推送"
    );
}

/// 统一超时为 4 秒，且账本覆盖全部七类资源，逐项确认才清空。
#[test]
fn uniform_timeout_and_complete_resource_ledger() {
    assert_eq!(PRIVACY_TRANSITION_TIMEOUT, Duration::from_secs(4));
    let mut controller = PrivacyLifecycleController::new();
    let resources = [
        PrivacyResource::CurtainWindows,
        PrivacyResource::PhysicalDisplayTakeover,
        PrivacyResource::VirtualDisplaySlot,
        PrivacyResource::CursorHidden,
        PrivacyResource::InputLockReference,
        PrivacyResource::CcdWatchdog,
        PrivacyResource::CursorWatchdog,
    ];
    for resource in resources {
        controller.activate_resource(resource);
    }
    assert_eq!(
        controller.ledger().active_resources().len(),
        resources.len()
    );
    assert!(!controller.recovery_pending());
    controller.begin_all_recovery();
    assert!(!controller.ledger().has_active());
    assert_eq!(
        controller.ledger().pending_recovery_resources().len(),
        resources.len()
    );
    for resource in &resources[..resources.len() - 1] {
        controller.confirm_resource_recovered(*resource);
        assert!(controller.ledger().has_recovery());
        assert!(controller.recovery_pending());
    }
    controller.confirm_resource_recovered(resources[resources.len() - 1]);
    assert!(!controller.ledger().has_recovery());
}
