//! 双向文件传输实时追踪、暂停/恢复、取消、重试与 64 KiB 分块流式管理器（`TransferManager`）：
//! - 上传与下载全程采用 64 KiB 恒定堆缓冲流式读写、免预读 0ms `Offer` 与尾包增量 BLAKE3 强校验；
//! - 支持 GPUI 零阻塞延迟异步建链入队（`enqueue_*`）、状态变更即时 UI 唤醒、目录递归传输与 `.part` 断点续传。
//!
//! @author kongweiguang

#[path = "transfer_directory_ops.rs"]
mod directory_ops;
#[path = "transfer_download.rs"]
mod download;
#[path = "transfer_enqueue.rs"]
mod enqueue;
#[path = "transfer_state_ops.rs"]
mod state_ops;
#[path = "transfer_upload.rs"]
mod upload;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use chrono::Utc;
use nndesk_application::FileTransferService;
use nndesk_domain::{
    DeviceId, TransferDirection, TransferId, TransferState, TransferTask, TransportPathKind,
};
use nndesk_ui::TransferProgressItem;
use tokio::sync::Notify;

pub use download::download_file_streaming_controlled;
pub use enqueue::EnqueueRoutingHint;
pub use upload::{upload_file_streaming, upload_file_streaming_controlled, wait_if_paused};

/// 流式文件读写、分块收发与增量 BLAKE3 计算的单块上限（64 KiB）。
pub const STREAMING_UPLOAD_CHUNK_BYTES: usize = 64 * 1024;

/// 失败或取消任务重试所需的方向与路径目标描述。
#[derive(Clone, Debug)]
pub struct RetryTarget {
    pub direction: TransferDirection,
    pub device_id: Option<DeviceId>,
    pub endpoint_id: String,
    pub local_path: String,
    pub remote_path: String,
    pub target_dir: Option<String>,
}

/// 单条传输任务的运行时追踪元数据（吞吐率、路径类型、取消标志与暂停唤醒原语）。
#[derive(Clone)]
pub(crate) struct TransferRuntimeMeta {
    pub(crate) direction: TransferDirection,
    pub(crate) device_id: Option<DeviceId>,
    pub(crate) endpoint_id: String,
    pub(crate) local_path: String,
    pub(crate) remote_path: String,
    pub(crate) target_dir: Option<String>,
    pub(crate) started_at: Instant,
    pub(crate) finished_throughput_bps: Option<u64>,
    pub(crate) path_kind: TransportPathKind,
    pub(crate) cancel_flag: Arc<AtomicBool>,
    pub(crate) cancel_notify: Arc<Notify>,
    pub(crate) paused: Arc<AtomicBool>,
    pub(crate) pause_notify: Arc<Notify>,
}

/// 流式上传/下载协程共享的协同取消与暂停控制原语。
pub struct TransferFlowControl {
    pub cancel_flag: Arc<AtomicBool>,
    pub cancel_notify: Arc<Notify>,
    pub paused: Arc<AtomicBool>,
    pub pause_notify: Arc<Notify>,
}

impl TransferFlowControl {
    /// 构造默认未取消、未暂停的传输流控原语。
    pub fn new() -> Self {
        Self {
            cancel_flag: Arc::new(AtomicBool::new(false)),
            cancel_notify: Arc::new(Notify::new()),
            paused: Arc::new(AtomicBool::new(false)),
            pause_notify: Arc::new(Notify::new()),
        }
    }
}

impl Default for TransferFlowControl {
    /// 委托 `TransferFlowControl::new` 构造默认未暂停流控原语。
    fn default() -> Self {
        Self::new()
    }
}

/// 桌面端双向文件传输运行时协调器（支持 64 KiB 双向流式、目录递归、暂停/恢复与零阻塞延迟建链入队）。
pub struct TransferManager {
    service: Arc<FileTransferService>,
    pub(crate) streaming_tasks: Mutex<BTreeMap<TransferId, TransferTask>>,
    pub(crate) meta: Mutex<HashMap<TransferId, TransferRuntimeMeta>>,
    pub(crate) cleared_service_ids: Mutex<HashSet<TransferId>>,
    on_progress_change: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl TransferManager {
    /// 绑定应用层 `FileTransferService` 创建传输管理器。
    pub fn new(service: Arc<FileTransferService>) -> Arc<Self> {
        Arc::new(Self {
            service,
            streaming_tasks: Mutex::new(BTreeMap::new()),
            meta: Mutex::new(HashMap::new()),
            cleared_service_ids: Mutex::new(HashSet::new()),
            on_progress_change: RwLock::new(None),
        })
    }

    /// 绑定传输状态变更增量通知回调（供窗口系统即时刷新主控制台抽屉与独立文件传输窗口）。
    pub fn set_on_progress_change(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self
            .on_progress_change
            .write()
            .unwrap_or_else(|p| p.into_inner()) = Some(cb);
    }

    /// 触发一次非阻塞进度变更通知。
    pub(crate) fn notify_progress_changed(&self) {
        let maybe_cb = self
            .on_progress_change
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(cb) = maybe_cb {
            cb();
        }
    }

    /// 登记一条受管传输任务并返回其协同控制原语，供生产流任务与状态机测试共用。
    pub fn register_tracked_task(
        &self,
        task: TransferTask,
        device_id: Option<DeviceId>,
        endpoint_id: String,
        target_dir: Option<String>,
        path_kind: TransportPathKind,
    ) -> TransferFlowControl {
        let ctrl = TransferFlowControl::new();
        let meta = TransferRuntimeMeta {
            direction: task.direction,
            device_id,
            endpoint_id,
            local_path: task.local_path.clone(),
            remote_path: task.remote_path.clone(),
            target_dir,
            started_at: Instant::now(),
            finished_throughput_bps: None,
            path_kind,
            cancel_flag: Arc::clone(&ctrl.cancel_flag),
            cancel_notify: Arc::clone(&ctrl.cancel_notify),
            paused: Arc::clone(&ctrl.paused),
            pause_notify: Arc::clone(&ctrl.pause_notify),
        };
        let task_id = task.id;
        self.meta
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(task_id, meta);
        self.store_streaming_task(task);
        ctrl
    }

    /// 返回当前全部未被清除的文件传输任务快照，附带实时吞吐率与传输路径标签。
    pub fn list_progress_items(&self) -> Vec<TransferProgressItem> {
        let cleared = self
            .cleared_service_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut merged: BTreeMap<TransferId, TransferTask> = self
            .service
            .list_tasks()
            .into_iter()
            .filter(|task| !cleared.contains(&task.id))
            .map(|task| (task.id, task))
            .collect();
        for (id, task) in self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
        {
            merged.insert(*id, task.clone());
        }

        let meta_guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
        merged
            .into_values()
            .map(|task| {
                let (throughput, path_kind) = match meta_guard.get(&task.id) {
                    Some(m) => {
                        let bps = m.finished_throughput_bps.unwrap_or_else(|| {
                            if task.state == TransferState::Paused {
                                0
                            } else {
                                let elapsed = m.started_at.elapsed().as_secs_f64().max(0.05);
                                (task.transferred_bytes as f64 / elapsed) as u64
                            }
                        });
                        (bps, m.path_kind)
                    }
                    None => (0, TransportPathKind::DirectLan),
                };
                TransferProgressItem {
                    task,
                    throughput_bytes_per_sec: throughput,
                    path_kind,
                }
            })
            .collect()
    }

    /// 判断指定设备当前是否存在尚未进入终态的在途文件传输任务。
    pub fn has_active_transfers_for_device(&self, device_id: DeviceId) -> bool {
        let active_ids: Vec<TransferId> = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|task| !is_terminal_transfer_state(task.state))
            .map(|task| task.id)
            .collect();
        if active_ids.is_empty() {
            return false;
        }
        let meta_guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
        active_ids.into_iter().any(|id| {
            meta_guard
                .get(&id)
                .is_some_and(|meta| meta.device_id == Some(device_id))
        })
    }

    /// 暂停单条进行中的传输任务：置位 `paused` 并在不拆流前提下将状态切换为 `Paused`。
    pub fn pause_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        {
            let mut tasks = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let task = tasks
                .get_mut(&transfer_id)
                .ok_or_else(|| "No pausable file transfer task found".to_owned())?;
            if task.state == TransferState::Paused {
                return Ok(());
            }
            if is_terminal_transfer_state(task.state) {
                return Err(
                    "The transfer task is already in a final state and cannot be paused".to_owned(),
                );
            }
            if let Some(meta) = self
                .meta
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&transfer_id)
            {
                meta.paused.store(true, Ordering::Release);
            }
            if task.state == TransferState::InProgress {
                task.transition_to(TransferState::Paused, Utc::now())
                    .map_err(|err| err.to_string())?;
            }
        }
        self.notify_progress_changed();
        Ok(())
    }

    /// 恢复单条已暂停的传输任务：清除 `paused`、唤醒等待协程并将状态切回 `InProgress`。
    pub fn resume_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        {
            let mut tasks = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let task = tasks
                .get_mut(&transfer_id)
                .ok_or_else(|| "No resumable file transfer task found".to_owned())?;
            if task.state != TransferState::Paused {
                return Err("Only paused file transfer tasks can be resumed".to_owned());
            }
            if let Some(meta) = self
                .meta
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&transfer_id)
            {
                meta.paused.store(false, Ordering::Release);
                meta.pause_notify.notify_waiters();
            }
            task.transition_to(TransferState::InProgress, Utc::now())
                .map_err(|err| err.to_string())?;
        }
        self.notify_progress_changed();
        Ok(())
    }

    /// 取消进行中或暂停中的文件传输：置位取消标志、唤醒暂停协程并将状态切为 `Cancelled`。
    pub fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        if let Some(meta) = self
            .meta
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&transfer_id)
        {
            meta.cancel_flag.store(true, Ordering::Release);
            meta.paused.store(false, Ordering::Release);
            meta.cancel_notify.notify_waiters();
            meta.pause_notify.notify_waiters();
        }
        let handled = {
            let mut guard = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(task) = guard.get_mut(&transfer_id) {
                if is_terminal_transfer_state(task.state) {
                    return Err(
                        "The transfer task is already in a final state and cannot be cancelled"
                            .to_owned(),
                    );
                }
                task.transition_to(TransferState::Cancelled, Utc::now())
                    .map_err(|err| err.to_string())?;
                true
            } else {
                false
            }
        };
        if handled {
            self.notify_progress_changed();
            return Ok(());
        }
        let res = self
            .service
            .mark_cancelled(transfer_id)
            .map(|_| ())
            .map_err(|err| err.to_string());
        if res.is_ok() {
            self.notify_progress_changed();
        }
        res
    }

    /// 批量暂停当前全部进行中的传输任务。
    pub fn pause_all(&self) -> Result<(), String> {
        let ids: Vec<TransferId> = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|t| matches!(t.state, TransferState::InProgress | TransferState::Queued))
            .map(|t| t.id)
            .collect();
        for id in ids {
            let _ = self.pause_transfer(id);
        }
        Ok(())
    }

    /// 批量恢复当前全部已暂停的传输任务。
    pub fn resume_all(&self) -> Result<(), String> {
        let ids: Vec<TransferId> = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|t| t.state == TransferState::Paused)
            .map(|t| t.id)
            .collect();
        for id in ids {
            let _ = self.resume_transfer(id);
        }
        Ok(())
    }

    /// 批量取消当前全部尚未进入终态的传输任务。
    pub fn cancel_all(&self) -> Result<(), String> {
        let mut ids: Vec<TransferId> = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|t| !is_terminal_transfer_state(t.state))
            .map(|t| t.id)
            .collect();
        for task in self.service.list_tasks() {
            if !is_terminal_transfer_state(task.state) && !ids.contains(&task.id) {
                ids.push(task.id);
            }
        }
        for id in ids {
            let _ = self.cancel_transfer(id);
        }
        Ok(())
    }

    /// 返回关联的应用层 `FileTransferService` 句柄。
    pub(crate) fn file_service(&self) -> &Arc<FileTransferService> {
        &self.service
    }
}

/// 判断文件传输状态是否已处于不可逆终态。
pub(crate) fn is_terminal_transfer_state(state: TransferState) -> bool {
    matches!(
        state,
        TransferState::Completed | TransferState::Cancelled | TransferState::Failed
    )
}
