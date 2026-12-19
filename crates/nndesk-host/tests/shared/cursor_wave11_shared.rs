//! 桌面与无头宿主共用的生产捕获策略重试循环与启动隐私同步回归。
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nndesk_application::{AppError, CursorCaptureMode, CursorMode};
use nndesk_media::CursorMailbox;
use tokio_util::sync::CancellationToken;

use super::shared_contract::host_cursor::{
    CursorModeController, HostCursorRegistry, run_capture_reconciliation_worker,
};
use super::shared_contract::{next_generation, registry, snapshot};

/// 可注入前若干次失败、随后恢复成功的确定性捕获控制器。
#[derive(Clone)]
struct RecoveryMode {
    state: Arc<Mutex<(u64, CursorCaptureMode)>>,
    failures: Arc<AtomicU32>,
    commands: Arc<Mutex<Vec<CursorCaptureMode>>>,
}

impl RecoveryMode {
    /// 以指定初始已应用形态创建控制器。
    fn new(mode: CursorCaptureMode) -> Self {
        Self {
            state: Arc::new(Mutex::new((0, mode))),
            failures: Arc::new(AtomicU32::new(0)),
            commands: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 令接下来的指定次数命令明确失败。
    fn fail_next_n(&self, count: u32) {
        self.failures.store(count, Ordering::SeqCst);
    }

    /// 返回当前平台已应用形态。
    fn mode(&self) -> CursorCaptureMode {
        self.state.lock().unwrap().1
    }

    /// 返回全部命令尝试，包含失败项。
    fn commands(&self) -> Vec<CursorCaptureMode> {
        self.commands.lock().unwrap().clone()
    }
}

impl CursorModeController for RecoveryMode {
    /// 按注入次数返回失败，成功后更新模拟平台形态与 revision。
    fn set_mode(&self, mode: CursorCaptureMode) -> Result<CursorCaptureMode, AppError> {
        self.commands.lock().unwrap().push(mode);
        let failed = self
            .failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                if remaining > 0 {
                    Some(remaining - 1)
                } else {
                    None
                }
            })
            .is_ok();
        if failed {
            return Err(AppError::Media("注入捕获命令瞬时失败".to_owned()));
        }
        let mut state = self.state.lock().unwrap();
        state.0 = state.0.saturating_add(1);
        state.1 = mode;
        Ok(mode)
    }

    /// 返回模拟平台的单调 revision 与实际应用形态。
    fn applied_state(&self) -> (u64, CursorCaptureMode) {
        *self.state.lock().unwrap()
    }
}

/// 等待异步生产循环达到条件；超时即失败而不是掩盖调度问题。
async fn wait_until(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if predicate() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("reconciliation worker condition timed out");
}

/// 瞬时命令失败后无需任何新策略事件或手工调用，生产循环自动按退避重试并收敛。
#[tokio::test]
async fn unified_worker_retries_failed_policy_without_new_events() {
    let registry: HostCursorRegistry = registry("SCK", true);
    registry.set_requested_mode(CursorMode::RemoteRendered);
    let mailbox = Arc::new(CursorMailbox::new());
    let (initial_snapshot, _feed) = snapshot(&mailbox, CursorCaptureMode::Embedded, 0, 1);
    let generation = next_generation();
    assert!(registry.attach_runner_with_generation(1, generation, initial_snapshot.clone(),));
    let controller = RecoveryMode::new(CursorCaptureMode::Embedded);
    let privacy = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let worker_registry = registry.clone();
    let worker_controller = controller.clone();
    let worker_privacy = Arc::clone(&privacy);
    let worker_cancel = cancel.clone();
    let identity = initial_snapshot.identity;
    let worker = tokio::spawn(run_capture_reconciliation_worker(
        worker_registry.clone(),
        move || worker_privacy.load(Ordering::SeqCst),
        move || {
            let _ = worker_registry.reconcile_primary_capture_with(
                1,
                generation,
                identity,
                &worker_controller,
            );
        },
        worker_cancel,
        Duration::from_millis(10),
    ));
    wait_until(|| !registry.has_pending_capture_reconcile()).await;
    assert!(controller.commands().is_empty());

    controller.fail_next_n(1);
    privacy.store(true, Ordering::SeqCst);
    let _ = registry.set_privacy_active(true);
    wait_until(|| {
        controller.mode() == CursorCaptureMode::Excluded
            && !registry.has_pending_capture_reconcile()
    })
    .await;
    assert_eq!(
        controller.commands(),
        vec![CursorCaptureMode::Excluded, CursorCaptureMode::Excluded]
    );
    cancel.cancel();
    worker.await.expect("reconciliation worker exits");
}

/// 启动前隐私已切换为开启时，工作循环首拍同步权威状态并自动收敛到 Excluded。
#[tokio::test]
async fn unified_worker_syncs_startup_privacy_before_first_reconcile() {
    let registry: HostCursorRegistry = registry("SCK", true);
    registry.set_requested_mode(CursorMode::RemoteRendered);
    let mailbox = Arc::new(CursorMailbox::new());
    let (initial_snapshot, _feed) = snapshot(&mailbox, CursorCaptureMode::Embedded, 0, 1);
    let generation = next_generation();
    assert!(registry.attach_runner_with_generation(1, generation, initial_snapshot.clone(),));
    let controller = RecoveryMode::new(CursorCaptureMode::Embedded);
    let privacy = Arc::new(AtomicBool::new(true));
    let cancel = CancellationToken::new();
    let worker_registry = registry.clone();
    let worker_controller = controller.clone();
    let worker_privacy = Arc::clone(&privacy);
    let worker_cancel = cancel.clone();
    let identity = initial_snapshot.identity;
    let worker = tokio::spawn(run_capture_reconciliation_worker(
        worker_registry.clone(),
        move || worker_privacy.load(Ordering::SeqCst),
        move || {
            let _ = worker_registry.reconcile_primary_capture_with(
                1,
                generation,
                identity,
                &worker_controller,
            );
        },
        worker_cancel,
        Duration::from_millis(10),
    ));
    wait_until(|| {
        registry.privacy_active()
            && controller.mode() == CursorCaptureMode::Excluded
            && !registry.has_pending_capture_reconcile()
    })
    .await;
    assert_eq!(controller.commands(), vec![CursorCaptureMode::Excluded]);
    cancel.cancel();
    worker.await.expect("reconciliation worker exits");
}
