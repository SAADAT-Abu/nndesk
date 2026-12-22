//! 独立 STA 线程非阻塞 Windows `DoDragDrop` 虚拟文件拖出封装。
//!
//! 治本根因说明（P0-5）：
//! - 在 GPUI UI 主线程的鼠标回调栈内同步调用模态 `DoDragDrop` 会直接冻死主界面（单块拉流等待期间
//!   界面完全无响应）并引发嵌套 Win32 消息循环重入 GPUI Entity 借用 panic；
//! - 本模块将 `OleInitialize` + `DoDragDrop` 隔离在独立专用 STA 线程（`nndesk-ole-drag-sta`）中执行，
//!   可选通过 RAII `AttachThreadInput` 临时挂载发起窗口所在线程的输入队列，使 OLE 拖拽循环能实时感知
//!   左键按下态与 ESC 取消，同时主线程 0ms 返回 `VirtualFileDragHandle` 永不卡顿、不重入。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};

use crate::{
    error::InfraError,
    platform::{
        virtual_file_source::{
            VirtualFileChunkSource, VirtualFileDescriptor, validate_virtual_file_descriptors,
        },
        win_virtual_file_drop::VirtualFileDragOutcome,
    },
};

/// 拖拽结束时在独立 STA 线程回调通知上层的闭包类型。
pub type DragOutCompleteCallback =
    Box<dyn FnOnce(Result<VirtualFileDragOutcome, InfraError>) + Send + 'static>;

/// 正在后台独立 STA 线程运行的虚拟文件拖出句柄（线程安全，可由 UI 线程随时取消或非阻塞轮询结果）。
pub struct VirtualFileDragHandle {
    cancel_flag: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    result_rx: Mutex<Option<mpsc::Receiver<Result<VirtualFileDragOutcome, InfraError>>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl VirtualFileDragHandle {
    /// 异步请求取消正在进行的原生拖出（可在 UI 主线程、快捷键或会话断连回调中无阻塞调用）。
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
    }

    /// 查询后台 STA 拖出线程是否已结束。
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    /// 非阻塞读取拖出结果；尚未结束返回 `None`，已结束则消费并返回最终结果。
    pub fn try_take_outcome(&self) -> Option<Result<VirtualFileDragOutcome, InfraError>> {
        let mut rx_guard = self.result_rx.lock().ok()?;
        let rx = rx_guard.as_ref()?;
        match rx.try_recv() {
            Ok(outcome) => {
                *rx_guard = None;
                drop(rx_guard);
                self.join_if_finished();
                Some(outcome)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                *rx_guard = None;
                Some(Err(InfraError::Clipboard {
                    reason: "The dedicated STA drag-out thread exited unexpectedly".to_owned(),
                }))
            }
        }
    }

    /// 阻塞等待后台 STA 拖出线程结束并返回最终结果（仅供测试或后台工作协程使用，勿在 UI 线程调用）。
    pub fn wait_outcome(self) -> Result<VirtualFileDragOutcome, InfraError> {
        let rx = self
            .result_rx
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
            .ok_or_else(|| InfraError::Clipboard {
                reason: "The drag-out result was already consumed".to_owned(),
            })?;
        let outcome = rx.recv().map_err(|_| InfraError::Clipboard {
            reason: "Failed to wait for the dedicated STA drag-out thread result".to_owned(),
        })?;
        if let Ok(mut thread_guard) = self.thread.lock()
            && let Some(handle) = thread_guard.take()
        {
            let _ = handle.join();
        }
        outcome
    }

    /// 若后台线程已标记完成则立即回收线程句柄，避免在 UI 线程中阻塞等待未结束的拖放循环。
    fn join_if_finished(&self) {
        if !self.is_finished() {
            return;
        }
        if let Ok(mut guard) = self.thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for VirtualFileDragHandle {
    /// 句柄释放时向后台 STA 线程发出取消信号；仅在线程已结束时 `join`，绝不阻塞 UI 线程。
    fn drop(&mut self) {
        self.cancel();
        self.join_if_finished();
    }
}

/// 返回当前操作系统线程 ID（Windows 返回 `GetCurrentThreadId()`，其余平台返回 `None`），
/// 供 UI 线程在发起 `spawn_virtual_file_drag_out` 时传入以便临时关联输入队列。
pub fn current_os_thread_id() -> Option<u32> {
    #[cfg(windows)]
    {
        // SAFETY: `GetCurrentThreadId` 无参数、只读查询当前 Win32 线程 ID。
        let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
        (tid != 0).then_some(tid)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 在独立专用 Windows STA 线程上非阻塞启动原生 `DoDragDrop` 虚拟文件拖出。
///
/// 设计约束：
/// - 立即校验虚拟文件描述符（空列表或非法文件名同步报错，不白起线程）；
/// - 永不在调用线程执行 `OleInitialize` / `DoDragDrop` 模态循环，彻底避免冻死 GPUI 主线程与重入 panic；
/// - 非 Windows 平台诚实返回 `InfraError::Unsupported`，绝不静默下载到 `~/Downloads`。
pub fn spawn_virtual_file_drag_out(
    files: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
    owner_thread_id: Option<u32>,
    on_complete: Option<DragOutCompleteCallback>,
) -> Result<VirtualFileDragHandle, InfraError> {
    validate_virtual_file_descriptors(&files)
        .map_err(|err| InfraError::invalid_input("virtual_files", err.to_string()))?;

    #[cfg(windows)]
    {
        spawn_drag_out_on_sta_thread(files, source, owner_thread_id, on_complete)
    }

    #[cfg(not(windows))]
    {
        let _ = (source, owner_thread_id, on_complete);
        Err(InfraError::Unsupported {
            feature: "win_virtual_file_drag_out",
            reason:
                "Only Windows supports DoDragDrop virtual file drag-out on a dedicated STA thread"
                    .to_owned(),
        })
    }
}

/// 仅测试用纯逻辑/跨平台验证入口：以自定义执行闭包模拟独立 STA 线程异步拖出与取消闭环，绝不触碰真实 OLE。
pub fn spawn_virtual_file_drag_with_runner<F>(
    files: Vec<VirtualFileDescriptor>,
    runner: F,
    on_complete: Option<DragOutCompleteCallback>,
) -> Result<VirtualFileDragHandle, InfraError>
where
    F: FnOnce(
            Vec<VirtualFileDescriptor>,
            Arc<AtomicBool>,
        ) -> Result<VirtualFileDragOutcome, InfraError>
        + Send
        + 'static,
{
    validate_virtual_file_descriptors(&files)
        .map_err(|err| InfraError::invalid_input("virtual_files", err.to_string()))?;
    spawn_drag_thread_inner(move |cancel_flag| runner(files, cancel_flag), on_complete)
}

#[cfg(windows)]
fn spawn_drag_out_on_sta_thread(
    files: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
    owner_thread_id: Option<u32>,
    on_complete: Option<DragOutCompleteCallback>,
) -> Result<VirtualFileDragHandle, InfraError> {
    spawn_drag_thread_inner(
        move |cancel_flag| {
            let _attach_guard =
                win_input_attach::ThreadInputAttachGuard::try_attach(owner_thread_id);
            super::begin_virtual_file_drag_out(files, source, Some(cancel_flag))
        },
        on_complete,
    )
}

fn spawn_drag_thread_inner<F>(
    task: F,
    on_complete: Option<DragOutCompleteCallback>,
) -> Result<VirtualFileDragHandle, InfraError>
where
    F: FnOnce(Arc<AtomicBool>) -> Result<VirtualFileDragOutcome, InfraError> + Send + 'static,
{
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();

    let thread_cancel = Arc::clone(&cancel_flag);
    let thread_finished = Arc::clone(&finished);
    let handle = thread::Builder::new()
        .name("nndesk-ole-drag-sta".to_owned())
        .spawn(move || {
            let outcome = task(thread_cancel);
            thread_finished.store(true, Ordering::SeqCst);
            if let Some(callback) = on_complete {
                let forwarded = match &outcome {
                    Ok(value) => Ok(*value),
                    Err(err) => Err(InfraError::Clipboard {
                        reason: err.to_string(),
                    }),
                };
                callback(forwarded);
            }
            let _ = tx.send(outcome);
        })
        .map_err(|err| InfraError::Clipboard {
            reason: format!(
                "Failed to start the dedicated STA virtual file drag-out thread: {err}"
            ),
        })?;

    Ok(VirtualFileDragHandle {
        cancel_flag,
        finished,
        result_rx: Mutex::new(Some(rx)),
        thread: Mutex::new(Some(handle)),
    })
}

#[cfg(windows)]
mod win_input_attach {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};

    /// RAII 线程输入队列临时附着守卫：仅当目标线程与当前 STA 线程不同时附着，离开作用域必配对解绑。
    pub(super) struct ThreadInputAttachGuard {
        sta_tid: u32,
        owner_tid: u32,
        attached: bool,
    }

    impl ThreadInputAttachGuard {
        /// 尝试将当前独立 STA 线程临时附着到发起拖拽的 UI 线程输入队列，失败时静默降级不阻断拖出。
        pub(super) fn try_attach(owner_thread_id: Option<u32>) -> Self {
            // SAFETY: 只读获取当前 Win32 线程 ID。
            let sta_tid = unsafe { GetCurrentThreadId() };
            let Some(owner_tid) = owner_thread_id.filter(|&tid| tid != 0 && tid != sta_tid) else {
                return Self {
                    sta_tid,
                    owner_tid: 0,
                    attached: false,
                };
            };
            // SAFETY: 两个线程 ID 均非零且互不相等，仅在返回成功时记录 `attached = true` 以便 Drop 配对解绑。
            let attached = unsafe { AttachThreadInput(sta_tid, owner_tid, true) }.as_bool();
            Self {
                sta_tid,
                owner_tid,
                attached,
            }
        }
    }

    impl Drop for ThreadInputAttachGuard {
        fn drop(&mut self) {
            if self.attached {
                // SAFETY: 与 `try_attach` 成功的 `AttachThreadInput(..., true)` 严格配对解绑。
                let _ = unsafe { AttachThreadInput(self.sta_tid, self.owner_tid, false) };
            }
        }
    }
}
