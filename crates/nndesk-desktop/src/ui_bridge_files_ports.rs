//! 文件传输与远端目录浏览桥接实现（`ui_bridge` 子模块）：
//! - **零阻塞入队**：`start_file_upload_to_dir` / `start_file_download_to_dir` / `retry_transfer` 在 0ms 内同步返回排队任务，
//!   后台协程按需建立免视频流轻量 Plane 0+3 QUIC 会话；
//! - 缓存连接失效时通过 `EvictingFileTransport` 自动驱逐并重连一次。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, BulkChannelKind, ControlMessage,
    ports::transport::{
        BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerPathIdentity, PeerTransport,
    },
};
use nndesk_domain::{DeviceId, EndpointIdentity, TransferDirection, TransferId, TransportPathKind};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};
use nndesk_ui::{FsDirectoryListing, TransferProgressItem};

use super::{DesktopUiBridge, await_off_gui};
use crate::{
    file_browser_client::{remote_create_dir, remote_list_dir, remote_list_roots},
    runtime::DesktopRuntime,
};

/// 包装缓存复用的独立轻量传输连接：一旦打开 Plane 3 批量流失败，立即驱逐失效缓存并自动建立一次新轻量连接重试。
pub(super) struct EvictingFileTransport {
    inner: RwLock<Arc<dyn PeerTransport>>,
    runtime: Arc<DesktopRuntime>,
    device_id: DeviceId,
    endpoint_id: EndpointIdentity,
    evicted: AtomicBool,
}

impl EvictingFileTransport {
    /// 基于已命中的缓存连接构造自动驱逐重连包装器。
    pub(super) fn wrap(
        inner: Arc<dyn PeerTransport>,
        runtime: Arc<DesktopRuntime>,
        device_id: DeviceId,
        endpoint_id: EndpointIdentity,
    ) -> Arc<dyn PeerTransport> {
        Arc::new(Self {
            inner: RwLock::new(inner),
            runtime,
            device_id,
            endpoint_id,
            evicted: AtomicBool::new(false),
        })
    }

    fn current_transport(&self) -> Arc<dyn PeerTransport> {
        Arc::clone(&self.inner.read().unwrap_or_else(|p| p.into_inner()))
    }
}

#[async_trait::async_trait]
impl PeerTransport for EvictingFileTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.current_transport().remote_endpoint_id()
    }

    fn stats(&self) -> PeerConnectionStats {
        self.current_transport().stats()
    }

    /// 从当前有效连接读取只读路径身份，避免重连包装层退回有副作用的统计采样。
    fn active_path_identity(&self) -> PeerPathIdentity {
        self.current_transport().active_path_identity()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        self.current_transport().send_control(message).await
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        self.current_transport().recv_control().await
    }

    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        self.current_transport().send_datagram(packet).await
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        self.current_transport().recv_datagram().await
    }

    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.current_transport()
            .send_video_frame(header, payload)
            .await
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        self.current_transport().recv_video_frame().await
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        let current = self.current_transport();
        match current.open_bulk_stream(kind).await {
            Ok(stream) => Ok(stream),
            Err(first_err) => {
                if !self.evicted.swap(true, Ordering::AcqRel) {
                    self.runtime.evict_file_transport(&self.endpoint_id);
                    if let Ok((_, fresh, _)) = self
                        .runtime
                        .get_or_connect_file_transport(self.device_id)
                        .await
                    {
                        *self.inner.write().unwrap_or_else(|p| p.into_inner()) = Arc::clone(&fresh);
                        if let Ok(stream) = fresh.open_bulk_stream(kind).await {
                            self.evicted.store(false, Ordering::Release);
                            return Ok(stream);
                        }
                    }
                }
                Err(first_err)
            }
        }
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        self.current_transport().accept_bulk_stream().await
    }

    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError> {
        self.current_transport().close(reason, deadline).await
    }
}

impl DesktopUiBridge {
    /// 在后台工作线程执行一次远端文件浏览 RPC（失效缓存自动驱逐重连一次）。
    pub(super) fn call_remote_fs<T, Fut>(
        &self,
        device_id: DeviceId,
        op: impl Fn(Arc<dyn PeerTransport>) -> Fut + Send + 'static,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        Fut: std::future::Future<Output = Result<T, String>> + Send,
    {
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(16),
            async move {
                let (ep, transport, from_cache) =
                    rt.get_or_connect_file_transport(device_id).await?;
                match op(Arc::clone(&transport)).await {
                    Ok(val) => Ok(val),
                    Err(first_err) if from_cache => {
                        rt.evict_file_transport(&ep);
                        let (_, retry_transport, _) = rt
                            .get_or_connect_file_transport(device_id)
                            .await
                            .map_err(|_| first_err.clone())?;
                        op(retry_transport).await
                    }
                    Err(err) => Err(err),
                }
            },
        )
    }

    pub(super) fn list_remote_roots_impl(
        &self,
        device_id: DeviceId,
    ) -> Result<FsDirectoryListing, String> {
        self.call_remote_fs(device_id, |transport| async move {
            remote_list_roots(&*transport).await
        })
    }

    pub(super) fn list_remote_dir_impl(
        &self,
        device_id: DeviceId,
        path: &str,
    ) -> Result<FsDirectoryListing, String> {
        let target_path = path.to_owned();
        self.call_remote_fs(device_id, move |transport| {
            let p = target_path.clone();
            async move { remote_list_dir(&*transport, &p).await }
        })
    }

    pub(super) fn create_remote_dir_impl(
        &self,
        device_id: DeviceId,
        parent_path: &str,
        name: &str,
    ) -> Result<String, String> {
        let parent = parent_path.to_owned();
        let dir_name = name.to_owned();
        self.call_remote_fs(device_id, move |transport| {
            let p = parent.clone();
            let n = dir_name.clone();
            async move { remote_create_dir(&*transport, &p, &n).await }
        })
    }

    /// 零阻塞入队上传本地文件或目录至远端指定目录。
    pub(super) fn start_file_upload_to_dir_impl(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
        remote_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        if local_paths.is_empty() {
            return Err("Please select local files or folders to upload first".to_owned());
        }
        let initial_ep = self.device_endpoint_str(device_id);
        let initial_path_kind = self
            .runtime
            .find_viewer_session_for_effective_device(device_id)
            .and_then(|s| s.active_transport())
            .map(|t| t.stats().path_kind)
            .unwrap_or(TransportPathKind::DirectLan);
        let rt = Arc::clone(&self.runtime);
        let items = self.runtime.transfer_manager.enqueue_uploads_to_dir(
            &self.runtime.runtime_handle,
            crate::transfer_manager::EnqueueRoutingHint {
                device_id: Some(device_id),
                initial_endpoint_id: initial_ep,
                initial_path_kind,
            },
            local_paths,
            remote_dir,
            async move {
                let (ep, raw_transport, from_cache) =
                    rt.get_or_connect_file_transport(device_id).await?;
                let wrapped = if from_cache {
                    EvictingFileTransport::wrap(
                        raw_transport,
                        Arc::clone(&rt),
                        device_id,
                        ep.clone(),
                    )
                } else {
                    raw_transport
                };
                Ok((wrapped, ep.as_str().to_owned()))
            },
        );
        Ok(items)
    }

    /// 零阻塞入队下载远端文件或目录至本地指定目录。
    pub(super) fn start_file_download_to_dir_impl(
        &self,
        device_id: DeviceId,
        remote_paths: Vec<String>,
        local_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        if remote_paths.is_empty() {
            return Err("Please select remote files or folders to download first".to_owned());
        }
        let initial_ep = self.device_endpoint_str(device_id);
        let initial_path_kind = self
            .runtime
            .find_viewer_session_for_effective_device(device_id)
            .and_then(|s| s.active_transport())
            .map(|t| t.stats().path_kind)
            .unwrap_or(TransportPathKind::DirectLan);
        let rt = Arc::clone(&self.runtime);
        let items = self.runtime.transfer_manager.enqueue_downloads_to_dir(
            &self.runtime.runtime_handle,
            crate::transfer_manager::EnqueueRoutingHint {
                device_id: Some(device_id),
                initial_endpoint_id: initial_ep,
                initial_path_kind,
            },
            remote_paths,
            local_dir,
            async move {
                let (ep, raw_transport, from_cache) =
                    rt.get_or_connect_file_transport(device_id).await?;
                let wrapped = if from_cache {
                    EvictingFileTransport::wrap(
                        raw_transport,
                        Arc::clone(&rt),
                        device_id,
                        ep.clone(),
                    )
                } else {
                    raw_transport
                };
                Ok((wrapped, ep.as_str().to_owned()))
            },
        );
        Ok(items)
    }

    /// 零阻塞重试失败或取消的文件传输任务。
    pub(super) fn retry_transfer_impl(
        &self,
        transfer_id: TransferId,
    ) -> Result<TransferProgressItem, String> {
        let target = self.runtime.transfer_manager.retry_meta(transfer_id)?;
        let active_opt = target
            .device_id
            .and_then(|did| self.runtime.find_viewer_session_for_effective_device(did))
            .or_else(|| {
                self.runtime
                    .find_viewer_session_by_endpoint(&target.endpoint_id)
            })
            .and_then(|s| s.active_transport());
        if active_opt.is_none() && target.device_id.is_none() {
            return Err("The original target device is not connected. Reconnect the session first, then retry the transfer".to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        let dev_id_opt = target.device_id;
        let ep_fallback = target.endpoint_id.clone();
        let resolve_fut = async move {
            if let Some(t) = active_opt {
                return Ok((t, ep_fallback));
            }
            let dev_id = dev_id_opt.ok_or_else(|| "Missing device info".to_owned())?;
            let (ep, raw_t, from_cache) = rt.get_or_connect_file_transport(dev_id).await?;
            let wrapped = if from_cache {
                EvictingFileTransport::wrap(raw_t, Arc::clone(&rt), dev_id, ep.clone())
            } else {
                raw_t
            };
            Ok((wrapped, ep.as_str().to_owned()))
        };

        match target.direction {
            TransferDirection::Upload => {
                let remote_dir = target
                    .target_dir
                    .clone()
                    .unwrap_or_else(|| "/incoming".to_owned());
                let items = self.runtime.transfer_manager.enqueue_uploads_to_dir(
                    &self.runtime.runtime_handle,
                    crate::transfer_manager::EnqueueRoutingHint {
                        device_id: target.device_id,
                        initial_endpoint_id: target.endpoint_id,
                        initial_path_kind: TransportPathKind::DirectLan,
                    },
                    vec![target.local_path],
                    remote_dir,
                    resolve_fut,
                );
                if let Some(first) = items.into_iter().next() {
                    return Ok(first);
                }
            }
            TransferDirection::Download => {
                let local_dir = target.target_dir.clone().unwrap_or_else(|| {
                    std::path::Path::new(&target.local_path)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| {
                            self.runtime
                                .prefs
                                .resolve_download_dir()
                                .to_string_lossy()
                                .into_owned()
                        })
                });
                if let Some(item) = self
                    .runtime
                    .transfer_manager
                    .enqueue_retry_download_with_id(
                        &self.runtime.runtime_handle,
                        transfer_id,
                        target,
                        local_dir,
                        TransportPathKind::DirectLan,
                        resolve_fut,
                    )
                {
                    return Ok(item);
                }
            }
        }
        self.runtime
            .transfer_manager
            .list_progress_items()
            .into_iter()
            .last()
            .ok_or_else(|| "File transfer task resubmitted".to_owned())
    }
}
