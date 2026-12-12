//! Plane 2 接收端按屏幕分槽的内部缓冲容器与 `draining_gop` 旧流淘汰判定辅助结构。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    time::Instant,
};

use nndesk_application::ports::transport::IncomingVideoFrame;
use nndesk_protocol::FrameFlags;

use crate::{
    video_idr_demand::IDR_STALL_REMINDER_INTERVAL, video_incoming_queue::MAX_TRACKED_DISPLAYS,
};

/// 缓冲在入站重排窗口中的单帧视频包及其到达时刻。
pub(crate) struct BufferedIncomingFrame {
    pub(crate) frame: IncomingVideoFrame,
    pub(crate) arrived_at: Instant,
}

/// 单个屏幕的独立接收状态槽：维护本屏交付水位、最新关键帧流序号与 `StreamReset` 催促计时。
#[derive(Default)]
pub(crate) struct DisplayRecvSlot {
    pub(crate) last_delivered_seq: Option<u64>,
    pub(crate) latest_keyframe_seq: Option<u64>,
    pub(crate) latest_keyframe_stream_id: Option<u64>,
    pub(crate) awaiting_idr_after_reset: bool,
    pub(crate) next_reset_reminder_at: Option<Instant>,
    pub(crate) last_frame_at: Option<Instant>,
}

impl DisplayRecvSlot {
    /// 判断给定可选 QUIC 流序号或参考帧序号是否已被本屏更新一代 GoP 的关键帧淘汰。
    pub(crate) fn is_superseded(&self, stream_id: Option<u64>, ref_seq: Option<u64>) -> bool {
        if let (Some(sid), Some(kf_sid)) = (stream_id, self.latest_keyframe_stream_id) {
            return sid < kf_sid;
        }
        stream_id.is_none()
            && matches!((ref_seq, self.latest_keyframe_seq), (Some(s), Some(kf)) if s < kf)
    }
}

/// 按屏聚合连续区间，序号仅在同一屏内比较。
pub(crate) type FrameKey = (u16, u64);

/// `IncomingVideoQueue` 受互斥锁保护的完整内部状态。
#[derive(Default)]
pub(crate) struct IncomingVideoState {
    pub(crate) frames: BTreeMap<FrameKey, BufferedIncomingFrame>,
    pub(crate) next_display: u16,
    pub(crate) slots: HashMap<u16, DisplayRecvSlot>,
    pub(crate) unattributed_awaiting_idr: bool,
    pub(crate) unattributed_next_reminder_at: Option<Instant>,
    pub(crate) pending_resets: VecDeque<Option<u16>>,
    pub(crate) closed: bool,
}

impl IncomingVideoState {
    /// 判断指定屏幕当前是否已缓冲可立即恢复解码的关键帧。
    pub(crate) fn has_keyframe(&self, display_id: u16) -> bool {
        self.frames
            .iter()
            .any(|((d, _), e)| *d == display_id && is_incoming_keyframe(&e.frame))
    }

    /// 统计指定屏幕当前占用的缓冲帧数（总量不超过 `16 × 6`，线性扫描开销可忽略）。
    pub(crate) fn buffered_count(&self, display_id: u16) -> usize {
        self.frames.keys().filter(|(d, _)| *d == display_id).count()
    }

    /// 去重追加一条待发 `StreamReset` 信号，保证每个屏幕至多挂起一条，队列天然有界。
    pub(crate) fn push_pending_reset(&mut self, display_id: Option<u16>) {
        if !self.pending_resets.contains(&display_id) {
            self.pending_resets.push_back(display_id);
        }
    }

    /// 移除指定屏幕的全部缓冲帧、挂起信号与状态槽（退订或槽位淘汰时调用）。
    pub(crate) fn purge_display(&mut self, display_id: u16) {
        self.frames.retain(|(d, _), _| *d != display_id);
        self.slots.remove(&display_id);
        self.pending_resets.retain(|p| *p != Some(display_id));
    }

    /// 获取（必要时创建）屏幕状态槽：超过上限时淘汰最久未出帧的其它屏幕，确保内存严格有界。
    pub(crate) fn slot_mut(&mut self, display_id: u16) -> &mut DisplayRecvSlot {
        if !self.slots.contains_key(&display_id)
            && self.slots.len() >= MAX_TRACKED_DISPLAYS
            && let Some(victim) = self
                .slots
                .iter()
                .min_by_key(|(_, s)| s.last_frame_at)
                .map(|(id, _)| *id)
        {
            self.purge_display(victim);
        }
        self.slots.entry(display_id).or_default()
    }

    /// 将指定屏幕标记为等待全新 IDR，并挂起一条 `StreamReset` 与 `500ms` 催促计时。
    pub(crate) fn mark_awaiting(&mut self, display_id: u16, now: Instant) {
        let slot = self.slot_mut(display_id);
        slot.awaiting_idr_after_reset = true;
        slot.next_reset_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
        self.push_pending_reset(Some(display_id));
    }
}

/// 判断入站视频帧是否携带协议层 `FrameFlags::KEY_FRAME` 关键帧标志。
pub(crate) fn is_incoming_keyframe(frame: &IncomingVideoFrame) -> bool {
    (frame.header.flags & FrameFlags::KEY_FRAME) != 0
}
