//! Windows 物理键鼠锁定专用 OS 线程服务、owner 隔离账本与自动恢复重试。
//!
//! 设计原因：Win32 `BlockInput(TRUE/FALSE)` 要求由锁定同一 OS 线程解除，且 `SendInput` 在
//! `BlockInput(TRUE)` 期间也必须调用同一线程才能正确更新输入状态。服务优先把 OS 调用注入到
//! `WinSendInputWorker` 线程；未注入时才退回自建专用线程。账本严格区分正常持有 owner 与
//! 已撤销但解除失败待重试 owner，避免一个会话的恢复重试误解另一个有效会话的锁。
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread::{self, JoinHandle},
    time::Duration,
};

use nndesk_application::{AppError, ports::system::PlatformInputLockExecutor};

use crate::error::InfraError;

/// 恢复失败后的后台重试节拍（仅由专用线程等待超时驱动，不阻塞调用方）。
const RECOVERY_RETRY_INTERVAL: Duration = Duration::from_millis(120);

/// 物理输入锁账本快照：用于诊断、回归测试与恢复责任审计。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PhysicalInputLockLedger {
    /// 当前 OS 层面是否仍实际锁定（只有确认解除成功才清零）。
    pub held: bool,
    /// 当前仍有效的正常锁定 owner 集合。
    pub owners: BTreeSet<String>,
    /// 已撤销但解除失败、仍需恢复的 owner 集合（与有效 owner 隔离）。
    pub recovery_owners: BTreeSet<String>,
    /// 最近一次解除失败的可读原因。
    pub last_release_error: Option<String>,
    /// 最近一次调用 OS 的线程名称标识（仅用于可观测性与测试断言）。
    pub owning_thread: Option<String>,
}

impl PhysicalInputLockLedger {
    /// 当前物理输入锁是否实际持有。
    pub fn is_held(&self) -> bool {
        self.held
    }

    /// 是否存在已撤销但尚未确认解除的恢复异常；正常锁定时为 false。
    pub fn recovery_pending(&self) -> bool {
        !self.recovery_owners.is_empty()
    }

    /// 指定 owner 是否仍有解除失败待恢复责任（供按会话 ACK 精确上报）。
    pub fn recovery_pending_for_owner(&self, owner: &str) -> bool {
        self.recovery_owners.contains(owner)
    }

    /// 当前是否正常持有有效会话锁（正常锁定即 true，不代表异常）。
    pub fn has_active_lock(&self) -> bool {
        self.held && !self.owners.is_empty()
    }

    /// 指定 owner 当前是否仍正常持有物理输入锁。
    pub fn has_active_lock_for_owner(&self, owner: &str) -> bool {
        self.held && self.owners.contains(owner)
    }

    /// 宿主/会话退出时是否需要清理（正常持有或异常恢复责任任一存在）。
    pub fn needs_cleanup_on_exit(&self) -> bool {
        self.held || !self.owners.is_empty() || !self.recovery_owners.is_empty()
    }
}

/// 注入式 OS 原语接口：生产为 Win32 `BlockInput`，测试为记录线程 ID 的可控桩。
pub trait PhysicalInputOs: Send + Sync + 'static {
    /// 在当前执行线程上调用 OS 锁定/解锁并返回实际结果。
    fn set_blocked(&self, locked: bool) -> Result<(), InfraError>;
}

/// 生产环境 Win32 `BlockInput` 原语。
#[derive(Default)]
pub struct SystemBlockInputOs;

impl PhysicalInputOs for SystemBlockInputOs {
    fn set_blocked(&self, locked: bool) -> Result<(), InfraError> {
        #[cfg(windows)]
        {
            crate::platform::win_power_win32::call_block_input_on_current_thread(locked)
        }
        #[cfg(not(windows))]
        {
            let _ = locked;
            Err(InfraError::Unsupported {
                feature: "lock_remote_input",
                reason: "Win32 BlockInput physical keyboard and mouse locking is not supported on non-Windows platforms".to_owned(),
            })
        }
    }
}

/// 专用线程命令集合。
enum InputLockCommand {
    Lock {
        owner: String,
        ticket: Option<nndesk_application::SecurityCommandTicket>,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    UnlockOwner {
        owner: String,
        ticket: Option<nndesk_application::SecurityCommandTicket>,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    UnlockAll {
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    RetryRelease {
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    Shutdown,
}

/// 进程唯一物理输入锁服务（可注入测试 OS 桩独立实例化）。
pub struct PhysicalInputLockService {
    tx: mpsc::Sender<InputLockCommand>,
    published: Arc<Mutex<PhysicalInputLockLedger>>,
    join: Mutex<Option<JoinHandle<()>>>,
    thread_id: thread::ThreadId,
}

struct WorkerContext {
    os: Arc<dyn PhysicalInputOs>,
    executor: Option<Arc<dyn PlatformInputLockExecutor>>,
    ledger: Arc<Mutex<PhysicalInputLockLedger>>,
    published: Arc<Mutex<PhysicalInputLockLedger>>,
}

impl PhysicalInputLockService {
    /// 以给定 OS 原语启动专用线程；线程名称固定便于诊断与测试断言。
    pub fn with_os<O: PhysicalInputOs>(os: O) -> Arc<Self> {
        Self::with_os_and_executor(os, None)
    }

    /// 以给定 OS 原语与可选注入输入线程执行器启动服务；注入后所有 OS 调用都在该输入线程执行。
    pub fn with_os_and_executor<O: PhysicalInputOs>(
        os: O,
        executor: Option<Arc<dyn PlatformInputLockExecutor>>,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<InputLockCommand>();
        let ledger = Arc::new(Mutex::new(PhysicalInputLockLedger::default()));
        let published = Arc::new(Mutex::new(PhysicalInputLockLedger::default()));
        let (ready_tx, ready_rx) = mpsc::channel::<thread::ThreadId>();
        let context = WorkerContext {
            os: Arc::new(os),
            executor,
            ledger,
            published: Arc::clone(&published),
        };
        let join = thread::Builder::new()
            .name("nndesk-physical-input-lock".to_owned())
            .spawn(move || {
                let tid = thread::current().id();
                let _ = ready_tx.send(tid);
                run_lock_worker(rx, context);
            })
            .expect("启动物理输入锁专用线程失败");
        let thread_id = ready_rx.recv().expect("物理输入锁专用线程初始化失败");
        Arc::new(Self {
            tx,
            published,
            join: Mutex::new(Some(join)),
            thread_id,
        })
    }

    /// 返回服务专用线程标识（注入输入线程时用于对比 OS 实际执行线程）。
    pub fn worker_thread_id(&self) -> thread::ThreadId {
        self.thread_id
    }

    /// 直接读取已发布账本快照，绝不同步等待输入锁线程响应。
    pub fn ledger(&self) -> PhysicalInputLockLedger {
        self.published
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 读取发布快照的兼容入口（无需同步线程；命令返回前已发布）。
    pub fn snapshot_synchronized(&self) -> PhysicalInputLockLedger {
        self.ledger()
    }

    /// 以指定会话标识申请锁定物理键鼠；重复申请按会话幂等合并。
    pub fn lock(&self, owner: &str) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::Lock {
            owner: owner.to_owned(),
            ticket: None,
            reply,
        })
    }

    /// 带显式安全命令票据申请物理键鼠锁定，票据随命令队列传递并在 OS 调用前复核。
    pub fn lock_with_ticket(
        &self,
        owner: &str,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::Lock {
            owner: owner.to_owned(),
            ticket: Some(ticket.clone()),
            reply,
        })
    }

    /// 释放指定会话的锁定责任；仅当无其他有效会话持有且确认 OS 解除后才清账本。
    pub fn unlock_owner(&self, owner: &str) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::UnlockOwner {
            owner: owner.to_owned(),
            ticket: None,
            reply,
        })
    }

    /// 带显式安全命令票据释放指定会话锁定，票据随命令队列传递并在 OS 调用前复核。
    pub fn unlock_owner_with_ticket(
        &self,
        owner: &str,
        ticket: &nndesk_application::SecurityCommandTicket,
    ) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::UnlockOwner {
            owner: owner.to_owned(),
            ticket: Some(ticket.clone()),
            reply,
        })
    }

    /// 无条件请求解除全部物理输入锁（紧急退出、进程兜底恢复使用）。
    pub fn unlock_all(&self) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::UnlockAll { reply })
    }

    /// 显式重试此前解除失败的恢复责任。
    pub fn retry_release(&self) -> Result<(), InfraError> {
        self.send_checked(|reply| InputLockCommand::RetryRelease { reply })
    }

    /// 将命令投递到专用线程并等待结果，确保所有账本变更串行。
    fn send_checked(
        &self,
        build: impl FnOnce(mpsc::Sender<Result<(), InfraError>>) -> InputLockCommand,
    ) -> Result<(), InfraError> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .send(build(reply))
            .map_err(|_| InfraError::SystemControl {
                action: "lock_remote_input",
                reason: "The physical input lock dedicated thread has exited".to_owned(),
            })?;
        rx.recv().map_err(|_| InfraError::SystemControl {
            action: "lock_remote_input",
            reason: "The physical input lock dedicated thread returned no result".to_owned(),
        })?
    }
}

impl Drop for PhysicalInputLockService {
    fn drop(&mut self) {
        let _ = self.tx.send(InputLockCommand::Shutdown);
        if let Ok(mut guard) = self.join.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

/// 校验显式票据（或未带票据时的线程局部代次）并转换为基础设施错误。
fn ensure_input_lock_allowed(
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    let res = match ticket {
        Some(ticket) => ticket.check(),
        None => nndesk_application::ensure_platform_security_effect_allowed(),
    };
    res.map_err(|err| InfraError::SystemControl {
        action: "lock_remote_input",
        reason: err.to_string(),
    })
}

/// 调用 OS 原语：凭证显式随闭包跨线程传递，并在真正调用 OS 前原子复核；
/// 注入输入线程时在该线程执行并等待，否则在当前专用线程直接执行。
fn perform_block(
    context: &WorkerContext,
    locked: bool,
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    ensure_input_lock_allowed(ticket)?;
    if let Some(executor) = &context.executor {
        let os = Arc::clone(&context.os);
        let ticket = ticket.cloned();
        return executor
            .execute_on_input_thread(Box::new(move || {
                ensure_input_lock_allowed(ticket.as_ref()).map_err(AppError::from)?;
                os.set_blocked(locked).map_err(AppError::from)?;
                if let Some(ticket) = &ticket {
                    ticket.note_effect_committed();
                }
                Ok(())
            }))
            .map_err(|err| InfraError::SystemControl {
                action: "lock_remote_input",
                reason: err.to_string(),
            });
    }
    context.os.set_blocked(locked)?;
    if let Some(ticket) = ticket {
        ticket.note_effect_committed();
    }
    Ok(())
}

/// 将最新账本发布给无阻塞查询方。
fn publish_ledger(context: &WorkerContext) {
    let snapshot = context
        .ledger
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    *context.published.lock().unwrap_or_else(|p| p.into_inner()) = snapshot;
}

/// 恢复责任由失败转为确认清除时通知隐私生命周期账本。
fn notify_if_recovered(before_pending: bool, context: &WorkerContext) {
    if !before_pending {
        return;
    }
    let recovered = !context
        .ledger
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .recovery_pending();
    if recovered {
        #[cfg(windows)]
        crate::platform::win_privacy_curtain_gui::confirm_input_lock_resource_recovered();
    }
}

/// 专用线程主循环：串行处理命令并在恢复异常时按节拍自动重试。
fn run_lock_worker(rx: mpsc::Receiver<InputLockCommand>, context: WorkerContext) {
    loop {
        let command = match rx.recv_timeout(RECOVERY_RETRY_INTERVAL) {
            Ok(command) => command,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let pending = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recovery_pending();
                let has_active = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .has_active_lock();
                if pending && !has_active {
                    let result = handle_retry_release(&context, None);
                    publish_ledger(&context);
                    notify_if_recovered(true, &context);
                    if let Err(err) = result {
                        let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
                        state.last_release_error = Some(err.to_string());
                    }
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match command {
            InputLockCommand::Lock {
                owner,
                ticket,
                reply,
            } => {
                let before = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recovery_pending();
                let result = handle_lock(&context, &owner, ticket.as_ref());
                publish_ledger(&context);
                notify_if_recovered(before, &context);
                let _ = reply.send(result);
            }
            InputLockCommand::UnlockOwner {
                owner,
                ticket,
                reply,
            } => {
                let before = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recovery_pending();
                let result = handle_unlock_owner(&context, &owner, ticket.as_ref());
                publish_ledger(&context);
                notify_if_recovered(before, &context);
                let _ = reply.send(result);
            }
            InputLockCommand::UnlockAll { reply } => {
                let before = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recovery_pending();
                let result = handle_unlock_all(&context);
                publish_ledger(&context);
                notify_if_recovered(before, &context);
                let _ = reply.send(result);
            }
            InputLockCommand::RetryRelease { reply } => {
                let before = context
                    .ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recovery_pending();
                let result = handle_retry_release(&context, None);
                publish_ledger(&context);
                notify_if_recovered(before, &context);
                let _ = reply.send(result);
            }
            InputLockCommand::Shutdown => {
                let _ = handle_unlock_all(&context);
                publish_ledger(&context);
                break;
            }
        }
    }
}

/// 处理锁定命令：已有锁时仅登记新 owner；需要新锁时确认 OS 成功后才登记持有态。
fn handle_lock(
    context: &WorkerContext,
    owner: &str,
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    ensure_input_lock_allowed(ticket)?;
    let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
    if state.held {
        state.recovery_owners.remove(owner);
        state.owners.insert(owner.to_owned());
        return Ok(());
    }
    drop(state);
    perform_block(context, true, ticket)?;
    if let Some(ticket) = ticket {
        ticket.record_outcome(true);
    }
    let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
    state.held = true;
    state.owners.clear();
    state.recovery_owners.clear();
    state.owners.insert(owner.to_owned());
    state.last_release_error = None;
    state.owning_thread = Some(format!("{:?}", thread::current().id()));
    Ok(())
}

/// 处理按 owner 解锁：仍有其他有效 owner 时只移除本 owner；否则才调用 OS 解锁。
fn handle_unlock_owner(
    context: &WorkerContext,
    owner: &str,
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    ensure_input_lock_allowed(ticket)?;
    enum UnlockDecision {
        Noop,
        RetryReleased,
        ReleaseNow,
    }
    // 只在账本锁内计算决策并立即释放 guard，禁止持锁重入 `handle_retry_release` 造成自死锁。
    let decision = {
        let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
        let was_active = state.owners.remove(owner);
        if !was_active && state.recovery_owners.contains(owner) {
            UnlockDecision::RetryReleased
        } else if was_active && state.owners.is_empty() && (state.held || state.recovery_pending())
        {
            UnlockDecision::ReleaseNow
        } else {
            UnlockDecision::Noop
        }
    };
    match decision {
        UnlockDecision::Noop => return Ok(()),
        UnlockDecision::RetryReleased => return handle_retry_release(context, ticket),
        UnlockDecision::ReleaseNow => {}
    }
    match perform_block(context, false, ticket) {
        Ok(()) => {
            if let Some(ticket) = ticket {
                ticket.record_outcome(false);
            }
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            state.held = false;
            state.owners.clear();
            state.recovery_owners.clear();
            state.last_release_error = None;
            Ok(())
        }
        Err(err) => {
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            state.recovery_owners.insert(owner.to_owned());
            let drained = std::mem::take(&mut state.owners);
            state.recovery_owners.extend(drained);
            state.last_release_error = Some(err.to_string());
            Err(err)
        }
    }
}

/// 处理强制全部解锁：失败时撤销全部有效 owner 并保留恢复集合供后续重试。
fn handle_unlock_all(context: &WorkerContext) -> Result<(), InfraError> {
    let needs_unlock = {
        let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
        if !state.held && !state.recovery_pending() {
            state.owners.clear();
            return Ok(());
        }
        true
    };
    if !needs_unlock {
        return Ok(());
    }
    match perform_block(context, false, None) {
        Ok(()) => {
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            state.held = false;
            state.owners.clear();
            state.recovery_owners.clear();
            state.last_release_error = None;
            Ok(())
        }
        Err(err) => {
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            let drained = std::mem::take(&mut state.owners);
            state.recovery_owners.extend(drained);
            state.last_release_error = Some(err.to_string());
            Err(err)
        }
    }
}

/// 恢复重试：若仍有有效 owner（如 A 失败后 B 正常加锁），绝不解除当前有效锁；仅无有效 owner 时重试。
fn handle_retry_release(
    context: &WorkerContext,
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
) -> Result<(), InfraError> {
    ensure_input_lock_allowed(ticket)?;
    let (pending, has_active) = {
        let state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
        (state.recovery_pending(), state.has_active_lock())
    };
    if !pending {
        return Ok(());
    }
    if has_active {
        return Err(InfraError::Conflict {
            reason: "A valid physical input lock holder still exists; restore retries for the revoked owner were deferred".to_owned(),
        });
    }
    match perform_block(context, false, ticket) {
        Ok(()) => {
            if let Some(ticket) = ticket {
                ticket.record_outcome(false);
            }
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            state.held = false;
            state.owners.clear();
            state.recovery_owners.clear();
            state.last_release_error = None;
            Ok(())
        }
        Err(err) => {
            let mut state = context.ledger.lock().unwrap_or_else(|p| p.into_inner());
            state.last_release_error = Some(err.to_string());
            Err(err)
        }
    }
}

static GLOBAL_INPUT_LOCK: OnceLock<Arc<PhysicalInputLockService>> = OnceLock::new();
static GLOBAL_INPUT_EXECUTOR: OnceLock<Mutex<Option<Arc<dyn PlatformInputLockExecutor>>>> =
    OnceLock::new();

/// 组合根在首次使用物理输入锁前注入 `WinSendInputWorker` 等专用输入线程执行器。
/// 重复注入同一执行器幂等成功；服务已初始化或已安装不同执行器时显式冲突报错。
pub fn install_global_physical_input_executor(
    executor: Arc<dyn PlatformInputLockExecutor>,
) -> Result<(), InfraError> {
    let slot = GLOBAL_INPUT_EXECUTOR.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = guard.as_ref() {
        // 同一组合根/共享执行器在多次运行时启动间重复注入必须幂等，即使全局服务已由
        // 首次使用初始化也不能误报冲突；只有尝试替换为不同执行器才拒绝。
        if Arc::ptr_eq(existing, &executor) {
            return Ok(());
        }
        return Err(InfraError::Conflict {
            reason: "A different physical input lock executor is already installed; refusing to overwrite the existing thread contract".to_owned(),
        });
    }
    if GLOBAL_INPUT_LOCK.get().is_some() {
        return Err(InfraError::Conflict {
            reason: "The physical input lock global service is already initialized; the thread executor cannot be replaced".to_owned(),
        });
    }
    *guard = Some(executor);
    Ok(())
}

/// 获取进程唯一物理输入锁服务。
pub fn global_physical_input_lock() -> &'static Arc<PhysicalInputLockService> {
    GLOBAL_INPUT_LOCK.get_or_init(|| {
        let executor = GLOBAL_INPUT_EXECUTOR
            .get()
            .and_then(|slot| slot.lock().unwrap_or_else(|p| p.into_inner()).clone());
        PhysicalInputLockService::with_os_and_executor(SystemBlockInputOs, executor)
    })
}

/// 生产入口：按默认宿主会话标识切换物理键鼠锁定。
#[cfg(windows)]
pub(crate) fn set_locked(locked: bool) -> Result<(), InfraError> {
    if locked {
        global_physical_input_lock().lock("host")
    } else {
        global_physical_input_lock().unlock_owner("host")
    }
}

/// 生产入口：按指定会话标识申请/释放物理键鼠锁定。
#[cfg(windows)]
pub(crate) fn set_locked_for_owner(locked: bool, owner: &str) -> Result<(), InfraError> {
    if locked {
        global_physical_input_lock().lock(owner)
    } else {
        global_physical_input_lock().unlock_owner(owner)
    }
}

/// 带显式代次票据的生产入口：票据贯穿专用线程命令队列并在 OS 副作用前复核。
#[cfg(windows)]
pub(crate) fn set_locked_for_owner_with_ticket(
    locked: bool,
    owner: &str,
    ticket: &nndesk_application::SecurityCommandTicket,
) -> Result<(), InfraError> {
    if locked {
        global_physical_input_lock().lock_with_ticket(owner, ticket)
    } else {
        global_physical_input_lock().unlock_owner_with_ticket(owner, ticket)
    }
}

/// 紧急退出入口：强制解除全部物理输入锁责任。
#[cfg(windows)]
pub(crate) fn force_unlock_all() -> Result<(), InfraError> {
    global_physical_input_lock().unlock_all()
}

/// 读取全局输入锁已发布账本快照（供异步 ACK/恢复判断直接读取，绝不阻塞等待输入线程）。
pub fn global_physical_input_lock_ledger() -> PhysicalInputLockLedger {
    global_physical_input_lock().ledger()
}

/// 兜底重试全局输入锁解除；仍有有效持有者或失败时保留恢复责任并返回错误。
pub fn retry_global_physical_input_unlock() -> Result<(), InfraError> {
    global_physical_input_lock().retry_release()
}
