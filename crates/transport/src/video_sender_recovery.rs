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
    /// 当前增量 P 帧因参考链等待 IDR 被跳过，并已按节流状态轮询恢复回调。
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

    /// 路径代次切换时标记旧链断裂但不立即触发回调，只同步跳过标志等待后续统一调度。
    pub fn on_route_epoch_reset(&mut self, now: Instant, shared_skip_flag: &AtomicBool) {
        let _ = self.idr_state.on_gop_broken(now);
        shared_skip_flag.store(self.idr_state.is_skipping_deltas(), Ordering::Release);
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

    /// 处理刚出队的视频帧：在出队确认后执行首帧排空延迟、参考链修复确认或增量跳过裁决，
    /// 对可发送帧返回携带修复标记的就绪选择结果。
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
        drop(guard);
        let mut frame = frame;
        // 仅因等待首帧排空而延迟，不应把等待耗时计入宽松关键帧预算导致误弃。
        frame.enqueued_at = now;
        SenderDeferredOutcome::Ready {
            frame,
            is_keepalive,
        }
    }
}
