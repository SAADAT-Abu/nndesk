//! 跨机文件流式直粘（`RemoteFilesOffered` -> Plane 3 `64 KiB` 按需拉流）、`<=80ms` 粘贴前抢同步与窗口边缘原生 Drag-Out。
//!
//! 设计原因与约束：
//! - **零 `%TEMP%` 落盘**：`Plane3VirtualFileChunkSource` 实现 `VirtualFileChunkSource`，
//!   仅在本地 Explorer 执行 `Ctrl+V` 或边缘 `DoDragDrop` 释放到目标目录时才按需打开 Plane 3 `FileTransfer` 子流，
//!   以 `64 KiB` 分块流式拉取字节，内存峰值恒定 `< 128 KiB`；
//! - **取消发送权与读游标彻底解耦**：活跃子流句柄登记在独立 `FileCancelSlot` 中，即便工作线程已 `.take()` 读游标并阻塞在
//!   `recv_frame`，并发调用 `cancel(file_index)` 仍能 `0ms` 唤醒阻塞读并立即向远端发出唯一一条 `FileTransferFrame::Cancel`；
//! - **`<=80ms` 粘贴前微超时抢同步**：会话内按下 `Ctrl+V`/`Cmd+V` 时先 O(1) 比对剪贴板序列号，未变则 `0ms` 直通，
//!   刚复制过新内容则在 `80ms`（`PRE_PASTE_SYNC_BUDGET`）预算内抢先把 `ClipboardUpdate` 排入 Plane 0 FIFO 队列前部。
//!
//! @author kongweiguang

#[path = "viewer_virtual_files_pull.rs"]
mod pull;
#[path = "viewer_virtual_files_sta.rs"]
mod sta_worker;

pub use sta_worker::build_virtual_descriptors;
pub(crate) use sta_worker::{
    alloc_virtual_clipboard_owner_token, clear_virtual_clipboard_files_for_owner,
    submit_virtual_clipboard_files_for_owner,
};

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};

use nndesk_application::ports::transport::PeerTransport;
use nndesk_infrastructure::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, VirtualFileChunkSource, VirtualFileError,
};
use nndesk_protocol::{BulkFrame, FileTransferFrame, OfferedRemoteFile};
use tokio_util::sync::CancellationToken;

use crate::viewer_session::LiveViewerSession;
use pull::{
    ActiveFilePullCursor, ActiveStreamCancelHandle, FileCancelSlot, open_pull_cursor_at,
    pull_from_cursor,
};

const CHUNK_PULL_TIMEOUT: Duration = Duration::from_secs(15);

/// 动态获取当前活跃会话 `PeerTransport` 的回调类型（使用弱引用避免 `Arc` 循环引用泄漏会话）。
pub type TransportProviderFn = Arc<dyn Fn() -> Option<Arc<dyn PeerTransport>> + Send + Sync>;

/// 基于 Plane 3 `FileTransferFrame::DownloadRequest` 的按需 `64 KiB` 流式虚拟文件数据源。
pub struct Plane3VirtualFileChunkSource {
    runtime: tokio::runtime::Handle,
    transport_provider: TransportProviderFn,
    files: Vec<OfferedRemoteFile>,
    cursors: Vec<Mutex<Option<ActiveFilePullCursor>>>,
    cancel_slots: Vec<Arc<FileCancelSlot>>,
    cancelled: Vec<AtomicBool>,
    cancel_tokens: Vec<CancellationToken>,
}

impl Plane3VirtualFileChunkSource {
    /// 使用指定 Tokio 运行时句柄、传输获取器与经过校验的远端文件清单构造流式数据源。
    pub fn new(
        runtime: tokio::runtime::Handle,
        transport_provider: TransportProviderFn,
        files: Vec<OfferedRemoteFile>,
    ) -> Self {
        let count = files.len();
        let mut cursors = Vec::with_capacity(count);
        let mut cancel_slots = Vec::with_capacity(count);
        let mut cancelled = Vec::with_capacity(count);
        let mut cancel_tokens = Vec::with_capacity(count);
        for _ in 0..count {
            cursors.push(Mutex::new(None));
            cancel_slots.push(Arc::new(FileCancelSlot::new()));
            cancelled.push(AtomicBool::new(false));
            cancel_tokens.push(CancellationToken::new());
        }
        Self {
            runtime,
            transport_provider,
            files,
            cursors,
            cancel_slots,
            cancelled,
            cancel_tokens,
        }
    }

    /// 绑定活跃 `LiveViewerSession`（内部仅持有 `Weak` 弱引用）构造虚拟文件数据源。
    pub fn for_session(session: &Arc<LiveViewerSession>, files: Vec<OfferedRemoteFile>) -> Self {
        let weak = Arc::downgrade(session);
        let provider: TransportProviderFn =
            Arc::new(move || weak.upgrade().and_then(|s| s.active_transport()));
        Self::new(session.runtime.clone(), provider, files)
    }

    /// 批量取消当前数据源管理的全部虚拟文件在途或驻留子流（幂等）。
    pub fn cancel_all(&self) {
        for idx in 0..self.files.len() {
            self.cancel(idx);
        }
    }

    /// 在独立写通道非阻塞派发 `FileTransferFrame::Cancel` 并优雅关闭 Plane 3 子流写半部。
    fn dispatch_stream_cancel(&self, handle: ActiveStreamCancelHandle, reason: &'static str) {
        self.runtime.spawn(async move {
            let _ = handle
                .stream
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Cancel {
                    transfer_id: handle.transfer_id,
                    reason: reason.to_owned(),
                }))
                .await;
            let _ = handle.stream.close().await;
        });
    }

    /// 在有界超时内拉取分块并支持 `cancel_tokens[file_index]` `0ms` 即时唤醒中止；超时时主动取消回收远端读盘子流。
    fn run_blocking_pull<T, Fut>(&self, file_index: usize, fut: Fut) -> Result<T, VirtualFileError>
    where
        T: Send + 'static,
        Fut: std::future::Future<Output = Result<T, VirtualFileError>> + Send + 'static,
    {
        let (tx, rx) = std_mpsc::sync_channel(1);
        let cancel_tok = self.cancel_tokens[file_index].clone();
        let handle = self.runtime.spawn(async move {
            let res = tokio::select! {
                _ = cancel_tok.cancelled() => Err(VirtualFileError::Cancelled { file_index }),
                out = fut => out,
            };
            let _ = tx.send(res);
        });
        match rx.recv_timeout(CHUNK_PULL_TIMEOUT) {
            Ok(res) => res,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                handle.abort();
                if let Some(active) = self.cancel_slots[file_index].take_active_for_abort() {
                    self.dispatch_stream_cancel(
                        active,
                        "Waited more than 15 seconds for a remote Plane 3 file chunk; aborted the substream",
                    );
                }
                Err(VirtualFileError::TimedOut {
                    file_index,
                    reason: "Waited more than 15 seconds for a remote Plane 3 file chunk"
                        .to_owned(),
                })
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                handle.abort();
                Err(VirtualFileError::Disconnected {
                    file_index,
                    reason: "The local async runtime has exited".to_owned(),
                })
            }
        }
    }
}

impl VirtualFileChunkSource for Plane3VirtualFileChunkSource {
    /// 按需从 Plane 3 子流读取最多 `max_len`（上限 `64 KiB`）字节分块；支持顺序复用游标、随机偏移重开流与并发取消。
    fn read_chunk(
        &self,
        file_index: usize,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, VirtualFileError> {
        let total_files = self.files.len();
        let Some(meta) = self.files.get(file_index) else {
            return Err(VirtualFileError::InvalidFileIndex {
                file_index,
                total_files,
            });
        };
        if self.cancelled[file_index].load(Ordering::Acquire) {
            return Err(VirtualFileError::Cancelled { file_index });
        }
        if max_len == 0 || offset >= meta.size_bytes {
            return Ok(Vec::new());
        }
        let cap_len = max_len.min(DEFAULT_VIRTUAL_FILE_CHUNK_BYTES);
        // 仅取出顺序读缓冲游标（不持有跨 I/O 互斥锁）；底层流取消句柄仍驻留在 `cancel_slots[file_index]`。
        let existing = self.cursors[file_index]
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let cancel_slot = Arc::clone(&self.cancel_slots[file_index]);
        let remote_path = meta.remote_path.clone();
        let expected_size_bytes = meta.size_bytes;
        let transport_provider = Arc::clone(&self.transport_provider);

        let (bytes, next_cursor) = self.run_blocking_pull(file_index, async move {
            let cursor = match existing {
                Some(c) if c.next_offset == offset => c,
                Some(stale) => {
                    cancel_slot.retire_stream_epoch(stale.stream_epoch);
                    let _ = stale.stream.close().await;
                    let transport =
                        (transport_provider)().ok_or_else(|| VirtualFileError::Disconnected {
                            file_index,
                            reason: "The remote control session disconnected".to_owned(),
                        })?;
                    open_pull_cursor_at(
                        transport,
                        &cancel_slot,
                        file_index,
                        remote_path,
                        expected_size_bytes,
                        offset,
                    )
                    .await?
                }
                None => {
                    let transport =
                        (transport_provider)().ok_or_else(|| VirtualFileError::Disconnected {
                            file_index,
                            reason: "The remote control session disconnected".to_owned(),
                        })?;
                    open_pull_cursor_at(
                        transport,
                        &cancel_slot,
                        file_index,
                        remote_path,
                        expected_size_bytes,
                        offset,
                    )
                    .await?
                }
            };
            pull_from_cursor(cursor, &cancel_slot, file_index, cap_len).await
        })?;

        if !self.cancelled[file_index].load(Ordering::Acquire) {
            let mut slot = self.cursors[file_index]
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !self.cancelled[file_index].load(Ordering::Acquire) {
                *slot = next_cursor;
                return Ok(bytes);
            }
        }
        if let Some(handle) = self.cancel_slots[file_index].mark_cancelled_and_take() {
            self.dispatch_stream_cancel(
                handle,
                "Locally cancelled the virtual file streaming pull",
            );
        } else if let Some(c) = next_cursor {
            self.runtime.spawn(async move {
                let _ = c.stream.close().await;
            });
        }
        Err(VirtualFileError::Cancelled { file_index })
    }

    /// 立即中止指定文件的虚拟流拉取：无论当前处于读阻塞期、握手期还是读间空闲期，均 `0ms` 派发唯一 `Cancel` 帧并关闭子流。
    fn cancel(&self, file_index: usize) {
        let Some(flag) = self.cancelled.get(file_index) else {
            return;
        };
        flag.store(true, Ordering::Release);
        if let Some(handle) = self
            .cancel_slots
            .get(file_index)
            .and_then(|slot| slot.mark_cancelled_and_take())
        {
            self.dispatch_stream_cancel(
                handle,
                "Locally cancelled the virtual file streaming pull",
            );
        }
        if let Some(tok) = self.cancel_tokens.get(file_index) {
            tok.cancel();
        }
        if let Some(cursor_mutex) = self.cursors.get(file_index) {
            let _ = cursor_mutex
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
        }
    }
}

struct ViewerClipMountSlot {
    owner_token: u64,
    active_source: Option<(Arc<dyn VirtualFileChunkSource>, usize)>,
}

#[cfg(test)]
#[path = "../tests/suites/clipboard_shutdown.rs"]
mod shutdown_tests;

static VIEWER_CLIP_MOUNTS: OnceLock<Mutex<HashMap<usize, ViewerClipMountSlot>>> = OnceLock::new();

/// 获取按 `LiveViewerSession` 指针索引的独立剪贴板归属与数据源追踪表。
fn viewer_clip_mounts() -> &'static Mutex<HashMap<usize, ViewerClipMountSlot>> {
    VIEWER_CLIP_MOUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 取消指定数据源覆盖的全部文件索引（用于新 Offer 替换或会话撤回时 `0ms` 中止在途拉流）。
fn cancel_all_source_files(source: &dyn VirtualFileChunkSource, count: usize) {
    for idx in 0..count {
        source.cancel(idx);
    }
}

/// 为指定主控会话登记新挂载数据源，自动取消旧数据源并复用或分配该会话唯一归属令牌。
fn register_viewer_clip_source(
    session: &Arc<LiveViewerSession>,
    source: Arc<dyn VirtualFileChunkSource>,
    file_count: usize,
) -> u64 {
    let key = Arc::as_ptr(session) as usize;
    let (owner_token, prev) = {
        let mut map = viewer_clip_mounts()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let entry = map.entry(key).or_insert_with(|| ViewerClipMountSlot {
            owner_token: alloc_virtual_clipboard_owner_token(),
            active_source: None,
        });
        let prev = entry.active_source.replace((source, file_count));
        (entry.owner_token, prev)
    };
    if let Some((old_src, old_count)) = prev {
        cancel_all_source_files(old_src.as_ref(), old_count);
    }
    owner_token
}

/// 清空当前主控会话缓存的远端供给文件、中止在途拉流并按归属令牌条件撤回系统虚拟剪贴板（绝不误清他会话）。
pub fn clear_offered_remote_files(session: &LiveViewerSession) {
    *session
        .offered_remote_files
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;
    let prev_drag = session
        .active_drag_out
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(handle) = prev_drag {
        handle.cancel();
    }
    let key = std::ptr::from_ref(session) as usize;
    let removed = viewer_clip_mounts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&key);
    if let Some(entry) = removed {
        if let Some((src, count)) = entry.active_source {
            cancel_all_source_files(src.as_ref(), count);
        }
        clear_virtual_clipboard_files_for_owner(entry.owner_token);
    }
}

/// 收到被控端旧版 `RemoteFilesOffered` 后登记会话缓存，并按会话归属令牌提交系统虚拟文件剪贴板。
pub fn mount_offered_remote_files(
    session: &Arc<LiveViewerSession>,
    offer_id: u64,
    files: Vec<OfferedRemoteFile>,
) {
    let (descriptors, valid_offers) = build_virtual_descriptors(files);
    if descriptors.is_empty() {
        clear_offered_remote_files(session);
        return;
    }
    *session
        .offered_remote_files
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some((offer_id, valid_offers.clone()));
    let count = descriptors.len();
    let source: Arc<dyn VirtualFileChunkSource> = Arc::new(
        Plane3VirtualFileChunkSource::for_session(session, valid_offers),
    );
    let owner_token = register_viewer_clip_source(session, Arc::clone(&source), count);
    let sys_clip = session.system_clipboard();
    submit_virtual_clipboard_files_for_owner(
        owner_token,
        descriptors,
        source,
        Box::new(move |seq| {
            if let Some(ref clip) = sys_clip {
                clip.note_external_clipboard_write(seq);
            }
        }),
    );
}

/// 收到被控端新版 `ClipboardVirtualFilesOffer` 目录树后按会话归属令牌挂载至系统虚拟剪贴板（含空目录与 `8 MiB` 窗口按需拉流），
/// 并同步刷新顶层普通文件摘要供会话顶缘胶囊拖出/保存继续兼容使用。
pub fn mount_offered_virtual_tree(
    session: &Arc<LiveViewerSession>,
    offer_id: u64,
    entries: Vec<nndesk_protocol::VirtualClipboardTreeEntry>,
) {
    if entries.is_empty() {
        clear_offered_remote_files(session);
        return;
    }
    let top_offers = crate::virtual_clip_bridge::top_level_offered_files(&entries);
    *session
        .offered_remote_files
        .lock()
        .unwrap_or_else(|p| p.into_inner()) =
        (!top_offers.is_empty()).then_some((offer_id, top_offers));
    let weak = Arc::downgrade(session);
    let provider: TransportProviderFn =
        Arc::new(move || weak.upgrade().and_then(|s| s.active_transport()));
    let key = Arc::as_ptr(session) as usize;
    let owner_token = {
        let mut map = viewer_clip_mounts()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.entry(key)
            .or_insert_with(|| ViewerClipMountSlot {
                owner_token: alloc_virtual_clipboard_owner_token(),
                active_source: None,
            })
            .owner_token
    };
    match crate::virtual_clip_bridge::submit_virtual_tree_for_owner(
        owner_token,
        session.runtime.clone(),
        provider,
        &entries,
        session.system_clipboard(),
    ) {
        Some(source) => {
            let file_count = source.file_count();
            let _ = register_viewer_clip_source(session, source, file_count);
        }
        None => {
            clear_offered_remote_files(session);
        }
    }
}
