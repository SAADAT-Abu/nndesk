//! Plane 2 接收端按 `display_id` 独立分槽的有界保序视频帧队列与 `StreamReset` 500ms 周期催促自愈状态机。
//!
//! 每个 `display_id` 拥有独立交付水位、缓冲配额、等待 IDR 标记、最新关键帧流序号与催促计时器，
//! 彻底隔离多屏淘汰与催促状态，并严密丢弃 `draining_gop` 晚于新一代 IDR 到达的过期旧帧。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use nndesk_application::ports::transport::IncomingVideoFrame;
use tokio::sync::Notify;
use tracing::trace;

use crate::{
    video_idr_demand::IDR_STALL_REMINDER_INTERVAL,
    video_incoming_slot::{BufferedIncomingFrame, IncomingVideoState, is_incoming_keyframe},
};

/// 单个屏幕允许缓冲的最大入站帧数（与旧版单屏窗口一致）。
pub const MAX_BUFFERED_FRAMES_PER_DISPLAY: usize = 6;
/// 单连接最多同时跟踪的屏幕槽位数，防止异常 `display_id` 无限增长。
pub const MAX_TRACKED_DISPLAYS: usize = 16;
/// 某屏幕持续无帧而其它屏幕仍在出帧超过该时长时，视为已被放弃，停止对其周期催促。
const ABANDONED_DISPLAY_TIMEOUT: Duration = Duration::from_secs(8);
/// 跨流轻微乱序到达时的最大重排宽限（8ms）。
const INCOMING_REORDER_GRACE: Duration = Duration::from_millis(8);

/// 主控端从 Plane 2 视频队列消费的强类型接收事件，显式暴露 `StreamReset` 断链信号。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VideoRecvEvent {
    /// 一帧已通过重排校验的完整视频包。
    Frame(IncomingVideoFrame),
    /// 入站 GoP 视频流被对端 `reset()`、半截截断或持续等待 IDR 超时催促（携带受影响屏幕）。
    StreamReset { display_id: Option<u16> },
}

/// 接收端按屏幕分槽的有界保序视频帧与 `StreamReset` 自愈事件队列。
pub struct IncomingVideoQueue {
    state: StdMutex<IncomingVideoState>,
    notify: Notify,
}

impl IncomingVideoQueue {
    /// 创建空的分槽入站视频帧队列。
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(IncomingVideoState::default()),
            notify: Notify::new(),
        })
    }

    /// 获取内部状态互斥锁（容忍中毒恢复以杜绝级联崩溃）。
    fn lock(&self) -> std::sync::MutexGuard<'_, IncomingVideoState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 推入完整解码输入帧（无流序号快捷入口，保持既有单测兼容）。
    pub fn push(&self, frame: IncomingVideoFrame) {
        self.push_from_stream(None, frame);
    }

    /// 按可选 QUIC 单调流序号推入完整视频帧：在同一屏幕内执行 `draining_gop` 旧流迟到帧严密丢弃、
    /// 新 IDR 清旧帧与满队淘汰，绝不触碰其它屏幕的缓冲帧、交付水位或等待 IDR 状态。
    pub fn push_from_stream(&self, stream_id: Option<u64>, frame: IncomingVideoFrame) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        let now = Instant::now();
        let seq = frame.header.frame_seq;
        let display_id = frame.header.display_id;
        let keyframe = is_incoming_keyframe(&frame);

        let slot = state.slot_mut(display_id);
        if matches!((stream_id, slot.latest_keyframe_stream_id), (Some(sid), Some(kf)) if sid < kf)
        {
            trace!(frame_seq = seq, display_id, "丢弃 draining_gop 旧流迟到帧");
            return;
        }
        slot.last_frame_at = Some(now);
        let slot_last = slot.last_delivered_seq;
        let slot_kf_seq = slot.latest_keyframe_seq;
        if keyframe {
            slot.awaiting_idr_after_reset = false;
            slot.next_reset_reminder_at = None;
            slot.latest_keyframe_seq = Some(seq);
            if let Some(sid) = stream_id {
                slot.latest_keyframe_stream_id = Some(sid);
            }
            state.unattributed_awaiting_idr = false;
            state.unattributed_next_reminder_at = None;
            state
                .pending_resets
                .retain(|p| *p != Some(display_id) && p.is_some());
            if slot_last.is_some_and(|last| seq <= last) {
                state.frames.retain(|(d, _), _| *d != display_id);
                state.slot_mut(display_id).last_delivered_seq = None;
            } else {
                state
                    .frames
                    .retain(|(d, s), _| *d != display_id || *s >= seq);
            }
        } else if slot_last.is_some_and(|last| seq <= last)
            || slot_kf_seq.is_some_and(|kf_seq| seq < kf_seq)
        {
            trace!(frame_seq = seq, display_id, "丢弃本屏迟到乱序旧视频帧");
            return;
        }

        state.frames.insert(
            (display_id, seq),
            BufferedIncomingFrame {
                frame,
                arrived_at: now,
            },
        );

        let mut evicted = false;
        while state.buffered_count(display_id) > MAX_BUFFERED_FRAMES_PER_DISPLAY {
            let Some(victim) = state
                .frames
                .iter()
                .find(|((d, _), e)| *d == display_id && !is_incoming_keyframe(&e.frame))
                .map(|(k, _)| *k)
                .or_else(|| state.frames.keys().find(|(d, _)| *d == display_id).copied())
            else {
                break;
            };
            state.frames.remove(&victim);
            evicted = true;
        }
        if evicted && !state.has_keyframe(display_id) {
            state.mark_awaiting(display_id, now);
        }
        drop(state);
        self.notify.notify_waiters();
    }

    /// 记录一次入站视频 GoP 流被 `reset()` 或半截断开事件（保持既有调用签名兼容）。
    pub fn record_stream_reset(&self, display_id: Option<u16>) {
        let _ = self.record_stream_reset_from_stream(None, display_id, None);
    }

    /// 携带可选 QUIC 流序号与最后帧序号记录 `StreamReset`：若该流已被更高流序号的新 IDR 接替则静默忽略并返回 `false`，
    /// 防止 `draining_gop` 被新 IDR 斩断时反向误触发多余的 `RequestIdr` 风暴。
    pub fn record_stream_reset_from_stream(
        &self,
        stream_id: Option<u64>,
        display_id: Option<u16>,
        ref_frame_seq: Option<u64>,
    ) -> bool {
        let mut state = self.lock();
        if state.closed {
            return false;
        }
        let target = display_id.or_else(|| {
            if state.slots.len() == 1 {
                return state.slots.keys().next().copied();
            }
            let mut fresh_pending = state
                .slots
                .iter()
                .filter(|(_, s)| s.last_frame_at.is_none() && !s.awaiting_idr_after_reset)
                .map(|(id, _)| *id);
            let candidate = fresh_pending.next()?;
            fresh_pending.next().is_none().then_some(candidate)
        });
        let now = Instant::now();
        match target {
            Some(d) => {
                if state
                    .slots
                    .get(&d)
                    .is_some_and(|slot| slot.is_superseded(stream_id, ref_frame_seq))
                    || state.has_keyframe(d)
                {
                    return false;
                }
                state.mark_awaiting(d, now);
            }
            None => {
                state.unattributed_awaiting_idr = true;
                state.unattributed_next_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
                state.push_pending_reset(None);
            }
        }
        drop(state);
        self.notify.notify_waiters();
        true
    }

    /// 返回是否存在任一屏幕因 `StreamReset` 或满队溢出正处于等待全新 IDR 恢复状态。
    pub fn is_awaiting_idr_after_reset(&self) -> bool {
        let state = self.lock();
        !state.closed
            && (state.unattributed_awaiting_idr
                || state.slots.values().any(|s| s.awaiting_idr_after_reset))
    }

    /// 返回指定屏幕是否正处于等待全新 IDR 恢复状态。
    pub fn is_display_awaiting_idr(&self, display_id: u16) -> bool {
        let state = self.lock();
        !state.closed
            && state
                .slots
                .get(&display_id)
                .is_some_and(|s| s.awaiting_idr_after_reset)
    }

    /// 返回指定屏幕当前缓冲的待交付帧数（供多屏隔离回归测试精确断言）。
    pub fn buffered_frames_for(&self, display_id: u16) -> usize {
        self.lock().buffered_count(display_id)
    }

    /// 预注册即将接收首帧的已订阅屏幕槽位：若该屏幕首帧在 0 字节到达前即遭 `RESET_STREAM`，
    /// 接收队列可将其精确归因至该待首帧屏幕而非退化为无归属广播或误伤已出画主屏。
    pub fn register_display(&self, display_id: u16) {
        let mut state = self.lock();
        if !state.closed {
            let _ = state.slot_mut(display_id);
        }
    }

    /// 退订屏幕时清理其全部缓冲帧、挂起信号与状态槽（幂等），避免已退订副屏持续催促 IDR。
    pub fn release_display(&self, display_id: u16) {
        let mut state = self.lock();
        state.purge_display(display_id);
        drop(state);
        self.notify.notify_waiters();
    }

    /// 暴露内部唤醒通知器，供 `run_video_receiver` 在新流重置挂载时即时重算 `500ms` 催促倒计时。
    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    /// 非阻塞原子取出最早挂起的 `StreamReset` 信号。
    pub fn take_stream_reset(&self) -> Option<Option<u16>> {
        self.lock().pending_resets.pop_front()
    }

    /// 计算距离任一屏幕下一次 `500ms` 未收到 IDR 周期催促还需等待的最短时长。
    pub(crate) fn next_reset_reminder_delay(&self, now: Instant) -> Option<Duration> {
        let state = self.lock();
        if state.closed {
            return None;
        }
        let unattributed_due = state
            .unattributed_awaiting_idr
            .then_some(state.unattributed_next_reminder_at)
            .flatten();
        state
            .slots
            .values()
            .filter(|s| s.awaiting_idr_after_reset)
            .filter_map(|s| s.next_reset_reminder_at)
            .chain(unattributed_due)
            .min()
            .map(|due| due.saturating_duration_since(now))
    }

    /// 推进各屏幕独立的 `500ms` 催促计时器：到期屏幕重挂 `StreamReset` 并返回 `true`；
    /// 已缓冲关键帧的屏幕自动解除等待；被放弃的屏幕（其它屏幕持续出帧而它 8 秒无帧）停止催促。
    pub(crate) fn poll_reset_reminder(&self, now: Instant) -> bool {
        let mut state = self.lock();
        if state.closed {
            return false;
        }
        let newest_frame_at = state.slots.values().filter_map(|s| s.last_frame_at).max();
        let awaiting: Vec<u16> = state
            .slots
            .iter()
            .filter(|(_, s)| s.awaiting_idr_after_reset)
            .map(|(id, _)| *id)
            .collect();
        let mut fired = false;
        if state.unattributed_awaiting_idr
            && state
                .unattributed_next_reminder_at
                .is_some_and(|due| now >= due)
        {
            state.unattributed_next_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
            state.push_pending_reset(None);
            fired = true;
        }
        for display_id in awaiting {
            let has_kf = state.has_keyframe(display_id);
            let Some(slot) = state.slots.get_mut(&display_id) else {
                continue;
            };
            let abandoned = newest_frame_at
                .zip(slot.last_frame_at)
                .is_some_and(|(newest, own)| {
                    newest.saturating_duration_since(own) >= ABANDONED_DISPLAY_TIMEOUT
                });
            if has_kf || abandoned {
                slot.awaiting_idr_after_reset = false;
                slot.next_reset_reminder_at = None;
                continue;
            }
            if slot.next_reset_reminder_at.is_some_and(|due| now >= due) {
                slot.next_reset_reminder_at = Some(now + IDR_STALL_REMINDER_INTERVAL);
                state.push_pending_reset(Some(display_id));
                fired = true;
            }
        }
        drop(state);
        if fired {
            self.notify.notify_waiters();
        }
        fired
    }

    /// 标记入站队列关闭并唤醒所有已注册的等待者。
    pub fn close(&self) {
        self.lock().closed = true;
        self.notify.notify_waiters();
    }

    /// 等待并弹出下一条强类型接收事件（完整视频帧或 `StreamReset` 信号）。
    pub async fn pop_event(&self) -> Option<VideoRecvEvent> {
        self.pop_internal(true).await
    }

    /// 等待并按序弹出下一帧完整视频包（保持 `PeerTransport::recv_video_frame` 兼容语义）。
    pub async fn pop(&self) -> Option<IncomingVideoFrame> {
        match self.pop_internal(false).await {
            Some(VideoRecvEvent::Frame(frame)) => Some(frame),
            Some(VideoRecvEvent::StreamReset { .. }) | None => None,
        }
    }

    /// 重置优先；仅比较各屏队首的等待时间，就绪者从上次交付的下一屏开始轮转。
    async fn pop_internal(&self, emit_reset_events: bool) -> Option<VideoRecvEvent> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let wait_for: Option<Duration> = {
                let now = Instant::now();
                let mut state = self.lock();

                if emit_reset_events {
                    while let Some(pending) = state.pending_resets.pop_front() {
                        if pending.is_some_and(|d| state.has_keyframe(d)) {
                            continue;
                        }
                        return Some(VideoRecvEvent::StreamReset {
                            display_id: pending,
                        });
                    }
                }

                let decision = state
                    .slots
                    .iter()
                    .filter_map(|(&display_id, slot)| {
                        let (&key, entry) = state
                            .frames
                            .range((display_id, 0)..=(display_id, u64::MAX))
                            .next()?;
                        let in_order = slot
                            .last_delivered_seq
                            .is_none_or(|last| key.1 <= last.saturating_add(1));
                        let buffer_full =
                            state.buffered_count(display_id) >= MAX_BUFFERED_FRAMES_PER_DISPLAY;
                        let elapsed = now.saturating_duration_since(entry.arrived_at);
                        let ready = is_incoming_keyframe(&entry.frame)
                            || in_order
                            || buffer_full
                            || elapsed >= INCOMING_REORDER_GRACE
                            || state.closed;
                        let delay =
                            (!ready).then(|| INCOMING_REORDER_GRACE.saturating_sub(elapsed));
                        Some((key, delay))
                    })
                    .min_by_key(|((display_id, _), delay)| {
                        (*delay, display_id.wrapping_sub(state.next_display))
                    });

                match decision {
                    Some((key, None)) => {
                        if let Some(entry) = state.frames.remove(&key) {
                            let (display_id, seq) = key;
                            state.slot_mut(display_id).last_delivered_seq = Some(seq);
                            state.next_display = display_id.wrapping_add(1);
                            return Some(VideoRecvEvent::Frame(entry.frame));
                        }
                        None
                    }
                    Some((_, Some(delay))) => Some(delay),
                    None if state.closed => return None,
                    None => None,
                }
            };

            if let Some(delay) = wait_for {
                tokio::select! {
                    biased;
                    _ = notified => {}
                    _ = tokio::time::sleep(delay) => {}
                }
            } else {
                notified.await;
            }
        }
    }
}
