//! 单应用连接只持有一套剪贴板资源。
//! @author kongweiguang

use crate::{
    runtime::DesktopRuntime, viewer_pumps::LatestClipboardWriter,
    virtual_clip_bridge::DesktopVirtualClipboardMount,
};
use nndesk_application::{
    ControlMessage,
    ports::{system::ClipboardPort, transport::PeerTransport},
    tools::VirtualClipboardShelf,
};
use nndesk_protocol::{FEAT_BIDIR_VIRTUAL_FILE_TREE, PeerCapabilitiesExtInfo};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

struct ActiveClipboard {
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
    writer: LatestClipboardWriter,
    shelf: Arc<VirtualClipboardShelf>,
    /// 出站去重代次：远端覆写本机剪贴板后作废旧摘要，否则 `A → B → A` 的第二次 `A` 会被静默丢弃。
    outbound: nndesk_infrastructure::ClipboardOutboundGuard,
}

pub(crate) struct StandaloneClipboard {
    runtime: Arc<DesktopRuntime>,
    transport: Arc<dyn PeerTransport>,
    enabled: AtomicBool,
    features: Arc<AtomicU64>,
    cancel: CancellationToken,
    active: Mutex<Option<ActiveClipboard>>,
    retired: Mutex<Vec<JoinHandle<()>>>,
    mount: DesktopVirtualClipboardMount,
}

impl StandaloneClipboard {
    /// 按连接隔离资源，避免撤销其他会话的文件挂载。
    pub(crate) fn start(
        runtime: Arc<DesktopRuntime>,
        transport: Arc<dyn PeerTransport>,
        enabled: bool,
        cancel: CancellationToken,
    ) -> Self {
        let this = Self {
            runtime,
            transport,
            enabled: AtomicBool::new(false),
            features: Arc::new(AtomicU64::new(0)),
            cancel,
            active: Mutex::new(None),
            retired: Mutex::new(Vec::new()),
            mount: DesktopVirtualClipboardMount::new(),
        };
        this.set_enabled(enabled);
        this
    }

    /// 控制消息由会话泵独占读取，此处只消费已分发的剪贴板消息。
    pub(crate) fn handle_control(&self, message: &ControlMessage) {
        if let ControlMessage::PeerCapabilitiesExt { feature_bits, .. } = message {
            self.features.store(*feature_bits, Ordering::Release);
            return;
        }
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !self.enabled.load(Ordering::Acquire) || self.cancel.is_cancelled() {
            return;
        }
        match message {
            ControlMessage::ClipboardUpdate(payload) => {
                self.mount.withdraw();
                if let Some(ActiveClipboard {
                    writer, outbound, ..
                }) = active.as_ref()
                {
                    outbound.invalidate();
                    writer.submit(payload.clone());
                }
            }
            ControlMessage::ClipboardVirtualFilesOffer {
                withdrawn, entries, ..
            } if self.features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0 => {
                if *withdrawn || entries.is_empty() {
                    self.mount.withdraw();
                } else {
                    let weak = Arc::downgrade(&self.transport);
                    self.mount.mount_tree(
                        self.runtime.runtime_handle.clone(),
                        Arc::new(move || weak.upgrade()),
                        entries,
                        Some(self.runtime.clipboard.clone()),
                    );
                }
            }
            _ => {}
        }
    }

    /// 每次启用使用新的取消令牌，旧请求不能继续读取已撤回的文件。
    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.retired
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retain(|task| !task.is_finished());
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if enabled == self.enabled.load(Ordering::Acquire) {
            return;
        }
        self.enabled.store(enabled, Ordering::Release);
        if let Some(ActiveClipboard {
            cancel,
            tasks,
            shelf,
            ..
        }) = active.take()
        {
            cancel.cancel();
            shelf.clear_and_withdraw();
            self.retired
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .extend(tasks);
        }
        self.mount.withdraw();
        if !enabled || self.cancel.is_cancelled() {
            return;
        }
        let token = self.cancel.child_token();
        let shelf = Arc::new(VirtualClipboardShelf::new());
        let _entered = self.runtime.runtime_handle.enter();
        let writer = LatestClipboardWriter::default();
        let clip: Arc<dyn ClipboardPort> = self.runtime.clipboard.clone();
        let write = writer.spawn_worker(clip, token.clone());
        let bulk = crate::virtual_clip_bridge::spawn_viewer_virtual_file_bulk_rx_task(
            self.transport.clone(),
            self.runtime.file_transfer.clone(),
            shelf.clone(),
            token.clone(),
        );
        let outbound = nndesk_infrastructure::ClipboardOutboundGuard::new();
        let poll = spawn_poll(
            self.runtime.clone(),
            self.transport.clone(),
            shelf.clone(),
            self.features.clone(),
            outbound.clone(),
            token.clone(),
        );
        *active = Some(ActiveClipboard {
            cancel: token,
            tasks: vec![write, bulk, poll],
            writer,
            shelf,
            outbound,
        });
    }

    /// 粘贴前抢同步：远程应用路径必须先把最新剪贴板送入控制流，再发送 `AppWindowInput`。
    ///
    /// 设计原因：宿主只能在“已经收到 `ClipboardUpdate`”时等待写入落盘；按键先到的语序里宿主
    /// 无任何待写内容可等，于是必然粘贴旧内容。这里在串行写者（actor）内直接完成抢同步，
    /// 保证两条消息在同一条控制流上严格先后。
    pub(crate) async fn paste_sync(&self, cancel: &CancellationToken) {
        use nndesk_infrastructure::platform::clipboard_privacy::PRE_PASTE_SYNC_BUDGET;

        if !self.enabled.load(Ordering::Acquire)
            || self.cancel.is_cancelled()
            || cancel.is_cancelled()
        {
            return;
        }
        let deadline = tokio::time::Instant::now() + PRE_PASTE_SYNC_BUDGET;
        // 不传历史游标：本会话可能因非剪贴板归属被宿主丢弃，粘贴时必须重新读取并重发。
        let read = self
            .runtime
            .clipboard
            .sync_before_paste(None, PRE_PASTE_SYNC_BUDGET);
        let payload = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            result = read => result.ok().flatten(),
        };
        let Some(payload) = payload else {
            return;
        };
        if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload) {
            tracing::warn!(
                bytes = nndesk_application::clipboard_payload_len(&payload),
                "The clipboard payload before the single app paste exceeds the single frame budget; not syncing this round"
            );
            return;
        }
        let message = ControlMessage::ClipboardUpdate(payload);
        let sent = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            result = tokio::time::timeout_at(
                deadline,
                super::send_control(&self.transport, &message),
            ) => result,
        };
        match sent {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "The clipboard sync before the single app paste failed to send; keys continue to be forwarded this round");
            }
            Err(_) => tracing::warn!(
                "The clipboard sync before the single app paste timed out; keys continue to be forwarded this round"
            ),
        }
    }

    /// 先撤销权限和系统挂载，再在统一期限内回收任务，避免末窗关闭被单个任务拖住。
    pub(crate) async fn shutdown(&mut self) {
        self.set_enabled(false);
        let tasks = std::mem::take(
            &mut *self
                .retired
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        for mut task in tasks {
            match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(Err(error)) => tracing::warn!(%error, "The clipboard task exited abnormally"),
                Err(_) => {
                    task.abort();
                    tracing::warn!("The clipboard task timed out exiting and was cancelled");
                }
                Ok(Ok(())) => {}
            }
        }
    }
}

impl Drop for StandaloneClipboard {
    /// 异常退出同样撤销本连接的授权，不能依赖调用者总能完成异步回收。
    fn drop(&mut self) {
        self.set_enabled(false);
    }
}
/// 文件读取或发送失败只停用本轮剪贴板同步，绝不取消共享 RemoteApp 会话；用户切回可重建启用周期。
fn spawn_poll(
    runtime: Arc<DesktopRuntime>,
    transport: Arc<dyn PeerTransport>,
    shelf: Arc<VirtualClipboardShelf>,
    features: Arc<AtomicU64>,
    outbound: nndesk_infrastructure::ClipboardOutboundGuard,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        // 文件游标按会话独立：Desktop 与 RemoteApp 共享同一剪贴板端口时不得互相吞掉 Explorer 复制。
        let mut files_cursor: Option<u64> = None;
        let mut last_sent: Option<(u64, blake3::Hash)> = None;
        loop {
            tokio::select! { biased; _ = cancel.cancelled() => break, _ = interval.tick() => {} }
            if features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0 {
                let clipboard = runtime.clipboard.clone();
                let shelf = shelf.clone();
                let cancelled = cancel.clone();
                let bits = features.load(Ordering::Acquire);
                let cursor = files_cursor;
                let result = tokio::task::spawn_blocking(move || {
                    let mut cursor = cursor;
                    let paths = match clipboard.poll_changed_files_since(&mut cursor) {
                        Ok(paths) => paths,
                        Err(error) => {
                            tracing::warn!(%error, "Failed to read the single app clipboard file");
                            return (cursor, None);
                        }
                    };
                    if cancelled.is_cancelled() {
                        return (cursor, None);
                    }
                    let Some(paths) = paths.filter(|paths| !paths.is_empty()) else {
                        return (cursor, None);
                    };
                    let snapshot = shelf.offer_paths(&paths);
                    if cancelled.is_cancelled() {
                        shelf.clear_and_withdraw();
                        return (cursor, None);
                    }
                    (
                        cursor,
                        snapshot.to_control_message_for_peer(
                            &PeerCapabilitiesExtInfo {
                                feature_bits: bits,
                                ..Default::default()
                            },
                            false,
                        ),
                    )
                })
                .await;
                match result {
                    Ok((cursor, Some(message))) => {
                        files_cursor = cursor;
                        // 瞬时失败只记告警并保留轮询：单次超时不得永久断送出站同步。
                        if !send_clipboard_control(&transport, &message, &cancel).await {
                            continue;
                        }
                    }
                    Ok((cursor, None)) => files_cursor = cursor,
                    Err(error) => {
                        tracing::warn!(%error, "The single app clipboard file read task exited abnormally")
                    }
                }
            }
            match runtime.clipboard.poll_changed().await {
                Ok(Some(payload)) => {
                    shelf.clear_and_withdraw();
                    if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload) {
                        tracing::warn!(
                            bytes = nndesk_application::clipboard_payload_len(&payload),
                            "The single app clipboard payload exceeds the single frame budget; skipping sync this round"
                        );
                        continue;
                    }
                    let digest = fast_payload_hash(&payload);
                    if outbound.is_duplicate(last_sent, digest) {
                        continue;
                    }
                    if !send_clipboard_control(
                        &transport,
                        &ControlMessage::ClipboardUpdate(payload),
                        &cancel,
                    )
                    .await
                    {
                        continue;
                    }
                    last_sent = Some((outbound.generation(), digest));
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "Failed to read the single app clipboard"),
            }
        }
    })
}

/// 计算剪贴板载荷快速原始字节摘要，与 Desktop 轮询保持同一去重口径。
fn fast_payload_hash(
    payload: &nndesk_application::ports::system::ClipboardPayload,
) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    match payload {
        nndesk_application::ports::system::ClipboardPayload::Text(text) => {
            hasher.update(b"T:");
            hasher.update(text.as_bytes());
        }
        nndesk_application::ports::system::ClipboardPayload::ImagePng(png) => {
            hasher.update(b"I:");
            hasher.update(png);
        }
    }
    hasher.finalize()
}

/// 同时限制写入时间并响应启用周期取消；单次可恢复失败只记录告警并让调用方继续轮询。
async fn send_clipboard_control(
    transport: &Arc<dyn PeerTransport>,
    message: &ControlMessage,
    cancel: &CancellationToken,
) -> bool {
    let (outcome, error) =
        nndesk_application::deliver_clipboard_control(transport.as_ref(), cancel, message).await;
    if let Some(error) = error {
        tracing::warn!(%error, "Failed to send the single app clipboard; keeping the poll to retry next tick");
    }
    outcome == nndesk_application::ClipboardDelivery::Sent
}

#[cfg(test)]
#[path = "../../tests/suites/standalone_clipboard.rs"]
mod tests;
