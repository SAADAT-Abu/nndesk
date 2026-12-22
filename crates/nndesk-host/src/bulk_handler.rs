//! 无头被控端 Plane 3 批量通道处理器：
//! - 强制执行 `AccessMode::FullControl` 与 `allow_file_transfer` 门控及 Windows 安全文件名校验；
//! - 分流 `FileBrowser`、`FileTransfer`（双向 64 KiB 流式断点续传 + 延迟增量 BLAKE3）、`PortForward` 与安全 `RemoteTerminal`！
//!
//! @author kongweiguang

#[path = "bulk_port_forward.rs"]
mod port_forward;

pub use port_forward::handle_host_port_forward_stream;

use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use nndesk_application::{
    AppError, BulkChannelKind, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
    tools::VirtualClipboardShelf,
};
use nndesk_domain::AccessMode;
use nndesk_infrastructure::HostFileAccessGuard;
use nndesk_protocol::{BulkFrame, FileTransferFrame, PortForwardFrame};
use nndesk_transport::IrohPeerTransport;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    file_transfer_io::{dispatch_file_transfer_stream, dispatch_file_transfer_stream_with_shelf},
    fs_browser::{handle_file_browser_stream_with_guard, reject_file_browser_request},
    terminal_ipc::{
        RemoteTerminalBackend, handle_remote_terminal_bulk_stream, reject_remote_terminal_stream,
    },
};

const MAX_SAFE_FILENAME_LEN: usize = 255;
/// 流式文件接收写盘与增量哈希的分块上限（64 KiB）。
pub const STREAMING_FILE_CHUNK_BYTES: usize = 64 * 1024;

const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Plane 3 批量子流接收循环装配参数。
#[derive(Clone)]
pub struct BulkRxDeps {
    pub peer: Arc<IrohPeerTransport>,
    pub file_transfer: Arc<FileTransferService>,
    pub download_dir: PathBuf,
    pub file_guard: Option<Arc<HostFileAccessGuard>>,
    pub virtual_clip_shelf: Option<Arc<VirtualClipboardShelf>>,
    pub terminal_backend: RemoteTerminalBackend,
    pub granted_mode: AccessMode,
    pub allow_file_transfer: bool,
    pub cancel: CancellationToken,
}

/// 校验远端传入文件名仅包含单一普通文件名组件，拦截目录穿越、Windows 盘符前缀与 NTFS ADS 冒号。
pub fn sanitize_safe_file_name(file_name: &str) -> Result<String, AppError> {
    if file_name.is_empty()
        || file_name.len() > MAX_SAFE_FILENAME_LEN
        || file_name.trim().is_empty()
        || file_name == "."
        || file_name == ".."
    {
        return Err(AppError::PermissionDenied(
            "Illegal or empty file name rejected".to_owned(),
        ));
    }
    if file_name.ends_with(' ') || file_name.ends_with('.') {
        return Err(AppError::PermissionDenied(format!(
            "File names must not end with a space or dot: {file_name}"
        )));
    }
    if file_name.chars().any(|ch| {
        ch.is_control() || matches!(ch, ':' | '<' | '>' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return Err(AppError::PermissionDenied(format!(
            "The file name contains illegal or platform reserved characters: {file_name}"
        )));
    }

    let mut components = Path::new(file_name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(normal)), None) if normal.to_str() == Some(file_name) => {}
        _ => {
            return Err(AppError::PermissionDenied(format!(
                "The file name must be a single plain path component: {file_name}"
            )));
        }
    }

    let stem = file_name
        .split('.')
        .next()
        .unwrap_or(file_name)
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_STEMS.contains(&stem.as_str()) {
        return Err(AppError::PermissionDenied(format!(
            "The file name is a system reserved device name: {file_name}"
        )));
    }
    Ok(file_name.to_owned())
}

/// 生成单会话 Plane 3 批量子流接收循环。
pub fn spawn_bulk_rx_task(deps: BulkRxDeps) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = deps.cancel.cancelled() => break,
                res = deps.peer.accept_bulk_stream() => match res {
                    Ok(Some(pair)) => pair,
                    Ok(None) | Err(_) => break,
                }
            };
            let (kind, stream) = accepted;
            let mut task_deps = deps.clone();
            task_deps.cancel = deps.cancel.child_token();
            tokio::spawn(async move {
                handle_bulk_stream(kind, stream, task_deps).await;
            });
        }
    })
}

pub(crate) async fn handle_bulk_stream(
    kind: BulkChannelKind,
    stream: Box<dyn BulkStream>,
    deps: BulkRxDeps,
) {
    let _ = &deps.file_transfer;
    if deps.granted_mode != AccessMode::FullControl {
        reject_unauthorized_bulk_stream(
            kind,
            &*stream,
            "View-only sessions cannot run this bulk channel operation",
        )
        .await;
        let _ = stream.close().await;
        return;
    }

    match kind {
        BulkChannelKind::FileTransfer => {
            if deps.file_guard.is_none() && !deps.allow_file_transfer {
                reject_unauthorized_bulk_stream(
                    kind,
                    &*stream,
                    "The host policy has disabled file transfer",
                )
                .await;
                let _ = stream.close().await;
                return;
            }
            let shelf_ctx = deps
                .virtual_clip_shelf
                .as_deref()
                .map(|shelf| (deps.file_transfer.as_ref(), shelf));
            if let Err(err) = dispatch_file_transfer_stream_with_shelf(
                &*stream,
                &deps.download_dir,
                deps.file_guard.as_deref(),
                shelf_ctx,
                deps.cancel,
            )
            .await
            {
                warn!("Failed to handle the Plane 3 streaming file transfer: {err}");
            }
            let _ = stream.close().await;
        }
        BulkChannelKind::FileBrowser => {
            handle_file_browser_stream_with_guard(
                stream,
                deps.granted_mode,
                deps.allow_file_transfer,
                deps.file_guard,
                deps.cancel,
            )
            .await;
        }
        BulkChannelKind::PortForward => {
            handle_host_port_forward_stream(stream, deps.cancel).await;
        }
        BulkChannelKind::RemoteTerminal => {
            handle_remote_terminal_bulk_stream(stream, deps.terminal_backend, deps.cancel).await;
        }
    }
}

/// 64 KiB 分块流式处理 Plane 3 文件传输流，供测试与调用方直接复用。
pub async fn receive_file_streaming(
    stream: &dyn BulkStream,
    download_dir: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    dispatch_file_transfer_stream(stream, download_dir, cancel).await
}

/// 分流处理带会话 `VirtualClipboardShelf` 的 Plane 3 文件传输流（支持 `StreamRangeRequest` 窗口拉流），供集成测试直接复验。
pub async fn dispatch_file_transfer_with_shelf(
    stream: &dyn BulkStream,
    download_dir: &Path,
    file_guard: Option<&HostFileAccessGuard>,
    file_transfer: &FileTransferService,
    shelf: &VirtualClipboardShelf,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    dispatch_file_transfer_stream_with_shelf(
        stream,
        download_dir,
        file_guard,
        Some((file_transfer, shelf)),
        cancel,
    )
    .await
}

async fn reject_unauthorized_bulk_stream(
    kind: BulkChannelKind,
    stream: &dyn BulkStream,
    reason: &str,
) {
    match kind {
        BulkChannelKind::FileTransfer => {
            if let Ok(Some(BulkFrame::FileTransfer(
                FileTransferFrame::Offer { transfer_id, .. }
                | FileTransferFrame::DownloadRequest { transfer_id, .. }
                | FileTransferFrame::StreamRangeRequest { transfer_id, .. },
            ))) = stream.recv_frame().await
            {
                let _ = stream
                    .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Reject {
                        transfer_id,
                        reason: reason.to_owned(),
                    }))
                    .await;
            }
        }
        BulkChannelKind::FileBrowser => {
            reject_file_browser_request(stream, reason.to_owned()).await;
        }
        BulkChannelKind::PortForward => {
            if let Ok(Some(BulkFrame::PortForward(PortForwardFrame::Open { stream_id, .. }))) =
                stream.recv_frame().await
            {
                let _ = stream
                    .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                        stream_id,
                        accepted: false,
                        reason: Some(reason.to_owned()),
                    }))
                    .await;
            }
        }
        BulkChannelKind::RemoteTerminal => {
            reject_remote_terminal_stream(stream, reason).await;
        }
    }
}
