//! 单应用会话的文件剪贴板专用接收器；拒绝其他批量通道和文件操作。
//! @author kongweiguang

use nndesk_application::{
    BulkChannelKind, FileTransferService, ports::transport::PeerTransport,
    tools::VirtualClipboardShelf,
};
use nndesk_protocol::{BulkFrame, FileTransferFrame};
use nndesk_transport::IrohPeerTransport;
use std::sync::{Arc, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(crate) struct ClipGate(Mutex<Option<CancellationToken>>);

impl ClipGate {
    /// 每个启用周期独立取消令牌，防止关闭后已经授权的读取继续发送。
    pub(crate) fn new(enabled: bool) -> Self {
        Self(Mutex::new(enabled.then(CancellationToken::new)))
    }

    /// 先取消当前周期的全部读取，再根据新状态决定是否允许新的读取。
    pub(crate) fn set_enabled(&self, enabled: bool) {
        let mut current = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        if enabled == current.is_some() {
            return;
        }
        if let Some(token) = current.take() {
            token.cancel();
        }
        if enabled {
            *current = Some(CancellationToken::new());
        }
    }

    /// 原子提交供给架快照，关闭必须等当前提交完成后再撤回授权。
    pub(crate) fn with_epoch<T>(
        &self,
        token: &CancellationToken,
        operation: impl FnOnce() -> T,
    ) -> Option<T> {
        let current = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        if current.is_none() || token.is_cancelled() {
            return None;
        }
        Some(operation())
    }
    /// 在同一把锁中快照授权，避免关闭与新读取之间留下未跟踪的任务。
    pub(crate) fn token(&self) -> Option<CancellationToken> {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
}

/// 共用一个接收循环，仅接受当前供给架中授权路径的窗口化读取。
pub(crate) fn spawn_clipboard_bulk(
    peer: Arc<IrohPeerTransport>,
    transfer: Arc<FileTransferService>,
    shelf: Arc<VirtualClipboardShelf>,
    gate: Arc<ClipGate>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = cancel.cancelled() => break,
                result = peer.accept_bulk_stream() => match result { Ok(Some(value)) => value, _ => break },
            };
            let (kind, stream) = accepted;
            let Some(epoch) = gate
                .token()
                .filter(|_| kind == BulkChannelKind::FileTransfer)
            else {
                if let Err(error) = stream.close().await {
                    tracing::debug!(%error, "Failed to close the unauthorized clipboard stream");
                }
                continue;
            };
            let transfer = transfer.clone();
            let shelf = shelf.clone();
            let session = cancel.clone();
            tokio::spawn(async move {
                handle_clipboard_stream(&*stream, &transfer, &shelf, epoch, session).await;
                if let Err(error) = stream.close().await {
                    tracing::debug!(%error, "Failed to close the clipboard file stream");
                }
            });
        }
    })
}

/// 只有已授权供给架内的窗口读取会进入文件服务，其余请求立即结束。
pub(crate) async fn handle_clipboard_stream(
    stream: &dyn nndesk_application::ports::transport::BulkStream,
    transfer: &FileTransferService,
    shelf: &VirtualClipboardShelf,
    epoch: CancellationToken,
    session: CancellationToken,
) {
    let result = tokio::select! {
        biased;
        _ = session.cancelled() => None,
        _ = epoch.cancelled() => None,
        frame = stream.recv_frame() => Some(frame),
    };
    if let Some(Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
        transfer_id,
        remote_path,
        offset,
        max_bytes,
    })))) = result
    {
        let result = tokio::select! {
            biased;
            _ = session.cancelled() => None,
            _ = epoch.cancelled() => None,
            result = transfer.serve_shelf_stream_range_request(shelf, stream, transfer_id, remote_path, (offset, max_bytes), None) => Some(result),
        };
        if let Some(Err(error)) = result {
            tracing::debug!(%error, "Reading the clipboard file was rejected or terminated");
        }
    }
}
