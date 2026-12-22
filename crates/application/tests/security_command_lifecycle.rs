//! Regression tests for the host security command credential lifecycle: covers revocation before
//! enqueue, revocation compensation after execution and compensation for late side effects after
//! timeout.
//!
//! Design: privacy screen/physical input lock blocking tasks may still take effect late after a 6s
//! timeout or disconnect,
//! so the global credential must guarantee interception before side effects, compensation after
//! side effects, and never double compensation.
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

/// The process-wide privacy screen resource slot is shared across owners, so these tests are
/// serialized so parallel tests cannot take over each other's generation.
static PRIVACY_RESOURCE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// The global `held_resources[SECURITY_RESOURCE_INPUT_LOCK]` slot is shared across tests, so these
/// regression tests are serialized.
static INPUT_LOCK_RESOURCE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// When the credential is revoked before entering the native side effect, nothing may run and
/// nothing may be compensated.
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

/// When the credential is revoked only after the original side effect ran, `RevokedAfterEffect`
/// must be returned and compensation run exactly once.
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

/// Deterministic revocation/late side effect path: a oneshot handshake confirms the side effect
/// started before the credential is revoked,
/// without relying on a short-timeout race; after releasing the block, compensation must run
/// exactly once.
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

/// After a new generation is registered for the same owner/target, the old generation's side effect
/// must be stopped by the generation gate before the platform entry.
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

/// A new generation that is only registered without committing OS side effects must not strip an
/// older executed request of its revocation compensation eligibility early.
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

/// After the new generation really commits OS side effects and takes over, the old generation's
/// late compensation must be skipped and never overwrite the new generation's state.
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

/// Platform side effects and resource ownership are recorded by the real owner, so other sessions'
/// disconnect guards cannot claim or clean them up by mistake.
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

/// When the native operation fails but the credential is still valid, `Failed` is returned, without
/// falsely reporting a timeout or compensation.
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

/// A->B takeover regression: after the new owner registers/applies a privacy screen generation, old
/// A's late compensation and tickets must be conditionally skipped,
/// never sending Off over B's authoritative state; the disconnect guard only cleans up its own
/// stale ownership.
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

/// Real timeout path: after the blocking operation exceeds the timeout the outer layer returns
/// TimedOut, and the late completion is compensated only once and finishes the credential wrap-up.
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
    // With the clock paused, it must be advanced explicitly to the 40ms deadline, eliminating
    // real-time scheduling races.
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

/// A new owner that only registered without committing must not block the old owner's conditional
/// release; only a takeover that really committed OS side effects refuses it.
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

/// Test stub recording the target mode of `set_privacy_mode_with_ticket` calls,
/// to verify late compensation falls back to `prior_mode` rather than a blind global Off.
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

/// Scenario A: with an active BlackoutCurtain already in place, a second switch to MonitorPowerOff
/// is revoked before `try_commit_effect`.
/// The platform-side `try_commit_effect` atomically returns false, the local rollback restores the
/// original BlackoutCurtain,
/// `effect_committed` stays false, and the outer layer never triggers a global Off compensation.
///
/// If the `try_commit_effect` atomic commit fix were reverted (back to the non-atomic
/// check-then-commit path),
/// the window between revocation and commit would wrongly set `effect_committed`, the outer
/// compensation count would become 1 and the test would fail.
#[tokio::test]
async fn second_switch_revoked_before_try_commit_rolls_back_locally_without_global_off()
-> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner = "security-test-try-commit-rollback";
    // Precondition: an active BlackoutCurtain is in place with its ownership registered.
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
            // Simulate revocation after the platform finishes switching but before calling
            // try_commit_effect:
            // the real platform chain cancels in this window, and try_commit_effect then fails
            // atomically.
            let _ = switch_for_op.cancel("try_commit_effect 前超时撤销");
            let committed = ticket.try_commit_effect(true);
            commit_returned_op.store(usize::from(committed), Ordering::SeqCst);
            if committed {
                Ok(())
            } else {
                // Platform local rollback chain: restore prior_mode, abort_uncommitted, without
                // registering effect_committed.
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

    // try_commit_effect must return false (revocation already happened), and effect_committed is
    // not set.
    assert_eq!(commit_returned.load(Ordering::SeqCst), 0);
    assert!(!switch_for_assert.effect_committed());
    // The local rollback path returns an error without committing side effects ->
    // AbortedBeforeEffect, with zero outer compensation.
    assert_eq!(outcome, SecurityCommandOutcome::AbortedBeforeEffect);
    assert_eq!(compensation.load(Ordering::SeqCst), 0);
    // The original BlackoutCurtain ownership must be kept and not cleared by a global Off
    // compensation.
    assert!(security_resource_owned_by(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    nndesk_application::clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    Ok(())
}

/// Scenario B: with an active BlackoutCurtain already in place, the second switch only triggers
/// outer late compensation by timeout **after** `try_commit_effect` committed.
/// Compensation must fall back to `prior_mode` (BlackoutCurtain),
/// rather than a blind global Off that wrongly closes the original curtain.
///
/// If the `compensate_privacy_mode_to_prior_mode` fix were reverted (back to a blind Off),
/// the recorded compensation target would be Off rather than BlackoutCurtain and the test would
/// fail.
#[tokio::test]
async fn second_switch_committed_then_timeout_compensates_to_prior_mode_not_off() -> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner = "security-test-committed-late-compensation";
    let prior_mode = PrivacyScreenMode::BlackoutCurtain;

    // Precondition: an active BlackoutCurtain is in place with its ownership registered.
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
    // Two-way handshake: after committing, the worker blocks until the test explicitly releases it,
    // 100% deterministic with zero sleep.
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel::<()>();

    let task = tokio::spawn(async move {
        run_security_command(
            switch,
            Duration::from_secs(5),
            move |ticket| {
                // The platform finishes switching and commits successfully: try_commit_effect
                // atomically returns true and effect_committed is set.
                let committed = ticket.try_commit_effect(true);
                assert!(committed, "提交前票据仍有效，try_commit_effect 必须成功");
                if let Ok(mut slot) = committed_slot_op.lock()
                    && let Some(tx) = slot.take()
                {
                    let _ = tx.send(());
                }
                // After committing, it blocks until the test cancels the credential and releases it
                // explicitly, eliminating the scheduling race of a fixed sleep.
                let _ = proceed_rx.recv();
                Ok(())
            },
            move |ticket| {
                // Outer late compensation: falls back to prior_mode and must restore
                // BlackoutCurtain rather than Off.
                compensate_privacy_mode_to_prior_mode(control_for_comp.as_ref(), prior_mode, ticket)
            },
        )
        .await
    });

    // Waits for the platform-side try_commit_effect to commit successfully, then revokes the
    // credential to simulate the outer timeout.
    committed_rx.await?;
    assert!(switch_for_op.effect_committed());
    let _ = switch_for_cancel.cancel("try_commit_effect 提交后超时撤销");
    // Explicitly releases the worker so it returns from the block and triggers the outer late
    // compensation decision.
    proceed_tx.send(())?;

    let outcome = task.await?;
    // Revoked after commit -> RevokedAfterEffect, and the outer compensation is triggered.
    assert!(matches!(
        outcome,
        SecurityCommandOutcome::RevokedAfterEffect {
            op_error: None,
            compensation_error: None,
        }
    ));

    // Core assertion: the compensation target must be prior_mode (BlackoutCurtain), never Off.
    let targets = control.compensation_targets.lock().unwrap();
    assert_eq!(targets.len(), 1, "迟到补偿必须恰好执行一次");
    assert_eq!(
        targets[0], prior_mode,
        "二次切换迟到补偿必须回退到 prior_mode={prior_mode:?}，严禁盲目全局 Off"
    );
    // The final mode is still BlackoutCurtain; the original curtain was not closed.
    assert_eq!(control.effective_privacy_mode(), prior_mode);
    drop(targets);

    nndesk_application::clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    Ok(())
}

/// P0 regression: the disconnect release (conditionally releasing Off and clearing ownership) must
/// advance `committed_owner_generation`,
/// invalidating every late `prior_mode` compensation of a second switch committed before the
/// disconnect, never reopening the blackout.
///
/// If the generation advance fix in `clear_security_resource_ownership` were reverted,
/// `can_compensate_effect` of pre-disconnect commands would still return true, compensation would
/// reopen the curtain by `prior_mode` and the test would fail.
#[tokio::test]
async fn disconnect_release_advances_generation_and_blocks_prior_mode_late_compensation()
-> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner = "security-test-disconnect-release-generation";

    // Precondition: an active BlackoutCurtain is in place with its ownership registered.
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

    // Second switch: commits successfully (effect_committed = true), then revoked by the
    // disconnect.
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

    // Disconnect release: conditionally releases Off and clears ownership, and must advance
    // committed_owner_generation.
    nndesk_application::clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    assert!(!security_resource_owned_by(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    // The disconnect revokes the second switch's credential.
    let _ = switch.cancel("会话断线撤销");

    // Late compensation from before the disconnect must be skipped: committed_owner_generation has
    // advanced to strictly greater than that command's generation.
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

    // The compensation ticket's check must also fail.
    assert!(
        SecurityCommandTicket::compensation(&switch)
            .check()
            .is_err(),
        "断线释放后旧补偿票据必须失效"
    );
    Ok(())
}

/// P0 regression (close command path): the close command's `try_commit_effect(false)` has already
/// removed `held_resources` early,
/// and right after, on disconnect, `clear_security_resource_ownership` finds `clear_held == false`.
/// After the fix, as long as no other owner holds it, `committed_owner_generation` must still be
/// advanced,
/// so the old close command's late `prior_mode` compensation returns `SkippedSuperseded` and never
/// reopens the blackout.
///
/// If the fix were reverted (advancing only when `clear_held == true`), disconnect cleanup would
/// not advance the generation,
/// the old close command's compensation eligibility would remain valid and the test would fail.
#[tokio::test]
async fn close_command_committed_off_then_disconnect_blocks_prior_mode_late_compensation()
-> TestResult {
    let _serial = PRIVACY_RESOURCE_TEST_LOCK.lock().await;
    let owner = "security-test-close-cmd-disconnect";

    // Precondition: an active BlackoutCurtain is in place with its ownership registered.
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

    // Close command: try_commit_effect(false) commits Off and removes held_resources early.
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
    // try_commit_effect(false) has removed held_resources, so the ownership query returns false.
    assert!(!security_resource_owned_by(
        owner,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    // Disconnect cleanup: clear_held == false (held_resources was removed by
    // try_commit_effect(false)),
    // but after the fix, as long as no other owner holds it, committed_owner_generation must still
    // be advanced.
    nndesk_application::clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);

    // The disconnect revokes the close command's credential.
    let _ = close_cmd.cancel("会话断线撤销");

    // The old close command's late prior_mode compensation must be skipped, never reopening the
    // blackout by prior_mode.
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

    // The compensation ticket's check must also fail.
    assert!(
        SecurityCommandTicket::compensation(&close_cmd)
            .check()
            .is_err(),
        "断线清理后旧关闭命令的补偿票据必须失效"
    );
    Ok(())
}

/// P2 regression (A-10): after 100 rounds of multi-session create/lock/unlock and disconnect
/// cleanup, the physical input lock dimension's
/// `latest_registered_generation` and `committed_owner_generation` in `SecurityCommandRegistry`
/// must all be reclaimed to zero.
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

        // Ownership and generation entries must be kept while the lock is held, never reclaimed
        // early.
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

    // Another 100 rounds: going straight to disconnect guard cleanup after locking (without an
    // unlock command) must also reclaim everything to zero.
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

/// P2 regression (A-10 guard boundary): input lock generations must not be reclaimed early while an
/// in-flight compensation task or pending recovery responsibility exists;
/// the shared privacy screen global generation keeps its monotonic increase protection after
/// release.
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
    // When ownership is cleared while a command/compensation task is unfinished (!finished),
    // generation entries must not be reclaimed early.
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

    // When a failed compensation registers pending recovery responsibility, the entry must be kept
    // after `mark_finished` until the recovery responsibility is cleared explicitly.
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

    // The shared privacy screen resource must keep its global monotonic generation protection after
    // cleanup.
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

/// When a concurrent new session has already requested a privacy screen generation in the registry,
/// the old session's disconnect cleanup must cap the global generation advance at the new session's
/// generation,
/// so the new session's `try_commit_effect` is not poisoned by overshooting, while the old
/// session's stale credentials are still fully retired.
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

    // The new session registered an uncommitted credential before the old session cleared
    // ownership.
    let new_cred = register_security_command(
        owner_new,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let new_ticket = SecurityCommandTicket::effect(&new_cred);

    clear_security_resource_ownership(owner_old, SECURITY_RESOURCE_PRIVACY_SCREEN);

    // The new session must still commit atomically as normal; the old session's tickets from before
    // the new registration stay invalid.
    assert!(
        new_ticket.try_commit_effect(true),
        "旧会话释放不得越过已登记新会话代次造成误拒"
    );
    new_cred.mark_finished();
    clear_security_resource_ownership(owner_new, SECURITY_RESOURCE_PRIVACY_SCREEN);
    Ok(())
}

/// When the outer cancel signal is set at the exact moment the side effect completes,
/// `run_security_command_with_cancel` must finish revocation and compensation
/// before `mark_finished`, never returning `Applied` directly or skipping compensation.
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
