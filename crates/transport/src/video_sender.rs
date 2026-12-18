//! Plane 2 视频 GoP 保序 Uni-Stream 发送主循环、单槽 `draining_gop` 防 IDR 雪崩与跨层背压上报。
//!
//! 根因级保证：
//! - **严格区分流内写半截损坏与未入流 P 帧淘汰**：
//!   - `execute_guarded_video_write` 在帧写出中途超时/抢占（流已半帧损坏）→ 立即 `reset(0x1002)`；
//!   - 未入流 P 帧在队列满溢、过期或写前预算等待超时（流内既有 IDR 帧边界完整）→ 严禁立即 `reset` 误杀在途 4K IDR，
//!     将其迁入单槽 `draining_gop` 保活继续传完出画，同时置 `skip_deltas_until_idr = true` 请求下一帧 IDR；
//!   - 新 IDR 真正出队时裁决 `draining_gop`（未排空立即 `reset(0x1002)` 斩断旧重传，已排空 `finish()`），确保单屏在途流 `<= 1`。
//! - **首帧完整 IDR 排空保护**：首帧 IDR 写入后必须等其所在 GoP 流完全排空才确认交付；
//!   期间到达的冗余新 IDR 延迟/合并，绝不提前重置仍在慢速 Relay 上传输的首帧救命流。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::{Connection, VarInt};
use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    multiplexer_sidecar::{MediaRoute, RouteEpochOutcome, run_until_route_epoch},
    video_display_hub::DisplaySlotBackpressureHandle,
    video_gop_stream::{
        ActiveGopStream, DrainingGopAdjudication, DrainingGopSlot, GopBudgetWaitCtx,
        GopPacingSample, SenderSlotHooks as LegacySenderSlotHooks,
        confirm_first_idr_drain_if_complete, mark_mid_write_reset_in_backlog,
        mark_prewrite_drop_in_backlog, park_active_gop, report_backlog_lag,
        wait_for_gop_send_budget,
    },
    video_idr_demand::{resolve_video_pacing, wait_optional_delay},
    video_queue::{QueuedVideoFrame, VideoFrameBacklog},
    video_sender_recovery::{
        SenderDeferredOutcome, SenderFrameSelection, SenderRecoveryCoordinator,
    },
};

pub use crate::video_idr_demand::{
    IDR_CALLBACK_THROTTLE, IDR_STALL_REMINDER_INTERVAL, IdrNeededCallback, SenderIdrDemandState,
    VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write, in_flight_budget_for_link,
};

pub(crate) const VIDEO_KEYFRAME_PRIORITY: i32 = 50;
pub(crate) const VIDEO_DELTA_PRIORITY: i32 = 30;
pub const VIDEO_RESET_ERROR_CODE: u32 = 0x1002;
const FIRST_IDR_WAIT_POLL: Duration = Duration::from_millis(5);

/// 预算暂停的单调状态：暂停进入时递增 generation，恢复只清除 paused 而保留 generation。
///
/// 设计原因：watch 会合并快速连续变化，单独的 bool 可能让 `true → false` 完全不可见；
/// 单调代次确保发送协程即使只观察到最终的恢复值，也能识别并清理中间发生过的暂停。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BudgetPauseState {
    pub generation: u64,
    pub paused: bool,
}

impl BudgetPauseState {
    /// 按暂停边界规则计算下一状态：进入暂停递增代次，恢复保持代次不变。
    pub(crate) fn transition(self, next_paused: bool) -> Self {
        if self.paused == next_paused {
            return self;
        }
        Self {
            generation: if next_paused {
                self.generation.saturating_add(1)
            } else {
                self.generation
            },
            paused: next_paused,
        }
    }
}

/// 单屏幕发送协程钩子：在既有背压/码率共享状态外增加预算暂停 watch 接收端，
/// 使显示预算变化可以完整打断阻塞中的打开流、预算等待与帧写入。
pub(crate) struct SenderSlotHooks {
    pub(crate) shared_skip_flag: Arc<AtomicBool>,
    pub(crate) bp_handle: Option<Arc<DisplaySlotBackpressureHandle>>,
    pub(crate) active_slot_count: Arc<AtomicUsize>,
    pub(crate) target_bitrate_kbps: Arc<AtomicU32>,
    pub(crate) budget_pause_rx: watch::Receiver<BudgetPauseState>,
}

impl SenderSlotHooks {
    /// 从位于 GoP 流模块的旧版钩子适配预算暂停接收端，保留 `run_video_sender` 旧组合根入口；
    /// 调用方必须同时保活 watch 发送端，未关心暂停的场景可使用 generation=0 的常闭通道。
    fn from_legacy(
        legacy: LegacySenderSlotHooks,
        budget_pause_rx: watch::Receiver<BudgetPauseState>,
    ) -> Self {
        Self {
            shared_skip_flag: legacy.shared_skip_flag,
            bp_handle: legacy.bp_handle,
            active_slot_count: legacy.active_slot_count,
            target_bitrate_kbps: legacy.target_bitrate_kbps,
            budget_pause_rx,
        }
    }
}

/// 后台 Plane 2 视频帧 GoP 保序发送循环（支持外部注入无耦合 `on_idr_needed` 自愈回调）。
/// 内部暂停通道使用 generation=0 的常闭状态，保持没有 hub 的旧调用行为不变。
pub async fn run_video_sender(
    conn: Connection,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    on_idr_needed: IdrNeededCallback,
    shutdown: CancellationToken,
) {
    let legacy_hooks = LegacySenderSlotHooks {
        shared_skip_flag: Arc::new(AtomicBool::new(false)),
        bp_handle: None,
        active_slot_count: Arc::new(AtomicUsize::new(1)),
        target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
    };
    let (_budget_pause_tx, budget_pause_rx) = watch::channel(BudgetPauseState::default());
    let hooks = SenderSlotHooks::from_legacy(legacy_hooks, budget_pause_rx);
    run_video_sender_with_slot(
        MediaRoute::new(conn),
        backlog,
        video_notify,
        preempt_notify,
        on_idr_needed,
        hooks,
        shutdown,
    )
    .await;
}

/// 发送操作被路由代次或预算暂停打断后的统一结果，保留原操作完成值供既有发送状态机继续处理。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SenderOperationOutcome<T> {
    Completed(T),
    RouteChanged,
    BudgetPaused,
}

/// 等待预算暂停或 generation 前进：常闭且代次未变的通道必须保持 Pending，
/// 避免旧版单元测试使用默认 state 时因发送端 dropped 而空转。
async fn wait_for_budget_pause(
    budget_pause_rx: &mut watch::Receiver<BudgetPauseState>,
    last_pause_generation: u64,
) {
    loop {
        let state = *budget_pause_rx.borrow_and_update();
        if state.paused || state.generation != last_pause_generation {
            return;
        }
        if budget_pause_rx.is_closed() {
            std::future::pending::<()>().await;
        }
        let _ = budget_pause_rx.changed().await;
    }
}

/// 暂停清理后等待恢复：返回最新恢复状态；取消或通道关闭时返回 `None`。
/// 调用方必须比较 generation，若等待期间又发生新暂停，应先回主循环顶部清理最新代次。
async fn wait_for_budget_resume(
    budget_pause_rx: &mut watch::Receiver<BudgetPauseState>,
    shutdown: &CancellationToken,
) -> Option<BudgetPauseState> {
    loop {
        let state = *budget_pause_rx.borrow_and_update();
        if !state.paused {
            return Some(state);
        }
        tokio::select! {
            _ = shutdown.cancelled() => return None,
            result = budget_pause_rx.changed() => {
                if result.is_err() {
                    return None;
                }
            }
        }
    }
}

/// 统一竞争路由代次变化与预算暂停，任何一个先发生都立即丢弃阻塞操作并回到主循环顶部处理。
/// generation 比较覆盖 watch 合并后的 `暂停 → 恢复`，避免最终 paused=false 漏掉清理。
async fn run_until_sender_interrupt<T, F>(
    route: &MediaRoute,
    known_epoch: u64,
    budget_pause_rx: &mut watch::Receiver<BudgetPauseState>,
    last_pause_generation: u64,
    fut: F,
) -> SenderOperationOutcome<T>
where
    F: std::future::Future<Output = T>,
{
    let operation = run_until_route_epoch(route, known_epoch, fut);
    tokio::pin!(operation);
    tokio::select! {
        biased;
        _ = wait_for_budget_pause(budget_pause_rx, last_pause_generation) => SenderOperationOutcome::BudgetPaused,
        outcome = &mut operation => match outcome {
            RouteEpochOutcome::Completed(value) => SenderOperationOutcome::Completed(value),
            RouteEpochOutcome::RouteChanged => SenderOperationOutcome::RouteChanged,
        },
    }
}

/// 预算打断时立即 reset 当前活跃 GOP，并保留已出队关键帧的恢复需求。
///
/// 设计约束：即使 `open_uni` 尚未创建 `active_gop`，当前帧是关键帧也必须记录 reset 需求；
/// 不能让“尚未写出修复 IDR”在恢复准备阶段被误判为无需恢复。
fn reset_active_gop_for_budget_pause(
    active_gop: &mut Option<ActiveGopStream>,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    reset_code: VarInt,
    frame_is_keyframe: bool,
) {
    let had_active_gop = if let Some(old) = active_gop.take() {
        old.reset_corrupted(reset_code);
        true
    } else {
        false
    };
    if had_active_gop || frame_is_keyframe {
        backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_budget_pause_reset();
    }
}

/// 分组活跃/排空 GOP 的可变引用，避免预算清理入口因代次参数而膨胀到难以调用的程度。
type BudgetPauseGops<'a> = (&'a mut Option<ActiveGopStream>, &'a mut DrainingGopSlot);

/// 预算暂停的统一清理：reset 旧活跃/排空 GOP、清理旧代次队列与 deferred/IDR 状态，并归零背压滞留。
/// hub 已武装恢复时保留水印后的新帧，直接 sender 路径则完整清空并锁定暂停水印。
fn cleanup_budget_pause(
    gops: BudgetPauseGops<'_>,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    recovery: &mut SenderRecoveryCoordinator,
    shared_skip_flag: &AtomicBool,
    bp_handle: Option<&Arc<DisplaySlotBackpressureHandle>>,
    reset_code: VarInt,
    target_generation: u64,
) {
    let (active_gop, draining_gop) = gops;
    reset_active_gop_for_budget_pause(active_gop, backlog, reset_code, false);
    draining_gop.reset_on_shutdown(reset_code);
    backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .cleanup_budget_pause_for_generation(target_generation);
    recovery.on_budget_paused(shared_skip_flag);
    if let Some(bp) = bp_handle {
        bp.report_lag(Duration::ZERO);
    }
}

/// 预算恢复的统一重建：只有尚未消费的暂停水印才在这里补武装，避免覆盖 hub 已固定的历史阈值。
///
/// 设计约束：已经存在修复 IDR 或参考链已经恢复时不重置需求状态；仍需恢复且尚未进入跳过态时才
/// 重置并唤醒一次 IDR 需求，重复恢复通知不会产生回调风暴。hub 的恢复帧保护标记留给主循环顶部
/// 核对最新 generation；直接 sender 自行武装后无需再修改 hub 的代次绑定标记。
fn prepare_budget_resume(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    recovery: &mut SenderRecoveryCoordinator,
    shared_skip_flag: &AtomicBool,
    now: Instant,
) {
    let recovery_needed = {
        let mut guard = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let had_paused_watermark = guard.has_paused_watermark();
        let reset_demand = guard.take_drop_idr_demand();
        if had_paused_watermark {
            guard.arm_resume_reference_chain();
        } else if reset_demand {
            // reset 后补断链但不抬高已有阈值，避免早到修复 IDR 被自己抬高的 max_seen 误杀。
            guard.arm_budget_reset_reference_chain();
        }
        let needed = guard.needs_resume_keyframe();
        let _ = guard.take_drop_idr_demand();
        needed
    };
    if recovery_needed {
        if recovery.idr_state().is_skipping_deltas() {
            shared_skip_flag.store(true, Ordering::Release);
        } else {
            recovery.on_budget_resumed(now, shared_skip_flag);
        }
    }
}

/// 内部带屏幕槽位背压上报与单槽 `draining_gop` 保活的发送主循环。
/// 连接总量按活跃槽数平分，Relay / Connecting 不再对单槽字节预算保留 16 KiB 固定地板。
///
/// 设计约束：暂停 watch 使用单调 generation 穿透值合并；任何阻塞操作被预算代次打断时先立即
/// reset 活跃旧流，再由主循环顶部统一清理旧 deferred/队列并武装恢复参考链。
pub(crate) async fn run_video_sender_with_slot(
    route: MediaRoute,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    on_idr_needed: IdrNeededCallback,
    hooks: SenderSlotHooks,
    shutdown: CancellationToken,
) {
    let SenderSlotHooks {
        shared_skip_flag,
        bp_handle,
        active_slot_count,
        target_bitrate_kbps,
        mut budget_pause_rx,
    } = hooks;
    // 回调出口再读一次最新暂停值：即使暂停发布与 begin_cycle 并发，也能把“暂停期间零 IDR 回调”
    // 从“下一轮才清理”收紧为回调時点的硬门禁，避免竞态窗口漏发恢复请求。
    let callback_pause_rx = budget_pause_rx.clone();
    let on_idr_needed: IdrNeededCallback = {
        let inner = on_idr_needed.clone();
        Arc::new(move || {
            if callback_pause_rx.borrow().paused {
                return;
            }
            inner();
        })
    };
    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    let mut active_gop: Option<ActiveGopStream> = None;
    let mut draining_gop = DrainingGopSlot::new();
    let mut recovery = SenderRecoveryCoordinator::new();
    let mut last_epoch = 0;
    let mut last_pause_generation = 0;

    loop {
        let pause_state = *budget_pause_rx.borrow_and_update();
        let pause_changed = pause_state.paused || pause_state.generation != last_pause_generation;
        if pause_changed {
            cleanup_budget_pause(
                (&mut active_gop, &mut draining_gop),
                &backlog,
                &mut recovery,
                &shared_skip_flag,
                bp_handle.as_ref(),
                reset_code,
                pause_state.generation,
            );
            // 清理期间若 hub 已推进更新代次，不得用旧目标执行 prepare 或推进 last_generation。
            if budget_pause_rx.borrow().generation != pause_state.generation {
                continue;
            }
            last_pause_generation = pause_state.generation;
            if pause_state.paused {
                let Some(resume_state) =
                    wait_for_budget_resume(&mut budget_pause_rx, &shutdown).await
                else {
                    return;
                };
                if resume_state.generation != pause_state.generation {
                    // 等待期间又发生了新暂停：保留 hub 的恢复武装标记，先由顶部处理最新 generation。
                    continue;
                }
            }
            // 即使 watch 已把 `暂停 → 恢复` 合并成 false，generation 仍保证这里执行完整清理和恢复武装。
            prepare_budget_resume(&backlog, &mut recovery, &shared_skip_flag, Instant::now());
            continue;
        }

        let wake = video_notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();

        let now = Instant::now();
        let (epoch, conn) = route.snapshot();
        if epoch != last_epoch {
            if let Some(old) = active_gop.take() {
                old.reset_corrupted(reset_code);
            }
            draining_gop.reset_on_shutdown(reset_code);
            {
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // 与 SidecarMux::switch 双处调用共享同一单调 reset；此处再兜底一次，确保单元路由发布也隔离旧 epoch。
                guard.reset_for_route_epoch(epoch);
                // 代次切换本身已由 on_route_epoch_reset 触发一次新 IDR 请求，消费队列侧重复断链需求避免二次即时回调。
                let _ = guard.take_drop_idr_demand();
            }
            recovery.on_route_epoch_reset(now, &shared_skip_flag);
            last_epoch = epoch;
        }
        // 先完成代次切换清理再进入循环门控，确保旧 epoch 抑制与旧延迟关键帧不会跳过新链路恢复回调。
        recovery.begin_cycle(&backlog, now, &shared_skip_flag, &on_idr_needed);
        let link_snap = crate::stats::inspect_route(&conn, epoch);
        let slots_now = active_slot_count.load(Ordering::Acquire).max(1);
        let configured_raw = target_bitrate_kbps.load(Ordering::Acquire);
        let resolved = resolve_video_pacing(&link_snap, slots_now, configured_raw);
        let drain_rate_bps = resolved.slot_bps;
        let budget_bytes = resolved.budget_bytes;
        let effective_kbps = resolved.effective_kbps;
        let draining_finished_keyframe = draining_gop.poll_finish_if_drained(now, drain_rate_bps);
        let active_first_drained = active_gop.as_ref().is_some_and(|gop| {
            confirm_first_idr_drain_if_complete(&backlog, &gop.estimator, now, drain_rate_bps)
        });

        let (is_empty, queue_drop_broke_gop, oldest_lag, first_idr_draining_now) = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.update_link_state(link_snap.rtt, link_snap.path_kind);
            if effective_kbps > 0 {
                guard.update_target_bitrate(effective_kbps);
            }
            if draining_finished_keyframe || active_first_drained {
                guard.mark_first_idr_stream_drained();
            }
            let maintenance = guard.maintain_for_sender(now);
            (
                maintenance.is_empty,
                maintenance.chain_broken,
                maintenance.oldest_pending_lag,
                maintenance.first_idr_stream_draining,
            )
        };
        if let Some(ref bp) = bp_handle {
            bp.report_lag(oldest_lag);
        }
        recovery.release_protection_if_ready(&backlog, now, &shared_skip_flag, &on_idr_needed);

        if queue_drop_broke_gop {
            park_active_gop(
                &mut active_gop,
                &mut draining_gop,
                &backlog,
                Instant::now(),
                drain_rate_bps,
                reset_code,
            );
            recovery.recover_from_queue_break(
                true,
                Instant::now(),
                &shared_skip_flag,
                &on_idr_needed,
            );
        }

        let mut next_entry: Option<(QueuedVideoFrame, bool)> = None;
        if recovery.has_deferred_keyframe() {
            match recovery.resolve_deferred_keyframe(&backlog, Instant::now()) {
                SenderDeferredOutcome::Idle | SenderDeferredOutcome::Superseded => {}
                SenderDeferredOutcome::Stale => {
                    // resolve 已在队列锁内确认该 deferred IDR 无法修复当前断链，这里只维持恢复请求。
                    recovery.maintain_idr_request_for_stale_keyframe(
                        Instant::now(),
                        &shared_skip_flag,
                        &on_idr_needed,
                    );
                    continue;
                }
                SenderDeferredOutcome::StillDraining => {
                    let wait_now = Instant::now();
                    let active_delay = active_gop
                        .as_mut()
                        .and_then(|gop| gop.remaining_drain_delay(wait_now, drain_rate_bps));
                    let draining_delay = draining_gop.next_drain_delay(wait_now, drain_rate_bps);
                    let wakeup_delay = match (active_delay, draining_delay) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                    let sleep_for = wakeup_delay
                        .map_or(FIRST_IDR_WAIT_POLL, |delay| delay.min(FIRST_IDR_WAIT_POLL))
                        .max(Duration::from_millis(1));
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        _ = route.wait_epoch_change(epoch) => continue,
                        _ = wait_for_budget_pause(&mut budget_pause_rx, last_pause_generation) => continue,
                        _ = wake => continue,
                        _ = tokio::time::sleep(sleep_for) => continue,
                    }
                }
                SenderDeferredOutcome::Ready {
                    frame,
                    is_keepalive,
                } => next_entry = Some((frame, is_keepalive)),
            }
        }

        if next_entry.is_none() {
            if is_empty {
                let now_wait = Instant::now();
                let remind_delay = recovery.next_wakeup_delay(now_wait);
                let active_drain_delay = if first_idr_draining_now {
                    active_gop
                        .as_mut()
                        .and_then(|gop| gop.remaining_drain_delay(now_wait, drain_rate_bps))
                } else {
                    None
                };
                let draining_delay = draining_gop.next_drain_delay(now_wait, drain_rate_bps);
                let drain_delay = match (active_drain_delay, draining_delay) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let mut wakeup_delay = match (remind_delay, drain_delay) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if first_idr_draining_now && wakeup_delay.is_none() {
                    // 首帧流可能在判定与调度之间刚排空：短轮询回顶确认交付并释放待触发恢复需求。
                    wakeup_delay = Some(Duration::from_millis(1));
                }
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = route.wait_epoch_change(epoch) => continue,
                    _ = wait_for_budget_pause(&mut budget_pause_rx, last_pause_generation) => continue,
                    _ = wake => continue,
                    _ = wait_optional_delay(wakeup_delay), if wakeup_delay.is_some() => continue,
                }
            }

            let pop_now = Instant::now();
            let Some(outcome) = ({
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.dequeue_for_sender_if_generation(pop_now, last_pause_generation)
            }) else {
                // 取锁前已发生预算代次切换：不弹出任何帧，直接回顶部处理新代次。
                continue;
            };
            if let Some(ref bp) = bp_handle {
                bp.report_lag(outcome.oldest_pending_lag);
            }
            if outcome.chain_broken {
                park_active_gop(
                    &mut active_gop,
                    &mut draining_gop,
                    &backlog,
                    Instant::now(),
                    drain_rate_bps,
                    reset_code,
                );
                recovery.recover_from_queue_break(
                    true,
                    Instant::now(),
                    &shared_skip_flag,
                    &on_idr_needed,
                );
            }
            let Some((frame, is_keepalive)) = outcome.frame else {
                continue;
            };
            next_entry = Some((frame, is_keepalive));
        }

        let Some((frame, is_keepalive)) = next_entry else {
            continue;
        };
        let (frame, is_keepalive, keyframe_repairs_chain) = match recovery.handle_dequeued_frame(
            &backlog,
            frame,
            is_keepalive,
            Instant::now(),
            &shared_skip_flag,
            &on_idr_needed,
        ) {
            SenderFrameSelection::Ready {
                frame,
                is_keepalive,
                keyframe_repairs_chain,
            } => (frame, is_keepalive, keyframe_repairs_chain),
            SenderFrameSelection::Deferred | SenderFrameSelection::SkippedDelta => continue,
        };
        let mut latest_slot_bps = drain_rate_bps;
        let is_keyframe = frame.is_keyframe();

        let base_frame_bytes = VIDEO_FRAME_HEADER_SIZE.saturating_add(frame.payload.len());
        let delta_needs_prefix = active_gop.is_none() && epoch != 0;
        let delta_wire_bytes = base_frame_bytes.saturating_add(if delta_needs_prefix {
            VIDEO_FRAME_HEADER_SIZE
        } else {
            0
        });
        let budget = {
            let guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.frame_budget(&frame)
        };
        if budget.saturating_sub(frame.enqueued_at.elapsed()).is_zero() {
            park_active_gop(
                &mut active_gop,
                &mut draining_gop,
                &backlog,
                Instant::now(),
                drain_rate_bps,
                reset_code,
            );
            let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, is_keyframe);
            if !superseded_by_idr {
                recovery.note_gop_broken(Instant::now(), &shared_skip_flag, &on_idr_needed);
            }
            continue;
        }

        let header_bytes = match frame.header.to_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(error = %err, "视频帧头编码失败，已跳过并请求新 IDR");
                park_active_gop(
                    &mut active_gop,
                    &mut draining_gop,
                    &backlog,
                    Instant::now(),
                    drain_rate_bps,
                    reset_code,
                );
                recovery.note_gop_broken(Instant::now(), &shared_skip_flag, &on_idr_needed);
                continue;
            }
        };

        if is_keyframe {
            let kf_now = Instant::now();
            if let Some(verdict) =
                draining_gop.adjudicate_for_new_keyframe(kf_now, drain_rate_bps, reset_code)
            {
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match verdict {
                    DrainingGopAdjudication::ResetImmediate => guard.record_in_flight_reset(),
                    DrainingGopAdjudication::FinishGracefully => {
                        guard.record_superseded_by_keyframe();
                    }
                }
            }
            if let Some(old_gop) = active_gop.take() {
                let _ = old_gop.adjudicate_on_new_keyframe(kf_now, drain_rate_bps, reset_code);
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_superseded_by_keyframe();
            }
        } else if active_gop.is_some() {
            let gop = active_gop.as_mut().expect("已检查 active_gop 存在");
            let strict_relay_pacing = resolved.strict_relay_pacing;
            let mut sample_pacing = || -> GopPacingSample {
                let (current_epoch, current_conn) = route.snapshot();
                if current_epoch != epoch {
                    return GopPacingSample {
                        slot_bps: drain_rate_bps,
                        budget_bytes,
                        route_changed: true,
                        strict_relay_pacing,
                    };
                }
                let snap = crate::stats::inspect_route(&current_conn, current_epoch);
                let slots = active_slot_count.load(Ordering::Acquire).max(1);
                let configured = target_bitrate_kbps.load(Ordering::Acquire);
                let pacing = resolve_video_pacing(&snap, slots, configured);
                GopPacingSample {
                    slot_bps: pacing.slot_bps,
                    budget_bytes: pacing.budget_bytes,
                    route_changed: false,
                    strict_relay_pacing: pacing.strict_relay_pacing,
                }
            };
            let wait_result = match run_until_sender_interrupt(
                &route,
                epoch,
                &mut budget_pause_rx,
                last_pause_generation,
                wait_for_gop_send_budget(GopBudgetWaitCtx {
                    estimator: &mut gop.estimator,
                    frame_bytes: delta_wire_bytes as u64,
                    enqueued_at: frame.enqueued_at,
                    budget,
                    backlog: &backlog,
                    bp_handle: bp_handle.as_deref(),
                    preempt_notify: &preempt_notify,
                    shutdown: &shutdown,
                    sample_pacing: &mut sample_pacing,
                }),
            )
            .await
            {
                SenderOperationOutcome::BudgetPaused => {
                    // 预算等待也可能在快速恢复后才被调度，活跃旧流必须在此立即 reset，不能等顶部。
                    reset_active_gop_for_budget_pause(
                        &mut active_gop,
                        &backlog,
                        reset_code,
                        is_keyframe,
                    );
                    continue;
                }
                SenderOperationOutcome::RouteChanged => continue,
                SenderOperationOutcome::Completed(result) => result,
            };
            latest_slot_bps = wait_result.slot_bps;
            match wait_result.outcome {
                VideoWriteOutcome::Sent => {}
                VideoWriteOutcome::Reset => {
                    park_active_gop(
                        &mut active_gop,
                        &mut draining_gop,
                        &backlog,
                        Instant::now(),
                        latest_slot_bps,
                        reset_code,
                    );
                    let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, false);
                    if !superseded_by_idr {
                        recovery.note_gop_broken(Instant::now(), &shared_skip_flag, &on_idr_needed);
                    }
                    report_backlog_lag(&backlog, bp_handle.as_ref(), Instant::now());
                    continue;
                }
                VideoWriteOutcome::ConnectionClosed => break,
            }
        }

        let open_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
        if open_budget.is_zero() {
            park_active_gop(
                &mut active_gop,
                &mut draining_gop,
                &backlog,
                Instant::now(),
                latest_slot_bps,
                reset_code,
            );
            let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, is_keyframe);
            if !superseded_by_idr {
                recovery.note_gop_broken(Instant::now(), &shared_skip_flag, &on_idr_needed);
            }
            report_backlog_lag(&backlog, bp_handle.as_ref(), Instant::now());
            continue;
        }

        let needs_epoch_prefix = active_gop.is_none() && epoch != 0;
        let wire_frame_bytes = base_frame_bytes.saturating_add(if needs_epoch_prefix {
            VIDEO_FRAME_HEADER_SIZE
        } else {
            0
        });
        if active_gop.is_none() {
            let open_res = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                outcome = run_until_sender_interrupt(
                    &route,
                    epoch,
                    &mut budget_pause_rx,
                    last_pause_generation,
                    tokio::time::timeout(open_budget, conn.open_uni()),
                ) => match outcome {
                    SenderOperationOutcome::BudgetPaused => {
                        reset_active_gop_for_budget_pause(&mut active_gop, &backlog, reset_code, is_keyframe);
                        continue;
                    }
                    SenderOperationOutcome::RouteChanged => continue,
                    SenderOperationOutcome::Completed(res) => res,
                },
            };
            let send = match open_res {
                Ok(Ok(stream)) => stream.into_inner(),
                Ok(Err(err)) => {
                    if matches!(conn, crate::quic_adapter::QuicConn::Noq(_)) {
                        continue;
                    }
                    debug!(error = %err, "打开 Plane 2 视频 GoP Uni-Stream 失败，退出发送循环");
                    break;
                }
                Err(_) => {
                    let superseded_by_idr = mark_prewrite_drop_in_backlog(&backlog, is_keyframe);
                    if !superseded_by_idr {
                        recovery.note_gop_broken(Instant::now(), &shared_skip_flag, &on_idr_needed);
                    }
                    report_backlog_lag(&backlog, bp_handle.as_ref(), Instant::now());
                    continue;
                }
            };
            let priority = if is_keyframe {
                VIDEO_KEYFRAME_PRIORITY
            } else {
                VIDEO_DELTA_PRIORITY
            };
            let _ = send.set_priority(priority);
            active_gop = Some(ActiveGopStream::new(send, Instant::now()));
        }

        let write_budget = budget
            .saturating_sub(frame.enqueued_at.elapsed())
            .max(Duration::from_millis(1));
        let write_branch = {
            let Some(gop) = active_gop.as_mut() else {
                continue;
            };

            let ctx = VideoWriteGuard {
                budget: write_budget,
                is_keyframe,
                backlog: &backlog,
                preempt_notify: &preempt_notify,
                shutdown: &shutdown,
            };
            let send = &mut gop.send;
            let write_fut = async {
                if needs_epoch_prefix {
                    send.write_all(&crate::video_epoch::prefix(epoch)).await?;
                }
                send.write_all(&header_bytes).await?;
                send.write_all(&frame.payload).await?;
                Ok::<(), iroh::endpoint::WriteError>(())
            };
            run_until_sender_interrupt(
                &route,
                epoch,
                &mut budget_pause_rx,
                last_pause_generation,
                execute_guarded_video_write(write_fut, ctx, |err| {
                    matches!(err, iroh::endpoint::WriteError::ConnectionLost(_))
                }),
            )
            .await
        };
        let write_outcome = match write_branch {
            SenderOperationOutcome::BudgetPaused => {
                // 写 Future 可能已半帧在途；即使 paused 已合并恢复，也必须立即 reset 旧流。
                reset_active_gop_for_budget_pause(
                    &mut active_gop,
                    &backlog,
                    reset_code,
                    is_keyframe,
                );
                continue;
            }
            SenderOperationOutcome::RouteChanged => {
                // 代次变化时写 Future 可能半帧在途：立即 reset 旧流回到循环顶部重置 epoch 状态并请求新 IDR。
                if let Some(corrupted) = active_gop.take() {
                    corrupted.reset_corrupted(reset_code);
                }
                continue;
            }
            SenderOperationOutcome::Completed(outcome) => outcome,
        };

        let finish_now = Instant::now();
        match write_outcome {
            VideoWriteOutcome::Sent => {
                if let Some(gop) = active_gop.as_mut() {
                    gop.record_written(wire_frame_bytes, is_keyframe, finish_now, latest_slot_bps);
                }
                recovery.record_frame_write_success(
                    &backlog,
                    is_keyframe,
                    is_keepalive,
                    keyframe_repairs_chain,
                    &shared_skip_flag,
                );
            }
            VideoWriteOutcome::Reset => {
                // 流内帧写半截超时/抢占（流已半帧损坏）：必须立即 reset(0x1002)，绝不迁入 draining_gop。
                if let Some(corrupted) = active_gop.take() {
                    corrupted.reset_corrupted(reset_code);
                }
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .abort_first_idr_stream_drain();
                let superseded_by_idr = mark_mid_write_reset_in_backlog(&backlog, is_keyframe);
                if !superseded_by_idr {
                    recovery.note_gop_broken(finish_now, &shared_skip_flag, &on_idr_needed);
                }
            }
            VideoWriteOutcome::ConnectionClosed => {
                if let Some(old) = active_gop.take() {
                    old.reset_corrupted(reset_code);
                }
                if matches!(conn, crate::quic_adapter::QuicConn::Noq(_)) {
                    continue;
                }
                break;
            }
        }
        report_backlog_lag(&backlog, bp_handle.as_ref(), finish_now);
    }

    if let Some(old) = active_gop.take() {
        old.reset_corrupted(reset_code);
    }
    draining_gop.reset_on_shutdown(reset_code);
    if let Some(ref bp) = bp_handle {
        bp.report_lag(Duration::ZERO);
    }
}

#[cfg(test)]
#[path = "../tests/unit/video_route_epoch.rs"]
mod tests;
