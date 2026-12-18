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
use nndesk_domain::stream::DisplayBudgetAssignment;
use tokio::{
    runtime::Handle,
    sync::{Notify, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

pub use crate::video_backpressure_hub::{
    DisplaySlotBackpressureHandle, VideoDisplayBackpressureHub,
};
use crate::{
    video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig, VideoQueueMetrics},
    video_sender::{
        BudgetPauseState, IdrNeededCallback, SenderSlotHooks, run_video_sender_with_slot,
    },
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
    /// 是否被统一显示预算暂停；枢纽入队与空闲退役都读取该标志，发送协程无新帧可处理。
    budget_paused: AtomicBool,
    /// 向发送协程发布单调暂停状态，generation 使 watch 合并后的快速暂停恢复仍可被检测。
    budget_pause_tx: watch::Sender<BudgetPauseState>,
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
    /// 权威快照中的真实主屏；尚未接入快照时才回退为已注册槽位中的最小 ID。
    primary_display_id: StdMutex<Option<u16>>,
    /// 编码端本轮重配产生的权威拓扑；存在时禁止发送端另行推算主屏和暂停集合。
    authoritative_budget: StdMutex<Option<nndesk_domain::stream::DisplayBudgetAssignment>>,
    slots: StdMutex<HashMap<u16, DisplaySendSlot>>,
    retired_metrics: StdMutex<VideoQueueMetrics>,
    retired_tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl VideoSendHub {
    /// 创建空发送枢纽；必须在 Tokio 运行时上下文内调用以捕获 `Handle`。
    /// 权威快照初始为 `None`，仅为尚未接入宿主的旧调用保留兜底；首次重配后统一切换到权威拓扑。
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
            primary_display_id: StdMutex::new(None),
            authoritative_budget: StdMutex::new(None),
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

    /// 同步更新本连接视频目标码率（kbps），并作为后续新建屏幕槽位的预算依据。
    /// 权威快照存在时槽位仍按该快照执行，避免旧兜底逻辑反向覆盖编码端拓扑。
    /// 在槽位锁内发布连接总量，避免并发增删覆盖最新分配。
    pub(crate) fn set_target_bitrate_kbps(&self, bitrate_kbps: u32) {
        let slots = self.lock_slots();
        self.target_bitrate_kbps
            .store(bitrate_kbps, Ordering::Release);
        self.redistribute(&slots);
    }

    /// 接入编码端本轮权威分配，并在槽位锁内同步连接总量、真实主屏及全部既有槽位。
    ///
    /// 锁顺序固定为 `slots → authoritative_budget / primary_display_id`；发布守卫在进入
    /// `redistribute` 前释放，避免同一线程重复锁死，同时槽位锁阻止新槽位穿过本次快照。
    pub(crate) fn apply_display_budget(&self, assignment: &DisplayBudgetAssignment) {
        let slots = self.lock_slots();
        *self
            .authoritative_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(assignment.clone());
        self.target_bitrate_kbps
            .store(assignment.total_bitrate_kbps, Ordering::Release);
        *self
            .primary_display_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(assignment.primary_display_id);
        self.redistribute(&slots);
    }

    /// 按权威快照计算单个槽位的暂停状态与码率，只有 `active_display_ids` 成员允许发送。
    ///
    /// 设计约束：`paused_display_ids` 只是编码端的原因列表，不能作为发送放行白名单；
    /// 快照外未登记槽位必须保持暂停，直到后续权威快照显式接纳，避免绕过活动屏预算上限。
    fn authoritative_slot_budget(
        assignment: &DisplayBudgetAssignment,
        display_id: u16,
    ) -> (bool, u32) {
        let paused = !assignment.active_display_ids.contains(&display_id);
        let bitrate_kbps = if paused {
            0
        } else if display_id == assignment.primary_display_id {
            assignment.primary_bitrate_kbps
        } else {
            assignment.secondary_bitrate_kbps
        };
        (paused, bitrate_kbps)
    }

    /// 统一落地单槽预算，复用单调 watch 发布、paused 积压清理及背压归零，防止两条分配路径漂移。
    ///
    /// 锁序约束：暂停先清队列并锁定水印；恢复先在 backlog 锁内武装参考链，再释放 atomic 并发布
    /// watch。发送协程被唤醒后仍需该锁，因此不可能读到尚未武装的恢复队列。
    fn apply_slot_budget(slot: &DisplaySendSlot, paused: bool, bitrate_kbps: u32) {
        let was_paused = slot.budget_paused.load(Ordering::Acquire);
        // 槽位锁串行化所有发布方，先计算本次状态，确保队列归属与 watch 发布使用同一 generation。
        let current_state = *slot.budget_pause_tx.borrow();
        let next_state = current_state.transition(paused);
        let mut backlog = slot
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if paused && !was_paused {
            backlog.on_hub_budget_pause(next_state.generation);
        } else if was_paused && !paused {
            backlog.on_hub_budget_resume(next_state.generation);
        }
        backlog.update_target_bitrate(bitrate_kbps);
        if was_paused != paused {
            slot.budget_paused.store(paused, Ordering::Release);
            slot.budget_pause_tx.send_if_modified(|current| {
                if *current == next_state {
                    false
                } else {
                    *current = next_state;
                    true
                }
            });
        }
        drop(backlog);
        if paused && !was_paused {
            slot.bp_handle.report_lag(Duration::ZERO);
        }
    }

    /// 增删槽位也会改变单屏预算，无需等待下一次 ABR 决策。
    ///
    /// 设计原因：权威快照存在时严格消费编码端的 `active_display_ids` 白名单，暂停原因列表不参与放行；
    /// 只有独立测试等尚未接入宿主的旧调用才保留 `plan_display_budgets` 兜底。暂停槽位在切换瞬间
    /// 清空旧积压并拒绝后续入队，恢复后先固定历史水印，再由宿主 IDR 重建参考链。
    fn redistribute(&self, slots: &HashMap<u16, DisplaySendSlot>) {
        let authoritative = self
            .authoritative_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(assignment) = authoritative {
            self.active_slot_count.store(
                assignment.active_display_ids.len().max(1),
                Ordering::Release,
            );
            for (&display_id, slot) in slots {
                let (paused, bitrate_kbps) =
                    Self::authoritative_slot_budget(&assignment, display_id);
                Self::apply_slot_budget(slot, paused, bitrate_kbps);
            }
            return;
        }
        if slots.is_empty() {
            self.active_slot_count.store(0, Ordering::Release);
            return;
        }
        let mut ordered: Vec<_> = slots.iter().collect();
        let mut primary_guard = self
            .primary_display_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let fallback_primary = slots.keys().min().copied().unwrap_or(0);
        let primary_display_id = (*primary_guard)
            .filter(|display_id| slots.contains_key(display_id))
            .unwrap_or(fallback_primary);
        *primary_guard = Some(primary_display_id);
        drop(primary_guard);
        ordered.sort_by_key(|(display_id, _)| (**display_id != primary_display_id, **display_id));
        let plan = nndesk_domain::stream::plan_display_budgets(
            self.target_bitrate_kbps(),
            slots.len(),
            60,
        );
        self.active_slot_count
            .store(plan.active_stream_count(), Ordering::Release);
        for (index, (_, slot)) in ordered.into_iter().enumerate() {
            let paused = index > plan.active_secondary_count;
            let bitrate_kbps = if paused {
                0
            } else if index == 0 {
                plan.primary_bitrate_kbps
            } else {
                plan.secondary_bitrate_kbps
            };
            Self::apply_slot_budget(slot, paused, bitrate_kbps);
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
    /// 新建槽位先继承已有权威快照，暂停首帧使用 generation=1，后续恢复保持代次，再由调用方统一重分配。
    fn spawn_slot(&self, display_id: u16, now: Instant) -> DisplaySendSlot {
        // 槽位锁已阻止权威快照并发替换，因此新建协程从第一帧起就继承同一份暂停状态。
        let initial_budget = self
            .authoritative_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .as_ref()
            .map(|assignment| Self::authoritative_slot_budget(assignment, display_id));
        let mut initial_backlog = VideoFrameBacklog::new(self.config);
        if let Some((_, bitrate_kbps)) = initial_budget {
            initial_backlog.update_target_bitrate(bitrate_kbps);
        }
        let backlog = Arc::new(StdMutex::new(initial_backlog));
        let video_notify = Arc::new(Notify::new());
        let preempt_notify = Arc::new(Notify::new());
        let skip_flag = Arc::new(AtomicBool::new(false));
        let bp_handle = Arc::new(self.backpressure_hub().register_subscriber(display_id));
        let cancel = self.shutdown.child_token();
        let initially_paused = initial_budget.is_some_and(|(paused, _)| paused);
        let initial_pause_state = BudgetPauseState {
            generation: if initially_paused { 1 } else { 0 },
            paused: initially_paused,
        };
        let (budget_pause_tx, budget_pause_rx) = watch::channel(initial_pause_state);
        let callbacks = self.callbacks.clone();
        let hook: IdrNeededCallback = Arc::new(move || callbacks.fire(display_id));
        let hooks = SenderSlotHooks {
            shared_skip_flag: Arc::clone(&skip_flag),
            bp_handle: Some(Arc::clone(&bp_handle)),
            active_slot_count: Arc::clone(&self.active_slot_count),
            target_bitrate_kbps: Arc::clone(&self.target_bitrate_kbps),
            budget_pause_rx,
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
            budget_paused: AtomicBool::new(initially_paused),
            budget_pause_tx,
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

    /// 路由代次切换后立即隔离全部活跃显示队列：淘汰旧 epoch 待发帧（含旧 IDR），
    /// 保留已经属于新 epoch 的帧，并解除旧首帧排空保护；在唤醒发送协程前调用，避免旧帧被送入新链路。
    pub(crate) fn reset_backlogs_for_epoch(&self, epoch: u64) {
        let slots = self.lock_slots();
        for slot in slots.values() {
            slot.backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .reset_for_route_epoch(epoch);
        }
    }

    /// 将一帧推入其 `display_id` 专属队列、即时刷新背压水位并唤醒对应发送协程。
    /// 预算 paused 槽位直接返回被丢弃帧序号，不入队也不唤醒发送协程；恢复后首帧由宿主强制为 IDR。
    /// 入队时读取当前路由代次并标记帧所属 epoch；与 switch 的队列重置形成双向兜底，
    /// 防止发布新路由与帧入队竞态把旧 epoch 帧留在新链路队列中。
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
                        && !s.budget_paused.load(Ordering::Acquire)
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
                    .filter(|(_, slot)| !slot.budget_paused.load(Ordering::Acquire))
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
            if slot.budget_paused.load(Ordering::Acquire) {
                debug!(
                    display_id,
                    frame_seq = frame.header.frame_seq,
                    "Plane 2 预算 paused 槽位拒绝新帧入队"
                );
                vec![frame.header.frame_seq]
            } else {
                let (evicted, should_preempt, oldest_lag) = {
                    let mut backlog = slot
                        .backlog
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let route_epoch = self.conn.epoch();
                    let evicted = backlog.push_for_epoch(frame, is_keepalive, route_epoch, now);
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
            }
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
