//! 文件传输任务内存状态变更、终态收敛、吞吐率定格与失败重试查询辅助模块（`transfer_manager` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use chrono::Utc;
use nndesk_application::AppError;
use nndesk_domain::{DeviceId, TransferId, TransferState, TransferTask, TransportPathKind};

use super::{RetryTarget, TransferManager, is_terminal_transfer_state};

impl TransferManager {
    /// 当延迟建链完成后同步更新预注册任务的对端 `endpoint_id` 与真实 `TransportPathKind`。
    pub(crate) fn update_task_runtime_routing(
        &self,
        id: TransferId,
        endpoint_id: &str,
        path_kind: TransportPathKind,
    ) {
        if let Some(meta) = self
            .meta
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_mut(&id)
        {
            meta.endpoint_id = endpoint_id.to_owned();
            meta.path_kind = path_kind;
            meta.started_at = Instant::now();
        }
    }

    /// 更新或写入一条流式任务的内存快照并唤醒 UI 增量刷新。
    pub(crate) fn store_streaming_task(&self, task: TransferTask) {
        self.streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(task.id, task);
        self.notify_progress_changed();
    }

    /// 从内存表与元数据中移除指定占位任务。
    pub(crate) fn remove_streaming_task(&self, id: TransferId) {
        self.streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        self.meta
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        self.notify_progress_changed();
    }

    /// 将指定非终态任务标记为失败并保留可读错误说明。
    pub(crate) fn mark_streaming_failed(&self, id: TransferId, reason: String) {
        let mut guard = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(task) = guard.get_mut(&id)
            && !is_terminal_transfer_state(task.state)
        {
            let _ = task.mark_failed(reason, Utc::now());
        }
        drop(guard);
        self.notify_progress_changed();
    }

    /// 根据流式传输返回的 `AppError` 兜底收敛仍处于非终态的任务。
    pub(crate) fn finish_streaming_with_error(&self, id: TransferId, err: &AppError) {
        let mut guard = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(task) = guard.get_mut(&id)
            && !is_terminal_transfer_state(task.state)
        {
            if matches!(err, AppError::Cancelled(_)) {
                let _ = task.transition_to(TransferState::Cancelled, Utc::now());
            } else {
                let _ = task.mark_failed(err.to_string(), Utc::now());
            }
        }
        drop(guard);
        self.notify_progress_changed();
    }

    /// 传输结束时定格任务最终平均吞吐率。
    pub(crate) fn freeze_throughput(
        &self,
        recorded_id: Arc<Mutex<Option<TransferId>>>,
        started_at: Instant,
        ok_bytes: Option<u64>,
    ) {
        if let Some(tid) = *recorded_id.lock().unwrap_or_else(|p| p.into_inner()) {
            let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
            let final_bytes = ok_bytes.unwrap_or_else(|| {
                self.streaming_tasks
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&tid)
                    .map(|t| t.transferred_bytes)
                    .unwrap_or(0)
            });
            if let Some(entry) = self
                .meta
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_mut(&tid)
            {
                entry.finished_throughput_bps = Some((final_bytes as f64 / elapsed) as u64);
            }
            self.notify_progress_changed();
        }
    }

    /// 清理全部已进入终态的历史传输任务记录。
    pub fn clear_finished(&self) -> Result<(), String> {
        let removed_ids: Vec<TransferId> = {
            let mut guard = self
                .streaming_tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let finished: Vec<TransferId> = guard
                .values()
                .filter(|t| is_terminal_transfer_state(t.state))
                .map(|t| t.id)
                .collect();
            for id in &finished {
                guard.remove(id);
            }
            finished
        };
        if !removed_ids.is_empty() {
            let mut meta_guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
            for id in removed_ids {
                meta_guard.remove(&id);
            }
        }
        let mut cleared = self
            .cleared_service_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for task in self.file_service().list_tasks() {
            if is_terminal_transfer_state(task.state) {
                cleared.insert(task.id);
            }
        }
        drop(cleared);
        self.notify_progress_changed();
        Ok(())
    }

    /// 查询可重试失败/取消任务对应的目标端点、设备 ID 与本地文件路径（向后兼容旧签名）。
    pub fn retry_target(
        &self,
        transfer_id: TransferId,
    ) -> Result<(Option<DeviceId>, String, String), String> {
        let target = self.retry_meta(transfer_id)?;
        Ok((target.device_id, target.endpoint_id, target.local_path))
    }

    /// 查询可重试失败/取消任务的完整双向重试目标信息。
    pub fn retry_meta(&self, transfer_id: TransferId) -> Result<RetryTarget, String> {
        let task = self
            .streaming_tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&transfer_id)
            .cloned()
            .or_else(|| self.file_service().get_task(transfer_id))
            .ok_or_else(|| "No file transfer task to retry found".to_owned())?;
        if !matches!(task.state, TransferState::Failed | TransferState::Cancelled) {
            return Err("Only failed or cancelled file transfer tasks can be retried".to_owned());
        }
        let guard = self.meta.lock().unwrap_or_else(|p| p.into_inner());
        let meta = guard
            .get(&transfer_id)
            .ok_or_else(|| "This task is missing its original path and peer session info. Please select the files again".to_owned())?;
        Ok(RetryTarget {
            direction: meta.direction,
            device_id: meta.device_id,
            endpoint_id: meta.endpoint_id.clone(),
            local_path: meta.local_path.clone(),
            remote_path: meta.remote_path.clone(),
            target_dir: meta.target_dir.clone(),
        })
    }
}
