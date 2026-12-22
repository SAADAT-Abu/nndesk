//! 单会话串行处理改窗，避免目标窗口无响应时阻塞输入泵。
//! @author kongweiguang

use nndesk_application::{
    WindowDiscoveryPort, WindowInstanceToken, host::standalone_app::WindowSession,
};
use nndesk_infrastructure::{
    HostViewportFitController, platform::win_window_discovery::WinWindowDiscoveryAdapter,
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
#[path = "../tests/suites/standalone_viewport.rs"]
mod tests;

struct Binding {
    generation: u64,
    token: WindowInstanceToken,
}

struct Work {
    token: WindowInstanceToken,
    kind: IntentKind,
    binding: Option<Weak<Binding>>,
}

impl Work {
    /// 只有会话泵持有强引用，检查不能延长授权；摘除清理独立于已撤销的用户绑定。
    fn current(&self) -> bool {
        self.binding
            .as_ref()
            .is_none_or(|binding| binding.strong_count() != 0)
    }
}

pub(super) enum IntentKind {
    Resize(u32, u32),
    Restore,
}

pub(super) struct Intent {
    pub id: u64,
    pub generation: u64,
    pub token: WindowInstanceToken,
    pub kind: IntentKind,
}

#[derive(Default)]
pub(super) struct PendingIntents(VecDeque<Intent>);

impl PendingIntents {
    /// 租约暂忙时保持用户操作顺序；达到上限后由调用方撤销会话。
    pub fn push(&mut self, intent: Intent) -> bool {
        if self.0.len() >= 64 {
            return false;
        }
        self.0.push_back(intent);
        true
    }

    /// 工作者未就绪时也随目录撤权，保留有效命令的相对顺序和可用容量。
    pub(super) fn reconcile(&mut self, session: &WindowSession) {
        self.0.retain(|intent| {
            session
                .target(intent.id, intent.generation)
                .is_some_and(|window| window.token == intent.token)
        });
    }

    /// 单写者按校准后的顺序逐条消费，系统实例仍需在提交前验证。
    pub fn pop(&mut self) -> Option<Intent> {
        self.0.pop_front()
    }
}

#[derive(Default)]
pub(super) struct DetachedRestores {
    pending: Vec<WindowInstanceToken>,
    retry_on_failure: HashMap<WindowInstanceToken, bool>,
}

impl DetachedRestores {
    /// 待提交与在途分开记录，同一实例再次摘除时不能让旧回执消费新请求。
    pub(super) fn defer(&mut self, token: WindowInstanceToken) {
        if !self.pending.contains(&token) {
            self.pending.push(token);
        }
    }

    /// 同窗只允许一次在途清理，排队成功后才把重试责任移交给对应回执。
    pub(super) fn dispatch(&mut self, mut submit: impl FnMut(WindowInstanceToken) -> bool) {
        self.pending.retain(|token| {
            if self.retry_on_failure.contains_key(token) || !submit(token.clone()) {
                return true;
            }
            self.retry_on_failure.insert(token.clone(), true);
            false
        });
    }

    /// 已排队的清理仍按序执行，但不能在重新附着后的用户命令之后再补一次还原。
    pub(super) fn supersede(&mut self, token: &WindowInstanceToken) {
        if let Some(retry) = self.retry_on_failure.get_mut(token) {
            *retry = false;
            self.pending.retain(|pending| pending != token);
        }
    }

    /// 只重试未被后续命令取代的失败，成功回执不触碰下一次摘除。
    pub(super) fn complete(&mut self, token: WindowInstanceToken, settled: bool) {
        if self.retry_on_failure.remove(&token) == Some(true) && !settled {
            self.defer(token);
        }
    }
}

trait Backend: Send + 'static {
    /// 在线程内建立所有权，防止启动阶段阻塞会话泵。
    fn open(&mut self) -> bool;
    /// 在调用前复核窗口授权，避免排队期间身份失效。
    fn allowed(&self, token: &WindowInstanceToken) -> bool;
    /// 保留绑定到同步改窗前，避免等待账本时错过撤权。
    fn resize(&mut self, work: &Work, width: u32, height: u32);
    /// 用户还原需要复核绑定，摘除清理还需返回结果以便重试。
    fn restore(&mut self, work: &Work) -> bool;
    /// 在所有已开始的操作结束后释放对应会话的账本所有权。
    fn close(&mut self, clean: bool);
}

struct SystemBackend {
    viewport: Arc<HostViewportFitController>,
    owner: (String, u64),
    cancel: CancellationToken,
}

impl Backend for SystemBackend {
    /// 所有工作者共用进程内许可，保证旧会话关闭先于新会话打开。
    fn open(&mut self) -> bool {
        match self
            .viewport
            .open_app_windows_if(self.owner.clone(), || !self.cancel.is_cancelled())
        {
            Ok(opened) => opened,
            Err(error) => {
                tracing::error!(%error, "The window ledger is unavailable");
                false
            }
        }
    }
    /// 排队期间桌面和窗口身份可能改变，必须在操作前重新核验。
    fn allowed(&self, token: &WindowInstanceToken) -> bool {
        super::desktop().is_ok() && WinWindowDiscoveryAdapter::default().validate(token)
    }

    /// 账本锁和系统身份检查都可能耗时，最后再无锁复核绑定。
    fn resize(&mut self, work: &Work, width: u32, height: u32) {
        let token = &work.token;
        if let Err(error) =
            self.viewport
                .resize_app_window_if(&self.owner, token, width, height, || {
                    self.allowed(token) && !self.cancel.is_cancelled() && work.current()
                })
        {
            tracing::warn!(%error, "Window size commit failed");
        }
    }

    /// 锁内拒绝迟到的用户还原，摘除清理仍受会话与系统实例校验约束。
    fn restore(&mut self, work: &Work) -> bool {
        let token = &work.token;
        match self.viewport.restore_app_window_if(&self.owner, token, || {
            self.allowed(token) && !self.cancel.is_cancelled() && work.current()
        }) {
            Ok(Some(Some(outcome))) => outcome.is_settled(),
            Ok(Some(None)) => true,
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(%error, "Single window restore failed");
                false
            }
        }
    }

    /// 所有操作串行结束后才关闭账本，旧代次由账本所有者检查隔离。
    fn close(&mut self, clean: bool) {
        if let Err(error) = self.viewport.close_app_windows(&self.owner, clean) {
            tracing::error!(%error, "Restore on disconnect failed");
        }
    }
}

static WORKER_BUSY: AtomicBool = AtomicBool::new(false);

struct WorkerLease;

impl WorkerLease {
    /// 阻塞工作者最多保留一条，后续会话可以在许可释放后重试。
    fn acquire() -> Option<Self> {
        WORKER_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for WorkerLease {
    /// 线程退出或启动失败均释放许可，避免临时错误永久禁用改窗。
    fn drop(&mut self) {
        WORKER_BUSY.store(false, Ordering::Release);
    }
}

pub(super) struct ViewportQueue {
    bindings: BTreeMap<u64, Arc<Binding>>,
    sender: Option<mpsc::SyncSender<Work>>,
    cancel: CancellationToken,
    clean: Arc<std::sync::atomic::AtomicBool>,
    results: mpsc::Receiver<(WindowInstanceToken, bool)>,
}

impl ViewportQueue {
    /// 忙时不启动新线程；调用方可在后续扫描重试，不能阻塞输入。
    pub(super) fn start(
        viewport: Arc<HostViewportFitController>,
        owner: (String, u64),
        cancel: CancellationToken,
    ) -> std::io::Result<Option<Self>> {
        let Some(lease) = WorkerLease::acquire() else {
            return Ok(None);
        };
        Self::with_backend(
            SystemBackend {
                viewport,
                owner,
                cancel: cancel.clone(),
            },
            cancel,
            64,
            Some(lease),
        )
        .map(Some)
    }

    /// 隔离可能阻塞的系统调用，出队与身份检查后均复核绑定，只有摘除清理产生回执。
    fn with_backend(
        mut backend: impl Backend,
        cancel: CancellationToken,
        capacity: usize,
        lease: Option<WorkerLease>,
    ) -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (sender, incoming) = mpsc::sync_channel::<Work>(capacity);
        let (result_tx, results) = mpsc::sync_channel(capacity);
        let clean = Arc::new(AtomicBool::new(false));
        let worker_clean = Arc::clone(&clean);
        let worker_cancel = cancel.clone();
        thread::Builder::new()
            .name("app-viewport".into())
            .spawn(move || {
                let _lease = lease;
                if worker_cancel.is_cancelled() {
                    return;
                }
                if !backend.open() {
                    worker_cancel.cancel();
                    return;
                }
                while let Ok(work) = incoming.recv() {
                    if worker_cancel.is_cancelled() || !work.current() {
                        continue;
                    }
                    let allowed = backend.allowed(&work.token)
                        && !worker_cancel.is_cancelled()
                        && work.current();
                    match work.kind {
                        IntentKind::Resize(width, height) => {
                            if allowed {
                                backend.resize(&work, width, height);
                            }
                        }
                        IntentKind::Restore => {
                            let settled = allowed && backend.restore(&work);
                            if work.binding.is_none()
                                && result_tx.try_send((work.token, settled)).is_err()
                            {
                                worker_cancel.cancel();
                            }
                        }
                    }
                }
                backend.close(worker_clean.load(Ordering::Acquire));
            })?;
        Ok(Self {
            bindings: BTreeMap::new(),
            sender: Some(sender),
            cancel,
            clean,
            results,
        })
    }

    /// 队列满说明可靠改窗顺序不能保证，撤销整个会话以失败关闭。
    fn submit(&self, work: Work) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        if self
            .sender
            .as_ref()
            .is_some_and(|sender| sender.try_send(work).is_ok())
        {
            true
        } else {
            self.cancel.cancel();
            false
        }
    }

    /// 显式摘除无需等下一次目录校准，也不能影响其他窗口的在途命令。
    pub(super) fn revoke(&mut self, id: u64) {
        self.bindings.remove(&id);
    }

    /// 目录是绑定的唯一真值；移除强引用即可撤销旧任务，不必等待工作者或获取账本锁。
    pub(super) fn reconcile(&mut self, session: &WindowSession) {
        self.bindings.retain(|id, binding| {
            session
                .target(*id, binding.generation)
                .is_some_and(|window| window.token == binding.token)
        });
    }

    /// 同一绑定的用户命令共享撤权时点，重新附着即使复用系统实例也不会复活旧命令。
    pub(super) fn command(&mut self, intent: Intent) -> bool {
        let binding = self.bindings.entry(intent.id).or_insert_with(|| {
            Arc::new(Binding {
                generation: intent.generation,
                token: intent.token.clone(),
            })
        });
        let binding = Arc::downgrade(binding);
        self.submit(Work {
            token: intent.token,
            kind: intent.kind,
            binding: Some(binding),
        })
    }

    /// 摘除清理必须在用户绑定失效后仍可执行，与用户命令共用队列以维持顺序。
    pub(super) fn restore_detached(&self, token: WindowInstanceToken) -> bool {
        self.submit(Work {
            token,
            kind: IntentKind::Restore,
            binding: None,
        })
    }

    /// 会话泵按结果重试未完成的摘除还原，避免等待工作线程。
    pub(super) fn take_results(&self) -> Vec<(WindowInstanceToken, bool)> {
        self.results.try_iter().collect()
    }

    /// 关闭不等待可能卡住的调用；丢弃待执行任务并在调用结束后有序清理。
    pub(super) fn finish(&mut self, clean: bool) {
        use std::sync::atomic::Ordering;
        if self.sender.is_some() {
            self.clean.store(clean, Ordering::Release);
            self.cancel.cancel();
            self.sender.take();
        }
    }
}

impl Drop for ViewportQueue {
    /// 未显式关闭时仍撤销任务，账本按异常断线处理。
    fn drop(&mut self) {
        self.finish(false);
    }
}
