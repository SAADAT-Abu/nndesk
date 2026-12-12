//! Plane 2 按 `display_id` 独立分槽的视频发送枢纽（集成多订阅者 `VideoDisplayBackpressureHub`）。
//!
//! 每个 `display_id` 拥有独立待发队列、独立发送协程（独立 GoP Uni-Stream、`draining_gop` 与 IDR 需求状态机）、
//! 独立背压槽位句柄及按屏 `DisplayIdrNeededCallback`；退订屏幕时回收其整个槽位。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex, RwLock as StdRwLock,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::multiplexer_sidecar::MediaRoute;
use nndesk_application::ports::transport::VideoSendBackpressureToken;
use tokio::{runtime::Handle, sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::debug;

pub use crate::video_backpressure_hub::{
    DisplaySlotBackpressureHandle, VideoDisplayBackpressureHub,
};
use crate::{
    video_gop_stream::SenderSlotHooks,
    video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig, VideoQueueMetrics},
    video_sender::{IdrNeededCallback, run_video_sender_with_slot},
};

/// 按屏幕精确索要 IDR 的回调签名（参数为断链屏幕的 `display_id`）。
pub type DisplayIdrNeededCallback = Arc<dyn Fn(u16) + Send + Sync>;

/// 单连接最多同时维持的发送槽位数；超过时回收最久未入队的槽位，防止异常 `display_id` 泄漏协程。
pub const MAX_SEND_DISPLAY_SLOTS: usize = 16;
/// 屏幕槽位持续无新帧入队超过该时长即自动退役（覆盖切屏后旧 `display_id` 遗留的催促风暴）。
pub const DISPLAY_SLOT_IDLE_RETIRE: Duration = Duration::from_secs(5);

struct DisplaySendSlot {
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    skip_flag: Arc<AtomicBool>,
    bp_handle: Arc<DisplaySlotBackpressureHandle>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    last_enqueue_at: Instant,
}

/// 共享的 IDR 回调注册槽：显式按屏回调优先，未注册时回退旧版无参回调（保持旧组合根行为兼容）。
#[derive(Clone, Default)]
pub(crate) struct IdrCallbackSlots {
    pub(crate) legacy: Arc<StdRwLock<Option<IdrNeededCallback>>>,
    pub(crate) per_display: Arc<StdRwLock<Option<DisplayIdrNeededCallback>>>,
}

impl IdrCallbackSlots {
    /// 为指定屏幕派发一次 IDR 需求：优先调用按屏回调，否则回退旧版广播式回调。
    pub(crate) fn fire(&self, display_id: u16) {
        let per_display = self
            .per_display
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(cb) = per_display {
            cb(display_id);
            return;
        }
        let legacy = self
            .legacy
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(cb) = legacy {
            cb();
        }
    }
}

/// 按屏幕分槽的 Plane 2 发送枢纽：惰性为新 `display_id` 创建独立队列、背压槽位与发送协程。
pub(crate) struct VideoSendHub {
    conn: MediaRoute,
    config: VideoQueueConfig,
    runtime: Handle,
    shutdown: CancellationToken,
    callbacks: IdrCallbackSlots,
    backpressure_hub: StdRwLock<Arc<VideoDisplayBackpressureHub>>,
    active_slot_count: Arc<AtomicUsize>,
    target_bitrate_kbps: Arc<AtomicU32>,
    slots: StdMutex<HashMap<u16, DisplaySendSlot>>,
    retired_metrics: StdMutex<VideoQueueMetrics>,
    retired_tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl VideoSendHub {
    /// 创建空发送枢纽；必须在 Tokio 运行时上下文内调用以捕获 `Handle`。
    pub(crate) fn new(
        conn: MediaRoute,
        config: VideoQueueConfig,
        shutdown: CancellationToken,
        callbacks: IdrCallbackSlots,
    ) -> Self {
        Self {
            conn,
            config,
            runtime: Handle::current(),
            shutdown,
            callbacks,
            backpressure_hub: StdRwLock::new(VideoDisplayBackpressureHub::new()),
            active_slot_count: Arc::new(AtomicUsize::new(0)),
            target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
            slots: StdMutex::new(HashMap::new()),
            retired_metrics: StdMutex::new(VideoQueueMetrics::default()),
            retired_tasks: StdMutex::new(Vec::new()),
        }
    }

    /// 获取屏幕槽位表互斥锁（容忍中毒恢复以保障退出清理不崩溃）。
    fn lock_slots(&self) -> std::sync::MutexGuard<'_, HashMap<u16, DisplaySendSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 返回当前绑定的多订阅者背压聚合中心句柄。
    pub(crate) fn backpressure_hub(&self) -> Arc<VideoDisplayBackpressureHub> {
        self.backpressure_hub
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 绑定跨会话共享的 `VideoDisplayBackpressureHub`，并将当前所有活跃屏幕发送槽位无缝迁移过去。
    pub(crate) fn set_backpressure_hub(&self, hub: Arc<VideoDisplayBackpressureHub>) {
        *self
            .backpressure_hub
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::clone(&hub);
        for slot in self.lock_slots().values() {
            slot.bp_handle.rebind_hub(Arc::clone(&hub));
        }
    }

    /// 获取指定 `display_id` 的跨层编码背压令牌。
    pub(crate) fn backpressure_token(&self, display_id: u16) -> VideoSendBackpressureToken {
        self.backpressure_hub().token_for_display(display_id)
    }

    /// 同步更新本连接视频目标码率（kbps）：立即写入全部已存在活跃屏幕队列，并作为后续新建屏幕槽位的初始码率预算依据。
    /// 在槽位锁内发布连接总量，避免并发增删覆盖最新分配。
    pub(crate) fn set_target_bitrate_kbps(&self, bitrate_kbps: u32) {
        let slots = self.lock_slots();
        self.target_bitrate_kbps
            .store(bitrate_kbps, Ordering::Release);
        self.redistribute(&slots);
    }

    /// 增删槽位也会改变单屏预算，无需等待下一次 ABR 决策。
    fn redistribute(&self, slots: &HashMap<u16, DisplaySendSlot>) {
        self.active_slot_count.store(slots.len(), Ordering::Release);
        let bitrate_kbps =
            nndesk_domain::stream::display_bitrate_kbps(self.target_bitrate_kbps(), slots.len());
        for slot in slots.values() {
            slot.backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .update_target_bitrate(bitrate_kbps);
        }
    }

    /// 返回当前显式同步的目标码率（kbps，未显式设置时为 `0`，由发送协程按实时链路吞吐自动驱动）。
    pub(crate) fn target_bitrate_kbps(&self) -> u32 {
        self.target_bitrate_kbps.load(Ordering::Acquire)
    }

    /// 查询指定活跃屏幕槽位针对给定待发帧计算出的实时传输预算（槽位尚未创建时返回 `None`）。
    pub(crate) fn display_frame_budget(
        &self,
        display_id: u16,
        frame: &QueuedVideoFrame,
    ) -> Option<Duration> {
        self.lock_slots().get(&display_id).map(|slot| {
            slot.backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .frame_budget(frame)
        })
    }

    /// 为指定屏幕创建独立队列、背压句柄与发送协程（调用方已持有槽位锁）。
    /// 新槽位首次入队前统一分配份额，不预填连接总码率。
    fn spawn_slot(&self, display_id: u16, now: Instant) -> DisplaySendSlot {
        let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(self.config)));
        let video_notify = Arc::new(Notify::new());
        let preempt_notify = Arc::new(Notify::new());
        let skip_flag = Arc::new(AtomicBool::new(false));
        let bp_handle = Arc::new(self.backpressure_hub().register_subscriber(display_id));
        let cancel = self.shutdown.child_token();
        let callbacks = self.callbacks.clone();
        let hook: IdrNeededCallback = Arc::new(move || callbacks.fire(display_id));
        let hooks = SenderSlotHooks {
            shared_skip_flag: Arc::clone(&skip_flag),
            bp_handle: Some(Arc::clone(&bp_handle)),
            active_slot_count: Arc::clone(&self.active_slot_count),
            target_bitrate_kbps: Arc::clone(&self.target_bitrate_kbps),
        };
        let task = self.runtime.spawn(run_video_sender_with_slot(
            self.conn.clone(),
            Arc::clone(&backlog),
            Arc::clone(&video_notify),
            Arc::clone(&preempt_notify),
            hook,
            hooks,
            cancel.clone(),
        ));
        debug!(display_id, "Plane 2 为新屏幕创建独立发送槽位");
        DisplaySendSlot {
            backlog,
            video_notify,
            preempt_notify,
            skip_flag,
            bp_handle,
            cancel,
            task,
            last_enqueue_at: now,
        }
    }

    /// 退役一个槽位：取消其发送协程、同步递减活跃槽位计数并将指标并入退役累计。
    /// 槽数已在摘除时更新，异步回收不能重复扣减。
    fn retire_slot(&self, display_id: u16, slot: DisplaySendSlot) {
        slot.cancel.cancel();
        slot.video_notify.notify_waiters();
        slot.preempt_notify.notify_waiters();
        let metrics = slot
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .metrics();
        self.retired_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .accumulate(&metrics);
        let mut retired = self
            .retired_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        retired.retain(|handle| !handle.is_finished());
        retired.push(slot.task);
        debug!(display_id, "Plane 2 屏幕发送槽位已退役");
    }

    /// 将一帧推入其 `display_id` 专属队列、即时刷新背压水位并唤醒对应发送协程。
    /// 仅在拓扑变化时重算各槽预算，避免每帧锁住全部队列。
    pub(crate) fn enqueue(&self, frame: QueuedVideoFrame, is_keepalive: bool) -> Vec<u64> {
        let display_id = frame.header.display_id;
        let now = Instant::now();
        let mut retire: Vec<(u16, DisplaySendSlot)> = Vec::new();
        let evicted = {
            let mut slots = self.lock_slots();
            let idle: Vec<u16> = slots
                .iter()
                .filter(|(id, s)| {
                    **id != display_id
                        && now.saturating_duration_since(s.last_enqueue_at)
                            >= DISPLAY_SLOT_IDLE_RETIRE
                })
                .map(|(id, _)| *id)
                .collect();
            for id in idle {
                if let Some(slot) = slots.remove(&id) {
                    retire.push((id, slot));
                }
            }
            if !slots.contains_key(&display_id) && slots.len() >= MAX_SEND_DISPLAY_SLOTS {
                let lru = slots
                    .iter()
                    .min_by_key(|(_, s)| s.last_enqueue_at)
                    .map(|(id, _)| *id);
                if let Some(id) = lru
                    && let Some(slot) = slots.remove(&id)
                {
                    retire.push((id, slot));
                }
            }
            if let std::collections::hash_map::Entry::Vacant(entry) = slots.entry(display_id) {
                entry.insert(self.spawn_slot(display_id, now));
                self.redistribute(&slots);
            } else if !retire.is_empty() {
                self.redistribute(&slots);
            }
            let slot = slots.get_mut(&display_id).expect("发送槽已注册");
            slot.last_enqueue_at = now;
            let (evicted, should_preempt, oldest_lag) = {
                let mut backlog = slot
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let evicted = backlog.push_with_kind(frame, is_keepalive, now);
                (
                    evicted,
                    backlog.should_preempt_in_flight(false),
                    backlog.oldest_pending_lag(now),
                )
            };
            slot.bp_handle.report_lag(oldest_lag);
            if should_preempt {
                slot.preempt_notify.notify_waiters();
            }
            slot.video_notify.notify_one();
            evicted
        };
        for (id, slot) in retire {
            self.retire_slot(id, slot);
        }
        evicted
    }

    /// 退订屏幕时立即回收其发送槽位（幂等）；返回是否命中已存在槽位。
    /// 先归还被退订屏幕的份额，再在锁外停止发送任务。
    pub(crate) fn release_display(&self, display_id: u16) -> bool {
        let mut slots = self.lock_slots();
        let removed = slots.remove(&display_id);
        match removed {
            Some(slot) => {
                self.redistribute(&slots);
                drop(slots);
                self.retire_slot(display_id, slot);
                true
            }
            None => false,
        }
    }

    /// 返回当前处于“跳过 P 帧等待 IDR”状态的屏幕列表。
    pub(crate) fn skipping_displays(&self) -> Vec<u16> {
        let slots = self.lock_slots();
        let mut ids: Vec<u16> = slots
            .iter()
            .filter(|(_, s)| s.skip_flag.load(Ordering::Acquire))
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// 唤醒全部发送协程。
    pub(crate) fn wake_all(&self) {
        for slot in self.lock_slots().values() {
            slot.video_notify.notify_one();
        }
    }

    /// 返回当前活跃发送槽位的屏幕列表（升序）。
    pub(crate) fn active_displays(&self) -> Vec<u16> {
        let mut ids: Vec<u16> = self.lock_slots().keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// 返回指定屏幕槽位的指标快照（不存在时为 `None`）。
    pub(crate) fn display_metrics(&self, display_id: u16) -> Option<VideoQueueMetrics> {
        self.lock_slots().get(&display_id).map(|slot| {
            slot.backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .metrics()
        })
    }

    /// 聚合全部活跃槽位与已退役槽位的累计指标，得到连接级单调发送指标。
    pub(crate) fn aggregate_metrics(&self) -> VideoQueueMetrics {
        let mut total = *self
            .retired_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for slot in self.lock_slots().values() {
            let metrics = slot
                .backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .metrics();
            total.accumulate(&metrics);
        }
        total
    }

    /// 关闭时取出全部发送协程句柄并清零活跃计数。
    pub(crate) fn drain_tasks(&self) -> Vec<JoinHandle<()>> {
        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        for (_, slot) in self.lock_slots().drain() {
            slot.cancel.cancel();
            slot.video_notify.notify_waiters();
            slot.preempt_notify.notify_waiters();
            handles.push(slot.task);
        }
        self.active_slot_count.store(0, Ordering::Release);
        handles.extend(
            self.retired_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .drain(..),
        );
        handles
    }

    /// `Drop` 兜底：直接中止全部发送协程，防止上层丢弃连接对象时泄漏任务。
    pub(crate) fn abort_all(&self) {
        for handle in self.drain_tasks() {
            handle.abort();
        }
    }
}
