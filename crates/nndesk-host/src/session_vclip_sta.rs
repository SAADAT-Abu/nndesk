//! 无头被控端（`nndesk-host`）操作系统级虚拟文件剪贴板挂载器与 Windows Session 0 铁律门禁。
//!
//! 设计原因与约束：
//! - **严禁在 Windows Session 0 服务监管进程调用 OLE 剪贴板**：`is_windows_interactive_desktop_session()` 在运行期通过
//!   `ProcessIdToSessionId(GetCurrentProcessId())` 实测当前进程会话 ID，为 `0` 时绝不拉起 STA 线程或触碰 `OleSetClipboard`；
//! - **交互式 Session 1+ 独立 STA 消息泵**：仅在 Windows Session 1+ 交互式桌面会话（如 `--worker` 或普通控制台）按需启动
//!   常驻单线程套件 `nndesk-host-vfile-ole-sta`，挂载成功后经 `SystemClipboardPort::note_external_clipboard_write` 推进序列号
//!   游标防止 C↔H 自回环乒乓；
//! - **按会话令牌隔离撤回**：多会话并发或重连顶替时按单调 `session_token` 校验归属，旧会话退出绝不误撤新会话刚挂载的剪贴板；
//! - **macOS 延迟承诺**：在 `#[cfg(target_os = "macos")]` 下接入 `MacPasteboardPromiseManager` 向 `NSPasteboard`
//!   注册 `public.file-url` 延迟文件承诺并在撤回/析构时调用 `shutdown_and_cleanup()` 清理暂存目录。
//!
//! @author kongweiguang

#[cfg(any(windows, target_os = "macos"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use nndesk_application::ports::transport::PeerTransport;
use nndesk_infrastructure::SystemClipboardPort;
#[cfg(any(windows, target_os = "macos"))]
use nndesk_infrastructure::platform::virtual_file_source::VirtualFileChunkSource;
use nndesk_protocol::VirtualClipboardTreeEntry;
#[cfg(windows)]
use tracing::debug;

use super::{WindowedBulkVirtualFileSource, build_tree_virtual_descriptors};

#[cfg(any(windows, target_os = "macos"))]
static NEXT_MOUNT_SESSION_TOKEN: AtomicU64 = AtomicU64::new(1);

#[cfg(windows)]
type ClipboardPlacedSeqHook = Box<dyn FnOnce(Option<u64>) + Send + 'static>;

/// 探测当前进程是否运行在 Windows 交互式桌面会话（Session 1+）；Session 0 系统服务进程严格返回 `false`。
#[cfg(windows)]
pub fn is_windows_interactive_desktop_session() -> bool {
    use windows_sys::Win32::System::{
        RemoteDesktop::ProcessIdToSessionId, Threading::GetCurrentProcessId,
    };
    let mut session_id: u32 = 0;
    // SAFETY: `GetCurrentProcessId` 与 `ProcessIdToSessionId` 均为无副作用只读系统查询 API，传入有效栈上 `u32` 指针。
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) };
    ok != 0 && session_id != 0
}

/// 非 Windows 平台占位：始终返回 `true`（仅 Windows 存在 Session 0 非交互服务隔离边界）。
#[cfg(not(windows))]
pub fn is_windows_interactive_desktop_session() -> bool {
    true
}

#[cfg(windows)]
mod win_sta {
    use std::{
        ptr::null_mut,
        sync::{Arc, Mutex, OnceLock, mpsc},
    };

    use nndesk_infrastructure::platform::{
        virtual_file_source::{VirtualFileChunkSource, VirtualFileDescriptor},
        win_virtual_file_drop::{VirtualFileClipboardSession, place_virtual_files_on_clipboard},
    };
    use tracing::warn;
    use windows_sys::Win32::{
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
            TranslateMessage, WM_USER,
        },
    };

    use super::ClipboardPlacedSeqHook;

    const WM_HOST_VCLIP_CMD: u32 = WM_USER + 0x52;

    enum StaClipboardCmd {
        Place {
            session_token: u64,
            descriptors: Vec<VirtualFileDescriptor>,
            source: Arc<dyn VirtualFileChunkSource>,
            on_placed: ClipboardPlacedSeqHook,
        },
        Clear {
            session_token: u64,
        },
    }

    struct StaWorkerHandle {
        tx: Mutex<mpsc::Sender<StaClipboardCmd>>,
        thread_id: u32,
    }

    static HOST_STA_WORKER: OnceLock<Option<StaWorkerHandle>> = OnceLock::new();

    /// 按需懒启动无头宿主交互式会话专用 OLE STA 剪贴板工作线程，握手确保 Win32 消息队列已就绪。
    fn ensure_sta_worker() -> Option<&'static StaWorkerHandle> {
        HOST_STA_WORKER
            .get_or_init(|| {
                let (cmd_tx, cmd_rx) = mpsc::channel::<StaClipboardCmd>();
                let (tid_tx, tid_rx) = mpsc::sync_channel::<u32>(1);
                let spawned = std::thread::Builder::new()
                    .name("nndesk-host-vfile-ole-sta".to_owned())
                    .spawn(move || {
                        // SAFETY: 首次 `PeekMessageW` 为当前线程创建 Win32 消息队列，保障后续 `PostThreadMessageW` 可靠唤醒。
                        unsafe {
                            let mut init_msg: MSG = std::mem::zeroed();
                            PeekMessageW(&mut init_msg, null_mut(), 0, 0, PM_NOREMOVE);
                            let _ = tid_tx.send(GetCurrentThreadId());
                        }
                        run_sta_message_loop(cmd_rx);
                    });
                match spawned {
                    Ok(_) => tid_rx.recv().ok().map(|thread_id| StaWorkerHandle {
                        tx: Mutex::new(cmd_tx),
                        thread_id,
                    }),
                    Err(err) => {
                        warn!("Failed to start the headless host virtual file OLE STA clipboard thread: {err}");
                        None
                    }
                }
            })
            .as_ref()
    }

    /// 驱动 OLE STA 线程消息泵并串行执行虚拟剪贴板挂载与按令牌条件撤回。
    fn run_sta_message_loop(cmd_rx: mpsc::Receiver<StaClipboardCmd>) {
        let mut active: Option<(u64, VirtualFileClipboardSession)> = None;
        loop {
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    StaClipboardCmd::Place {
                        session_token,
                        descriptors,
                        source,
                        on_placed,
                    } => {
                        if let Some((_, mut prev)) = active.take() {
                            let _ = prev.clear();
                        }
                        match place_virtual_files_on_clipboard(descriptors, source) {
                            Ok(session) => {
                                let seq = session.clipboard_sequence_after_place();
                                on_placed(seq);
                                active = Some((session_token, session));
                            }
                            Err(err) => {
                                warn!(
                                    "The headless host failed to mount the controller's virtual files to the OLE clipboard: {err}"
                                )
                            }
                        }
                    }
                    StaClipboardCmd::Clear { session_token } => {
                        if active
                            .as_ref()
                            .is_some_and(|(tok, _)| *tok == session_token)
                            && let Some((_, mut prev)) = active.take()
                        {
                            let _ = prev.clear();
                        }
                    }
                }
            }

            // SAFETY: 当前线程拥有独立 Win32 STA 消息队列，`msg` 零初始化后交由 `GetMessageW` 填充。
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                let ret = GetMessageW(&mut msg, null_mut(), 0, 0);
                if ret <= 0 {
                    break;
                }
                if msg.message == WM_HOST_VCLIP_CMD {
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        drop(active);
    }

    /// 向 STA 线程投递一条命令并经 `PostThreadMessageW` 唤醒消息循环。
    fn dispatch_cmd(cmd: StaClipboardCmd) {
        let Some(worker) = ensure_sta_worker() else {
            return;
        };
        let sent = worker
            .tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send(cmd)
            .is_ok();
        if sent {
            // SAFETY: `worker.thread_id` 已在启动握手完成队列初始化，安全发送用户消息唤醒阻塞中的 `GetMessageW`。
            unsafe {
                PostThreadMessageW(worker.thread_id, WM_HOST_VCLIP_CMD, 0, 0);
            }
        }
    }

    /// 异步请求 STA 线程挂载一批虚拟文件描述符至 Windows 系统剪贴板。
    pub(super) fn submit_place(
        session_token: u64,
        descriptors: Vec<VirtualFileDescriptor>,
        source: Arc<dyn VirtualFileChunkSource>,
        on_placed: ClipboardPlacedSeqHook,
    ) {
        dispatch_cmd(StaClipboardCmd::Place {
            session_token,
            descriptors,
            source,
            on_placed,
        });
    }

    /// 若当前剪贴板仍归属 `session_token` 则异步请求 STA 线程安全撤回（仅在工作线程已启动时执行，零额外副作用）。
    pub(super) fn submit_clear_if_started(session_token: u64) {
        if HOST_STA_WORKER.get().is_none() {
            return;
        }
        dispatch_cmd(StaClipboardCmd::Clear { session_token });
    }
}

/// 单个入站被控会话持有的系统级虚拟文件剪贴板挂载控制器（绑定唯一 `session_token` 防跨会话误撤回）。
pub struct HostVirtualClipboardMount {
    #[cfg(windows)]
    session_token: u64,
    clipboard: Option<Arc<SystemClipboardPort>>,
    active_source: Mutex<Option<Arc<WindowedBulkVirtualFileSource>>>,
    #[cfg(target_os = "macos")]
    mac_promise: nndesk_infrastructure::MacPasteboardPromiseManager,
}

impl HostVirtualClipboardMount {
    /// 为当前会话构造新的虚拟文件剪贴板挂载控制器。
    pub fn new(clipboard: Option<Arc<SystemClipboardPort>>) -> Self {
        #[cfg(any(windows, target_os = "macos"))]
        let session_token = NEXT_MOUNT_SESSION_TOKEN.fetch_add(1, Ordering::Relaxed);
        Self {
            #[cfg(windows)]
            session_token,
            clipboard,
            active_source: Mutex::new(None),
            #[cfg(target_os = "macos")]
            mac_promise: nndesk_infrastructure::MacPasteboardPromiseManager::new(
                std::env::temp_dir()
                    .join("nndesk-vclip-stage")
                    .join(format!("host-{}-{}", std::process::id(), session_token)),
            ),
        }
    }

    /// 将主控端通过 `ClipboardVirtualFilesOffer` 下发的目录树挂载到本机交互式会话剪贴板。
    ///
    /// 安全约束：Windows Session 0 服务监管进程严禁调用任何 OLE 剪贴板 API，命中直接记录 `debug!` 并跳过。
    pub fn mount_tree_offer(
        &self,
        runtime: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        offer_id: u64,
        entries: Vec<VirtualClipboardTreeEntry>,
    ) {
        let (descriptors, valid_entries) = build_tree_virtual_descriptors(entries);
        if descriptors.is_empty() {
            self.withdraw();
            return;
        }

        let source = Arc::new(WindowedBulkVirtualFileSource::for_transport(
            runtime.clone(),
            transport,
            valid_entries,
        ));
        if let Some(prev) = self
            .active_source
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(Arc::clone(&source))
        {
            prev.cancel_all();
        }

        #[cfg(windows)]
        {
            if !is_windows_interactive_desktop_session() {
                debug!(
                    offer_id,
                    "This process runs in the Windows Session 0 service session where the OLE clipboard is forbidden; skipped mounting the controller's virtual files"
                );
                return;
            }
            let clip_for_cb = self.clipboard.clone();
            let chunk_source: Arc<dyn VirtualFileChunkSource> = source;
            let on_placed: ClipboardPlacedSeqHook = Box::new(move |seq| {
                if let Some(ref clip) = clip_for_cb {
                    clip.note_external_clipboard_write(seq);
                }
            });
            win_sta::submit_place(self.session_token, descriptors, chunk_source, on_placed);
        }

        #[cfg(target_os = "macos")]
        {
            let mut top_names = Vec::new();
            let mut mac_entries = Vec::with_capacity(descriptors.len());
            for (idx, desc) in descriptors.iter().enumerate() {
                let rel = desc.name.replace('\\', "/");
                if let Some(top) = rel.split('/').next().filter(|s| !s.is_empty())
                    && !top_names.iter().any(|existing: &String| existing == top)
                {
                    top_names.push(top.to_owned());
                }
                mac_entries.push(nndesk_infrastructure::MacPasteboardTreeEntry {
                    relative_path: rel,
                    is_dir: desc.is_directory(),
                    size_bytes: desc.size,
                    modified_unix_secs: desc.modified_unix_secs,
                    source_file_index: (!desc.is_directory()).then_some(idx),
                });
            }
            let chunk_source: Arc<dyn VirtualFileChunkSource> = source;
            match self.mac_promise.offer_virtual_tree(
                offer_id,
                top_names,
                mac_entries,
                chunk_source,
            ) {
                Ok(seq) => {
                    if let Some(ref clip) = self.clipboard {
                        clip.note_external_clipboard_write(seq);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        "The headless host failed to mount the macOS deferred virtual file promise: {err}"
                    );
                }
            }
        }

        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (offer_id, descriptors, &self.clipboard);
        }
    }

    /// 幂等撤回本会话已挂载的虚拟文件剪贴板，并向全部未完结在途窗口流广播 `Cancel` 释放带宽。
    pub fn withdraw(&self) {
        if let Some(prev) = self
            .active_source
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            prev.cancel_all();
        }

        #[cfg(windows)]
        {
            if !is_windows_interactive_desktop_session() {
                return;
            }
            win_sta::submit_clear_if_started(self.session_token);
        }

        #[cfg(target_os = "macos")]
        {
            self.mac_promise.shutdown_and_cleanup();
        }
    }
}

impl Drop for HostVirtualClipboardMount {
    /// 会话控制器释放时自动撤回剪贴板并中止全部在途窗口流，防止悬空数据源或带宽泄漏。
    fn drop(&mut self) {
        self.withdraw();
    }
}
