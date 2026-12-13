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
                if let Some(ActiveClipboard { writer, .. }) = active.as_ref() {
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
        let poll = spawn_poll(
            self.runtime.clone(),
            self.transport.clone(),
            shelf.clone(),
            self.features.clone(),
            token.clone(),
            self.cancel.clone(),
        );
        *active = Some(ActiveClipboard {
            cancel: token,
            tasks: vec![write, bulk, poll],
            writer,
            shelf,
        });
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
                Ok(Err(error)) => tracing::warn!(%error, "剪贴板任务退出异常"),
                Err(_) => {
                    task.abort();
                    tracing::warn!("剪贴板任务退出超时，已取消");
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
/// 文件读取失败不影响文本同步；发送失败则中断会话，避免保留已失效的供给状态。
fn spawn_poll(
    runtime: Arc<DesktopRuntime>,
    transport: Arc<dyn PeerTransport>,
    shelf: Arc<VirtualClipboardShelf>,
    features: Arc<AtomicU64>,
    cancel: CancellationToken,
    session: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! { biased; _ = cancel.cancelled() => break, _ = interval.tick() => {} }
            if features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0 {
                let clipboard = runtime.clipboard.clone();
                let shelf = shelf.clone();
                let cancelled = cancel.clone();
                let bits = features.load(Ordering::Acquire);
                let result = tokio::task::spawn_blocking(move || {
                    let paths = match clipboard.poll_changed_files() {
                        Ok(paths) => paths?,
                        Err(error) => {
                            tracing::warn!(%error, "读取单应用剪贴板文件失败");
                            return None;
                        }
                    };
                    if paths.is_empty() || cancelled.is_cancelled() {
                        return None;
                    }
                    let snapshot = shelf.offer_paths(&paths);
                    if cancelled.is_cancelled() {
                        shelf.clear_and_withdraw();
                        return None;
                    }
                    snapshot.to_control_message_for_peer(
                        &PeerCapabilitiesExtInfo {
                            feature_bits: bits,
                            ..Default::default()
                        },
                        false,
                    )
                })
                .await;
                match result {
                    Ok(Some(message)) => {
                        if !send_clipboard_control(&transport, &message, &cancel, &session).await {
                            break;
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!(%error, "单应用剪贴板文件读取任务异常退出"),
                }
            }
            match runtime.clipboard.poll_changed().await {
                Ok(Some(payload)) => {
                    shelf.clear_and_withdraw();
                    if !send_clipboard_control(
                        &transport,
                        &ControlMessage::ClipboardUpdate(payload),
                        &cancel,
                        &session,
                    )
                    .await
                    {
                        break;
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "读取单应用剪贴板失败"),
            }
        }
    })
}

/// 同时限制写入时间并响应启用周期取消，避免拥塞阻止关闭或发送撤销后的旧内容。
async fn send_clipboard_control(
    transport: &Arc<dyn PeerTransport>,
    message: &ControlMessage,
    cancel: &CancellationToken,
    session: &CancellationToken,
) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        result = super::send_control(transport, message) => match result {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, "单应用剪贴板发送失败，结束当前连接");
                session.cancel();
                false
            }
        },
    }
}
