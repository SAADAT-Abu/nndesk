//! Windows 物理键鼠锁定专用线程所有权与恢复账本回归测试。
//!
//! 设计原因：Win32 `BlockInput` 必须由锁定同一 OS 线程解除，且解除失败时绝不能提前清账本。
//! 这里通过可注入 OS 桩精确断言线程 ID 一致、会话归属引用合并、失败保留恢复责任与重试成功清除。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle, ThreadId},
};

use nndesk_application::AppError;
use nndesk_application::ports::system::PlatformInputLockExecutor;
use nndesk_infrastructure::{InfraError, PhysicalInputLockService, PhysicalInputOs};

type TestResult = Result<(), Box<dyn Error>>;

/// 记录每次 OS 调用线程与参数的可控 `PhysicalInputOs` 桩。
#[derive(Clone)]
struct RecordingBlockInputOs {
    calls: Arc<Mutex<Vec<(bool, ThreadId)>>>,
    fail_unlock: Arc<AtomicBool>,
}

impl RecordingBlockInputOs {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_unlock: Arc::new(AtomicBool::new(false)),
        }
    }

    fn calls(&self) -> Vec<(bool, ThreadId)> {
        self.calls.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl PhysicalInputOs for RecordingBlockInputOs {
    fn set_blocked(&self, locked: bool) -> Result<(), InfraError> {
        self.calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((locked, std::thread::current().id()));
        if !locked && self.fail_unlock.load(Ordering::Acquire) {
            return Err(InfraError::SystemControl {
                action: "lock_remote_input",
                reason: "模拟 BlockInput 解除失败".to_owned(),
            });
        }
        Ok(())
    }
}

/// 模拟组合根注入的 `WinSendInputWorker` 同线程执行器：所有任务由独立输入线程执行并同步返回结果。
type InputExecutorTask = Box<dyn FnOnce() -> Result<(), AppError> + Send>;
type InputExecutorMessage = (InputExecutorTask, mpsc::SyncSender<Result<(), AppError>>);

struct RecordingInputExecutor {
    tx: Option<mpsc::SyncSender<InputExecutorMessage>>,
    thread_id: ThreadId,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl RecordingInputExecutor {
    fn start() -> Arc<Self> {
        let (tx, rx) = mpsc::sync_channel::<InputExecutorMessage>(8);
        let (tid_tx, tid_rx) = mpsc::sync_channel(1);
        let join = thread::Builder::new()
            .name("test-input-executor".to_owned())
            .spawn(move || {
                let _ = tid_tx.send(thread::current().id());
                while let Ok((task, reply)) = rx.recv() {
                    let _ = reply.send(task());
                }
            })
            .expect("启动注入输入线程");
        let thread_id = tid_rx.recv().expect("注入输入线程 ID");
        Arc::new(Self {
            tx: Some(tx),
            thread_id,
            join: Mutex::new(Some(join)),
        })
    }
}

impl PlatformInputLockExecutor for RecordingInputExecutor {
    fn execute_on_input_thread(
        &self,
        task: Box<dyn FnOnce() -> Result<(), AppError> + Send>,
    ) -> Result<(), AppError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .as_ref()
            .ok_or_else(|| AppError::Internal("注入输入线程已关闭".to_owned()))?
            .send((task, reply_tx))
            .map_err(|_| AppError::Internal("注入输入线程通道关闭".to_owned()))?;
        reply_rx
            .recv()
            .map_err(|_| AppError::Internal("注入输入线程未返回结果".to_owned()))?
    }
}

impl Drop for RecordingInputExecutor {
    fn drop(&mut self) {
        // 先关闭发送端让输入线程自然退出，再在无锁状态下等待，避免持锁 join。
        let _ = self.tx.take();
        let join = self.join.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(join) = join {
            let _ = join.join();
        }
    }
}

/// 多会话共享同一专用线程：仅首次真正锁定、最后一个会话释放才解锁，线程 ID 全程一致。
#[test]
fn dedicated_thread_owns_block_input_and_merges_owner_references() -> TestResult {
    let os = RecordingBlockInputOs::new();
    let service = PhysicalInputLockService::with_os(os.clone());
    let worker = service.worker_thread_id();

    service.lock("session-a")?;
    service.lock("session-b")?;
    service.lock("session-a")?;
    let first = os.calls();
    assert_eq!(first.len(), 1, "重复锁定不得重复调用 BlockInput(TRUE)");
    assert!(first[0].0);
    assert_eq!(first[0].1, worker, "锁定必须发生在专用线程");
    let ledger = service.snapshot_synchronized();
    assert!(ledger.held && !ledger.recovery_pending());
    assert_eq!(
        ledger.owners,
        ["session-a".to_owned(), "session-b".to_owned()]
            .into_iter()
            .collect()
    );

    service.unlock_owner("session-a")?;
    assert_eq!(os.calls().len(), 1, "仍有会话持有时不得提前解除 OS 锁");
    let ledger = service.snapshot_synchronized();
    assert!(ledger.held);
    assert_eq!(
        ledger.owners,
        ["session-b".to_owned()].into_iter().collect()
    );

    service.unlock_owner("session-b")?;
    let calls = os.calls();
    assert_eq!(calls.len(), 2);
    assert!(!calls[1].0);
    assert_eq!(calls[1].1, worker, "解除必须与锁定在同一专用线程");
    let ledger = service.snapshot_synchronized();
    assert!(!ledger.held && !ledger.recovery_pending() && ledger.owners.is_empty());
    Ok(())
}

/// owner 错配解锁必须幂等拒绝释放，绝不能误伤当前有效持有者的物理输入锁。
#[test]
fn wrong_owner_unlock_is_isolated_and_keeps_active_holder() -> TestResult {
    let os = RecordingBlockInputOs::new();
    let service = PhysicalInputLockService::with_os(os.clone());
    service.lock("session-a")?;
    let calls_before = os.calls().len();

    service.unlock_owner("session-wrong")?;
    let ledger = service.snapshot_synchronized();
    assert!(ledger.held, "错配 owner 不得解除物理输入锁");
    assert!(ledger.owners.contains("session-a"));
    assert!(!ledger.owners.contains("session-wrong"));
    assert_eq!(
        os.calls().len(),
        calls_before,
        "错配 owner 不得产生任何 OS BlockInput 调用"
    );

    service.unlock_owner("session-a")?;
    let ledger = service.snapshot_synchronized();
    assert!(!ledger.held);
    assert!(!ledger.recovery_pending());
    Ok(())
}

/// 注入 `WinSendInputWorker` 类执行器后，BlockInput 必须路由到该输入线程而非自建专用线程。
#[test]
fn injected_input_thread_executor_routes_block_input_calls_on_worker_thread() -> TestResult {
    let os = RecordingBlockInputOs::new();
    let executor = RecordingInputExecutor::start();
    let executor_tid = executor.thread_id;
    let service =
        PhysicalInputLockService::with_os_and_executor(os.clone(), Some(executor.clone()));
    let _ = service.worker_thread_id();

    service.lock("session-a")?;
    service.unlock_owner("session-a")?;
    let calls = os.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].0 && !calls[1].0);
    assert!(
        calls.iter().all(|(_, tid)| *tid == executor_tid),
        "注入执行器后 BlockInput 必须与 SendInput 同处输入线程：{calls:?}"
    );
    Ok(())
}

/// A 解锁失败后 B 加锁，A 再次解锁/重试不得自死锁也不得误伤 B，最终 B 解锁才确认恢复。
#[test]
fn failed_unlock_then_new_owner_lock_then_old_owner_retry_preserves_new_holder() -> TestResult {
    let os = RecordingBlockInputOs::new();
    let service = PhysicalInputLockService::with_os(os.clone());
    service.lock("session-a")?;
    os.fail_unlock.store(true, Ordering::Release);
    service
        .unlock_owner("session-a")
        .expect_err("A 首次解锁失败必须报错");
    let ledger = service.snapshot_synchronized();
    assert!(ledger.held);
    assert!(ledger.owners.is_empty());
    assert!(ledger.recovery_owners.contains("session-a"));

    service.lock("session-b")?;
    let calls_before = os.calls().len();
    let ledger = service.snapshot_synchronized();
    assert!(ledger.held);
    assert!(ledger.owners.contains("session-b"));
    assert!(ledger.recovery_owners.contains("session-a"));

    os.fail_unlock.store(false, Ordering::Release);
    let retry_err = service
        .unlock_owner("session-a")
        .expect_err("B 仍有效持有时，A 的恢复重试必须延后且不得解锁当前持有者");
    assert!(
        retry_err
            .to_string()
            .contains("A valid physical input lock holder still exists")
    );
    assert_eq!(os.calls().len(), calls_before);
    let ledger = service.snapshot_synchronized();
    assert!(ledger.held && ledger.owners.contains("session-b"));

    service.unlock_owner("session-b")?;
    let ledger = service.snapshot_synchronized();
    assert!(!ledger.held);
    assert!(ledger.owners.is_empty());
    assert!(!ledger.recovery_pending());
    Ok(())
}

/// 解除失败必须保留 held/recovery_pending/owner 责任，重试确认成功后一次性清零。
#[test]
fn failed_unlock_retains_ledger_obligation_until_retry_confirmed() -> TestResult {
    let os = RecordingBlockInputOs::new();
    let service = PhysicalInputLockService::with_os(os.clone());
    service.lock("session-a")?;
    os.fail_unlock.store(true, Ordering::Release);

    let err = service
        .unlock_owner("session-a")
        .expect_err("OS 解除失败时必须向调用方传播错误");
    assert!(err.to_string().contains("模拟 BlockInput 解除失败"));
    let ledger = service.snapshot_synchronized();
    assert!(ledger.held, "未确认解除前 held 不得清零");
    assert!(ledger.recovery_pending());
    assert!(
        ledger.recovery_owners.contains("session-a"),
        "解除失败后 owner 必须转入 recovery_owners 持续保留恢复责任"
    );
    assert!(ledger.owners.is_empty());
    assert!(
        ledger
            .last_release_error
            .as_deref()
            .is_some_and(|msg| msg.contains("模拟 BlockInput 解除失败"))
    );

    os.fail_unlock.store(false, Ordering::Release);
    service.retry_release()?;
    let ledger = service.snapshot_synchronized();
    assert!(!ledger.held && !ledger.recovery_pending() && ledger.owners.is_empty());
    assert!(ledger.last_release_error.is_none());
    Ok(())
}
