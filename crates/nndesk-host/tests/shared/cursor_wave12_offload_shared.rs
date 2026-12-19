//! 桌面与无头宿主共用的阻塞捕获策略卸载回归。
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nndesk_application::{AppError, CursorCaptureMode, CursorMode};
use nndesk_media::CursorMailbox;
use tokio::runtime::Builder;
use tokio_util::sync::CancellationToken;

use super::shared_contract::host_cursor::{
    CursorModeController, HostCursorRegistry, run_capture_reconciliation_worker,
};
use super::shared_contract::{next_generation, registry, snapshot};

/// 在同步命令中睡眠的控制器，模拟持有平台锁的慢速热切换。
#[derive(Clone)]
struct DelayedMode {
    state: Arc<Mutex<(u64, CursorCaptureMode)>>,
    entered: Arc<AtomicBool>,
}

impl DelayedMode {
    /// 从指定初始已应用形态启动。
    fn new(mode: CursorCaptureMode) -> Self {
        Self {
            state: Arc::new(Mutex::new((0, mode))),
            entered: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 返回当前形态与是否仍在阻塞中。
    fn mode_and_entered(&self) -> (CursorCaptureMode, bool) {
        (
            self.state.lock().unwrap().1,
            self.entered.load(Ordering::SeqCst),
        )
    }
}

impl CursorModeController for DelayedMode {
    /// 在阻塞池线程中同步睡眠，证明运行期心跳不依赖该调用返回。
    fn set_mode(&self, mode: CursorCaptureMode) -> Result<CursorCaptureMode, AppError> {
        self.entered.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(240));
        let mut state = self.state.lock().unwrap();
        state.0 = state.0.saturating_add(1);
        state.1 = mode;
        self.entered.store(false, Ordering::SeqCst);
        Ok(mode)
    }

    /// 返回模拟平台的单调 revision 与已应用形态。
    fn applied_state(&self) -> (u64, CursorCaptureMode) {
        *self.state.lock().unwrap()
    }
}

/// 单工作线程运行时的异步心跳必须在阻塞的捕获命令执行期间持续触发。
#[test]
fn blocking_capture_reconcile_does_not_starve_single_worker_runtime() {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build single-thread runtime")
        .block_on(async {
            let registry: HostCursorRegistry = registry("SCK", true);
            registry.set_requested_mode(CursorMode::RemoteRendered);
            let mailbox = Arc::new(CursorMailbox::new());
            let (initial_snapshot, _) =
                snapshot(&mailbox, CursorCaptureMode::Excluded, 0, 1);
            let generation = next_generation();
            assert!(registry.attach_runner_with_generation(
                1,
                generation,
                initial_snapshot.clone(),
            ));
            let controller = DelayedMode::new(CursorCaptureMode::Excluded);
            let cancel = CancellationToken::new();
            let heartbeat = Arc::new(AtomicU32::new(0));
            let heartbeat_task = {
                let heartbeat = Arc::clone(&heartbeat);
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    let mut ticker = tokio::time::interval(Duration::from_millis(15));
                    loop {
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = ticker.tick() => {
                                heartbeat.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                })
            };
            let worker_registry = registry.clone();
            let worker_controller = controller.clone();
            let identity = initial_snapshot.identity;
            let worker = tokio::spawn(run_capture_reconciliation_worker(
                worker_registry.clone(),
                || false,
                move || {
                    let _ = worker_registry.reconcile_primary_capture_with(
                        1,
                        generation,
                        identity,
                        &worker_controller,
                    );
                },
                cancel.clone(),
                Duration::from_millis(10),
            ));
            tokio::time::timeout(Duration::from_secs(2), async {
                while !controller.mode_and_entered().1 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("blocking command starts");
            let before = heartbeat.load(Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(60)).await;
            let during = heartbeat.load(Ordering::SeqCst);
            assert!(controller.mode_and_entered().1);
            assert!(
                during >= before + 2,
                "heartbeat ticks must continue while blocking command runs: before={before}, during={during}"
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if controller.mode_and_entered().0 == CursorCaptureMode::Embedded
                        && !registry.has_pending_capture_reconcile()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("blocking command converges");
            cancel.cancel();
            worker.await.expect("offloaded worker exits");
            heartbeat_task.await.expect("heartbeat exits");
        });
}
