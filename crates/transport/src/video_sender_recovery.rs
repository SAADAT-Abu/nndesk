//! 发送端选择阶段恢复协调器：统一拥有 IDR 需求状态、延迟关键帧、首帧排空保护抑制与出队恢复裁决，
//! 供生产视频发送循环与整形链路确定性回归测试共用同一状态转换，避免测试绕过真实协调逻辑。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    video_idr_demand::{IdrNeededCallback, SenderIdrDemandState, sync_and_fire_idr_if_needed},
    video_queue::{QueuedVideoFrame, VideoFrameBacklog},
};

/// 协调器处理刚出队帧后的确定性选择结果。
#[derive(Debug)]
pub enum SenderFrameSelection {
    /// 首帧完整 IDR 仍在排空：当前关键帧已存入延迟槽等待后续合并/发送。
    Deferred,
    /// 当前帧因参考链等待 IDR 被跳过（含无法修复断链的旧/非修复关键帧），并已按节流状态轮询恢复回调。
    SkippedDelta,
    /// 帧可进入预算等待与写流阶段，同时携带其是否真正修复了参考链。
    Ready {
        frame: QueuedVideoFrame,
        is_keepalive: bool,
        keyframe_repairs_chain: bool,
    },
}

/// 延迟关键帧在每轮发送前重新解析的结果。
#[derive(Debug)]
pub enum SenderDeferredOutcome {
    /// 当前没有延迟关键帧。
    Idle,
    /// 首帧完整 IDR 仍在排空，延迟关键帧继续保留并等待再次评估。
    StillDraining,
    /// 队列已出现更新 IDR，旧延迟关键帧按正常替换记账并丢弃。
    Superseded,
    /// 等待期间参考链再次断裂，延迟关键帧已无法修复当前断链，必须丢弃并维持 IDR 请求。
    Stale,
    /// 保护已结束，延迟关键帧刷新入队时间后进入发送选择。
    Ready {
        frame: QueuedVideoFrame,
        is_keepalive: bool,
    },
}

/// 发送端选择阶段恢复协调器：集中管理 `SenderIdrDemandState` 与延迟关键帧，
/// 消除发送循环中散落的抑制开关、回调同步和出队恢复特判，确保每轮只保留一个待触发恢复需求。
#[derive(Debug, Default)]
pub struct SenderRecoveryCoordinator {
    idr_state: SenderIdrDemandState,
    deferred_keyframe: Option<(QueuedVideoFrame, bool)>,
}

impl SenderRecoveryCoordinator {
    /// 创建初始健康、无恢复回调抑制且无延迟关键帧的协调器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回内部 IDR 需求状态机只读引用，供发送循环与回归测试核对跳过/节流状态。
    pub fn idr_state(&self) -> &SenderIdrDemandState {
        &self.idr_state
    }

    /// 返回当前是否处于首帧 IDR 排空保护导致的恢复回调抑制期。
    pub fn is_recovery_suppressed(&self) -> bool {
        self.idr_state.is_recovery_suppressed()
    }

    /// 返回当前是否存在等待首帧排空结束后再评估的关键帧。
    pub fn has_deferred_keyframe(&self) -> bool {
        self.deferred_keyframe.is_some()
    }

    /// 统一同步共享跳过标志原子位，并在需要时触发外部 IDR 请求回调。
    fn sync_and_fire(
        &self,
        shared_skip_flag: &AtomicBool,
        should_fire: bool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        sync_and_fire_idr_if_needed(
            &self.idr_state,
            shared_skip_flag,
            should_fire,
            on_idr_needed,
        );
        should_fire
    }

    /// 每轮发送循环开始时的统一门控：按队列首帧排空态与延迟关键帧设置回调抑制，
    /// 轮询已到期的节流尾沿/催促回调并同步共享跳过标志；返回本次是否触发回调。
    pub fn begin_cycle(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        let first_idr_draining = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_first_idr_stream_draining();
        self.idr_state
            .set_recovery_suppressed(first_idr_draining || self.deferred_keyframe.is_some());
        let fire = self.idr_state.poll_scheduled_callback(now);
        self.sync_and_fire(shared_skip_flag, fire, on_idr_needed)
    }

    /// 在首帧排空确认/延迟关键帧清空后解除保护抑制，并立即重评估累计的恢复需求；
    /// 保护结束瞬间只触发一次合并后的回调，绝不产生 0ms 空转。
    pub fn release_protection_if_ready(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        let first_idr_draining = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_first_idr_stream_draining();
        if first_idr_draining || !self.idr_state.is_recovery_suppressed() {
            return false;
        }
        self.idr_state.set_recovery_suppressed(false);
        let fire = self.idr_state.poll_scheduled_callback(now);
        self.sync_and_fire(shared_skip_flag, fire, on_idr_needed)
    }

    /// 轮询节流尾沿与持续等待催促回调，并同步共享跳过标志。
    pub fn poll_scheduled_callback(
        &mut self,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        let fire = self.idr_state.poll_scheduled_callback(now);
        self.sync_and_fire(shared_skip_flag, fire, on_idr_needed)
    }

    /// 返回当前队列空闲时下一次恢复回调或催促唤醒的正等待时长（保护抑制期间返回 `None`）。
    pub fn next_wakeup_delay(&self, now: Instant) -> Option<Duration> {
        self.idr_state.next_wakeup_delay(now)
    }

    /// 记录一次 GoP/参考链断裂事件并驱动统一回调抑制与节流状态机；返回本次是否触发回调。
    pub fn note_gop_broken(
        &mut self,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        let fire = self.idr_state.on_gop_broken(now);
        self.sync_and_fire(shared_skip_flag, fire, on_idr_needed)
    }

    /// 消费队列维护或原子出队产生的断链裁决并驱动恢复回调状态机；返回本次是否触发回调。
    pub fn recover_from_queue_break(
        &mut self,
        chain_broken: bool,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> bool {
        if chain_broken {
            self.note_gop_broken(now, shared_skip_flag, on_idr_needed)
        } else {
            false
        }
    }

    /// 持续断链下拒绝旧/非修复关键帧时维持恢复请求：
    /// 已处于跳过态则轮询节流尾沿，否则记录一次断链并按既有节流规则触发回调，绝不静默丢失 IDR 需求。
    pub fn maintain_idr_request_for_stale_keyframe(
        &mut self,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) {
        if self.idr_state.is_skipping_deltas() {
            let _ = self.poll_scheduled_callback(now, shared_skip_flag, on_idr_needed);
        } else {
            let _ = self.note_gop_broken(now, shared_skip_flag, on_idr_needed);
        }
        shared_skip_flag.store(true, Ordering::Release);
    }

    /// 路径代次切换时彻底清理旧 epoch 的延迟关键帧与恢复状态：
    /// 旧链路上缓存的首帧延迟关键帧绝不能再污染新链路首帧，必须丢弃并立即置位新 IDR 需求；
    /// 同时清除旧节流窗口与排空抑制，让下一次循环立即触发一次干净 IDR 请求并保持跳过标志一致。
    pub fn on_route_epoch_reset(&mut self, now: Instant, shared_skip_flag: &AtomicBool) {
        self.deferred_keyframe = None;
        self.idr_state.reset_for_route_epoch(now);
        shared_skip_flag.store(true, Ordering::Release);
    }

    /// 预算暂停时清空延迟关键帧并替换为全新健康 IDR 状态机：旧节流计时、断链跳过和催促回调全部失效，
    /// 暂停期间即使外部误走一轮门控也不会产生 IDR 回调；共享跳过标志同步清零，避免编码侧继续被旧断链锁定。
    pub(crate) fn on_budget_paused(&mut self, shared_skip_flag: &AtomicBool) {
        self.deferred_keyframe = None;
        self.idr_state = SenderIdrDemandState::new();
        shared_skip_flag.store(false, Ordering::Release);
    }

    /// 预算恢复时重新进入断链/跳过增量状态：复用路由代次的干净 IDR 重置语义，
    /// 让下一轮 `begin_cycle` 只触发一次立即恢复请求，后续仍受既有 150ms 节流与 500ms 催促状态机约束。
    pub(crate) fn on_budget_resumed(&mut self, now: Instant, shared_skip_flag: &AtomicBool) {
        self.idr_state.reset_for_route_epoch(now);
        shared_skip_flag.store(true, Ordering::Release);
    }

    /// 关键帧完成出队确认时更新需求状态：只有真正修复参考链的新 IDR 才解除跳过与待触发需求，
    /// 旧保留/延迟 IDR 必须保留现有断链恢复状态。
    pub fn on_keyframe_dequeued(&mut self, repairs_chain: bool, shared_skip_flag: &AtomicBool) {
        if repairs_chain {
            self.idr_state.on_keyframe_dequeued();
            shared_skip_flag.store(false, Ordering::Release);
        } else {
            shared_skip_flag.store(self.idr_state.is_skipping_deltas(), Ordering::Release);
        }
    }

    /// 关键帧完整写入流后更新需求状态：只有真正修复参考链的新 IDR 才清除断链等待计时器。
    pub fn on_keyframe_sent(&mut self, repairs_chain: bool, shared_skip_flag: &AtomicBool) {
        if repairs_chain {
            self.idr_state.on_keyframe_sent();
            shared_skip_flag.store(false, Ordering::Release);
        } else {
            shared_skip_flag.store(self.idr_state.is_skipping_deltas(), Ordering::Release);
        }
    }

    /// 处理刚出队的视频帧：只要队列仍处于持续断链且当前关键帧不够新（`!repairs_chain`），
    /// 就直接拒绝发送并维持 IDR 请求，与一次性 `drop_broke_reference_chain` 通知是否已消费无关；
    /// 只有真正修复参考链的关键帧才允许进入首帧排空延迟或普通写入路径。
    pub fn handle_dequeued_frame(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        frame: QueuedVideoFrame,
        is_keepalive: bool,
        now: Instant,
        shared_skip_flag: &AtomicBool,
        on_idr_needed: &IdrNeededCallback,
    ) -> SenderFrameSelection {
        if frame.is_keyframe() {
            let (first_idr_draining, repairs_chain) = {
                let mut guard = backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let first_idr_draining = guard.is_first_idr_stream_draining();
                let repairs_chain = guard.acknowledge_reference_chain_keyframe(&frame);
                (first_idr_draining, repairs_chain)
            };
            if !repairs_chain {
                self.maintain_idr_request_for_stale_keyframe(now, shared_skip_flag, on_idr_needed);
                return SenderFrameSelection::SkippedDelta;
            }
            if first_idr_draining {
                self.deferred_keyframe = Some((frame, is_keepalive));
                return SenderFrameSelection::Deferred;
            }
            self.on_keyframe_dequeued(repairs_chain, shared_skip_flag);
            return SenderFrameSelection::Ready {
                frame,
                is_keepalive,
                keyframe_repairs_chain: repairs_chain,
            };
        }
        if self.idr_state.is_skipping_deltas() {
            let _ = self.poll_scheduled_callback(now, shared_skip_flag, on_idr_needed);
            return SenderFrameSelection::SkippedDelta;
        }
        SenderFrameSelection::Ready {
            frame,
            is_keepalive,
            keyframe_repairs_chain: false,
        }
    }

    /// 记录一帧完整写入流后的生产状态转换：关键帧触发首帧排空保护与需求状态更新，
    /// 随后在队列锁内累计发送指标，保证发送循环与测试复用同一条成功路径。
    pub fn record_frame_write_success(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        is_keyframe: bool,
        is_keepalive: bool,
        keyframe_repairs_chain: bool,
        shared_skip_flag: &AtomicBool,
    ) {
        if is_keyframe {
            self.on_keyframe_sent(keyframe_repairs_chain, shared_skip_flag);
        }
        let mut guard = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if is_keyframe {
            guard.begin_first_idr_stream_drain();
        }
        guard.record_sent_with_kind(is_keepalive);
    }

    /// 每轮发送前重新解析延迟关键帧：首帧排空未结束时继续保留待下一轮；
    /// 若队列已有更新 IDR 则按正常替换清理，否则刷新入队时间后返回可发送帧。
    pub fn resolve_deferred_keyframe(
        &mut self,
        backlog: &Arc<StdMutex<VideoFrameBacklog>>,
        now: Instant,
    ) -> SenderDeferredOutcome {
        let Some((frame, is_keepalive)) = self.deferred_keyframe.take() else {
            return SenderDeferredOutcome::Idle;
        };
        let mut guard = backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_first_idr_stream_draining() {
            drop(guard);
            self.deferred_keyframe = Some((frame, is_keepalive));
            return SenderDeferredOutcome::StillDraining;
        }
        if guard.has_pending_keyframe() {
            guard.record_superseded_by_keyframe();
            return SenderDeferredOutcome::Superseded;
        }
        // 发布前必须重新确认参考链：等待期间若发生新丢帧，旧 deferred IDR 可能已经不够新。
        let repairs_chain = guard.acknowledge_reference_chain_keyframe(&frame);
        drop(guard);
        if !repairs_chain {
            return SenderDeferredOutcome::Stale;
        }
        let mut frame = frame;
        // 仅因等待首帧排空而延迟，不应把等待耗时计入宽松关键帧预算导致误弃。
        frame.enqueued_at = now;
        SenderDeferredOutcome::Ready {
            frame,
            is_keepalive,
        }
    }
}
