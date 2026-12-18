//! 宿主安全命令凭证生命周期回归测试：覆盖入队前撤销、执行后撤销补偿与超时迟到副作用补偿。
//!
//! 设计原因：隐私屏/物理输入锁阻塞任务在 6s 超时或断线后仍可能迟到生效，
//! 必须由全局凭证保证副作用前拦截、副作用后补偿且绝不重复补偿。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, HostPlatformCapabilities, RemotePowerAction, SECURITY_RESOURCE_INPUT_LOCK,
    SECURITY_RESOURCE_PRIVACY_SCREEN, SecurityCommandOutcome, SecurityCommandTicket,
    active_security_command_count, clear_security_resource_ownership,
    compensate_privacy_mode_to_prior_mode, ensure_platform_security_effect_allowed,
    ports::system::HostPowerControlPort, record_platform_security_effect_outcome,
    register_security_command, revoke_security_commands_for_owner, run_security_command,
    run_security_command_with_cancel,
    security_command::security_registry_diagnostics_for_owner_prefix, security_resource_owned_by,
    security_resource_recovery_pending_for_owner,
};
use nndesk_domain::PrivacyScreenMode;
use tokio::sync::oneshot;

type TestResult = Result<(), Box<dyn Error>>;

/// 进程级隐私屏资源槽跨 owner 共享，相关测试串行化避免并行测试互相接管代次。
static PRIVACY_RESOURCE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// 全局 `held_resources[SECURITY_RESOURCE_INPUT_LOCK]` 槽跨测试共享，相关回归测试串行化。
static INPUT_LOCK_RESOURCE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 凭证在进入原生副作用前被撤销时，不得执行操作也不得补偿。
#[tokio::test]
async fn revoked_before_start_aborts_without_side_effect_or_compensation() -> TestResult {
    let owner = "security-test-before";
    let credential = register_security_command(owner, "privacy", Duration::from_secs(5));
    assert_eq!(active_security_command_count(owner), 1);
    let revoked = revoke_security_commands_for_owner(owner);
    assert_eq!(revoked, 1);
    assert!(credential.is_cancelled());
    assert_eq!(active_security_command_count(owner), 0);

    let effects = Arc::new(AtomicUsize::new(0));
    let compensation = Arc::new(AtomicUsize::new(0));
    let effects_op = Arc::clone(&effects);
    let compensation_op = Arc::clone(&compensation);
    let outcome = run_security_command(
        credential,
        Duration::from_secs(5),
        move |_ticket| {
            effects_op.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        move |_ticket| {
            compensation_op.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .await;
    assert_eq!(outcome, SecurityCommandOutcome::AbortedBeforeEffect);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    assert_eq!(compensation.load(Ordering::SeqCst), 0);
    Ok(())
}

/// 原副作用已执行后凭证才被撤销，必须返回 `RevokedAfterEffect` 并恰好补偿一次。
#[tokio::test]
async fn revoked_after_effect_runs_compensation_exactly_once() -> TestResult {
    let owner = "security-test-after";
    let credential = register_security_command(owner, "privacy", Duration::from_secs(5));
    let credential_for_task = credential.clone();
    let effects = Arc::new(AtomicUsize::new(0));
    let compensation = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();

    let effects_op = Arc::clone(&effects);
    let compensation_op = Arc::clone(&compensation);
    let task = tokio::spawn(async move {
        run_security_command(
            credential_for_task,
            Duration::from_secs(5),
            move |_ticket| {
                effects_op.fetch_add(1, Ordering::SeqCst);
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            },
            move |_ticket| {
                compensation_op.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
    });

    started_rx.await?;
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert!(credential.cancel("会话断线撤销"));
    release_tx.send(())?;
    let outcome = task.await?;
    assert!(matches!(
        outcome,
        SecurityCommandOutcome::RevokedAfterEffect {
            op_error: None,
            compensation_error: None,
        }
    ));
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(compensation.load(Ordering::SeqCst), 1);
    Ok(())
}

/// 确定性撤销/迟到副作用路径：用 oneshot 握手确认副作用已开始后再撤销凭证，
/// 不依赖短超时竞态；释放阻塞后必须补偿恰好一次。
#[tokio::test]
async fn timeout_revokes_credential_and_late_side_effect_compensates() -> TestResult {
    let owner = "security-test-timeout";
    let credential = register_security_command(owner, "privacy", Duration::from_secs(5));
    let credential_for_task = credential.clone();
    let credential_for_cancel = credential.clone();
    let effects = Arc::new(AtomicUsize::new(0));
    let compensation = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (compensated_tx, compensated_rx) = oneshot::channel();
    let compensated_slot = Arc::new(Mutex::new(Some(compensated_tx)));

    let effects_op = Arc::clone(&effects);
    let compensation_op = Arc::clone(&compensation);
    let compensation_slot = Arc::clone(&compensated_slot);
    let task = tokio::spawn(async move {
        run_security_command(
            credential_for_task,
            Duration::from_secs(5),
            move |_ticket| {
                effects_op.fetch_add(1, Ordering::SeqCst);
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            },
            move |_ticket| {
                compensation_op.fetch_add(1, Ordering::SeqCst);
                if let Ok(mut slot) = compensation_slot.lock()
                    && let Some(tx) = slot.take()
                {
                    let _ = tx.send(());
                }
                Ok(())
            },
        )
        .await
    });

    started_rx.await?;
    assert!(credential_for_cancel.cancel("安全命令执行超时"));
    assert!(credential.is_cancelled());
    assert_eq!(
        credential.cancel_reason().as_deref(),
        Some("安全命令执行超时")
    );
    release_tx.send(())?;
    let outcome = task.await?;
    assert!(matches!(
        outcome,
        SecurityCommandOutcome::RevokedAfterEffect {
            op_error: None,
            compensation_error: None,
        }
    ));
    compensated_rx.await?;
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(compensation.load(Ordering::SeqCst), 1);
    Ok(())
}

/// 同一 owner/target 新代次登记后，旧代次副作用必须在平台入口前被代次闸门拦截。
#[tokio::test]
async fn newer_owner_generation_blocks_stale_side_effect_before_platform_call() -> TestResult {
    let owner = "security-test-superseded-before";
    let stale = register_security_command(owner, "privacy", Duration::from_secs(5));
    let current = register_security_command(owner, "privacy", Duration::from_secs(5));
    let effects = Arc::new(AtomicUsize::new(0));
    let effects_op = Arc::clone(&effects);
    let outcome = run_security_command(
        stale,
        Duration::from_secs(5),
        move |_ticket| {
            ensure_platform_security_effect_allowed()?;
            effects_op.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        |_ticket| Ok(()),
    )
    .await;
    assert_eq!(outcome, SecurityCommandOutcome::AbortedBeforeEffect);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    let _ = current.cancel("测试清理");
    current.mark_finished();
    Ok(())
}

/// 仅登记新代次尚未提交 OS 副作用时，不得提前剥夺旧已执行请求的撤销补偿资格。
#[tokio::test]
async fn registered_newer_generation_does_not_preempt_old_compensation() -> TestResult {
    let owner = "security-test-superseded-comp";
    let stale = register_security_command(owner, "privacy", Duration::from_secs(5));
    let stale_for_task = stale.clone();
    let compensation = Arc::new(AtomicUsize::new(0));
    let compensation_op = Arc::clone(&compensation);
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let task = tokio::spawn(async move {
        run_security_command(
            stale_for_task,
            Duration::from_secs(5),
            move |_ticket| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            },
            move |_ticket| {
                compensation_op.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
    });
    started_rx.await?;
    let _ = stale.cancel("会话断线撤销旧代次");
    let current = register_security_command(owner, "privacy", Duration::from_secs(5));
    release_tx.send(())?;
    let outcome = task.await?;
    assert!(matches!(
        outcome,
        SecurityCommandOutcome::RevokedAfterEffect {
            op_error: None,
            compensation_error: None,
        }
    ));
    assert_eq!(compensation.load(Ordering::SeqCst), 1);
    let _ = current.cancel("测试清理");
    current.mark_finished();
    Ok(())
}

/// 新代次真正提交 OS 副作用完成接管后，旧代次迟到补偿必须跳过，绝不能覆盖新代次状态。
#[tokio::test]
async fn committed_newer_generation_blocks_stale_compensation() -> TestResult {
    let owner = "security-test-committed-superseded-comp";
    let stale = register_security_command(owner, "privacy-committed", Duration::from_secs(5));
    let stale_for_task = stale.clone();
    let compensation = Arc::new(AtomicUsize::new(0));
    let compensation_op = Arc::clone(&compensation);
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let task = tokio::spawn(async move {
        run_security_command(
            stale_for_task,
            Duration::from_secs(5),
            move |ticket| {
                ticket.record_outcome(true);
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            },
            move |_ticket| {
                compensation_op.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
    });
    started_rx.await?;
    let _ = stale.cancel("会话断线撤销旧代次");
    let current = register_security_command(owner, "privacy-committed", Duration::from_secs(5));
    let current_for_task = current.clone();
    let applied = run_security_command(
        current_for_task,
        Duration::from_secs(5),
        |ticket| {
            ticket.record_outcome(true);
            Ok(())
        },
        |_ticket| Ok(()),
    )
    .await;
    assert_eq!(applied, SecurityCommandOutcome::Applied);
    release_tx.send(())?;
    let outcome = task.await?;
    assert!(matches!(
        outcome,
        SecurityCommandOutcome::RevokedAfterEffect {
            op_error: None,
            compensation_error: None,
        }
    ));
    assert_eq!(compensation.load(Ordering::SeqCst), 0);
    current.mark_finished();
    Ok(())
}

/// 平台副作用与资源归属按真实 owner 记录，其他会话断线守卫无法误认领或清理。
#[tokio::test]
async fn platform_effect_records_owner_scoped_resource_ownership() -> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner_a = "security-test-owner-a";
    let owner_b = "security-test-owner-b";
    let credential = register_security_command(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let outcome = run_security_command(
        credential,
        Duration::from_secs(5),
        |_ticket| {
            ensure_platform_security_effect_allowed()?;
            record_platform_security_effect_outcome(true);
            Ok(())
        },
        |_ticket| Ok(()),
    )
    .await;
    assert_eq!(outcome, SecurityCommandOutcome::Applied);
    assert!(security_resource_owned_by(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    assert!(!security_resource_owned_by(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    nndesk_application::clear_security_resource_ownership(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
    );
    assert!(security_resource_owned_by(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    nndesk_application::clear_security_resource_ownership(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
    );
    assert!(!security_resource_owned_by(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    Ok(())
}

/// 原生操作失败但凭证仍有效时返回 `Failed`，不误报超时或已补偿。
#[tokio::test]
async fn failed_operation_reports_failure_without_compensation() -> TestResult {
    let owner = "security-test-failed";
    let credential = register_security_command(owner, "privacy", Duration::from_secs(5));
    let compensation = Arc::new(AtomicUsize::new(0));
    let compensation_op = Arc::clone(&compensation);
    let outcome = run_security_command(
        credential,
        Duration::from_secs(5),
        |_ticket| Err(AppError::Internal("模拟隐私屏切换失败".to_owned())),
        move |_ticket| {
            compensation_op.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .await;
    match outcome {
        SecurityCommandOutcome::Failed(reason) => {
            assert!(reason.contains("模拟隐私屏切换失败"));
        }
        other => panic!("应返回 Failed，实际：{other:?}"),
    }
    assert_eq!(compensation.load(Ordering::SeqCst), 0);
    Ok(())
}

/// A→B 接管回归：新 owner 登记/生效隐私屏代次后，旧 A 的迟到补偿与票据必须被条件式跳过，
/// 不得发送 Off 覆盖 B 的权威状态；断线守卫只清理自身陈旧归属。
#[tokio::test]
async fn owner_b_privacy_takeover_blocks_stale_a_compensation_and_preserves_b_ownership()
-> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner_a = "security-test-takeover-a";
    let owner_b = "security-test-takeover-b";
    let credential_a = register_security_command(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let credential_a_for_task = credential_a.clone();
    let compensation_a = Arc::new(AtomicUsize::new(0));
    let compensation_a_op = Arc::clone(&compensation_a);
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let task = tokio::spawn(async move {
        run_security_command(
            credential_a_for_task,
            Duration::from_secs(5),
            move |ticket| {
                ticket.record_outcome(true);
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            },
            move |_ticket| {
                compensation_a_op.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
    });
    started_rx.await?;
    assert!(security_resource_owned_by(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    assert!(credential_a.cancel("A 会话断线撤销"));
    let credential_b = register_security_command(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let outcome_b = run_security_command(
        credential_b.clone(),
        Duration::from_secs(5),
        |ticket| {
            ticket.record_outcome(true);
            Ok(())
        },
        |_ticket| Ok(()),
    )
    .await;
    assert_eq!(outcome_b, SecurityCommandOutcome::Applied);
    assert!(security_resource_owned_by(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    assert!(!security_resource_owned_by(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    release_tx.send(())?;
    let outcome_a = task.await?;
    assert!(matches!(
        outcome_a,
        SecurityCommandOutcome::RevokedAfterEffect {
            op_error: None,
            compensation_error: None,
        }
    ));
    assert_eq!(compensation_a.load(Ordering::SeqCst), 0);
    let direct = nndesk_application::compensate_security_command_if_revoked(&credential_a, || {
        compensation_a.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    assert_eq!(
        direct,
        nndesk_application::SecurityCompensationOutcome::SkippedSuperseded
    );
    assert_eq!(compensation_a.load(Ordering::SeqCst), 0);
    assert!(
        nndesk_application::SecurityCommandTicket::compensation(&credential_a)
            .check()
            .is_err()
    );
    assert!(security_resource_owned_by(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    nndesk_application::clear_security_resource_ownership(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
    );
    Ok(())
}

/// 真实超时路径：阻塞操作超过 timeout 后外层返回 TimedOut，迟到完成只补偿一次并完成凭证收尾。
#[tokio::test(start_paused = true)]
async fn real_timeout_compensates_late_operation_exactly_once() -> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner = "security-test-real-timeout";
    let credential = register_security_command(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let credential_for_task = credential.clone();
    let compensation = Arc::new(AtomicUsize::new(0));
    let compensation_op = Arc::clone(&compensation);
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (compensated_tx, compensated_rx) = oneshot::channel();
    let compensated_slot = Arc::new(Mutex::new(Some(compensated_tx)));
    let compensation_slot = Arc::clone(&compensated_slot);
    let task = tokio::spawn(async move {
        run_security_command(
            credential_for_task,
            Duration::from_millis(40),
            move |ticket| {
                ticket.record_outcome(true);
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            },
            move |_ticket| {
                compensation_op.fetch_add(1, Ordering::SeqCst);
                if let Ok(mut slot) = compensation_slot.lock()
                    && let Some(tx) = slot.take()
                {
                    let _ = tx.send(());
                }
                Ok(())
            },
        )
        .await
    });
    started_rx.await?;
    // 暂停时钟下必须显式推进到 40ms 期限，杜绝真实时间调度竞态。
    tokio::time::advance(Duration::from_millis(40)).await;
    let outcome = task.await?;
    assert_eq!(outcome, SecurityCommandOutcome::TimedOut);
    release_tx.send(())?;
    compensated_rx.await?;
    while !credential.is_finished() {
        tokio::task::yield_now().await;
    }
    assert_eq!(compensation.load(Ordering::SeqCst), 1);
    nndesk_application::clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    Ok(())
}

/// 仅登记未提交的新 owner 不得阻断旧 owner 条件释放；已真正提交 OS 副作用的接管才拒绝。
#[tokio::test]
async fn conditional_privacy_release_ignores_uncommitted_owner_but_blocks_committed_takeover()
-> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner_a = "security-test-conditional-release-a";
    let owner_b = "security-test-conditional-release-b";
    let credential_a = register_security_command(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    nndesk_application::SecurityCommandTicket::effect(&credential_a).record_outcome(true);
    assert!(security_resource_owned_by(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    let credential_b = register_security_command(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let allowed_release =
        nndesk_application::SecurityCommandTicket::conditional_privacy_release(owner_a);
    allowed_release.check()?;
    allowed_release.record_outcome(false);
    assert!(!security_resource_owned_by(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    let _ = credential_b.cancel("测试撤销未提交新 owner 请求");
    credential_b.mark_finished();
    credential_a.mark_finished();

    let credential_a2 = register_security_command(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let ticket_a2 = nndesk_application::SecurityCommandTicket::effect(&credential_a2);
    ticket_a2.record_outcome(true);
    let credential_b2 = register_security_command(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let ticket_b2 = nndesk_application::SecurityCommandTicket::effect(&credential_b2);
    ticket_b2.record_outcome(true);
    let blocked_release =
        nndesk_application::SecurityCommandTicket::conditional_privacy_release(owner_a);
    assert!(blocked_release.check().is_err());
    assert!(blocked_release.is_conditional_privacy_release_skipped());
    assert!(security_resource_owned_by(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    ticket_b2.record_outcome(false);
    assert!(!security_resource_owned_by(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    credential_b2.mark_finished();
    credential_a2.mark_finished();
    Ok(())
}

/// 记录 `set_privacy_mode_with_ticket` 调用目标模式的测试桩，
/// 用于验证迟到补偿按 `prior_mode` 回退而非盲目全局 Off。
struct RecordingPowerControl {
    current_mode: Mutex<PrivacyScreenMode>,
    compensation_targets: Mutex<Vec<PrivacyScreenMode>>,
}

impl RecordingPowerControl {
    fn new(initial: PrivacyScreenMode) -> Self {
        Self {
            current_mode: Mutex::new(initial),
            compensation_targets: Mutex::new(Vec::new()),
        }
    }
}

impl HostPowerControlPort for RecordingPowerControl {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities::default()
    }

    fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        *self.current_mode.lock().unwrap() = mode;
        Ok(())
    }

    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Ok(())
    }

    fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
        Ok(())
    }

    fn effective_privacy_mode(&self) -> PrivacyScreenMode {
        *self.current_mode.lock().unwrap()
    }

    fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &SecurityCommandTicket,
    ) -> Result<(), AppError> {
        ticket.check()?;
        if ticket.is_compensating() {
            self.compensation_targets.lock().unwrap().push(mode);
        }
        *self.current_mode.lock().unwrap() = mode;
        Ok(())
    }
}

/// 场景 A：已有 BlackoutCurtain 活跃幕布，二次切换至 MonitorPowerOff 时在 `try_commit_effect`
/// 前撤销。平台侧 `try_commit_effect` 原子返回 false，本地回滚恢复原 BlackoutCurtain，
/// `effect_committed` 保持 false，外层绝不触发全局 Off 补偿。
///
/// 若撤回 `try_commit_effect` 原子提交修复（回退为先检查后提交的非原子路径），
/// 撤销与提交之间的窗口会让 `effect_committed` 被错误置真，外层补偿计数将变为 1，测试必然失败。
#[tokio::test]
async fn second_switch_revoked_before_try_commit_rolls_back_locally_without_global_off()
-> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner = "security-test-try-commit-rollback";
    // 前置：已有 BlackoutCurtain 活跃幕布并完成归属登记。
    let prior = register_security_command(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    SecurityCommandTicket::effect(&prior).record_outcome(true);
    prior.mark_finished();
    assert!(security_resource_owned_by(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    let switch = register_security_command(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let switch_for_op = switch.clone();
    let switch_for_assert = switch.clone();
    let compensation = Arc::new(AtomicUsize::new(0));
    let compensation_op = Arc::clone(&compensation);
    let commit_returned = Arc::new(AtomicUsize::new(0));
    let commit_returned_op = Arc::clone(&commit_returned);

    let outcome = run_security_command(
        switch,
        Duration::from_secs(5),
        move |ticket| {
            // 模拟平台完成切换后、调用 try_commit_effect 前发生撤销：
            // 真实平台链路在此窗口内 cancel，随后 try_commit_effect 原子判定失败。
            let _ = switch_for_op.cancel("try_commit_effect 前超时撤销");
            let committed = ticket.try_commit_effect(true);
            commit_returned_op.store(usize::from(committed), Ordering::SeqCst);
            if committed {
                Ok(())
            } else {
                // 平台本地回滚链路：恢复 prior_mode，abort_uncommitted，不登记 effect_committed。
                Err(AppError::InvalidState(
                    "try_commit_effect 返回 false，已本地回滚原 BlackoutCurtain".to_owned(),
                ))
            }
        },
        move |_ticket| {
            compensation_op.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .await;

    // try_commit_effect 必须返回 false（撤销已发生），effect_committed 未被置位。
    assert_eq!(commit_returned.load(Ordering::SeqCst), 0);
    assert!(!switch_for_assert.effect_committed());
    // 本地回滚路径返回错误且未提交副作用 → AbortedBeforeEffect，外层补偿零触发。
    assert_eq!(outcome, SecurityCommandOutcome::AbortedBeforeEffect);
    assert_eq!(compensation.load(Ordering::SeqCst), 0);
    // 原 BlackoutCurtain 归属必须保留，未被全局 Off 补偿清除。
    assert!(security_resource_owned_by(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    nndesk_application::clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    Ok(())
}

/// 场景 B：已有 BlackoutCurtain 活跃幕布，二次切换在 `try_commit_effect` 提交**之后**
/// 才因超时触发外层迟到补偿。补偿必须按 `prior_mode`（BlackoutCurtain）回退恢复，
/// 而非盲目全局 Off 误关原幕布。
///
/// 若撤回 `compensate_privacy_mode_to_prior_mode` 修复（回退为盲目 Off），
/// 记录到的补偿目标将是 Off 而非 BlackoutCurtain，测试必然失败。
#[tokio::test]
async fn second_switch_committed_then_timeout_compensates_to_prior_mode_not_off() -> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner = "security-test-committed-late-compensation";
    let prior_mode = PrivacyScreenMode::BlackoutCurtain;

    // 前置：已有 BlackoutCurtain 活跃幕布并完成归属登记。
    let prior = register_security_command(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    SecurityCommandTicket::effect(&prior).record_outcome(true);
    prior.mark_finished();
    assert!(security_resource_owned_by(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    let control = Arc::new(RecordingPowerControl::new(prior_mode));
    let control_for_comp = Arc::clone(&control);

    let switch = register_security_command(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let switch_for_op = switch.clone();
    let switch_for_cancel = switch.clone();
    let (committed_tx, committed_rx) = oneshot::channel();
    let committed_slot = Arc::new(Mutex::new(Some(committed_tx)));
    let committed_slot_op = Arc::clone(&committed_slot);
    // 双向握手：worker 提交后阻塞等待测试方显式放行，100% 确定性零 sleep。
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel::<()>();

    let task = tokio::spawn(async move {
        run_security_command(
            switch,
            Duration::from_secs(5),
            move |ticket| {
                // 平台完成切换并成功提交：try_commit_effect 原子返回 true，effect_committed 置位。
                let committed = ticket.try_commit_effect(true);
                assert!(committed, "提交前票据仍有效，try_commit_effect 必须成功");
                if let Ok(mut slot) = committed_slot_op.lock()
                    && let Some(tx) = slot.take()
                {
                    let _ = tx.send(());
                }
                // 提交后阻塞等待测试方取消凭证并显式放行，杜绝固定 sleep 的调度竞态。
                let _ = proceed_rx.recv();
                Ok(())
            },
            move |ticket| {
                // 外层迟到补偿：按 prior_mode 回退，必须恢复 BlackoutCurtain 而非 Off。
                compensate_privacy_mode_to_prior_mode(control_for_comp.as_ref(), prior_mode, ticket)
            },
        )
        .await
    });

    // 等待平台侧 try_commit_effect 提交成功后，再撤销凭证模拟外层超时。
    committed_rx.await?;
    assert!(switch_for_op.effect_committed());
    let _ = switch_for_cancel.cancel("try_commit_effect 提交后超时撤销");
    // 显式放行 worker，使其从阻塞中返回并触发外层迟到补偿判定。
    proceed_tx.send(())?;

    let outcome = task.await?;
    // 提交后撤销 → RevokedAfterEffect，外层补偿被触发。
    assert!(matches!(
        outcome,
        SecurityCommandOutcome::RevokedAfterEffect {
            op_error: None,
            compensation_error: None,
        }
    ));

    // 核心断言：补偿目标必须是 prior_mode（BlackoutCurtain），绝不是 Off。
    let targets = control.compensation_targets.lock().unwrap();
    assert_eq!(targets.len(), 1, "迟到补偿必须恰好执行一次");
    assert_eq!(
        targets[0], prior_mode,
        "二次切换迟到补偿必须回退到 prior_mode={prior_mode:?}，严禁盲目全局 Off"
    );
    // 最终模式仍为 BlackoutCurtain，原幕布未被关闭。
    assert_eq!(control.effective_privacy_mode(), prior_mode);
    drop(targets);

    nndesk_application::clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    Ok(())
}

/// P0 回归：断线释放（条件释放 Off 并清除归属）必须推进 `committed_owner_generation`，
/// 令断线前已提交的二次切换的迟到 `prior_mode` 补偿全部失效，绝不重新开启黑幕。
///
/// 若撤回 `clear_security_resource_ownership` 中的代次推进修复，
/// 断线前命令的 `can_compensate_effect` 仍返回 true，补偿会按 `prior_mode` 重开幕布，测试必然失败。
#[tokio::test]
async fn disconnect_release_advances_generation_and_blocks_prior_mode_late_compensation()
-> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner = "security-test-disconnect-release-generation";

    // 前置：已有 BlackoutCurtain 活跃幕布并完成归属登记。
    let prior = register_security_command(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    SecurityCommandTicket::effect(&prior).record_outcome(true);
    prior.mark_finished();
    assert!(security_resource_owned_by(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    // 二次切换：提交成功（effect_committed = true），随后被断线撤销。
    let switch = register_security_command(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let switch_ticket = SecurityCommandTicket::effect(&switch);
    assert!(
        switch_ticket.try_commit_effect(true),
        "二次切换提交前票据有效，try_commit_effect 必须成功"
    );
    assert!(switch.effect_committed());

    // 断线释放：条件释放 Off 并清除归属，必须推进 committed_owner_generation。
    nndesk_application::clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    assert!(!security_resource_owned_by(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    // 断线撤销二次切换凭证。
    let _ = switch.cancel("会话断线撤销");

    // 断线前的迟到补偿必须被跳过：committed_owner_generation 已推进至严格大于该命令代次。
    let compensation_called = Arc::new(AtomicUsize::new(0));
    let compensation_called_op = Arc::clone(&compensation_called);
    let outcome = nndesk_application::compensate_security_command_if_revoked(&switch, || {
        compensation_called_op.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    assert_eq!(
        outcome,
        nndesk_application::SecurityCompensationOutcome::SkippedSuperseded,
        "断线释放后断线前的迟到补偿必须被跳过，绝不按 prior_mode 重开幕布"
    );
    assert_eq!(
        compensation_called.load(Ordering::SeqCst),
        0,
        "补偿闭包绝不允许被执行"
    );

    // 补偿票据的 check 也必须失败。
    assert!(
        SecurityCommandTicket::compensation(&switch)
            .check()
            .is_err(),
        "断线释放后旧补偿票据必须失效"
    );
    Ok(())
}

/// P0 回归（关闭命令路径）：关闭命令执行 `try_commit_effect(false)` 已提前移除 `held_resources`，
/// 紧接着断线时 `clear_security_resource_ownership` 发现 `clear_held == false`。
/// 修复后只要没有其他 owner 持有，仍须推进 `committed_owner_generation`，
/// 令旧关闭命令的 `prior_mode` 迟到补偿返回 `SkippedSuperseded`，绝不重开黑幕。
///
/// 若撤回修复（仅 `clear_held == true` 时推进），断线清理不会推进代次，
/// 旧关闭命令的补偿资格仍然有效，测试必然失败。
#[tokio::test]
async fn close_command_committed_off_then_disconnect_blocks_prior_mode_late_compensation()
-> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner = "security-test-close-cmd-disconnect";

    // 前置：已有 BlackoutCurtain 活跃幕布并完成归属登记。
    let prior = register_security_command(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    SecurityCommandTicket::effect(&prior).record_outcome(true);
    prior.mark_finished();
    assert!(security_resource_owned_by(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    // 关闭命令：try_commit_effect(false) 提交 Off，提前移除 held_resources。
    let close_cmd = register_security_command(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let close_ticket = SecurityCommandTicket::effect(&close_cmd);
    assert!(
        close_ticket.try_commit_effect(false),
        "关闭命令提交前票据有效，try_commit_effect(false) 必须成功"
    );
    assert!(close_cmd.effect_committed());
    // try_commit_effect(false) 已将 held_resources 移除，归属查询返回 false。
    assert!(!security_resource_owned_by(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    // 断线清理：clear_held == false（held_resources 已被 try_commit_effect(false) 移除），
    // 但修复后只要没有其他 owner 持有，仍须推进 committed_owner_generation。
    nndesk_application::clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);

    // 断线撤销关闭命令凭证。
    let _ = close_cmd.cancel("会话断线撤销");

    // 旧关闭命令的 prior_mode 迟到补偿必须被跳过，绝不按 prior_mode 重开黑幕。
    let compensation_called = Arc::new(AtomicUsize::new(0));
    let compensation_called_op = Arc::clone(&compensation_called);
    let outcome = nndesk_application::compensate_security_command_if_revoked(&close_cmd, || {
        compensation_called_op.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    assert_eq!(
        outcome,
        nndesk_application::SecurityCompensationOutcome::SkippedSuperseded,
        "关闭命令 try_commit_effect(false) 后断线，迟到补偿必须被跳过"
    );
    assert_eq!(
        compensation_called.load(Ordering::SeqCst),
        0,
        "补偿闭包绝不允许被执行"
    );

    // 补偿票据的 check 也必须失败。
    assert!(
        SecurityCommandTicket::compensation(&close_cmd)
            .check()
            .is_err(),
        "断线清理后旧关闭命令的补偿票据必须失效"
    );
    Ok(())
}

/// P2 回归（A-10）：100 轮多会话创建/加锁/解锁与断线清理后，`SecurityCommandRegistry` 中
/// 物理输入锁维度的 `latest_registered_generation` 与 `committed_owner_generation` 必须全部回收归零。
#[tokio::test]
async fn multi_session_input_lock_lifecycle_reclaims_registry_generations_to_zero() -> TestResult {
    let _serial = INPUT_LOCK_RESOURCE_TEST_LOCK.lock().await;
    let lock_prefix = "host-session-a10-lock-";
    for idx in 0..100usize {
        let owner = format!("{lock_prefix}{idx}");
        let lock_cred =
            register_security_command(&owner, SECURITY_RESOURCE_INPUT_LOCK, Duration::from_secs(5));
        let lock_outcome = run_security_command(
            lock_cred,
            Duration::from_secs(5),
            |ticket| {
                assert!(ticket.try_commit_effect(true));
                Ok(())
            },
            |_ticket| Ok(()),
        )
        .await;
        assert_eq!(lock_outcome, SecurityCommandOutcome::Applied);

        // 持锁期间必须保留归属与代次条目，绝不提前回收。
        let held_diag = security_registry_diagnostics_for_owner_prefix(lock_prefix);
        assert_eq!(held_diag.input_lock_latest_registered_count, 1);
        assert_eq!(held_diag.input_lock_committed_owner_count, 1);
        assert!(held_diag.input_lock_held_by_prefix);

        let unlock_cred =
            register_security_command(&owner, SECURITY_RESOURCE_INPUT_LOCK, Duration::from_secs(5));
        let unlock_outcome = run_security_command(
            unlock_cred,
            Duration::from_secs(5),
            |ticket| {
                assert!(ticket.try_commit_effect(false));
                Ok(())
            },
            |_ticket| Ok(()),
        )
        .await;
        assert_eq!(unlock_outcome, SecurityCommandOutcome::Applied);
    }

    let after_unlock = security_registry_diagnostics_for_owner_prefix(lock_prefix);
    assert_eq!(after_unlock.input_lock_latest_registered_count, 0);
    assert_eq!(after_unlock.input_lock_committed_owner_count, 0);
    assert_eq!(after_unlock.input_lock_active_count, 0);
    assert_eq!(after_unlock.input_lock_recovery_owner_count, 0);
    assert_eq!(after_unlock.input_lock_unfinished_entry_count, 0);
    assert!(!after_unlock.input_lock_held_by_prefix);

    // 另一组 100 轮：加锁后直接走断线守卫清理（未发解锁命令），也必须全部回收归零。
    let disc_prefix = "host-session-a10-disc-";
    for idx in 0..100usize {
        let owner = format!("{disc_prefix}{idx}");
        let lock_cred =
            register_security_command(&owner, SECURITY_RESOURCE_INPUT_LOCK, Duration::from_secs(5));
        let outcome = run_security_command(
            lock_cred,
            Duration::from_secs(5),
            |ticket| {
                ticket.record_outcome(true);
                Ok(())
            },
            |_ticket| Ok(()),
        )
        .await;
        assert_eq!(outcome, SecurityCommandOutcome::Applied);
        revoke_security_commands_for_owner(&owner);
        clear_security_resource_ownership(&owner, SECURITY_RESOURCE_INPUT_LOCK);
    }

    let after_disconnect = security_registry_diagnostics_for_owner_prefix(disc_prefix);
    assert_eq!(after_disconnect.input_lock_latest_registered_count, 0);
    assert_eq!(after_disconnect.input_lock_committed_owner_count, 0);
    assert_eq!(after_disconnect.input_lock_active_count, 0);
    assert_eq!(after_disconnect.input_lock_recovery_owner_count, 0);
    assert_eq!(after_disconnect.input_lock_unfinished_entry_count, 0);
    assert!(!after_disconnect.input_lock_held_by_prefix);
    Ok(())
}

/// P2 回归（A-10 守卫边界）：存在在途补偿任务或待恢复责任时不得提前回收输入锁代次；
/// 共享隐私屏全局代次在释放后继续保持单调递增保护。
#[tokio::test]
async fn input_lock_reclaim_waits_for_inflight_compensation_and_recovery_while_privacy_stays_monotonic()
-> TestResult {
    let _input_serial = INPUT_LOCK_RESOURCE_TEST_LOCK.lock().await;
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let prefix = "host-session-a10-guard-";
    let owner_inflight = format!("{prefix}inflight");

    let cred = register_security_command(
        &owner_inflight,
        SECURITY_RESOURCE_INPUT_LOCK,
        Duration::from_secs(5),
    );
    let cred_for_task = cred.clone();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let task = tokio::spawn(async move {
        run_security_command(
            cred_for_task,
            Duration::from_secs(5),
            move |ticket| {
                ticket.record_outcome(true);
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            },
            |_ticket| Ok(()),
        )
        .await
    });

    started_rx.await?;
    assert!(cred.cancel("测试在途撤销"));
    // 清除归属时仍有未完成命令/补偿任务（!finished），不得提前回收代次条目。
    clear_security_resource_ownership(&owner_inflight, SECURITY_RESOURCE_INPUT_LOCK);
    let during_inflight = security_registry_diagnostics_for_owner_prefix(prefix);
    assert_eq!(during_inflight.input_lock_latest_registered_count, 1);
    assert_eq!(during_inflight.input_lock_committed_owner_count, 1);
    assert_eq!(during_inflight.input_lock_unfinished_entry_count, 1);

    release_tx.send(())?;
    let outcome = task.await?;
    assert!(matches!(
        outcome,
        SecurityCommandOutcome::RevokedAfterEffect {
            op_error: None,
            compensation_error: None,
        }
    ));
    let after_inflight = security_registry_diagnostics_for_owner_prefix(prefix);
    assert_eq!(after_inflight.input_lock_latest_registered_count, 0);
    assert_eq!(after_inflight.input_lock_committed_owner_count, 0);
    assert_eq!(after_inflight.input_lock_unfinished_entry_count, 0);

    // 补偿失败登记待恢复责任时，`mark_finished` 后仍须保留条目直到显式清除恢复责任。
    let owner_recovery = format!("{prefix}recovery");
    let rec_cred = register_security_command(
        &owner_recovery,
        SECURITY_RESOURCE_INPUT_LOCK,
        Duration::from_secs(5),
    );
    let rec_cred_task = rec_cred.clone();
    let (rec_started_tx, rec_started_rx) = oneshot::channel();
    let (rec_release_tx, rec_release_rx) = std::sync::mpsc::channel();
    let rec_task = tokio::spawn(async move {
        run_security_command(
            rec_cred_task,
            Duration::from_secs(5),
            move |ticket| {
                ticket.record_outcome(true);
                let _ = rec_started_tx.send(());
                let _ = rec_release_rx.recv();
                Ok(())
            },
            |_ticket| Err(AppError::Internal("模拟解锁补偿失败".to_owned())),
        )
        .await
    });
    rec_started_rx.await?;
    assert!(rec_cred.cancel("测试补偿失败保留恢复责任"));
    rec_release_tx.send(())?;
    let rec_outcome = rec_task.await?;
    assert!(matches!(
        rec_outcome,
        SecurityCommandOutcome::RevokedAfterEffect {
            op_error: None,
            compensation_error: Some(_),
        }
    ));
    assert!(security_resource_recovery_pending_for_owner(
        &owner_recovery,
        SECURITY_RESOURCE_INPUT_LOCK
    ));
    let during_recovery = security_registry_diagnostics_for_owner_prefix(prefix);
    assert_eq!(during_recovery.input_lock_latest_registered_count, 1);
    assert_eq!(during_recovery.input_lock_committed_owner_count, 1);
    assert_eq!(during_recovery.input_lock_recovery_owner_count, 1);

    clear_security_resource_ownership(&owner_recovery, SECURITY_RESOURCE_INPUT_LOCK);
    let after_recovery = security_registry_diagnostics_for_owner_prefix(prefix);
    assert_eq!(after_recovery.input_lock_latest_registered_count, 0);
    assert_eq!(after_recovery.input_lock_committed_owner_count, 0);
    assert_eq!(after_recovery.input_lock_recovery_owner_count, 0);

    // 共享隐私屏资源在清理后必须继续保留全局代次单调递增保护。
    let priv_owner = format!("{prefix}privacy");
    let priv_cred = register_security_command(
        &priv_owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    assert!(SecurityCommandTicket::effect(&priv_cred).try_commit_effect(true));
    priv_cred.mark_finished();
    let before_clear_priv_gen = security_registry_diagnostics_for_owner_prefix(prefix)
        .privacy_committed_generation
        .expect("隐私屏已提交应有全局代次");
    clear_security_resource_ownership(&priv_owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    let after_clear_priv_gen = security_registry_diagnostics_for_owner_prefix(prefix)
        .privacy_committed_generation
        .expect("清理后共享隐私屏全局代次仍必须保留并单调推进");
    assert!(after_clear_priv_gen > before_clear_priv_gen);
    Ok(())
}

/// 并发新会话已在登记表申请隐私屏代次时，旧会话断线清理推进全局代次必须以新会话代次为上限，
/// 防止越界毒化新会话的 `try_commit_effect`，同时仍彻底淘汰旧会话的陈旧凭证。
#[tokio::test]
async fn clear_privacy_ownership_caps_generation_below_concurrent_new_session() -> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner_old = "privacy-concurrent-old";
    let owner_new = "privacy-concurrent-new";

    let old_cred = register_security_command(
        owner_old,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let old_ticket = SecurityCommandTicket::effect(&old_cred);
    assert!(old_ticket.try_commit_effect(true));
    old_cred.mark_finished();

    // 新会话在旧会话执行清属前已登记尚未提交的凭证。
    let new_cred = register_security_command(
        owner_new,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let new_ticket = SecurityCommandTicket::effect(&new_cred);

    clear_security_resource_ownership(owner_old, SECURITY_RESOURCE_PRIVACY_SCREEN);

    // 新会话必须仍能正常原子提交；旧会话新登记前的旧票据继续失效。
    assert!(
        new_ticket.try_commit_effect(true),
        "旧会话释放不得越过已登记新会话代次造成误拒"
    );
    new_cred.mark_finished();
    clear_security_resource_ownership(owner_new, SECURITY_RESOURCE_PRIVACY_SCREEN);
    Ok(())
}

/// 当副作用执行完成瞬间外层取消信号恰好置位时，`run_security_command_with_cancel` 必须在 `mark_finished`
/// 前完成撤销与补偿，不得直接返回 `Applied` 或跳过补偿。
#[tokio::test]
async fn run_security_command_with_cancel_compensates_when_cancelled_right_after_op() -> TestResult
{
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner = "security-cancel-after-op";
    let cred = register_security_command(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_in_op = Arc::clone(&cancelled);
    let cancelled_pred = Arc::clone(&cancelled);
    let comp_calls = Arc::new(AtomicUsize::new(0));
    let comp_calls_cb = Arc::clone(&comp_calls);

    let outcome = run_security_command_with_cancel(
        cred,
        Duration::from_secs(2),
        move |ticket| {
            assert!(ticket.try_commit_effect(true));
            cancelled_in_op.store(true, Ordering::Release);
            Ok(())
        },
        move |ticket| {
            assert!(ticket.check().is_ok(), "补偿票据在标记 finished 前必须有效");
            comp_calls_cb.fetch_add(1, Ordering::SeqCst);
            ticket.record_outcome(false);
            Ok(())
        },
        move || cancelled_pred.load(Ordering::Acquire),
    )
    .await;

    assert!(matches!(
        outcome,
        SecurityCommandOutcome::RevokedAfterEffect {
            op_error: None,
            compensation_error: None,
        }
    ));
    assert_eq!(comp_calls.load(Ordering::SeqCst), 1);
    clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    Ok(())
}
