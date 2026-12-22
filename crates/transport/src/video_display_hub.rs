//! Plane 2 video send hub with separate slots per `display_id` (integrating the multi-subscriber
//! `VideoDisplayBackpressureHub`).
//!
//! Each `display_id` has its own pending queue, its own send task (its own GoP Uni-Stream,
//! `draining_gop` and IDR demand state machine),
//! its own backpressure slot handle and per-display `DisplayIdrNeededCallback`; unsubscribing a
//! display reclaims its whole slot.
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

/// Signature of the callback requesting IDR precisely per display (the argument is the `display_id`
/// of the broken display).
pub type DisplayIdrNeededCallback = Arc<dyn Fn(u16) + Send + Sync>;

/// Maximum send slots a single connection keeps at once; beyond it the slot least recently enqueued
/// is reclaimed, so abnormal `display_id`s cannot leak tasks.
pub const MAX_SEND_DISPLAY_SLOTS: usize = 16;
/// A display slot retires automatically when no new frame is enqueued for longer than this
/// (covering nag storms left by an old `display_id` after a display switch).
pub const DISPLAY_SLOT_IDLE_RETIRE: Duration = Duration::from_secs(5);

struct DisplaySendSlot {
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    skip_flag: Arc<AtomicBool>,
    /// Whether it is paused by the unified display budget; both hub enqueue and idle retirement
    /// read this flag, and the send task has no new frames to process.
    budget_paused: AtomicBool,
    /// Publishes a monotonic pause state to the send task; the generation lets a fast pause/resume
    /// still be detected after watch coalescing.
    budget_pause_tx: watch::Sender<BudgetPauseState>,
    bp_handle: Arc<DisplaySlotBackpressureHandle>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    last_enqueue_at: Instant,
}

/// Shared IDR callback registration slot: an explicit per-display callback takes priority, falling
/// back to the legacy parameterless callback when not registered (keeping old composition root
/// behaviour compatible).
#[derive(Clone, Default)]
pub(crate) struct IdrCallbackSlots {
    pub(crate) legacy: Arc<StdRwLock<Option<IdrNeededCallback>>>,
    pub(crate) per_display: Arc<StdRwLock<Option<DisplayIdrNeededCallback>>>,
}

impl IdrCallbackSlots {
    /// Dispatches one IDR demand for a display: calls the per-display callback first, otherwise
    /// falls back to the legacy broadcast callback.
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

/// Plane 2 send hub slotted per display: lazily creates a separate queue, backpressure slot and
/// send task for each new `display_id`.
pub(crate) struct VideoSendHub {
    conn: MediaRoute,
    config: VideoQueueConfig,
    runtime: Handle,
    shutdown: CancellationToken,
    callbacks: IdrCallbackSlots,
    backpressure_hub: StdRwLock<Arc<VideoDisplayBackpressureHub>>,
    active_slot_count: Arc<AtomicUsize>,
    target_bitrate_kbps: Arc<AtomicU32>,
    /// The real primary display from the authoritative snapshot; falls back to the smallest ID
    /// among registered slots only before a snapshot arrives.
    primary_display_id: StdMutex<Option<u16>>,
    /// Authoritative topology produced by the encoder's reconfiguration this round; while present,
    /// the sender must not infer the primary display or pause set on its own.
    authoritative_budget: StdMutex<Option<nndesk_domain::stream::DisplayBudgetAssignment>>,
    slots: StdMutex<HashMap<u16, DisplaySendSlot>>,
    retired_metrics: StdMutex<VideoQueueMetrics>,
    retired_tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl VideoSendHub {
    /// Creates an empty send hub; must be called inside a Tokio runtime context to capture the
    /// `Handle`.
    /// The authoritative snapshot starts as `None`, a fallback kept only for old calls not yet
    /// wired to the host; after the first reconfiguration everything switches to the authoritative
    /// topology.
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

    /// Acquires the display slot table mutex (tolerating poison recovery so exit cleanup does not
    /// crash).
    fn lock_slots(&self) -> std::sync::MutexGuard<'_, HashMap<u16, DisplaySendSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Returns the currently bound multi-subscriber backpressure aggregation hub handle.
    pub(crate) fn backpressure_hub(&self) -> Arc<VideoDisplayBackpressureHub> {
        self.backpressure_hub
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Binds the cross-session shared `VideoDisplayBackpressureHub`, seamlessly moving every
    /// current active display send slot over to it.
    pub(crate) fn set_backpressure_hub(&self, hub: Arc<VideoDisplayBackpressureHub>) {
        *self
            .backpressure_hub
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::clone(&hub);
        for slot in self.lock_slots().values() {
            slot.bp_handle.rebind_hub(Arc::clone(&hub));
        }
    }

    /// Gets the cross-layer encode backpressure token of a given `display_id`.
    pub(crate) fn backpressure_token(&self, display_id: u16) -> VideoSendBackpressureToken {
        self.backpressure_hub().token_for_display(display_id)
    }

    /// Synchronously updates this connection's target video bitrate (kbps), also used as the budget
    /// basis for display slots created later.
    /// While the authoritative snapshot exists, slots still follow it, so the old fallback logic
    /// cannot override the encoder's topology in reverse.
    /// The connection total is published inside the slot lock, so concurrent adds/removes cannot
    /// overwrite the latest allocation.
    pub(crate) fn set_target_bitrate_kbps(&self, bitrate_kbps: u32) {
        let slots = self.lock_slots();
        self.target_bitrate_kbps
            .store(bitrate_kbps, Ordering::Release);
        self.redistribute(&slots);
    }

    /// Accepts the encoder's authoritative allocation for this round, syncing the connection total,
    /// the real primary display and every existing slot inside the slot lock.
    ///
    /// The lock order is fixed as `slots -> authoritative_budget / primary_display_id`; the publish
    /// guard is released before
    /// `redistribute`, avoiding the same thread deadlocking itself, while the slot lock stops new
    /// slots from slipping past this snapshot.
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

    /// Computes a single slot's pause state and bitrate from the authoritative snapshot; only
    /// members of `active_display_ids` may send.
    ///
    /// Design constraint: `paused_display_ids` is only the encoder's list of reasons and cannot be
    /// used as a send allowlist;
    /// unregistered slots outside the snapshot must stay paused until a later authoritative
    /// snapshot admits them explicitly, so the active display budget cap cannot be bypassed.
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

    /// Applies the per-slot budget uniformly, reusing monotonic watch publishing, paused backlog
    /// cleanup and backpressure reset, so the two allocation paths cannot drift.
    ///
    /// Lock order constraint: pausing clears the queue and locks the watermark first; resuming arms
    /// the reference chain inside the backlog lock first, then releases the atomic and publishes
    /// the watch. The woken send task still needs that lock, so it can never read a resume queue
    /// not yet armed.
    fn apply_slot_budget(slot: &DisplaySendSlot, paused: bool, bitrate_kbps: u32) {
        let was_paused = slot.budget_paused.load(Ordering::Acquire);
        // The slot lock serializes every publisher, computing this state first so queue ownership
        // and the watch publication use the same generation.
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

    /// Adding or removing slots also changes the per-display budget, without waiting for the next
    /// ABR decision.
    ///
    /// Design: while the authoritative snapshot exists, the encoder's `active_display_ids`
    /// allowlist is consumed strictly, and the pause reason list takes no part in admission;
    /// only old calls not yet wired to the host, such as standalone tests, keep the
    /// `plan_display_budgets` fallback. A paused slot clears its old backlog at the moment of the
    /// switch
    /// and refuses later enqueues; after resuming it first pins the historical watermark, then the
    /// host rebuilds the reference chain with an IDR.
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

    /// Returns the currently explicitly synced target bitrate (kbps; `0` when not set explicitly,
    /// in which case the send task drives it automatically from live link throughput).
    pub(crate) fn target_bitrate_kbps(&self) -> u32 {
        self.target_bitrate_kbps.load(Ordering::Acquire)
    }

    /// Queries the live transport budget a given active display slot computes for a given pending
    /// frame (`None` when the slot does not exist yet).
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

    /// Creates a separate queue, backpressure handle and send task for a display (the caller
    /// already holds the slot lock).
    /// New slots inherit the existing authoritative snapshot first; a paused first frame uses
    /// generation=1, later resumes keep the generation, and the caller then redistributes
    /// uniformly.
    fn spawn_slot(&self, display_id: u16, now: Instant) -> DisplaySendSlot {
        // The slot lock prevents concurrent replacement of the authoritative snapshot, so a new
        // task inherits the same pause state from its first frame.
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

    /// Retires a slot: cancels its send task, decrements the active slot count synchronously and
    /// folds its metrics into the retired totals.
    /// The slot count was already updated on removal, so async reclamation must not decrement it
    /// again.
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

    /// Immediately isolates every active display queue after a route generation switch: evicts
    /// pending frames of the old epoch (including old IDRs),
    /// keeps frames already belonging to the new epoch, and lifts the old first-frame drain
    /// protection; called before waking send tasks so old frames are not sent onto the new link.
    pub(crate) fn reset_backlogs_for_epoch(&self, epoch: u64) {
        let slots = self.lock_slots();
        for slot in slots.values() {
            slot.backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .reset_for_route_epoch(epoch);
        }
    }

    /// Pushes a frame into its `display_id`'s dedicated queue, refreshes the backpressure watermark
    /// immediately and wakes the matching send task.
    /// A budget-paused slot returns the dropped frame number directly, without enqueueing or waking
    /// the send task; after resuming the host forces the first frame to be an IDR.
    /// The current route generation is read at enqueue time to tag the frame's epoch; together with
    /// switch's queue reset this forms a two-way fallback,
    /// so a race between publishing the new route and enqueueing frames cannot leave old epoch
    /// frames in the new link's queue.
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

    /// Reclaims a display's send slot immediately when it is unsubscribed (idempotent); returns
    /// whether an existing slot was hit.
    /// Returns the unsubscribed display's share first, then stops the send task outside the lock.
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

    /// Returns the displays currently in the "skip P-frames waiting for IDR" state.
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

    /// Wakes every send task.
    pub(crate) fn wake_all(&self) {
        for slot in self.lock_slots().values() {
            slot.video_notify.notify_one();
        }
    }

    /// Returns the displays of the currently active send slots (ascending).
    pub(crate) fn active_displays(&self) -> Vec<u16> {
        let mut ids: Vec<u16> = self.lock_slots().keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Returns a metrics snapshot of a display slot (`None` when it does not exist).
    pub(crate) fn display_metrics(&self, display_id: u16) -> Option<VideoQueueMetrics> {
        self.lock_slots().get(&display_id).map(|slot| {
            slot.backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .metrics()
        })
    }

    /// Aggregates the cumulative metrics of every active and retired slot into connection-level
    /// monotonic send metrics.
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

    /// On close, takes every send task handle and resets the active count.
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

    /// `Drop` fallback: aborts every send task directly, so tasks do not leak when upper layers
    /// drop the connection object.
    pub(crate) fn abort_all(&self) {
        for handle in self.drain_tasks() {
            handle.abort();
        }
    }
}
