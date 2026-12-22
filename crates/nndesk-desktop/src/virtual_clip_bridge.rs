//! 双向虚拟文件剪贴板（`ClipboardVirtualFilesOffer`）目录树映射、`8 MiB` 窗口流桥接与主控端按需供给泵。
//!
//! 设计原因与约束：
//! - **主控端与桌面内嵌被控端共用**：H→C 与 C→H 均通过本模块映射为系统虚拟文件描述符并挂载至交互式桌面剪贴板，
//!   按需经 Plane 3 `StreamRangeRequest` 窗口化拉流；
//! - **Windows Session 0 零 OLE 红线**：`is_interactive_desktop_session` 在 Windows 运行期经 `ProcessIdToSessionId`
//!   强制确认当前进程属于交互式桌面会话（`session_id >= 1`），严禁在 Session 0 调用任何 OLE 剪贴板 API；
//! - **取消句柄与读游标解耦**：读取器在 `read_chunk` 期间被工作线程取出，独立 `VirtualStreamCancelHandle` 驻留于
//!   `cancel_handles`，资源管理器取消时 `cancel(file_index)` 可 `0ms` 唤醒阻塞读并向对端发出 `Cancel`；
//! - **主控端白名单安全边界**：`spawn_viewer_virtual_file_bulk_rx_task` 仅受理 `FileTransfer` 通道下对主控端本机
//!   `VirtualClipboardShelf` 已主动复制路径的拉流请求，绝不允许被控端越权读取主控端硬盘任意文件。
//!
//! @author kongweiguang

#[path = "virtual_clip_mount.rs"]
mod mount;

pub use mount::DesktopVirtualClipboardMount;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};

use nndesk_application::{
    AppError, BulkChannelKind, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
    tools::{VirtualClipboardShelf, VirtualStreamCancelHandle, WindowedVirtualStreamReader},
};
use nndesk_infrastructure::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, VirtualFileChunkSource, VirtualFileDescriptor,
    VirtualFileError,
};
use nndesk_protocol::{BulkFrame, FileTransferFrame, OfferedRemoteFile, VirtualClipboardTreeEntry};
use tokio::{sync::watch, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::viewer_virtual_files::TransportProviderFn;

/// 单次窗口化分块拉取的最长阻塞等待（与 `Plane3VirtualFileChunkSource` 对齐）。
const TREE_CHUNK_PULL_TIMEOUT: Duration = Duration::from_secs(15);

/// 判断当前进程是否运行在允许调用交互式桌面剪贴板（Windows `OleSetClipboard`）的用户会话（`Session 1+`）。
///
/// 约束：Windows 下通过 `kernel32::ProcessIdToSessionId` 实测当前进程会话 ID，返回 `0` 时严格拒绝任何 OLE 剪贴板操作。
pub fn is_interactive_desktop_session() -> bool {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
        }
        let mut session_id = 0u32;
        // SAFETY: `GetCurrentProcessId` 与 `ProcessIdToSessionId` 均为无副作用的只读 Win32 系统查询。
        let ok = unsafe {
            ProcessIdToSessionId(
                windows_sys::Win32::System::Threading::GetCurrentProcessId(),
                &mut session_id,
            )
        };
        ok != 0 && session_id != 0
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// 将 `CancellationToken` 轻量化桥接为 `watch::Receiver<bool>`，供 `serve_shelf_stream_range_request` `0ms` 响应会话取消。
pub(crate) fn bridge_cancel_token_to_watch(cancel: CancellationToken) -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(cancel.is_cancelled());
    if !cancel.is_cancelled() {
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = tx.send(true);
                }
                _ = tx.closed() => {}
            }
        });
    }
    rx
}

/// 目录树中单个普通文件的远端拉流元数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeVirtualFile {
    pub remote_path: String,
    pub size_bytes: u64,
}

/// 将对端目录树条目映射为系统虚拟文件描述符，并返回与描述符索引严格 1:1 对齐的拉流槽位（目录为 `None`）。
///
/// 约束：任何未通过 `VirtualFileDescriptor` 防穿越净化的条目整体剔除，绝不让描述符与拉流槽位错位。
pub fn build_tree_virtual_descriptors(
    entries: &[VirtualClipboardTreeEntry],
) -> (Vec<VirtualFileDescriptor>, Vec<Option<TreeVirtualFile>>) {
    let mut descriptors = Vec::with_capacity(entries.len());
    let mut files = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.is_dir {
            if let Ok(desc) = VirtualFileDescriptor::new_directory(&entry.relative_path) {
                descriptors.push(desc);
                files.push(None);
            }
            continue;
        }
        let Ok(mut desc) =
            VirtualFileDescriptor::new_relative_file(&entry.relative_path, entry.size_bytes)
        else {
            continue;
        };
        if let Some(secs) = entry.modified_unix_secs {
            desc = desc.with_modified_unix_secs(secs);
        }
        descriptors.push(desc);
        files.push(Some(TreeVirtualFile {
            remote_path: entry.remote_path.clone(),
            size_bytes: entry.size_bytes,
        }));
    }
    (descriptors, files)
}

/// 提取目录树中的顶层普通文件，供会话顶缘胶囊沿用既有 `DownloadRequest` 拖出/保存路径。
pub fn top_level_offered_files(entries: &[VirtualClipboardTreeEntry]) -> Vec<OfferedRemoteFile> {
    entries
        .iter()
        .filter(|e| !e.is_dir && !e.relative_path.contains('/'))
        .map(|e| OfferedRemoteFile {
            file_name: e.relative_path.clone(),
            remote_path: e.remote_path.clone(),
            size_bytes: e.size_bytes,
        })
        .collect()
}

/// 将应用层窗口流错误映射为虚拟文件错误（取消语义优先保持为 `Cancelled`）。
fn map_app_error(file_index: usize, err: AppError) -> VirtualFileError {
    match err {
        AppError::Cancelled(_) => VirtualFileError::Cancelled { file_index },
        AppError::Transport(reason) => VirtualFileError::Disconnected { file_index, reason },
        other => VirtualFileError::RemoteIo {
            file_index,
            reason: other.to_string(),
        },
    }
}

/// 基于 `WindowedVirtualStreamReader` 的目录树虚拟文件同步拉流数据源。
pub struct WindowedVirtualFileChunkSource {
    runtime: tokio::runtime::Handle,
    transport_provider: TransportProviderFn,
    files: Vec<Option<TreeVirtualFile>>,
    readers: Vec<Mutex<Option<WindowedVirtualStreamReader>>>,
    cancel_handles: Vec<Mutex<Vec<VirtualStreamCancelHandle>>>,
    cancelled: Vec<AtomicBool>,
}

impl WindowedVirtualFileChunkSource {
    /// 使用运行时句柄、传输获取器与 `build_tree_virtual_descriptors` 产出的拉流槽位构造数据源。
    pub fn new(
        runtime: tokio::runtime::Handle,
        transport_provider: TransportProviderFn,
        files: Vec<Option<TreeVirtualFile>>,
    ) -> Self {
        let count = files.len();
        Self {
            runtime,
            transport_provider,
            files,
            readers: (0..count).map(|_| Mutex::new(None)).collect(),
            cancel_handles: (0..count).map(|_| Mutex::new(Vec::new())).collect(),
            cancelled: (0..count).map(|_| AtomicBool::new(false)).collect(),
        }
    }

    /// 取出缓存的顺序读取器，或在首次读取时为该文件新建窗口流读取器并登记独立取消句柄。
    fn take_or_open_reader(
        &self,
        file_index: usize,
        file: &TreeVirtualFile,
    ) -> Result<WindowedVirtualStreamReader, VirtualFileError> {
        let cached = self.readers[file_index]
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(reader) = cached {
            return Ok(reader);
        }
        let transport =
            (self.transport_provider)().ok_or_else(|| VirtualFileError::Disconnected {
                file_index,
                reason: "The remote control session disconnected".to_owned(),
            })?;
        let (reader, handle) = WindowedVirtualStreamReader::for_transport(
            transport,
            file.remote_path.clone(),
            file.size_bytes,
            Some(self.runtime.clone()),
        );
        self.cancel_handles[file_index]
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(handle.clone());
        if self.cancelled[file_index].load(Ordering::Acquire) {
            handle.cancel();
            return Err(VirtualFileError::Cancelled { file_index });
        }
        Ok(reader)
    }

    /// 返回当前目录树映射包含的描述符总数。
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// 幂等中止本数据源管理的全部文件窗口流（用于新 Offer 覆盖或会话退出时立即释放远端带宽）。
    pub fn cancel_all(&self) {
        for idx in 0..self.files.len() {
            self.cancel(idx);
        }
    }

    /// 中止指定文件全部已登记读取器的在途窗口（向远端发送 `Cancel` 并唤醒阻塞读）。
    fn cancel_registered_readers(&self, file_index: usize) {
        let handles: Vec<VirtualStreamCancelHandle> = self.cancel_handles[file_index]
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        for handle in handles {
            handle.cancel();
        }
    }
}

impl VirtualFileChunkSource for WindowedVirtualFileChunkSource {
    /// 在有界超时内按偏移拉取至多 `64 KiB` 分块；偏移跳变由读取器内部 `seek_to` 取消旧窗口后重新开窗。
    fn read_chunk(
        &self,
        file_index: usize,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, VirtualFileError> {
        let total_files = self.files.len();
        let Some(slot) = self.files.get(file_index) else {
            return Err(VirtualFileError::InvalidFileIndex {
                file_index,
                total_files,
            });
        };
        let Some(file) = slot else {
            return Ok(Vec::new());
        };
        if self.cancelled[file_index].load(Ordering::Acquire) {
            return Err(VirtualFileError::Cancelled { file_index });
        }
        if max_len == 0 || offset >= file.size_bytes {
            return Ok(Vec::new());
        }
        let cap_len = max_len.min(DEFAULT_VIRTUAL_FILE_CHUNK_BYTES);
        let mut reader = self.take_or_open_reader(file_index, file)?;

        let (tx, rx) = std_mpsc::sync_channel(1);
        self.runtime.spawn(async move {
            let res = reader.read_chunk_at(offset, cap_len).await;
            let _ = tx.send((reader, res));
        });
        match rx.recv_timeout(TREE_CHUNK_PULL_TIMEOUT) {
            Ok((reader, Ok(bytes))) => {
                if self.cancelled[file_index].load(Ordering::Acquire) {
                    return Err(VirtualFileError::Cancelled { file_index });
                }
                let mut guard = self.readers[file_index]
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if guard.is_none() {
                    *guard = Some(reader);
                }
                Ok(bytes)
            }
            Ok((_reader, Err(err))) => {
                if self.cancelled[file_index].load(Ordering::Acquire) {
                    Err(VirtualFileError::Cancelled { file_index })
                } else {
                    Err(map_app_error(file_index, err))
                }
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                self.cancel_registered_readers(file_index);
                Err(VirtualFileError::TimedOut {
                    file_index,
                    reason: "Waited more than 15 seconds for a remote Plane 3 window stream chunk; aborted the substream".to_owned(),
                })
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => Err(VirtualFileError::Disconnected {
                file_index,
                reason: "The local async runtime has exited".to_owned(),
            }),
        }
    }

    /// 幂等取消：置位取消标志、丢弃驻留读取器并经独立取消句柄 `0ms` 中止在途窗口。
    fn cancel(&self, file_index: usize) {
        let Some(flag) = self.cancelled.get(file_index) else {
            return;
        };
        flag.store(true, Ordering::Release);
        let parked = self.readers[file_index]
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        drop(parked);
        self.cancel_registered_readers(file_index);
    }
}

/// 将对端目录树按指定归属令牌 `owner_token` 非阻塞挂载至本机交互式桌面虚拟文件剪贴板，返回活跃数据源供调用方追踪取消。
///
/// 约束：自动执行 `is_interactive_desktop_session()` 运行期守卫，Session 0 绝不触碰 OLE 剪贴板；
/// 挂载成功后立即通过 `note_external_clipboard_write` 推进防回环序列号游标。
pub fn submit_virtual_tree_for_owner(
    owner_token: u64,
    runtime: tokio::runtime::Handle,
    transport_provider: TransportProviderFn,
    entries: &[VirtualClipboardTreeEntry],
    system_clipboard: Option<Arc<nndesk_infrastructure::SystemClipboardPort>>,
) -> Option<Arc<WindowedVirtualFileChunkSource>> {
    if !is_interactive_desktop_session() {
        debug!(
            "This is a non-interactive Session 0 session; refused to mount the OLE virtual file clipboard"
        );
        return None;
    }
    let (descriptors, files) = build_tree_virtual_descriptors(entries);
    if descriptors.is_empty() {
        return None;
    }
    let concrete = Arc::new(WindowedVirtualFileChunkSource::new(
        runtime,
        transport_provider,
        files,
    ));
    let source: Arc<dyn VirtualFileChunkSource> = concrete.clone();
    crate::viewer_virtual_files::submit_virtual_clipboard_files_for_owner(
        owner_token,
        descriptors,
        source,
        Box::new(move |seq| {
            if let Some(ref clip) = system_clipboard {
                clip.note_external_clipboard_write(seq);
            }
        }),
    );
    Some(concrete)
}

/// 响应主控端侧单条来自被控端的 Plane 3 `FileTransfer` 按需拉流子流（仅授权主控端 `VirtualClipboardShelf` 已复制路径）。
pub async fn handle_viewer_virtual_file_stream(
    stream: &dyn BulkStream,
    file_transfer: &FileTransferService,
    shelf: &VirtualClipboardShelf,
    cancel: CancellationToken,
) -> Result<u64, AppError> {
    let first = tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::Cancelled("The controller session is closed".to_owned())),
        res = stream.recv_frame() => res?,
    };
    let Some(BulkFrame::FileTransfer(frame)) = first else {
        return Err(AppError::Transport(
            "The controller virtual file stream expected a FileTransferFrame".to_owned(),
        ));
    };
    let cancel_rx = bridge_cancel_token_to_watch(cancel);
    match frame {
        FileTransferFrame::StreamRangeRequest {
            transfer_id,
            remote_path,
            offset,
            max_bytes,
        } => {
            file_transfer
                .serve_shelf_stream_range_request(
                    shelf,
                    stream,
                    transfer_id,
                    remote_path,
                    (offset, max_bytes),
                    Some(cancel_rx),
                )
                .await
        }
        other => {
            let reason = format!(
                "The controller only responds to clipboard virtual file window pulls; refusing an unexpected frame: {other:?}"
            );
            let _ = stream.close().await;
            Err(AppError::PermissionDenied(reason))
        }
    }
}

/// 启动主控端 Plane 3 `accept_bulk_stream` 响应任务：为 C→H 双向虚拟文件粘贴提供零越权按需流式读取。
pub(crate) fn spawn_viewer_virtual_file_bulk_rx_task(
    transport: Arc<dyn PeerTransport>,
    file_transfer: Arc<FileTransferService>,
    shelf: Arc<VirtualClipboardShelf>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = cancel.cancelled() => break,
                res = transport.accept_bulk_stream() => match res {
                    Ok(Some(pair)) => pair,
                    Ok(None) | Err(_) => break,
                }
            };
            let (kind, stream) = accepted;
            if kind != BulkChannelKind::FileTransfer {
                let _ = stream.close().await;
                continue;
            }
            let ft = Arc::clone(&file_transfer);
            let sh = Arc::clone(&shelf);
            let c = cancel.child_token();
            tokio::spawn(async move {
                if let Err(err) = handle_viewer_virtual_file_stream(&*stream, &ft, &sh, c).await {
                    debug!("The controller response to the C→H virtual file pull ended: {err}");
                }
                if let Err(err) = stream.close().await {
                    warn!("Failed to close the controller C→H virtual file substream: {err}");
                }
            });
        }
    })
}
