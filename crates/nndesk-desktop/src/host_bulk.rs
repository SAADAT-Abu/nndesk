//! 被控端 Plane 3 批量通道处理器（远端文件浏览器、双向 64 KiB 流式文件传输、真实 TCP 端口映射与本地持久化 PTY 终端）：
//! 强制执行 `AccessMode::FullControl` 与协助文件传输开关门控、Windows 安全文件名校验
//! （阻断盘符相对路径与 ADS 冒号）以及协议级拒绝回执。
//!
//! @author kongweiguang

#[path = "host_terminal_stream.rs"]
pub(crate) mod terminal_stream;

use std::{
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_application::{
    AppError, BulkChannelKind, FileTransferService, PersistentTerminalPort,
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

use terminal_stream::{handle_persistent_terminal_stream, reject_remote_terminal_stream};

use crate::{
    host_file_transfer_io::{
        dispatch_file_transfer_stream, dispatch_file_transfer_stream_full, send_file_reject,
    },
    host_fs_browser::{handle_file_browser_stream_with_guard, reject_file_browser_request},
    port_forward_runtime::handle_host_port_forward_stream,
};

const MAX_SAFE_FILENAME_LEN: usize = 255;
/// 流式文件接收写盘与增量 BLAKE3 校验的分块上限（64 KiB）。
pub const STREAMING_FILE_CHUNK_BYTES: usize = 64 * 1024;

const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 动态解析接收文件目录的回调类型。
pub type DownloadDirResolver = Arc<dyn Fn() -> PathBuf + Send + Sync>;

/// 根据远端画布落点 `(display_id, x_norm, y_norm)` 与兜底目录探测真实宿主机文件夹的回调类型。
pub type DropTargetDirResolver = Arc<dyn Fn(u16, u16, u16, &Path) -> PathBuf + Send + Sync>;

/// Plane 3 批量通道接收任务装配参数。
pub struct BulkRxConfig {
    pub peer: Arc<IrohPeerTransport>,
    pub file_transfer: Arc<FileTransferService>,
    pub download_dir_resolver: DownloadDirResolver,
    pub drop_target_resolver: Option<DropTargetDirResolver>,
    pub allow_file_transfer: Arc<AtomicBool>,
    pub file_guard: Option<Arc<HostFileAccessGuard>>,
    pub local_clip_shelf: Option<Arc<VirtualClipboardShelf>>,
    pub terminal_port: Option<Arc<dyn PersistentTerminalPort>>,
    pub granted_mode: AccessMode,
    pub cancel: CancellationToken,
}

/// 校验远端传入的文件名仅包含单一普通文件名组件，杜绝路径穿越、Windows 盘符前缀与 NTFS ADS 冒号注入。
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

/// 生成单会话 Plane 3 批量子流接收任务。
pub fn spawn_bulk_rx_task(cfg: BulkRxConfig) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = cfg.cancel.cancelled() => break,
                res = cfg.peer.accept_bulk_stream() => match res {
                    Ok(Some(pair)) => pair,
                    Ok(None) | Err(_) => break,
                }
            };
            let (kind, stream) = accepted;
            let task_ctx = BulkStreamTaskCtx {
                file_transfer: Arc::clone(&cfg.file_transfer),
                download_dir: (cfg.download_dir_resolver)(),
                drop_target_resolver: cfg.drop_target_resolver.clone(),
                allow_file_transfer: cfg.allow_file_transfer.load(Ordering::Relaxed),
                file_guard: cfg.file_guard.clone(),
                local_clip_shelf: cfg.local_clip_shelf.clone(),
                terminal_port: cfg.terminal_port.clone(),
                granted_mode: cfg.granted_mode,
                cancel: cfg.cancel.child_token(),
            };
            tokio::spawn(async move {
                handle_bulk_stream(kind, stream, task_ctx).await;
            });
        }
    })
}

pub(crate) struct BulkStreamTaskCtx {
    pub(crate) file_transfer: Arc<FileTransferService>,
    pub(crate) download_dir: PathBuf,
    pub(crate) drop_target_resolver: Option<DropTargetDirResolver>,
    pub(crate) allow_file_transfer: bool,
    pub(crate) file_guard: Option<Arc<HostFileAccessGuard>>,
    pub(crate) local_clip_shelf: Option<Arc<VirtualClipboardShelf>>,
    pub(crate) terminal_port: Option<Arc<dyn PersistentTerminalPort>>,
    pub(crate) granted_mode: AccessMode,
    pub(crate) cancel: CancellationToken,
}

/// 分发单条 Plane 3 批量子流（QUIC 与 WebRTC `nndesk-bulk` 共用），当 `ctx.local_clip_shelf` 存在时自动支持 `StreamRangeRequest` 8 MiB 窗口拉流。
pub(crate) async fn handle_bulk_stream(
    kind: BulkChannelKind,
    stream: Box<dyn BulkStream>,
    ctx: BulkStreamTaskCtx,
) {
    let _ = (&ctx.file_transfer, send_file_reject);
    if ctx.granted_mode != AccessMode::FullControl {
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
            if ctx.file_guard.is_none() && !ctx.allow_file_transfer {
                reject_unauthorized_bulk_stream(
                    kind,
                    &*stream,
                    "The host security settings have turned off file transfer during remote assistance",
                )
                .await;
                let _ = stream.close().await;
                return;
            }
            let shelf_ctx = ctx
                .local_clip_shelf
                .as_deref()
                .map(|shelf| (ctx.file_transfer.as_ref(), shelf));
            if let Err(err) = dispatch_file_transfer_stream_full(
                &*stream,
                &ctx.download_dir,
                ctx.drop_target_resolver,
                ctx.file_guard.as_deref(),
                shelf_ctx,
                ctx.cancel,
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
                ctx.granted_mode,
                ctx.allow_file_transfer,
                ctx.file_guard,
                ctx.cancel,
            )
            .await;
        }
        BulkChannelKind::PortForward => {
            handle_host_port_forward_stream(stream, ctx.cancel).await;
        }
        BulkChannelKind::RemoteTerminal => match ctx.terminal_port {
            Some(port) => {
                handle_persistent_terminal_stream(stream, port, ctx.cancel).await;
            }
            None => {
                reject_remote_terminal_stream(
                    &*stream,
                    "This host has not enabled the persistent remote terminal capability",
                )
                .await;
                let _ = stream.close().await;
            }
        },
    }
}

/// 64 KiB 分块流式处理 Plane 3 文件传输流，供测试与调用方直接复用。
pub async fn receive_file_streaming(
    stream: &dyn BulkStream,
    download_dir: &Path,
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    dispatch_file_transfer_stream(stream, download_dir, None, cancel).await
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
                send_file_reject(stream, transfer_id, reason.to_owned()).await;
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
