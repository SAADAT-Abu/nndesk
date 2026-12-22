//! 文件传输零阻塞异步入队与目录/重试任务编排入口（`TransferManager` 子模块）：
//! - 为 GPUI 主线程提供 0ms 同步返回初始 `TransferProgressItem` 列表的 `enqueue_*` 系列方法；
//! - 在后台 Tokio 协程中延迟解析或按需建立轻量 Plane 0+3 连接并驱动单文件/递归目录流式传输。
//!
//! @author kongweiguang

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
};

use chrono::Utc;
use nndesk_application::ports::transport::PeerTransport;
use nndesk_domain::{
    DeviceId, TransferDirection, TransferId, TransferTask, TransferTaskSpec, TransportPathKind,
};
use nndesk_ui::TransferProgressItem;
use tracing::warn;

use super::{RetryTarget, STREAMING_UPLOAD_CHUNK_BYTES, TransferFlowControl, TransferManager};
use crate::file_browser_client::{join_remote_path, remote_list_dir, remote_path_basename};

/// 延迟异步入队时的初始设备与路径提示信息。
#[derive(Clone, Debug)]
pub struct EnqueueRoutingHint {
    pub device_id: Option<DeviceId>,
    pub initial_endpoint_id: String,
    pub initial_path_kind: TransportPathKind,
}

type PreparedWorkQueue = Vec<(String, Option<(TransferId, TransferFlowControl)>)>;

impl TransferManager {
    /// 异步启动一批本地文件 64 KiB 流式上传至远端默认接收目录（兼容拖放与旧入口）。
    pub fn spawn_uploads(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_paths: Vec<String>,
    ) {
        self.spawn_uploads_at(
            runtime_handle,
            transport,
            device_id,
            endpoint_id,
            local_paths,
            None,
        );
    }

    /// 异步启动一批拖放本地文件或文件夹 64 KiB 流式上传，并携带可选的远端画布落点目标标记（如 `/@drop/0/32768/32768`）。
    ///
    /// 设计原因：拖入文件夹时在本地安全递归展开普通文件（跳过符号链接防循环），
    /// 并通过向后兼容的 `{base}/@rel/{rel_subpath}` 保留完整相对子目录层级，实现文件与文件夹“拖到哪放哪”。
    pub fn spawn_uploads_at(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_paths: Vec<String>,
        target_remote_dir: Option<String>,
    ) {
        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            let base_marker = target_remote_dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("/incoming")
                .trim_end_matches('/')
                .to_owned();
            for local_path in local_paths {
                let path = PathBuf::from(&local_path);
                let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
                    warn!(path = %local_path, "Failed to read the metadata of a local path to drag-and-drop upload; skipped");
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    let expanded = collect_dropped_dir_files(&path).await;
                    for (file_path, rel_dir) in expanded {
                        let remote_target = if rel_dir.is_empty() {
                            target_remote_dir.clone()
                        } else {
                            Some(format!("{base_marker}/@rel/{rel_dir}"))
                        };
                        mgr.run_single_upload(
                            Arc::clone(&transport),
                            device_id,
                            endpoint_id.clone(),
                            file_path.to_string_lossy().into_owned(),
                            remote_target,
                            None,
                        )
                        .await;
                    }
                } else if meta.is_file() {
                    mgr.run_single_upload(
                        Arc::clone(&transport),
                        device_id,
                        endpoint_id.clone(),
                        local_path,
                        target_remote_dir.clone(),
                        None,
                    )
                    .await;
                }
            }
        });
    }

    /// 异步将一批本机文件或文件夹递归上传到远端指定目录（已有活跃连接版本）。
    pub fn spawn_uploads_to_dir(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        local_paths: Vec<String>,
        remote_dir: String,
    ) -> Vec<TransferProgressItem> {
        let path_kind = transport.stats().path_kind;
        self.enqueue_uploads_to_dir(
            runtime_handle,
            EnqueueRoutingHint {
                device_id,
                initial_endpoint_id: endpoint_id.clone(),
                initial_path_kind: path_kind,
            },
            local_paths,
            remote_dir,
            async move { Ok((transport, endpoint_id)) },
        )
    }

    /// GPUI 主线程零阻塞入队上传：0ms 同步注册排队任务并返回，后台协程按需解析/建立轻量 Plane 0+3 连接后执行流式上传。
    pub fn enqueue_uploads_to_dir<Fut>(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        routing: EnqueueRoutingHint,
        local_paths: Vec<String>,
        remote_dir: String,
        resolve_transport: Fut,
    ) -> Vec<TransferProgressItem>
    where
        Fut: Future<Output = Result<(Arc<dyn PeerTransport>, String), String>> + Send + 'static,
    {
        let EnqueueRoutingHint {
            device_id,
            initial_endpoint_id,
            initial_path_kind,
        } = routing;
        let (initial_items, work_items) = self.prepare_upload_work_items(
            device_id,
            &initial_endpoint_id,
            initial_path_kind,
            local_paths,
            &remote_dir,
        );
        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            let (transport, endpoint_id) = match resolve_transport.await {
                Ok(pair) => pair,
                Err(reason) => {
                    for (_, pre_reg) in work_items {
                        if let Some((tid, _)) = pre_reg {
                            mgr.mark_streaming_failed(tid, reason.clone());
                        }
                    }
                    return;
                }
            };
            for (local_path, pre_reg) in work_items {
                let meta = match tokio::fs::metadata(&local_path).await {
                    Ok(m) => m,
                    Err(err) => {
                        warn!(path = %local_path, "Failed to read the metadata of the local path to upload: {err}");
                        if let Some((tid, _)) = pre_reg {
                            mgr.mark_streaming_failed(tid, format!("Cannot read the local file: {err}"));
                        }
                        continue;
                    }
                };
                if meta.is_dir() {
                    if let Some((placeholder_id, ctrl)) = pre_reg {
                        if ctrl.cancel_flag.load(Ordering::Acquire) {
                            continue;
                        }
                        mgr.remove_streaming_task(placeholder_id);
                    }
                    let _ = mgr
                        .upload_directory_recursive(
                            Arc::clone(&transport),
                            device_id,
                            endpoint_id.clone(),
                            PathBuf::from(&local_path),
                            remote_dir.clone(),
                        )
                        .await;
                } else {
                    mgr.run_single_upload(
                        Arc::clone(&transport),
                        device_id,
                        endpoint_id.clone(),
                        local_path,
                        Some(remote_dir.clone()),
                        pre_reg,
                    )
                    .await;
                }
            }
        });
        initial_items
    }

    /// 异步将一批远端文件或文件夹下载到本机指定目录（已有活跃连接版本）。
    pub fn spawn_downloads_to_dir(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        remote_paths: Vec<String>,
        local_dir: String,
    ) -> Vec<TransferProgressItem> {
        let path_kind = transport.stats().path_kind;
        self.enqueue_downloads_to_dir(
            runtime_handle,
            EnqueueRoutingHint {
                device_id,
                initial_endpoint_id: endpoint_id.clone(),
                initial_path_kind: path_kind,
            },
            remote_paths,
            local_dir,
            async move { Ok((transport, endpoint_id)) },
        )
    }

    /// GPUI 主线程零阻塞入队下载：0ms 同步注册排队任务并返回，后台协程按需解析/建立轻量 Plane 0+3 连接后执行流式下载。
    pub fn enqueue_downloads_to_dir<Fut>(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        routing: EnqueueRoutingHint,
        remote_paths: Vec<String>,
        local_dir: String,
        resolve_transport: Fut,
    ) -> Vec<TransferProgressItem>
    where
        Fut: Future<Output = Result<(Arc<dyn PeerTransport>, String), String>> + Send + 'static,
    {
        let EnqueueRoutingHint {
            device_id,
            initial_endpoint_id,
            initial_path_kind,
        } = routing;
        let mut initial_items = Vec::new();
        let mut work_items: PreparedWorkQueue = Vec::new();

        for remote_path in remote_paths {
            let base =
                remote_path_basename(&remote_path).unwrap_or_else(|| "download.bin".to_owned());
            let local_preview = Path::new(&local_dir)
                .join(&base)
                .to_string_lossy()
                .into_owned();
            if let Ok(task) = TransferTask::new(
                TransferTaskSpec {
                    direction: TransferDirection::Download,
                    file_name: base,
                    local_path: local_preview,
                    remote_path: remote_path.clone(),
                    total_bytes: 0,
                    chunk_size: STREAMING_UPLOAD_CHUNK_BYTES as u32,
                    expected_blake3: None,
                },
                Utc::now(),
            ) {
                let tid = task.id;
                let ctrl = self.register_tracked_task(
                    task.clone(),
                    device_id,
                    initial_endpoint_id.clone(),
                    Some(local_dir.clone()),
                    initial_path_kind,
                );
                initial_items.push(TransferProgressItem {
                    task,
                    throughput_bytes_per_sec: 0,
                    path_kind: initial_path_kind,
                });
                work_items.push((remote_path, Some((tid, ctrl))));
            } else {
                work_items.push((remote_path, None));
            }
        }

        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            let (transport, endpoint_id) = match resolve_transport.await {
                Ok(pair) => pair,
                Err(reason) => {
                    for (_, pre_reg) in work_items {
                        if let Some((tid, _)) = pre_reg {
                            mgr.mark_streaming_failed(tid, reason.clone());
                        }
                    }
                    return;
                }
            };
            for (remote_path, pre_reg) in work_items {
                if let Ok(listing) = remote_list_dir(&*transport, &remote_path).await {
                    if let Some((placeholder_id, _)) = pre_reg {
                        mgr.remove_streaming_task(placeholder_id);
                    }
                    mgr.download_directory_recursive(
                        Arc::clone(&transport),
                        device_id,
                        endpoint_id.clone(),
                        remote_path,
                        listing.entries,
                        PathBuf::from(&local_dir),
                    )
                    .await;
                } else {
                    mgr.run_single_download(
                        Arc::clone(&transport),
                        device_id,
                        endpoint_id.clone(),
                        remote_path,
                        PathBuf::from(&local_dir),
                        pre_reg,
                    )
                    .await;
                }
            }
        });
        initial_items
    }

    /// 复用原 `transfer_id` 原地重试单个远端文件下载，自动续接已有 `.{transfer_id}.nndesk.part` 断点文件。
    pub fn retry_download_with_id(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transport: Arc<dyn PeerTransport>,
        transfer_id: TransferId,
        target: RetryTarget,
        local_dir: String,
    ) -> Option<TransferProgressItem> {
        let path_kind = transport.stats().path_kind;
        let endpoint_id = target.endpoint_id.clone();
        self.enqueue_retry_download_with_id(
            runtime_handle,
            transfer_id,
            target,
            local_dir,
            path_kind,
            async move { Ok((transport, endpoint_id)) },
        )
    }

    /// 零阻塞入队重试单个下载任务（保持原 `transfer_id` 以续传已有 `.part` 临时文件）。
    pub fn enqueue_retry_download_with_id<Fut>(
        self: &Arc<Self>,
        runtime_handle: &tokio::runtime::Handle,
        transfer_id: TransferId,
        target: RetryTarget,
        local_dir: String,
        initial_path_kind: TransportPathKind,
        resolve_transport: Fut,
    ) -> Option<TransferProgressItem>
    where
        Fut: Future<Output = Result<(Arc<dyn PeerTransport>, String), String>> + Send + 'static,
    {
        let base =
            remote_path_basename(&target.remote_path).unwrap_or_else(|| "download.bin".to_owned());
        let local_preview = Path::new(&local_dir)
            .join(&base)
            .to_string_lossy()
            .into_owned();
        let mut task = TransferTask::new(
            TransferTaskSpec {
                direction: TransferDirection::Download,
                file_name: base,
                local_path: local_preview,
                remote_path: target.remote_path.clone(),
                total_bytes: 0,
                chunk_size: STREAMING_UPLOAD_CHUNK_BYTES as u32,
                expected_blake3: None,
            },
            Utc::now(),
        )
        .ok()?;
        task.id = transfer_id;
        let ctrl = self.register_tracked_task(
            task.clone(),
            target.device_id,
            target.endpoint_id.clone(),
            Some(local_dir.clone()),
            initial_path_kind,
        );
        let item = TransferProgressItem {
            task,
            throughput_bytes_per_sec: 0,
            path_kind: initial_path_kind,
        };
        let mgr = Arc::clone(self);
        runtime_handle.spawn(async move {
            match resolve_transport.await {
                Ok((transport, endpoint_id)) => {
                    mgr.run_single_download(
                        transport,
                        target.device_id,
                        endpoint_id,
                        target.remote_path,
                        PathBuf::from(&local_dir),
                        Some((transfer_id, ctrl)),
                    )
                    .await;
                }
                Err(reason) => {
                    mgr.mark_streaming_failed(transfer_id, reason);
                }
            }
        });
        Some(item)
    }

    /// 预注册上传任务列表并返回初始进度条目与待处理队列。
    fn prepare_upload_work_items(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: &str,
        path_kind: TransportPathKind,
        local_paths: Vec<String>,
        remote_dir: &str,
    ) -> (Vec<TransferProgressItem>, PreparedWorkQueue) {
        let mut initial_items = Vec::new();
        let mut work_items = Vec::new();
        for local_path in local_paths {
            let p = Path::new(&local_path);
            let spec_opt = if p.is_file()
                && let Ok(meta) = std::fs::metadata(p)
                && let Some(file_name) = p.file_name().and_then(|n| n.to_str())
            {
                Some((file_name.to_owned(), remote_dir.to_owned(), meta.len()))
            } else if p.is_dir()
                && let Some(dir_name) = p.file_name().and_then(|n| n.to_str())
            {
                Some((
                    dir_name.to_owned(),
                    join_remote_path(remote_dir, dir_name),
                    0,
                ))
            } else {
                None
            };
            if let Some((file_name, target_remote, total_bytes)) = spec_opt
                && let Ok(task) = TransferTask::new(
                    TransferTaskSpec {
                        direction: TransferDirection::Upload,
                        file_name,
                        local_path: local_path.clone(),
                        remote_path: target_remote,
                        total_bytes,
                        chunk_size: STREAMING_UPLOAD_CHUNK_BYTES as u32,
                        expected_blake3: None,
                    },
                    Utc::now(),
                )
            {
                let tid = task.id;
                let ctrl = self.register_tracked_task(
                    task.clone(),
                    device_id,
                    endpoint_id.to_owned(),
                    Some(remote_dir.to_owned()),
                    path_kind,
                );
                initial_items.push(TransferProgressItem {
                    task,
                    throughput_bytes_per_sec: 0,
                    path_kind,
                });
                work_items.push((local_path, Some((tid, ctrl))));
            } else {
                work_items.push((local_path, None));
            }
        }
        (initial_items, work_items)
    }
}

/// 递归收集拖入本地文件夹内的所有普通文件及以 `/` 分隔的相对目录路径（含顶层文件夹名，跳过符号链接防死循环）。
async fn collect_dropped_dir_files(root_dir: &Path) -> Vec<(PathBuf, String)> {
    let Some(root_name) = root_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(ToOwned::to_owned)
    else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut stack = vec![(root_dir.to_path_buf(), root_name)];
    while let Some((cur_dir, cur_rel)) = stack.pop() {
        let Ok(mut rd) = tokio::fs::read_dir(&cur_dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let entry_path = entry.path();
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if let Some(name) = entry.file_name().to_str()
                    && !name.is_empty()
                {
                    stack.push((entry_path, format!("{cur_rel}/{name}")));
                }
            } else if ft.is_file() {
                files.push((entry_path, cur_rel.clone()));
            }
        }
    }
    files
}
