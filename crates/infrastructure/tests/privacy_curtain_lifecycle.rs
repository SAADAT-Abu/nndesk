//! 防窥真熄屏接管释放失败保留状态与重试成功回归测试。
//!
//! 设计原因：物理接管释放失败时若提前清旗标，后续 `Off` 会误判为未接管而跳过释放，
//! 造成虚拟屏/物理黑屏永久残留；此处锁定“仅成功才清旗标、失败上抛且可重试”不变量。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use nndesk_application::ports::system::HostPowerControlPort;
use nndesk_domain::PrivacyScreenMode;
use nndesk_infrastructure::platform::privacy_lifecycle::{
    CurtainSlotInitialVisibility, decide_curtain_slot_initial_visibility,
    plan_curtain_slot_initial_visibilities,
};
use nndesk_infrastructure::{
    DisplayCoverageBounds, DisplayTopologyEntry, DisplayTopologySnapshot, InfraError,
    LayoutSyncFailureAction, MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS, MacLayoutResyncStateMachine,
    MacPowerControl, PRIVACY_TRANSITION_TIMEOUT, PhysicalDisplayRecovery,
    PrivacyCompletionDecision, PrivacyLifecycleController, PrivacyLifecyclePhase, PrivacyResource,
    PrivacyStatePushRegistration, advance_physical_display_release_state, can_disarm_ccd_watchdog,
    classify_physical_display_recovery, decide_layout_sync_failure_action,
    execute_emergency_privacy_exit_sequence, mac_privacy_command_revoked,
    notify_mac_layout_topology_changed_for_test, notify_privacy_state_push_callbacks,
    register_mac_privacy_layout_change_callback, release_takeover_with,
    set_simulated_mac_layout_screens_for_test, simulated_mac_layout_snapshot,
};

static PRIVACY_PUSH_AND_LAYOUT_TEST_LOCK: Mutex<()> = Mutex::new(());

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
    assert!(err.to_string().contains("not confirmed as lit"));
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
    let _serial = PRIVACY_PUSH_AND_LAYOUT_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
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

/// 纯覆盖守卫状态机：新增扩展屏、置换新屏或单屏分辨率扩大时严禁回滚缩回旧集合，
/// 仅拔出副屏或同屏无扩张重排时允许安全回滚至旧窗口集合。
#[test]
fn coverage_guard_forbids_shrinking_rollback_when_new_display_added() {
    let display_a = DisplayCoverageBounds::new(1001, 0, 0, 1920, 1080);
    let display_b = DisplayCoverageBounds::new(1002, 1920, 0, 2560, 1440);
    let display_a_larger = DisplayCoverageBounds::new(1001, 0, 0, 2560, 1440);

    // 单屏 A -> 接入扩展屏 B：旧集合仅覆盖 A，禁止缩回单屏让 B 裸露。
    assert_eq!(
        decide_layout_sync_failure_action(&[display_a], &[display_a, display_b]),
        LayoutSyncFailureAction::PreserveFullCoverageAndResync
    );
    // 拔掉扩展屏 B：旧集合 {A, B} 仍覆盖 {A}，允许安全回滚。
    assert_eq!(
        decide_layout_sync_failure_action(&[display_a, display_b], &[display_a]),
        LayoutSyncFailureAction::RollbackToPreviousWindows
    );
    // 同屏 A 分辨率扩大：旧 1080p 窗无法覆盖 1440p，禁止缩回旧窗。
    assert_eq!(
        decide_layout_sync_failure_action(&[display_a], &[display_a_larger]),
        LayoutSyncFailureAction::PreserveFullCoverageAndResync
    );
    // 同屏同尺寸：允许回滚。
    assert_eq!(
        decide_layout_sync_failure_action(&[display_a], &[display_a]),
        LayoutSyncFailureAction::RollbackToPreviousWindows
    );
    // 替换不同 display_id 的同尺寸显示器：旧窗对应旧屏，禁止直接缩回。
    assert_eq!(
        decide_layout_sync_failure_action(
            &[DisplayCoverageBounds::by_display_id(1)],
            &[DisplayCoverageBounds::by_display_id(2)],
        ),
        LayoutSyncFailureAction::PreserveFullCoverageAndResync
    );
}

/// 拓扑排除有界重试状态机：指数退避封顶、达最大重试次数后停止排队，且新代次接管与取消立即失效旧代次。
#[test]
fn layout_resync_state_machine_enforces_bounded_retries_and_epoch_fencing() {
    let mut sm =
        MacLayoutResyncStateMachine::new(3, Duration::from_millis(50), Duration::from_millis(150));
    sm.schedule(10, vec![201, 202], Some("sck timeout".to_owned()));
    assert!(sm.is_pending());
    assert_eq!(sm.next_backoff(), Duration::from_millis(50));
    assert!(sm.mark_failed(10, "err1"));
    assert_eq!(sm.attempts(), 1);
    assert_eq!(sm.next_backoff(), Duration::from_millis(100));
    assert!(sm.mark_failed(10, "err2"));
    assert_eq!(sm.attempts(), 2);
    assert_eq!(sm.next_backoff(), Duration::from_millis(150));
    // 过期代次失败/成功不得推进或清空当前代次。
    assert!(!sm.mark_failed(9, "stale"));
    assert!(!sm.mark_succeeded(9));
    assert_eq!(sm.attempts(), 2);
    // 第 3 次失败触及上限，停止继续重试并保留最后错误。
    assert!(!sm.mark_failed(10, "err3"));
    assert!(!sm.is_pending());
    assert_eq!(sm.last_error(), Some("err3"));

    // 新代次重置预算，取消立即清空待重试任务。
    sm.schedule(11, vec![301], None);
    assert!(sm.is_pending());
    assert_eq!(sm.attempts(), 0);
    sm.cancel();
    assert!(!sm.is_pending());
    assert_eq!(MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS, 6);
}

/// P0 回归（跨平台可运行）：单屏 BlackoutCurtain -> 热插拔新增第二屏 B 且 SCK 排除首次同步失败时：
/// 1. 禁止回滚缩回单屏覆盖（保留 A+B 全屏窗口与黑屏遮罩生效）；
/// 2. 立即进入 `RecoveryPending` 并主动向已连接主控端推送 `recovery_pending = true`；
/// 3. 后台有界重试同步排除成功后自动退出 `RecoveryPending` 并再次推送 `recovery_pending = false`。
#[test]
fn hotplug_new_display_sync_failure_preserves_full_coverage_pushes_recovery_and_auto_heals() {
    let _serial = PRIVACY_PUSH_AND_LAYOUT_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());

    let display_a = DisplayCoverageBounds::new(1, 0, 0, 1920, 1080);
    let display_b = DisplayCoverageBounds::new(2, 1920, 0, 2560, 1440);

    let sync_calls = Arc::new(AtomicUsize::new(0));
    let synced_batches = Arc::new(Mutex::new(Vec::<Vec<u32>>::new()));
    let (retry_done_tx, retry_done_rx) = mpsc::channel::<()>();
    let retry_done_tx = Mutex::new(Some(retry_done_tx));

    let sync_calls_cb = Arc::clone(&sync_calls);
    let synced_batches_cb = Arc::clone(&synced_batches);
    let mp = Arc::new(MacPowerControl::new().with_privacy_exclusion_synchronizer(
        Arc::new(move |ids| {
            let attempt = sync_calls_cb.fetch_add(1, Ordering::SeqCst) + 1;
            synced_batches_cb
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(ids.to_vec());
            if attempt == 1 {
                return Err(InfraError::InvalidInput {
                    field: "privacy_exclusion",
                    reason: "模拟 SCShareableContent 热插拔瞬时超时".to_owned(),
                });
            }
            if let Ok(mut slot) = retry_done_tx.lock()
                && let Some(tx) = slot.take()
            {
                let _ = tx.send(());
            }
            Ok(())
        }),
        true,
    ));

    let (push_tx, push_rx) = mpsc::channel::<(PrivacyScreenMode, bool, bool)>();
    let mp_for_push = Arc::clone(&mp);
    let _push_reg = PrivacyStatePushRegistration::new(Arc::new(move || {
        let snap = simulated_mac_layout_snapshot();
        let _ = push_tx.send((
            mp_for_push.effective_privacy_mode(),
            mp_for_push.privacy_recovery_pending(),
            snap.curtain_revealed,
        ));
    }));

    mp.set_simulated_privacy_mode_for_test(PrivacyScreenMode::BlackoutCurtain);
    set_simulated_mac_layout_screens_for_test(vec![display_a], vec![101], true);

    // 热插拔接入扩展屏 B：新窗 [201, 202] 覆盖 A+B，首次同步排除失败。
    notify_mac_layout_topology_changed_for_test(vec![display_a, display_b], vec![201, 202]);

    // 验证 1：首次推送必须报告 BlackoutCurtain + recovery_pending=true + 遮罩已显影覆盖 A+B。
    let first_push = push_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("进入 RecoveryPending 时必须立即推送权威安全状态");
    assert_eq!(first_push, (PrivacyScreenMode::BlackoutCurtain, true, true));

    let after_fail_snap = simulated_mac_layout_snapshot();
    assert_eq!(
        after_fail_snap.active_displays,
        vec![display_a, display_b],
        "禁止回滚缩回单屏 A，必须保留 A+B 全屏覆盖"
    );
    assert_eq!(after_fail_snap.active_window_ids, vec![201, 202]);
    assert!(
        after_fail_snap.curtain_revealed,
        "覆盖守卫必须立即显影新增屏幕遮罩，防止旁人窥视 B"
    );
    assert_eq!(after_fail_snap.rollback_shrunk_blocked_count, 1);
    assert_eq!(after_fail_snap.rollback_performed_count, 0);

    // 验证 2：等待后台有界重试线程自动完成第 2 次同步排除并清除 recovery_pending。
    retry_done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("后台有界重试必须自动重新同步 SCK 排除列表");
    let second_push = push_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("重试自愈成功后必须再次推送状态清除 recovery_pending");
    assert_eq!(
        second_push,
        (PrivacyScreenMode::BlackoutCurtain, false, true)
    );
    assert!(!mp.privacy_recovery_pending());
    assert_eq!(
        mp.effective_privacy_mode(),
        PrivacyScreenMode::BlackoutCurtain
    );
    assert!(!mp.has_pending_layout_resync());

    let batches = synced_batches
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0], vec![201, 202, 101]);
    assert_eq!(batches[1], vec![201, 202]);

    register_mac_privacy_layout_change_callback(None);
}

/// P1-06：防窥幕布重建初始透明度决策：
/// 1. 首次准备期（未显影）全部屏幕保持 `alpha = 0.0` 延迟显影，防止黑屏自锁；
/// 2. 已显影热插拔换代时，仅已被旧幕布完整覆盖的屏幕保持 `alpha = 0.0` 无缝换代，
///    新增显示器、被替换新显示器及分辨率扩容屏幕必须立即 `alpha = 1.0` 遮挡，消除同步期泄密窗口。
#[test]
fn rebuild_curtain_visibility_defers_only_previously_covered_screens() {
    let display_a = DisplayCoverageBounds::new(1001, 0, 0, 1920, 1080);
    let display_b = DisplayCoverageBounds::new(1002, 1920, 0, 2560, 1440);
    let display_a_expanded = DisplayCoverageBounds::new(1001, 0, 0, 2560, 1440);
    let display_c_replaced = DisplayCoverageBounds::new(1003, 0, 0, 1920, 1080);

    // 首次开启两阶段准备期：尚未显影时所有屏幕必须延迟至 SCK 排除后再显影。
    assert_eq!(
        plan_curtain_slot_initial_visibilities(false, &[], &[display_a, display_b]),
        vec![
            (display_a, CurtainSlotInitialVisibility::DeferredHidden),
            (display_b, CurtainSlotInitialVisibility::DeferredHidden),
        ]
    );
    assert_eq!(
        CurtainSlotInitialVisibility::DeferredHidden.alpha_value(),
        0.0
    );
    assert_eq!(
        CurtainSlotInitialVisibility::ImmediateOpaque.alpha_value(),
        1.0
    );

    // 已显影状态热插拔新增扩展屏 B：A 已被旧可见幕布覆盖保持 0.0 无缝接管；B 必须立即 1.0 遮挡。
    assert_eq!(
        plan_curtain_slot_initial_visibilities(true, &[display_a], &[display_a, display_b]),
        vec![
            (display_a, CurtainSlotInitialVisibility::DeferredHidden),
            (display_b, CurtainSlotInitialVisibility::ImmediateOpaque),
        ]
    );

    // 按纯 display_id 集合匹配同样成立：已有屏 1 延迟显影，新接入屏 2 立即不透明。
    assert_eq!(
        decide_curtain_slot_initial_visibility(
            true,
            &[DisplayCoverageBounds::by_display_id(1)],
            &DisplayCoverageBounds::by_display_id(1),
        ),
        CurtainSlotInitialVisibility::DeferredHidden
    );
    assert_eq!(
        decide_curtain_slot_initial_visibility(
            true,
            &[DisplayCoverageBounds::by_display_id(1)],
            &DisplayCoverageBounds::by_display_id(2),
        ),
        CurtainSlotInitialVisibility::ImmediateOpaque
    );

    // 已有屏幕分辨率扩容或被不同 display_id 显示器替换：旧幕布无法覆盖新区域，必须立即 1.0 遮挡。
    assert_eq!(
        decide_curtain_slot_initial_visibility(true, &[display_a], &display_a_expanded),
        CurtainSlotInitialVisibility::ImmediateOpaque
    );
    assert_eq!(
        decide_curtain_slot_initial_visibility(true, &[display_a], &display_c_replaced),
        CurtainSlotInitialVisibility::ImmediateOpaque
    );

    // 拔掉副屏 B 仅保留已覆盖的主屏 A：A 保持 0.0 无闪烁换代。
    assert_eq!(
        plan_curtain_slot_initial_visibilities(true, &[display_a, display_b], &[display_a]),
        vec![(display_a, CurtainSlotInitialVisibility::DeferredHidden)]
    );
}

/// Gamma/真熄屏强制降级为黑幕时只能更新生效模式与接管状态，绝不能清除未解决的热插拔 `RecoveryPending`。
#[test]
fn note_mode_downgraded_updates_effective_without_clearing_recovery_pending() {
    let t0 = Instant::now();
    let mut controller = PrivacyLifecycleController::new();
    let token = controller.begin(PrivacyScreenMode::MonitorPowerOff, t0);
    controller.activate_resource(PrivacyResource::CurtainWindows);
    controller.activate_resource(PrivacyResource::PhysicalDisplayTakeover);
    controller.activate_resource(PrivacyResource::CcdWatchdog);
    assert!(matches!(
        controller.complete(token, Ok(PrivacyScreenMode::MonitorPowerOff), t0),
        PrivacyCompletionDecision::Applied {
            phase: PrivacyLifecyclePhase::Active,
            ..
        }
    ));

    controller.note_layout_failure("热插拔 SCK 同步失败", t0);
    assert!(controller.recovery_pending());

    controller.note_mode_downgraded(PrivacyScreenMode::BlackoutCurtain, t0);
    assert_eq!(
        controller.effective_mode(),
        PrivacyScreenMode::BlackoutCurtain
    );
    assert!(
        controller.recovery_pending(),
        "Gamma 降级绝不能掩盖未完成的热插拔 SCK RecoveryPending"
    );
    assert!(
        controller
            .ledger()
            .pending_recovery_resources()
            .contains(&PrivacyResource::CurtainWindows)
    );
    assert!(
        !controller
            .ledger()
            .has_active_resource(PrivacyResource::PhysicalDisplayTakeover)
    );
}

/// macOS 未绑定 SCK 排除器时直接拒绝开启且不滞留 `RecoveryPending`；物理紧急退出 `⌃⌥P` 立即取消挂起重试。
#[test]
fn mac_power_unsupported_without_sync_and_emergency_hotkey_cancels_resync() {
    let _serial = PRIVACY_PUSH_AND_LAYOUT_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());

    let mp = MacPowerControl::new();
    let err = mp
        .set_privacy_mode(PrivacyScreenMode::BlackoutCurtain)
        .expect_err("未绑定窗口排除同步器时必须拒绝开启防窥");
    assert!(err.to_string().contains("window exclusion coordinator"));
    assert!(
        !mp.privacy_recovery_pending(),
        "零 OS 资源创建前拒绝不得残留 RecoveryPending"
    );

    let display_a = DisplayCoverageBounds::new(1, 0, 0, 1920, 1080);
    let display_b = DisplayCoverageBounds::new(2, 1920, 0, 2560, 1440);
    let mp_sync = MacPowerControl::new().with_privacy_exclusion_synchronizer(
        Arc::new(|_| {
            Err(InfraError::InvalidInput {
                field: "privacy_exclusion",
                reason: "模拟热插拔同步失败".to_owned(),
            })
        }),
        true,
    );
    mp_sync.set_simulated_privacy_mode_for_test(PrivacyScreenMode::BlackoutCurtain);
    set_simulated_mac_layout_screens_for_test(vec![display_a], vec![101], true);
    notify_mac_layout_topology_changed_for_test(vec![display_a, display_b], vec![201, 202]);
    assert!(mp_sync.has_pending_layout_resync());

    nndesk_infrastructure::handle_mac_emergency_hotkey_reset();
    assert!(
        !mp_sync.has_pending_layout_resync(),
        "⌃⌥P 紧急退出必须立即取消排队的拓扑重试"
    );
    assert_eq!(mp_sync.effective_privacy_mode(), PrivacyScreenMode::Off);
    register_mac_privacy_layout_change_callback(None);
}
