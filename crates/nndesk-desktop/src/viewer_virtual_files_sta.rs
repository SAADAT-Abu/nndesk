//! Windows 专用单线程套件（STA）OLE 虚拟文件剪贴板守护线程与独立 STA 非阻塞拖出桥接。
//!
//! 根因设计约束（#86 P0-5 / P1-3）：
//! - `place_virtual_files_on_clipboard` 在常驻后台 STA 线程（`nndesk-vfile-ole-sta`）执行，挂载成功后通过
//!   `clipboard_sequence_after_place()` + `SystemClipboardPort::note_external_clipboard_write` 推进轮询游标，
//!   **绝不清空容量 32 的防回环指纹池**；
//! - 会话顶缘胶囊点击 `[按住拖出]` 时调用 `@desktop-infra` 的 `spawn_virtual_file_drag_out` 在独立 STA 线程
//!   （`nndesk-ole-drag-sta`）执行 `DoDragDrop`，GPUI 主线程 0ms 返回，彻底杜绝主线程冻死与消息泵重入 panic；
//! - `[保存至下载]` 由用户显式点击触发，在后台工作线程流式拉取落盘并返回可读保存路径。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use nndesk_infrastructure::platform::virtual_file_source::{
    VirtualFileChunkSource, VirtualFileDescriptor,
};
use nndesk_protocol::OfferedRemoteFile;
use nndesk_ui::OfferedRemoteFilesSummary;

pub(crate) type ClipboardPlacedSeqHook = Box<dyn FnOnce(Option<u64>) + Send + 'static>;

static NEXT_CLIPBOARD_OWNER_TOKEN: AtomicU64 = AtomicU64::new(1);

/// 分配进程内全局唯一且单调递增的系统虚拟文件剪贴板归属令牌，防止多会话退出时误清他会话剪贴板。
pub(crate) fn alloc_virtual_clipboard_owner_token() -> u64 {
    NEXT_CLIPBOARD_OWNER_TOKEN.fetch_add(1, Ordering::Relaxed)
}

#[cfg(windows)]
mod imp {
    use std::{
        ptr::null_mut,
        sync::{Arc, OnceLock, mpsc as std_mpsc},
    };

    use crossbeam_channel::{Sender, unbounded};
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

    const WM_VFILE_CLIPBOARD_CMD: u32 = WM_USER + 0x4E;

    enum StaClipboardCmd {
        Place {
            owner_token: u64,
            descriptors: Vec<VirtualFileDescriptor>,
            source: Arc<dyn VirtualFileChunkSource>,
            on_placed: ClipboardPlacedSeqHook,
        },
        Clear {
            owner_token: u64,
        },
    }

    struct StaWorkerHandle {
        tx: Sender<StaClipboardCmd>,
        thread_id: u32,
    }

    static STA_WORKER: OnceLock<Option<StaWorkerHandle>> = OnceLock::new();

    fn ensure_sta_worker() -> Option<&'static StaWorkerHandle> {
        STA_WORKER
            .get_or_init(|| {
                let (cmd_tx, cmd_rx) = unbounded::<StaClipboardCmd>();
                let (tid_tx, tid_rx) = std_mpsc::sync_channel::<u32>(1);
                let spawned = std::thread::Builder::new()
                    .name("nndesk-vfile-ole-sta".to_owned())
                    .spawn(move || {
                        // SAFETY: 首次调用 `PeekMessageW` 为当前线程建立 Win32 消息队列，确保后续 `PostThreadMessageW` 100% 投递成功。
                        unsafe {
                            let mut init_msg: MSG = std::mem::zeroed();
                            PeekMessageW(&mut init_msg, null_mut(), 0, 0, PM_NOREMOVE);
                            let _ = tid_tx.send(GetCurrentThreadId());
                        }
                        run_sta_message_loop(cmd_rx);
                    });
                match spawned {
                    Ok(_) => tid_rx.recv().ok().map(|thread_id| StaWorkerHandle {
                        tx: cmd_tx,
                        thread_id,
                    }),
                    Err(err) => {
                        warn!("Failed to start the virtual file OLE STA clipboard worker thread: {err}");
                        None
                    }
                }
            })
            .as_ref()
    }

    fn run_sta_message_loop(cmd_rx: crossbeam_channel::Receiver<StaClipboardCmd>) {
        let mut active_session: Option<(u64, VirtualFileClipboardSession)> = None;
        loop {
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    StaClipboardCmd::Place {
                        owner_token,
                        descriptors,
                        source,
                        on_placed,
                    } => {
                        if let Some((_, mut prev)) = active_session.take() {
                            let _ = prev.clear();
                        }
                        match place_virtual_files_on_clipboard(descriptors, source) {
                            Ok(session) => {
                                let seq = session.clipboard_sequence_after_place();
                                on_placed(seq);
                                active_session = Some((owner_token, session));
                            }
                            Err(err) => warn!(
                                "Failed to mount the remote virtual file to the Windows OLE clipboard: {err}"
                            ),
                        }
                    }
                    StaClipboardCmd::Clear { owner_token } => {
                        if active_session
                            .as_ref()
                            .is_some_and(|(tok, _)| *tok == owner_token)
                            && let Some((_, mut prev)) = active_session.take()
                        {
                            let _ = prev.clear();
                        }
                    }
                }
            }

            // SAFETY: 当前线程为独立 Win32 STA 消息泵线程，`msg` 在栈上零初始化后供 `GetMessageW` 填充。
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                let ret = GetMessageW(&mut msg, null_mut(), 0, 0);
                if ret <= 0 {
                    break;
                }
                if msg.message == WM_VFILE_CLIPBOARD_CMD {
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        drop(active_session);
    }

    /// 按归属令牌向常驻 STA 线程发送条件撤回指令：仅当剪贴板仍归属 `owner_token` 时才清空，绝不误清他会话。
    pub(super) fn clear_sta_clipboard_for_owner(owner_token: u64) {
        let Some(worker) = STA_WORKER.get().and_then(|slot| slot.as_ref()) else {
            return;
        };
        if worker
            .tx
            .send(StaClipboardCmd::Clear { owner_token })
            .is_ok()
        {
            // SAFETY: `worker.thread_id` 已在启动阶段建立 Win32 消息队列。
            unsafe {
                PostThreadMessageW(worker.thread_id, WM_VFILE_CLIPBOARD_CMD, 0, 0);
            }
        }
    }

    pub(super) fn submit_to_sta_clipboard_for_owner(
        owner_token: u64,
        descriptors: Vec<VirtualFileDescriptor>,
        source: Arc<dyn VirtualFileChunkSource>,
        on_placed: ClipboardPlacedSeqHook,
    ) {
        if !crate::virtual_clip_bridge::is_interactive_desktop_session() {
            return;
        }
        let Some(worker) = ensure_sta_worker() else {
            return;
        };
        if worker
            .tx
            .send(StaClipboardCmd::Place {
                owner_token,
                descriptors,
                source,
                on_placed,
            })
            .is_ok()
        {
            // SAFETY: `worker.thread_id` 已在线程启动握手阶段建立 Win32 消息队列，唤醒 `GetMessageW` 处理命令。
            unsafe {
                PostThreadMessageW(worker.thread_id, WM_VFILE_CLIPBOARD_CMD, 0, 0);
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[path = "viewer_virtual_files_mac.rs"]
mod mac_promise;

/// 按归属令牌条件撤回系统剪贴板虚拟文件对象（Windows STA / macOS `NSPasteboard` 承诺，幂等防跨会话误清）。
pub(crate) fn clear_virtual_clipboard_files_for_owner(owner_token: u64) {
    #[cfg(windows)]
    {
        imp::clear_sta_clipboard_for_owner(owner_token);
    }
    #[cfg(target_os = "macos")]
    {
        mac_promise::clear_mac_clipboard_for_owner(owner_token);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = owner_token;
    }
}

/// 将一批远端虚拟文件按 `owner_token` 归属非阻塞提交给系统剪贴板（Windows STA / macOS 延迟承诺），成功后推进防回环游标。
pub(crate) fn submit_virtual_clipboard_files_for_owner(
    owner_token: u64,
    descriptors: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
    on_placed: ClipboardPlacedSeqHook,
) {
    #[cfg(windows)]
    {
        imp::submit_to_sta_clipboard_for_owner(owner_token, descriptors, source, on_placed);
    }
    #[cfg(target_os = "macos")]
    {
        mac_promise::submit_to_mac_clipboard_for_owner(owner_token, descriptors, source, on_placed);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (owner_token, descriptors, source, on_placed);
    }
}

impl crate::session_bridge::DesktopSessionBridge {
    /// 会话内按下 `Ctrl+V` / `Cmd+V` 时的 `<=80ms` 微超时无竞态剪贴板抢同步。
    ///
    /// 关键约束：只有本次 `ClipboardUpdate` 真正成功入队/发送后才推进 `last_synced_clipboard_seq`。
    /// 早期实现在读取超时、去重抑制或发送失败时仍无条件写入该序号，随后 250ms 轮询会因序号等于
    /// “已同步”而永久跳过这份新复制内容，导致主控端复制后在远控端无法粘贴。
    /// 会话内按下 `Ctrl+V` / `Cmd+V` 时的抢同步【请求】标记。
    ///
    /// 设计原因：UI/钩子线程绝不能阻塞在剪贴板读取上；这里只置位，真正读取与入队由可靠输入泵在
    /// 同一个 FIFO 项内 `.await` 完成，使“抢同步 → `V Pressed`”的顺序、截止时间与失败语义只有一套。
    pub(crate) fn pre_paste_clipboard_sync_impl(&self) {
        self.pending_pre_paste
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// 粘贴前抢同步：在调用方（FIFO 泵）内完成读取与有序入队，共用同一个绝对截止时间。
    ///
    /// 关键约束：
    /// - 不再 spawn 后台任务再阻塞等待：超时的读取结果直接丢弃，不可能晚于按键写入控制流；
    /// - 不信任历史游标：即使本会话曾“发送成功”却被宿主因非归属丢弃，粘贴时也会重新读取并重发；
    /// - 只在真正成功入队/发送后才推进 `last_synced_clipboard_seq`。
    pub(crate) async fn paste_sync_now(&self) {
        use nndesk_application::ControlMessage;
        use nndesk_infrastructure::platform::clipboard_privacy::PRE_PASTE_SYNC_BUDGET;
        use std::sync::atomic::Ordering;

        if !self.session.clipboard_sync.load(Ordering::Relaxed) {
            return;
        }
        let Some(transport) = self.session.active_transport() else {
            return;
        };
        let sys_clip = self.session.system_clipboard();
        let Some(trait_clip) = self.session.clipboard.clone() else {
            return;
        };
        let deadline = tokio::time::Instant::now() + PRE_PASTE_SYNC_BUDGET;
        let current_seq = sys_clip
            .as_ref()
            .and_then(|sc| sc.peek_change_sequence())
            .or_else(|| self.session.clipboard.as_ref()?.change_sequence());

        // 统一绝对截止时间：读取超限就不发送任何内容，且不会再有任何后台任务补发。
        let maybe_payload = match sys_clip {
            Some(sc) => {
                let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
                tokio::time::timeout(budget, sc.sync_before_paste(None, budget))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten()
            }
            None => {
                let clip = trait_clip.clone();
                tokio::time::timeout_at(deadline, async move { clip.read().await })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten()
            }
        };
        let Some(payload) = maybe_payload else {
            return;
        };
        if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload) {
            tracing::warn!(
                bytes = nndesk_application::clipboard_payload_len(&payload),
                "The clipboard payload before paste exceeds the single frame budget; not syncing this round"
            );
            return;
        }
        let msg = ControlMessage::ClipboardUpdate(payload);
        let mut sent = self
            .session
            .current_iroh_transport()
            .is_some_and(|iroh| iroh.try_enqueue_control(msg.clone()));
        if !sent {
            sent = tokio::time::timeout_at(deadline, transport.send_control(&msg))
                .await
                .is_ok_and(|result| result.is_ok());
        }
        if sent && let Some(seq) = current_seq {
            self.session
                .last_synced_clipboard_seq
                .store(seq, Ordering::Release);
        }
    }

    /// 读取当前会话缓存的远端剪贴板供给文件轻量摘要（供会话顶缘胶囊渲染）。
    pub(crate) fn offered_remote_files_summary_impl(&self) -> Option<OfferedRemoteFilesSummary> {
        let guard = self
            .session
            .offered_remote_files
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (offer_id, files) = guard.as_ref()?;
        let (descriptors, _) = super::build_virtual_descriptors(files.clone());
        let first = descriptors.first()?;
        let total_bytes = descriptors
            .iter()
            .fold(0_u64, |acc, d| acc.saturating_add(d.size));
        Some(OfferedRemoteFilesSummary {
            offer_id: *offer_id,
            file_count: descriptors.len(),
            primary_file_name: first.name.clone(),
            total_bytes,
        })
    }

    /// 返回当前会话是否缓存有可按需拉流的远端剪贴板文件。
    pub(crate) fn has_offered_remote_files_impl(&self) -> bool {
        self.offered_remote_files_summary_impl().is_some()
    }

    /// 在独立 STA 线程非阻塞启动 Windows 原生 `DoDragDrop` 虚拟文件流式拖出（GPUI 主线程 0ms 返回）。
    pub(crate) fn begin_virtual_file_drag_out_impl(&self) -> Result<(), String> {
        {
            let mut active = self
                .session
                .active_drag_out
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(ref existing) = *active
                && !existing.is_finished()
            {
                return Ok(());
            }
            *active = None;
        }
        let offered = self
            .session
            .offered_remote_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|(_, files)| files.clone())
            .unwrap_or_default();
        let (descriptors, valid_offers) = super::build_virtual_descriptors(offered);
        if descriptors.is_empty() {
            return Err("No remote clipboard files to drag out".to_owned());
        }
        let source: Arc<dyn VirtualFileChunkSource> = Arc::new(
            super::Plane3VirtualFileChunkSource::for_session(&self.session, valid_offers),
        );
        let owner_tid = nndesk_infrastructure::current_os_thread_id();
        let handle = nndesk_infrastructure::spawn_virtual_file_drag_out(
            descriptors,
            source,
            owner_tid,
            None,
        )
        .map_err(|err| format!("Failed to start the virtual file streaming drag out: {err}"))?;
        *self
            .session
            .active_drag_out
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(())
    }

    /// 用户显式点击「保存至下载」后（在后台线程池调用），将当前远端剪贴板文件流式落盘至本机下载目录并返回可读摘要。
    pub(crate) fn save_offered_remote_files_impl(&self) -> Result<String, String> {
        let offered = self
            .session
            .offered_remote_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|(_, files)| files.clone())
            .unwrap_or_default();
        let (descriptors, valid_offers) = super::build_virtual_descriptors(offered);
        if descriptors.is_empty() {
            return Err("The remote clipboard files have expired or were cleared".to_owned());
        }
        let dest_dir = dirs::download_dir()
            .or_else(dirs::desktop_dir)
            .ok_or_else(|| "Cannot locate the local Downloads or Desktop directory".to_owned())?;
        let source: Arc<dyn VirtualFileChunkSource> = Arc::new(
            super::Plane3VirtualFileChunkSource::for_session(&self.session, valid_offers),
        );
        let mut last_saved = None;
        for (idx, desc) in descriptors.iter().enumerate() {
            let path = nndesk_infrastructure::platform::mac_file_promise_drop::write_promised_file(
                &dest_dir,
                idx,
                desc,
                Arc::clone(&source),
            )
            .map_err(|err| format!("Failed to save “{}”: {err}", desc.name))?;
            last_saved = Some(path);
        }
        if descriptors.len() == 1
            && let Some(saved_path) = last_saved
        {
            Ok(format!(
                "Saved by streaming to {}",
                saved_path.final_path.display()
            ))
        } else {
            Ok(format!(
                "Saved {} remote files to {}",
                descriptors.len(),
                dest_dir.display()
            ))
        }
    }
}

/// 净化并对齐远端供给文件元数据：剔除非法文件名条目，保持 `VirtualFileDescriptor` 与 `OfferedRemoteFile` 索引严格 1:1。
pub fn build_virtual_descriptors(
    files: Vec<OfferedRemoteFile>,
) -> (Vec<VirtualFileDescriptor>, Vec<OfferedRemoteFile>) {
    let mut descriptors = Vec::with_capacity(files.len());
    let mut valid_offers = Vec::with_capacity(files.len());
    for item in files {
        if let Ok(desc) = VirtualFileDescriptor::new(&item.file_name, item.size_bytes) {
            descriptors.push(desc);
            valid_offers.push(item);
        }
    }
    (descriptors, valid_offers)
}
