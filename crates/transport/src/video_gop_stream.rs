//! Plane 2 单条视频 GoP Uni-Stream 的单调字节排空估算器、`ActiveGopStream` 与单槽 `DrainingGopSlot` 状态机。
//!
//! 根因修复要点：
//! 1. **彻底废除全连接 `sent_bytes - lost_bytes` 水位估算**：
//!    旧实现在无线突发丢包时因 `lost_bytes` 激增导致差值单调倒退归零，把后续 P 帧锁死至超时 Reset；
//!    在多屏或并发文件传输时又被其它流字节错误抵扣。现改为严格隔离的单流单调累计写入字节 + 基于 QUIC `cwnd/srtt`
//!    有界速率的连续漏桶排空时间窗估算，对丢包倒退与跨流流量 100% 免疫。
//! 2. **防 4K IDR 雪崩的单槽 `DrainingGopSlot`**：
//!    未入流 P 帧淘汰或写前预算超时时，流内已写完的 IDR 边界 100% 完整；将其迁入单槽 `draining_gop` 保留 `SendStream`
//!    句柄继续传完出画，并在新 IDR 真正出队时裁决（未排空立即 `reset(0x1002)` 斩断旧重传，已排空 `finish()`），
//!    保证每屏幕任何时刻在途 GoP 流严格 `<= 1`。
//!
//! @author kongweiguang

use std::{
    cell::Cell,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::{SendStream, VarInt};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub use crate::video_idr_demand::{
    DeltaAdmission, GopBudgetStep, GopPacingSample, estimate_gop_drain_rate_bps,
    evaluate_delta_admission, evaluate_gop_budget_step,
};
use crate::{
    video_display_hub::DisplaySlotBackpressureHandle,
    video_idr_demand::{BACKPRESSURE_POLL_STEP, VideoWriteOutcome},
    video_queue::VideoFrameBacklog,
};

/// 排空估算允许的最小正速率（1 B/s）：仅用于防止 0 速率或除零死锁，
/// 不再以旧 64 KiB/s 地板高估 350 kbps 慢速 Relay 的真实单槽速率。
pub const MIN_GOP_DRAIN_RATE_BYTES_PER_SEC: u64 = 1;

/// 旧 GoP 流被裁决结束时的动作分类（供单测与指标精确区分优雅 `FIN` 与 `RESET_STREAM(0x1002)`）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrainingGopAdjudication {
    /// 流内所有完整帧均已按预算排空，调用 `finish()` 发送正常 `FIN` EOF。
    FinishGracefully,
    /// 流已发生半帧写入损坏，或新 IDR 到来时旧流仍有未排空重传残余，立即调用 `reset(0x1002)` 斩断。
    ResetImmediate,
}

/// 根据流是否半帧损坏以及当前剩余未排空字节数，纯确定性地裁决 GoP 流终止方式。
pub const fn decide_gop_termination(
    is_mid_frame_corrupted: bool,
    estimated_unsent_bytes: u64,
) -> DrainingGopAdjudication {
    if is_mid_frame_corrupted || estimated_unsent_bytes > 0 {
        DrainingGopAdjudication::ResetImmediate
    } else {
        DrainingGopAdjudication::FinishGracefully
    }
}

/// 单条视频 GoP 流纯内存单调字节与连续速率排空估算器（无 I/O 依赖，支持确定性回归测试）。
#[derive(Clone, Debug)]
pub struct GopStreamEstimator {
    total_written_bytes: u64,
    backlog_bytes_f64: Cell<f64>,
    last_accounted_at: Cell<Instant>,
    last_rate_bps: Cell<u64>,
    frames_written: u64,
    has_complete_keyframe: bool,
}

impl GopStreamEstimator {
    /// 在流创建时刻初始化空估算器。
    pub fn new(now: Instant) -> Self {
        Self {
            total_written_bytes: 0,
            backlog_bytes_f64: Cell::new(0.0),
            last_accounted_at: Cell::new(now),
            last_rate_bps: Cell::new(0),
            frames_written: 0,
            has_complete_keyframe: false,
        }
    }

    /// 返回本条 GoP 流自打开以来累计完整写入的总字节数（严格单调递增，不受其它流影响）。
    pub fn total_written_bytes(&self) -> u64 {
        self.total_written_bytes
    }

    /// 返回本条 GoP 流已完整写入的帧数（用于判断流是否包含至少一帧边界完整的数据）。
    pub fn frames_written(&self) -> u64 {
        self.frames_written
    }

    /// 返回本条 GoP 流是否已成功完整写入至少一帧 IDR 关键帧。
    pub fn has_complete_keyframe(&self) -> bool {
        self.has_complete_keyframe
    }

    /// 内部连续漏桶推进实现：因查询 API 保持 `&self` 兼容，使用 `Cell` 保存时间/速率游标。
    /// 已流逝区间严格按上一时刻速率结算，随后再切换到新速率，防止码率上调时把过去低速率时段
    /// 追溯按高速率抵扣而少计在途字节；速率下限仅保留 1 B/s 防 0/除零。
    fn advance_internal(&self, now: Instant, drain_rate_bps: u64) {
        let last_accounted_at = self.last_accounted_at.get();
        if now < last_accounted_at {
            // 乱序/倒退时间戳必须被完全忽略，不得改写 last_rate_bps 或时间游标。
            return;
        }
        let new_rate = drain_rate_bps.max(MIN_GOP_DRAIN_RATE_BYTES_PER_SEC);
        let elapsed_secs = now
            .saturating_duration_since(last_accounted_at)
            .as_secs_f64();
        if elapsed_secs > 0.0 {
            let last_rate = self.last_rate_bps.get();
            let prev_rate = if last_rate > 0 { last_rate } else { new_rate } as f64;
            let backlog = self.backlog_bytes_f64.get();
            self.backlog_bytes_f64
                .set((backlog - elapsed_secs * prev_rate).max(0.0));
            self.last_accounted_at.set(now);
        }
        self.last_rate_bps.set(new_rate);
    }

    /// 将内部连续漏桶推进至 `now`：保留原有 `&mut self` 公开签名供确定性测试驱动。
    pub fn advance_to(&mut self, now: Instant, drain_rate_bps: u64) {
        self.advance_internal(now, drain_rate_bps);
    }

    /// 推进至 `now` 后估算本条流尚未排空出网的字节数（随时间严格单调递减至 `0`）。
    pub fn estimated_unsent_bytes(&self, now: Instant, drain_rate_bps: u64) -> u64 {
        self.advance_internal(now, drain_rate_bps);
        let backlog = self.backlog_bytes_f64.get();
        if backlog < 0.5 {
            0
        } else {
            backlog.ceil() as u64
        }
    }

    /// 判断本条流已写入的完整帧是否已按当前速率全部排空。
    pub fn is_drained(&self, now: Instant, drain_rate_bps: u64) -> bool {
        self.estimated_unsent_bytes(now, drain_rate_bps) == 0
    }

    /// 估算本条流完全排空至 `0` 还需等待的剩余时长（已排空时返回 `None`）。
    pub fn remaining_drain_delay(&self, now: Instant, drain_rate_bps: u64) -> Option<Duration> {
        self.advance_internal(now, drain_rate_bps);
        let backlog = self.backlog_bytes_f64.get();
        if backlog < 0.5 {
            return None;
        }
        let rate = self
            .last_rate_bps
            .get()
            .max(MIN_GOP_DRAIN_RATE_BYTES_PER_SEC) as f64;
        let secs = (backlog / rate).clamp(0.001, 10.0);
        Some(Duration::from_secs_f64(secs))
    }

    /// 在单帧 `[帧头 + 可选 epoch 前缀 + 载荷]` 完整写入 `SendStream` 后累加单流水位。
    pub fn record_written(
        &mut self,
        bytes: usize,
        is_keyframe: bool,
        now: Instant,
        drain_rate_bps: u64,
    ) {
        self.advance_internal(now, drain_rate_bps);
        self.total_written_bytes = self.total_written_bytes.saturating_add(bytes as u64);
        self.backlog_bytes_f64
            .set(self.backlog_bytes_f64.get() + bytes as f64);
        self.frames_written = self.frames_written.saturating_add(1);
        if is_keyframe {
            self.has_complete_keyframe = true;
        }
    }
}

/// 持有真实 QUIC `SendStream` 句柄的活跃或排空中视频 GoP 流。
pub(crate) struct ActiveGopStream {
    pub(crate) send: SendStream,
    pub(crate) estimator: GopStreamEstimator,
}

impl ActiveGopStream {
    /// 绑定新打开的 QUIC Uni-Stream 并启动单流排空估算器。
    pub(crate) fn new(send: SendStream, now: Instant) -> Self {
        Self {
            send,
            estimator: GopStreamEstimator::new(now),
        }
    }

    /// 估算当前单流完全排空还需等待的时长（已排空返回 `None`）。
    pub(crate) fn remaining_drain_delay(
        &mut self,
        now: Instant,
        drain_rate_bps: u64,
    ) -> Option<Duration> {
        self.estimator.remaining_drain_delay(now, drain_rate_bps)
    }

    /// 记录一帧完整写入当前 GoP 流。
    pub(crate) fn record_written(
        &mut self,
        bytes: usize,
        is_keyframe: bool,
        now: Instant,
        drain_rate_bps: u64,
    ) {
        self.estimator
            .record_written(bytes, is_keyframe, now, drain_rate_bps);
    }

    /// 当新 IDR 出队接替本流时执行最终裁决：已排空则 `finish()`，仍有在途残余则立即 `reset(code)` 斩断僵尸重传。
    pub(crate) fn adjudicate_on_new_keyframe(
        mut self,
        now: Instant,
        drain_rate_bps: u64,
        code: VarInt,
    ) -> DrainingGopAdjudication {
        let unsent = self.estimator.estimated_unsent_bytes(now, drain_rate_bps);
        match decide_gop_termination(false, unsent) {
            DrainingGopAdjudication::FinishGracefully => {
                let _ = self.send.finish();
                DrainingGopAdjudication::FinishGracefully
            }
            DrainingGopAdjudication::ResetImmediate => {
                let _ = self.send.reset(code);
                DrainingGopAdjudication::ResetImmediate
            }
        }
    }

    /// 当流内帧写半截超时或连接关闭导致流边界已损坏时，无条件立即 `reset(code)`。
    pub(crate) fn reset_corrupted(mut self, code: VarInt) {
        let _ = self.send.reset(code);
    }
}

/// 单槽排空保活容器：暂存帧边界完整但后续 P 帧已断链的上一代 GoP 流（确保在途救命 IDR 能继续传完出画面，
/// 同时保留 `SendStream` 句柄供新 IDR 到来时随时 `reset(0x1002)`，严格维持单屏在途 GoP 流 `<= 1`）。
#[derive(Default)]
pub(crate) struct DrainingGopSlot {
    inner: Option<ActiveGopStream>,
}

impl DrainingGopSlot {
    /// 创建空的单槽 `draining_gop` 容器。
    pub(crate) fn new() -> Self {
        Self { inner: None }
    }

    /// 将边界完整的 `active_gop` 迁入单槽排空：
    /// - 若该流尚未写入任何完整帧（0 帧空流），直接 `reset` 清理不留空句柄；
    /// - 若槽内已有更早的旧流，先裁决清理旧流再放入新流；
    /// - 若迁入瞬间本流已完全排空，立即 `finish()` 发送 `FIN` 释放对端读取协程。
    pub(crate) fn park_intact(
        &mut self,
        mut active: ActiveGopStream,
        now: Instant,
        drain_rate_bps: u64,
        code: VarInt,
    ) -> (Option<DrainingGopAdjudication>, bool) {
        let prev_verdict = self.adjudicate_for_new_keyframe(now, drain_rate_bps, code);
        if active.estimator.frames_written() == 0 {
            active.reset_corrupted(code);
            return (prev_verdict, false);
        }
        let had_complete_keyframe = active.estimator.has_complete_keyframe();
        if active.estimator.is_drained(now, drain_rate_bps) {
            let _ = active.send.finish();
            return (prev_verdict, had_complete_keyframe);
        }
        self.inner = Some(active);
        (prev_verdict, false)
    }

    /// 轮询检查槽内保活的 GoP 流是否已自然排空：一旦排空立即 `finish()` 发送 `FIN`；
    /// 返回值表示本次收尾的完整流是否曾写出完整 IDR 关键帧（供首帧交付对账）。
    pub(crate) fn poll_finish_if_drained(&mut self, now: Instant, drain_rate_bps: u64) -> bool {
        let should_finish = self
            .inner
            .as_mut()
            .is_some_and(|gop| gop.estimator.is_drained(now, drain_rate_bps));
        if should_finish && let Some(mut gop) = self.inner.take() {
            let had_complete_keyframe = gop.estimator.has_complete_keyframe();
            let _ = gop.send.finish();
            return had_complete_keyframe;
        }
        false
    }

    /// 返回当前保活流距离自然排空完成还需等待的时长（供空队列 `select!` 定时收尾）。
    pub(crate) fn next_drain_delay(
        &mut self,
        now: Instant,
        drain_rate_bps: u64,
    ) -> Option<Duration> {
        self.inner
            .as_mut()
            .and_then(|gop| gop.estimator.remaining_drain_delay(now, drain_rate_bps))
    }

    /// 当新 IDR 真正出队准备开新流时裁决并清空 `draining_gop`：未排空立即 `reset(0x1002)`，已排空 `finish()`。
    pub(crate) fn adjudicate_for_new_keyframe(
        &mut self,
        now: Instant,
        drain_rate_bps: u64,
        code: VarInt,
    ) -> Option<DrainingGopAdjudication> {
        self.inner
            .take()
            .map(|gop| gop.adjudicate_on_new_keyframe(now, drain_rate_bps, code))
    }

    /// 会话关闭退出时立即重置清理残留句柄。
    pub(crate) fn reset_on_shutdown(&mut self, code: VarInt) {
        if let Some(gop) = self.inner.take() {
            gop.reset_corrupted(code);
        }
    }
}

/// 单屏幕发送协程挂载的可选跨层协同钩子（跳过状态原子位、多订阅者背压槽位句柄、并发屏幕计数与共享目标码率）。
pub(crate) struct SenderSlotHooks {
    pub(crate) shared_skip_flag: Arc<AtomicBool>,
    pub(crate) bp_handle: Option<Arc<DisplaySlotBackpressureHandle>>,
    pub(crate) active_slot_count: Arc<AtomicUsize>,
    pub(crate) target_bitrate_kbps: Arc<AtomicU32>,
}

/// 将帧边界完整的 `active_gop` 迁入单槽 `draining_gop`（绝不直接 `reset` 误杀在途 IDR）。
/// 返回 `true` 表示迁入瞬间该完整流已排空并被 `finish()`，可供首帧 IDR 交付对账。
pub(crate) fn park_intact_active_gop(
    active_gop: &mut Option<ActiveGopStream>,
    draining_gop: &mut DrainingGopSlot,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    now: Instant,
    drain_rate_bps: u64,
    reset_code: VarInt,
) -> bool {
    let Some(intact) = active_gop.take() else {
        return false;
    };
    let (verdict, completed_complete_keyframe) =
        draining_gop.park_intact(intact, now, drain_rate_bps, reset_code);
    if let Some(DrainingGopAdjudication::ResetImmediate) = verdict {
        backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record_in_flight_reset();
    }
    completed_complete_keyframe
}

/// 将完好的 `active_gop` 迁入 `draining_gop` 保活；若迁入瞬间首帧完整 IDR 流刚好排空，则同步确认首帧交付。
pub(crate) fn park_active_gop(
    active_gop: &mut Option<ActiveGopStream>,
    draining_gop: &mut DrainingGopSlot,
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    now: Instant,
    drain_rate_bps: u64,
    reset_code: VarInt,
) {
    let completed_first_keyframe = park_intact_active_gop(
        active_gop,
        draining_gop,
        backlog,
        now,
        drain_rate_bps,
        reset_code,
    );
    if completed_first_keyframe {
        backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_first_idr_stream_drained();
    }
}

/// 读取当前待发队列队首最旧滞留时长并上报至屏幕槽位背压句柄，驱动多订阅者背压令牌即时刷新。
pub(crate) fn report_backlog_lag(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    bp_handle: Option<&Arc<DisplaySlotBackpressureHandle>>,
    now: Instant,
) {
    if let Some(bp) = bp_handle {
        let lag = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .oldest_pending_lag(now);
        bp.report_lag(lag);
    }
}

/// 记录写前阶段因预算耗尽或队列抢占而丢弃帧的统计指标（区分是否已有更新 IDR 接替）。
pub(crate) fn mark_prewrite_drop_in_backlog(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    was_keyframe: bool,
) -> bool {
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let has_newer_kf = if was_keyframe {
        guard.has_pending_keyframe()
    } else {
        guard.should_preempt_awaiting_ack()
    };
    if has_newer_kf {
        guard.record_superseded_by_keyframe();
    } else {
        guard.record_dropped_expired();
    }
    has_newer_kf
}

/// 记录流内写半截发生 `RESET_STREAM` 的统计指标（区分是否已有更新 IDR 接替）。
pub(crate) fn mark_mid_write_reset_in_backlog(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    in_flight_was_keyframe: bool,
) -> bool {
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let has_newer_kf = if in_flight_was_keyframe {
        guard.has_pending_keyframe()
    } else {
        guard.should_preempt_awaiting_ack()
    };
    if has_newer_kf {
        guard.record_superseded_by_keyframe();
    } else {
        guard.record_in_flight_reset();
    }
    has_newer_kf
}

/// 写前预算等待结果：同时携带最新重采样的 `slot_bps`，确保后续落盘记录与疏散保活不使用旧速率。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GopBudgetWaitResult {
    pub outcome: VideoWriteOutcome,
    pub slot_bps: u64,
}

/// 写前等待单条 GoP 流排空窗口所需的上下文。
pub struct GopBudgetWaitCtx<'a> {
    pub estimator: &'a mut GopStreamEstimator,
    pub frame_bytes: u64,
    pub enqueued_at: Instant,
    pub budget: Duration,
    pub backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    pub bp_handle: Option<&'a DisplaySlotBackpressureHandle>,
    pub preempt_notify: &'a Arc<Notify>,
    pub shutdown: &'a CancellationToken,
    pub sample_pacing: &'a mut (dyn FnMut() -> GopPacingSample + Send),
}

/// 在将下一帧增量 P 帧写入 `active_gop` 前执行准入等待：每个轮询周期重采样当前速率/预算/路径，
/// 直接返回最新 `slot_bps` 供成功落盘或超时疏散复用；等待期间刷新背压滞留，
/// 可被取消令牌、抢占通知、路径换代或剩余截止时间即时中断。
pub async fn wait_for_gop_send_budget(ctx: GopBudgetWaitCtx<'_>) -> GopBudgetWaitResult {
    loop {
        let now = Instant::now();
        let pacing = (ctx.sample_pacing)();
        let slot_bps = pacing.slot_bps;
        let remaining = ctx
            .budget
            .saturating_sub(now.saturating_duration_since(ctx.enqueued_at));
        let unsent = ctx.estimator.estimated_unsent_bytes(now, slot_bps);
        match evaluate_gop_budget_step(&pacing, unsent, ctx.frame_bytes, remaining) {
            GopBudgetStep::Ready => {
                return GopBudgetWaitResult {
                    outcome: VideoWriteOutcome::Sent,
                    slot_bps,
                };
            }
            GopBudgetStep::Drop => {
                return GopBudgetWaitResult {
                    outcome: VideoWriteOutcome::Reset,
                    slot_bps,
                };
            }
            GopBudgetStep::Wait(wait) => {
                if let Some(bp) = ctx.bp_handle {
                    let queue_lag = ctx
                        .backlog
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .oldest_pending_lag(now);
                    let current_frame_lag = now.saturating_duration_since(ctx.enqueued_at);
                    bp.report_lag(queue_lag.max(current_frame_lag));
                }
                if remaining.is_zero() {
                    return GopBudgetWaitResult {
                        outcome: VideoWriteOutcome::Reset,
                        slot_bps,
                    };
                }
                let preempted = ctx.preempt_notify.notified();
                tokio::pin!(preempted);
                preempted.as_mut().enable();
                let should_preempt = ctx
                    .backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .should_preempt_in_flight(false);
                if should_preempt {
                    return GopBudgetWaitResult {
                        outcome: VideoWriteOutcome::Reset,
                        slot_bps,
                    };
                }
                let sleep_for = wait.min(remaining).min(BACKPRESSURE_POLL_STEP);
                tokio::select! {
                    biased;
                    _ = ctx.shutdown.cancelled() => {
                        return GopBudgetWaitResult {
                            outcome: VideoWriteOutcome::ConnectionClosed,
                            slot_bps,
                        };
                    }
                    _ = preempted => {}
                    _ = tokio::time::sleep(sleep_for) => {}
                }
            }
        }
    }
}

/// 使用真实估算器判定首个完整 IDR 流是否排空；排空时驱动队列确认首帧交付。
/// 生产发送循环的活跃流与确定性整形回归测试共用这一状态转换。
pub fn confirm_first_idr_drain_if_complete(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    estimator: &GopStreamEstimator,
    now: Instant,
    slot_bps: u64,
) -> bool {
    if !estimator.has_complete_keyframe() {
        return false;
    }
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.is_first_idr_stream_draining() || !estimator.is_drained(now, slot_bps) {
        return false;
    }
    guard.mark_first_idr_stream_drained();
    true
}
