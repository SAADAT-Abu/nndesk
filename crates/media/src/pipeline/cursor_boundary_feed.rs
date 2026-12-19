//! 光标表示边界的同步无损 FIFO：编码帧入队前发布，视频桥接收后即可同步排空。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
};

use nndesk_domain::CursorCaptureMode;
use tokio::sync::Notify;

/// 单个已编码帧对应的光标表示迁移边界。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorCaptureBoundary {
    /// 平台已应用配置的单调 epoch，也是陈旧编码产物的 fenced 标识。
    pub revision: u64,
    /// 后端确认并实际应用的形态，可能不同于控制面请求值。
    pub capture_mode: CursorCaptureMode,
    /// 该形态首个允许呈现的真实 runner 编码帧序号（从 1 开始）。
    pub first_runner_frame_seq: u64,
}

const BOUNDARY_QUEUE_CAP: usize = 128;

#[derive(Debug)]
struct CursorBoundaryQueue {
    fifo: VecDeque<CursorCaptureBoundary>,
    latest: CursorCaptureBoundary,
    publication_seq: u64,
}

fn lock_queue(queue: &Arc<Mutex<CursorBoundaryQueue>>) -> MutexGuard<'_, CursorBoundaryQueue> {
    queue.lock().unwrap_or_else(|p| p.into_inner())
}

/// 同步无损边界读取端；克隆共享同一 FIFO，不会像 watch 一样折叠中间迁移。
#[derive(Clone)]
pub struct CursorBoundaryFeed {
    queue: Arc<Mutex<CursorBoundaryQueue>>,
    notify: Arc<Notify>,
}

/// 边界写入端；`send_boundary` 在调用方线程同步完成 FIFO 推入和唤醒。
#[derive(Clone)]
pub struct CursorBoundaryFeedSender {
    queue: Arc<Mutex<CursorBoundaryQueue>>,
    notify: Arc<Notify>,
}

impl CursorBoundaryFeed {
    /// 创建一对共享队列端点；`initial` 只作为 latest，不占用迁移 FIFO 槽位。
    pub fn new_pair(initial: CursorCaptureBoundary) -> (CursorBoundaryFeedSender, Self) {
        let queue = Arc::new(Mutex::new(CursorBoundaryQueue {
            fifo: VecDeque::new(),
            latest: initial,
            publication_seq: 0,
        }));
        let notify = Arc::new(Notify::new());
        (
            CursorBoundaryFeedSender {
                queue: Arc::clone(&queue),
                notify: Arc::clone(&notify),
            },
            Self { queue, notify },
        )
    }

    /// 同步弹出所有 `first_runner_frame_seq <= runner_frame_seq` 的边界，严格保持发布顺序。
    pub fn drain_up_to(&self, runner_frame_seq: u64) -> Vec<CursorCaptureBoundary> {
        let mut queue = lock_queue(&self.queue);
        let mut drained = Vec::new();
        let mut remaining = VecDeque::with_capacity(queue.fifo.len());
        for boundary in queue.fifo.drain(..) {
            if boundary.first_runner_frame_seq <= runner_frame_seq {
                drained.push(boundary);
            } else {
                remaining.push_back(boundary);
            }
        }
        queue.fifo = remaining;
        drained
    }

    /// 非破坏性读取所有序号不超过指定帧的边界，保持与 `drain_up_to` 相同的 FIFO 顺序。
    pub fn peek_up_to(&self, runner_frame_seq: u64) -> Vec<CursorCaptureBoundary> {
        lock_queue(&self.queue)
            .fifo
            .iter()
            .filter(|boundary| boundary.first_runner_frame_seq <= runner_frame_seq)
            .copied()
            .collect()
    }

    /// 把传输取消后未转发的边界按原顺序恢复到队首；恢复项优先保留，超限时从队尾截断。
    /// 这不是新边界发布，因此不修改 `latest()`，但会唤醒等待方重新检查队列。
    pub fn requeue_front(&self, boundaries: Vec<CursorCaptureBoundary>) {
        if boundaries.is_empty() {
            return;
        }
        {
            let mut queue = lock_queue(&self.queue);
            for boundary in boundaries.into_iter().rev() {
                queue.fifo.push_front(boundary);
            }
            queue.fifo.truncate(BOUNDARY_QUEUE_CAP);
            queue.publication_seq = queue.publication_seq.saturating_add(1);
        }
        self.notify.notify_waiters();
    }

    /// 返回最近一次同步发布的边界；平台已应用但尚未编码的迁移不会提前修改它。
    pub fn latest(&self) -> CursorCaptureBoundary {
        lock_queue(&self.queue).latest
    }

    /// 等待下一次发布唤醒；唤醒可合并，返回后必须用 `drain_up_to` 获取无损序列。
    pub async fn notified(&self) {
        let observed_seq = lock_queue(&self.queue).publication_seq;
        let notified = self.notify.notified();
        tokio::pin!(notified);
        // 先注册 waiter 再复核序号，notify_waiters 不留旧 permit，也不会丢失并发发布。
        notified.as_mut().enable();
        if lock_queue(&self.queue).publication_seq != observed_seq {
            return;
        }
        notified.await;
    }
}

impl CursorBoundaryFeedSender {
    /// 同步追加边界；仅在病理性积压超过 128 条时丢弃最旧项，最新状态始终保留。
    pub fn send_boundary(&self, boundary: CursorCaptureBoundary) {
        {
            let mut queue = lock_queue(&self.queue);
            if queue.fifo.len() >= BOUNDARY_QUEUE_CAP {
                queue.fifo.pop_front();
            }
            queue.fifo.push_back(boundary);
            queue.latest = boundary;
            queue.publication_seq = queue.publication_seq.saturating_add(1);
        }
        self.notify.notify_waiters();
    }

    /// 启动握手前重置为后端真实初始形态，不制造运行期迁移。
    pub(crate) fn reset_latest(&self, initial: CursorCaptureBoundary) {
        let mut queue = lock_queue(&self.queue);
        queue.fifo.clear();
        queue.latest = initial;
        queue.publication_seq = 0;
    }

    /// 克隆共享读取端，供 `HostMediaRunner` 在构造后分发给 Worker 3。
    pub(crate) fn feed(&self) -> CursorBoundaryFeed {
        CursorBoundaryFeed {
            queue: Arc::clone(&self.queue),
            notify: Arc::clone(&self.notify),
        }
    }
}
