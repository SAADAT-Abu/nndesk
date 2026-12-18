//! Plane 2 视频零积压调度队列：待发超限或超时即时淘汰旧帧、保护关键帧（IDR）、
//! 区分静态保活脉冲帧与常规运动帧，并追踪队列侧丢帧断链信号防止 bufferbloat 与死锁。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use bytes::Bytes;
use nndesk_domain::TransportPathKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader};

use crate::video_idr_demand::relay_delta_deadline;

/// 默认视频待发队列上限：最多保留 4 帧（容忍 30fps 下约 130ms 瞬时抖动，避免误丢 P 帧破坏参考链）。
pub const DEFAULT_MAX_PENDING_VIDEO_FRAMES: usize = 4;
/// 默认单帧视频发送超时预算（毫秒），超时触发流 `reset()` 防止陈旧帧阻塞新帧。
pub const DEFAULT_VIDEO_FRAME_TIMEOUT: Duration = Duration::from_millis(120);

const MAX_DELTA_BUDGET: Duration = Duration::from_millis(2_500);
const RELAY_MIN_KEYFRAME_BUDGET: Duration = Duration::from_millis(2_500);
const FIRST_FRAME_SLOW_LINK_MIN_BUDGET: Duration = Duration::from_millis(6_000);
const MAX_KEYFRAME_BUDGET: Duration = Duration::from_secs(8);
const SLOW_LINK_RTT_THRESHOLD: Duration = Duration::from_millis(40);
/// 触发按帧字节体积动态放宽传输预算的大关键帧门槛（64 KiB），保护 4K / 高纹理 IDR 不被窄预算腰斩。
const LARGE_KEYFRAME_THRESHOLD_BYTES: usize = 64 * 1024;
const LAN_CONSERVATIVE_IDR_KBPS: u64 = 8_000;
const WAN_CONSERVATIVE_IDR_KBPS: u64 = 4_000;
const RELAY_CONSERVATIVE_IDR_KBPS: u64 = 1_500;
const LAN_AWDL_KEYFRAME_MARGIN: Duration = Duration::from_millis(180);

/// Plane 2 视频零积压队列配置。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoQueueConfig {
    pub max_pending_frames: usize,
    pub frame_timeout: Duration,
    pub keyframe_timeout_multiplier: u32,
}

impl Default for VideoQueueConfig {
    /// 返回面向低延迟桌面串流的默认配置（深度 4 帧、120ms 超时、关键帧 2 倍保护预算）。
    fn default() -> Self {
        Self {
            max_pending_frames: DEFAULT_MAX_PENDING_VIDEO_FRAMES,
            frame_timeout: DEFAULT_VIDEO_FRAME_TIMEOUT,
            keyframe_timeout_multiplier: 2,
        }
    }
}

/// Plane 2 视频队列运行期可观测指标，供 ABR 反馈与拥塞测试精确断言。
///
/// 严格区分真实拥塞丢帧（积压溢出、超时过期、慢流中止）、新 IDR 主动替换旧参考链的正常清理
/// （`superseded_by_keyframe_frames`）与 1~2fps 静态保活脉冲帧（`sent_keepalive_frames`）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VideoQueueMetrics {
    pub enqueued_frames: u64,
    pub sent_frames: u64,
    pub sent_keepalive_frames: u64,
    pub dropped_backlog_frames: u64,
    pub dropped_expired_frames: u64,
    pub reset_in_flight_streams: u64,
    pub superseded_by_keyframe_frames: u64,
    pub received_reset_streams: u64,
}

impl VideoQueueMetrics {
    /// 返回发送侧因真实拥塞（队列溢出、超时过期或慢流中断）丢弃的视频帧总数，供 ABR 感知拥塞背压；
    /// 刻意不包含新 IDR 主动淘汰旧 P 帧的正常参考链刷新计数。
    pub fn total_send_drops(&self) -> u64 {
        self.dropped_backlog_frames
            .saturating_add(self.dropped_expired_frames)
            .saturating_add(self.reset_in_flight_streams)
    }

    /// 返回累计发送成功的常规运动视频帧数（总已发帧扣除静态保活脉冲帧）。
    pub fn regular_sent_frames(&self) -> u64 {
        self.sent_frames.saturating_sub(self.sent_keepalive_frames)
    }

    /// 饱和累加另一组指标：多屏分槽发送时把各屏幕（含已退役屏幕）计数聚合成连接级单调指标，
    /// 保证 ABR 游标增量永不因槽位回收而倒退。
    pub fn accumulate(&mut self, other: &VideoQueueMetrics) {
        self.enqueued_frames = self.enqueued_frames.saturating_add(other.enqueued_frames);
        self.sent_frames = self.sent_frames.saturating_add(other.sent_frames);
        self.sent_keepalive_frames = self
            .sent_keepalive_frames
            .saturating_add(other.sent_keepalive_frames);
        self.dropped_backlog_frames = self
            .dropped_backlog_frames
            .saturating_add(other.dropped_backlog_frames);
        self.dropped_expired_frames = self
            .dropped_expired_frames
            .saturating_add(other.dropped_expired_frames);
        self.reset_in_flight_streams = self
            .reset_in_flight_streams
            .saturating_add(other.reset_in_flight_streams);
        self.superseded_by_keyframe_frames = self
            .superseded_by_keyframe_frames
            .saturating_add(other.superseded_by_keyframe_frames);
        self.received_reset_streams = self
            .received_reset_streams
            .saturating_add(other.received_reset_streams);
    }
}

/// 发送循环周期维护结果：单次队列锁内完成过期修剪、断链需求消费与调度快照采集。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SenderQueueMaintenance {
    /// 本次维护后是否存在需要驱动恢复回调的参考链断裂需求。
    pub chain_broken: bool,
    pub is_empty: bool,
    pub oldest_pending_lag: Duration,
    pub first_idr_stream_draining: bool,
}

/// 发送侧一次原子出队的结果：同时给出帧、断链恢复裁决与最新排队滞留快照。
#[derive(Clone, Debug)]
pub struct SenderDequeueOutcome {
    /// 本次弹出的待发帧（队列为空或全部过期时为 `None`）。
    pub frame: Option<(QueuedVideoFrame, bool)>,
    /// 本次出队或过期修剪产生了新的断链需求且弹出的关键帧不足以修复链时为 `true`；
    /// 调用方必须疏散在途 GoP 并向发送端 IDR 需求状态机报告断链。
    pub chain_broken: bool,
    /// 弹出的关键帧是否真正满足修复阈值并已确认清除队列断链状态。
    pub keyframe_repairs_chain: bool,
    /// 出队完成后队首最旧待发帧的当前滞留时长。
    pub oldest_pending_lag: Duration,
}

/// 队列中等待发送的单帧编码视频数据。
#[derive(Clone, Debug)]
pub struct QueuedVideoFrame {
    pub header: VideoFrameHeader,
    pub payload: Bytes,
    pub enqueued_at: Instant,
}

impl QueuedVideoFrame {
    /// 判断该待发帧是否为需要优先保护的 IDR 关键帧。
    pub fn is_keyframe(&self) -> bool {
        (self.header.flags & FrameFlags::KEY_FRAME) != 0
    }

    /// 判断该待发帧是否携带协议层 `FrameFlags::STILL_KEEPALIVE` 静态保活重复 P 帧标志。
    pub fn is_still_keepalive(&self) -> bool {
        (self.header.flags & FrameFlags::STILL_KEEPALIVE) != 0
    }
}

#[derive(Clone, Debug)]
struct PendingVideoEntry {
    frame: QueuedVideoFrame,
    is_keepalive: bool,
    /// 入队时所属的路由代次，供路由切换时精准淘汰旧 epoch 待发帧。
    route_epoch: u64,
}

/// 严格零积压的视频帧调度队列（纯内存状态机，可在单元与集成测试中确定性验证）。
#[derive(Debug)]
pub struct VideoFrameBacklog {
    config: VideoQueueConfig,
    pending: VecDeque<PendingVideoEntry>,
    metrics: VideoQueueMetrics,
    current_rtt: Duration,
    current_path: TransportPathKind,
    target_bitrate_kbps: Option<u32>,
    /// 当队列因满队或超时主动丢弃了帧时置 `true`，驱动发送循环立即请求 IDR。
    drop_broke_reference_chain: bool,
    /// 参考链已断裂且尚未遇到足够新的修复 IDR：后续到达的增量 P 帧仍依赖已丢失帧。
    reference_chain_broken: bool,
    /// 断链后修复 IDR 必须严格超过的丢失帧序号（`frame_seq > broken_after_seq`）。
    broken_after_seq: Option<u64>,
    /// 发送侧是否已接管首帧交付追踪（启用后不再以 `sent_frames > 0` 误判首帧已送达）。
    first_idr_armed: bool,
    /// 首个完整 IDR 已写入 GoP 流但该流仍在排空出网中（此时禁止新 IDR 抢占/重置首帧流）。
    first_idr_stream_draining: bool,
    /// 首个完整 IDR 流已完全排空（或经确认交付）。
    first_idr_confirmed: bool,
    /// 当前队列所属的路由代次，初始为 0，随路由切换单调递增。
    route_epoch: u64,
    /// 队列曾接收过的最大 `frame_seq`，确保路由切换后的修复 IDR 必须严格超过旧代次已见序号。
    max_seen_seq: Option<u64>,
    /// 暂停边界锁定的历史最大序号；恢复武装前不得用恢复后新到帧抬高自己。
    paused_watermark_seq: Option<u64>,
    /// 队列当前所属的预算代次，由 hub 或直接 sender 的清理目标单调推进。
    budget_generation: u64,
    /// 等待发送协程处理的恢复清理代次；只有完全匹配才能消费，防止旧代次清理新代次状态。
    resume_cleanup_generation: Option<u64>,
}

impl VideoFrameBacklog {
    /// 按给定配置创建空视频待发队列，强制上限至少为 1 避免队列失效。
    /// 暂停水印与恢复清理标记初始化为未武装，避免空队列继承任何历史暂停状态。
    pub fn new(mut config: VideoQueueConfig) -> Self {
        config.max_pending_frames = config.max_pending_frames.max(1);
        config.keyframe_timeout_multiplier = config.keyframe_timeout_multiplier.max(1);
        Self {
            config,
            pending: VecDeque::with_capacity(config.max_pending_frames + 1),
            metrics: VideoQueueMetrics::default(),
            current_rtt: Duration::ZERO,
            current_path: TransportPathKind::DirectLan,
            target_bitrate_kbps: None,
            drop_broke_reference_chain: false,
            reference_chain_broken: false,
            broken_after_seq: None,
            first_idr_armed: false,
            first_idr_stream_draining: false,
            first_idr_confirmed: false,
            route_epoch: 0,
            max_seen_seq: None,
            paused_watermark_seq: None,
            budget_generation: 0,
            resume_cleanup_generation: None,
        }
    }

    /// 返回队列当前所属的路由代次，供显示槽位入队时标记帧所属 epoch。
    pub fn route_epoch(&self) -> u64 {
        self.route_epoch
    }

    /// 刷新当前传输链路的实时微秒级 RTT 与路径类型，驱动单帧发送预算自适应伸缩。
    pub fn update_link_state(&mut self, rtt: Duration, path: TransportPathKind) {
        self.current_rtt = rtt;
        self.current_path = path;
    }

    /// 刷新当前目标编码码率（kbps），用于在大体积 4K IDR 遭遇低码率链路时按真实序列化耗时动态放宽传输预算。
    pub fn update_target_bitrate(&mut self, bitrate_kbps: u32) {
        self.target_bitrate_kbps = (bitrate_kbps > 0).then_some(bitrate_kbps);
    }

    /// 返回队首最旧待发帧的当前排队滞留时长（队列为空时返回 `Duration::ZERO`），供多订阅者编码背压聚合采样。
    pub fn oldest_pending_lag(&self, now: Instant) -> Duration {
        self.pending.front().map_or(Duration::ZERO, |entry| {
            now.saturating_duration_since(entry.frame.enqueued_at)
        })
    }

    /// 返回是否已成功送达至少一帧视频画面（用于首帧 IDR 慢启动保护）。
    /// 一旦发送侧接管追踪，不再仅凭 `sent_frames > 0` 推断首帧交付，
    /// 而是等待首个完整 IDR 流排空/确认后才返回 `true`。
    pub fn has_delivered_first_frame(&self) -> bool {
        if self.first_idr_armed {
            self.first_idr_confirmed
        } else {
            self.metrics.sent_frames > 0
        }
    }

    /// 标记首个完整 IDR 已写入 GoP 流并进入排空期（后续新 IDR 必须延迟/合并而不重置该流）。
    pub fn begin_first_idr_stream_drain(&mut self) {
        if !self.first_idr_confirmed {
            self.first_idr_armed = true;
            self.first_idr_stream_draining = true;
        }
    }

    /// 标记首个完整 IDR 流已完全排空，首帧交付正式确认。
    pub fn mark_first_idr_stream_drained(&mut self) {
        if !self.first_idr_confirmed {
            self.first_idr_armed = true;
            self.first_idr_confirmed = true;
        }
        self.first_idr_stream_draining = false;
    }

    /// 首个完整 IDR 所在流在确认交付前被 reset 损坏时调用：解除排空等待但仍保持未确认态。
    pub fn abort_first_idr_stream_drain(&mut self) {
        if !self.first_idr_confirmed {
            self.first_idr_armed = true;
            self.first_idr_stream_draining = false;
        }
    }

    /// 返回首个完整 IDR 流是否仍在排空等待交付（用于延迟冗余新 IDR）。
    pub fn is_first_idr_stream_draining(&self) -> bool {
        self.first_idr_armed && !self.first_idr_confirmed && self.first_idr_stream_draining
    }

    /// 返回当前队列中是否存在待发送的 IDR 关键帧。
    pub fn has_pending_keyframe(&self) -> bool {
        self.pending.iter().any(|entry| entry.frame.is_keyframe())
    }

    /// 返回当前参考链是否仍处于断裂待修复状态。
    pub fn is_reference_chain_broken(&self) -> bool {
        self.reference_chain_broken
    }

    /// 返回断链修复 IDR 必须严格超过的丢失帧序号；未断链时返回 `None`。
    pub fn broken_after_seq(&self) -> Option<u64> {
        self.broken_after_seq
    }

    /// 判断给定关键帧是否足以修复当前断链：无断链或 `frame_seq > broken_after_seq`。
    pub fn keyframe_repairs_reference_chain(&self, frame: &QueuedVideoFrame) -> bool {
        !self.reference_chain_broken
            || self
                .broken_after_seq
                .is_none_or(|after| frame.header.frame_seq > after)
    }

    /// 当关键帧被发送侧正式出队接收时确认修复：仅在关键帧足够新时清除断链需求并返回 `true`。
    /// 旧保留/延迟 IDR 不得清除后续丢帧产生的新断链需求。
    pub fn acknowledge_reference_chain_keyframe(&mut self, frame: &QueuedVideoFrame) -> bool {
        if !self.keyframe_repairs_reference_chain(frame) {
            return false;
        }
        self.reference_chain_broken = false;
        self.broken_after_seq = None;
        self.drop_broke_reference_chain = false;
        true
    }

    /// 标记参考链因丢失指定序号帧而断裂，记录修复阈值并置即时 IDR 需求。
    fn mark_reference_chain_broken(&mut self, dropped_seq: u64) {
        self.reference_chain_broken = true;
        self.broken_after_seq = Some(
            self.broken_after_seq
                .map_or(dropped_seq, |after| after.max(dropped_seq)),
        );
        self.drop_broke_reference_chain = true;
    }

    /// 判断队列中是否已存在足以修复当前断链的关键帧（允许其后继增量正常入队）。
    fn has_pending_repair_keyframe(&self) -> bool {
        self.reference_chain_broken
            && self.pending.iter().any(|entry| {
                entry.frame.is_keyframe() && self.keyframe_repairs_reference_chain(&entry.frame)
            })
    }

    /// 原子消费一次因队列溢出或超时丢帧导致的参考链断裂标记。
    pub fn take_drop_idr_demand(&mut self) -> bool {
        std::mem::replace(&mut self.drop_broke_reference_chain, false)
    }

    /// 返回当前队列配置快照。
    pub fn config(&self) -> VideoQueueConfig {
        self.config
    }

    /// 返回当前待发帧数量。
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// 判断当前是否无待发帧。
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// 返回累计调度与丢弃指标快照。
    pub fn metrics(&self) -> VideoQueueMetrics {
        self.metrics
    }

    /// 记录一次成功通过 QUIC Uni-Stream 发送完成的常规视频帧。
    pub fn record_sent(&mut self) {
        self.record_sent_with_kind(false);
    }

    /// 记录一次成功通过 QUIC Uni-Stream 发送完成的视频帧（区分是否为静态保活脉冲帧）。
    pub fn record_sent_with_kind(&mut self, is_keepalive: bool) {
        self.metrics.sent_frames = self.metrics.sent_frames.saturating_add(1);
        if is_keepalive {
            self.metrics.sent_keepalive_frames =
                self.metrics.sent_keepalive_frames.saturating_add(1);
        }
    }

    /// 记录一次已出队但尚未写入流的帧因超过时效预算被丢弃的事件（不误计为在途流 `RESET_STREAM`）。
    pub fn record_dropped_expired(&mut self) {
        self.metrics.dropped_expired_frames = self.metrics.dropped_expired_frames.saturating_add(1);
    }

    /// 记录一次在途慢流因拥塞超时被 `reset()` 强行中止的事件（计入 ABR 拥塞反馈）。
    pub fn record_in_flight_reset(&mut self) {
        self.metrics.reset_in_flight_streams =
            self.metrics.reset_in_flight_streams.saturating_add(1);
    }

    /// 记录一次新 IDR 到达主动结束旧 GoP 流/旧增量帧的正常替换（不计入 ABR 拥塞丢帧）。
    pub fn record_superseded_by_keyframe(&mut self) {
        self.metrics.superseded_by_keyframe_frames =
            self.metrics.superseded_by_keyframe_frames.saturating_add(1);
    }

    /// 记录一次接收端观察到对端 `reset()` 丢弃旧视频流的事件。
    pub fn record_received_reset(&mut self) {
        self.metrics.received_reset_streams = self.metrics.received_reset_streams.saturating_add(1);
    }

    /// 推入常规视频帧并立即执行零积压修剪，返回本次入队被淘汰的旧帧序号列表。
    pub fn push(&mut self, frame: QueuedVideoFrame, now: Instant) -> Vec<u64> {
        self.push_with_kind(frame, false, now)
    }

    /// 推入视频帧（可显式标记是否为静态保活重复脉冲 P 帧）并执行零积压修剪。
    pub fn push_with_kind(
        &mut self,
        frame: QueuedVideoFrame,
        is_keepalive: bool,
        now: Instant,
    ) -> Vec<u64> {
        let epoch = self.route_epoch;
        self.push_for_epoch(frame, is_keepalive, epoch, now)
    }

    /// 按指定路由代次推入视频帧并执行零积压修剪：
    /// 早于当前队列代次的迟到旧帧直接按淘汰返回，避免旧链路帧在代次切换后重新污染新链路。
    pub fn push_for_epoch(
        &mut self,
        frame: QueuedVideoFrame,
        is_keepalive: bool,
        epoch: u64,
        now: Instant,
    ) -> Vec<u64> {
        let frame_seq = frame.header.frame_seq;
        if epoch < self.route_epoch {
            self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);
            return vec![frame_seq];
        }
        self.max_seen_seq = Some(
            self.max_seen_seq
                .map_or(frame_seq, |seen| seen.max(frame_seq)),
        );
        let mut evicted = self.prune_expired(now);
        self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);

        // 新 IDR 到达：旧待发关键帧同样被更新 IDR 取代，连同其后旧参考链增量一并清理，
        // 避免慢速首帧排空期间积压多个冗余 IDR 形成雪崩。
        if frame.is_keyframe() {
            if self.keyframe_repairs_reference_chain(&frame) {
                self.drop_broke_reference_chain = false;
            }
            while let Some(existing) = self.pending.pop_front() {
                evicted.push(existing.frame.header.frame_seq);
                self.metrics.superseded_by_keyframe_frames =
                    self.metrics.superseded_by_keyframe_frames.saturating_add(1);
            }
        } else if self.reference_chain_broken {
            let frame_after_break = self
                .broken_after_seq
                .is_none_or(|after| frame.header.frame_seq > after);
            if !(frame_after_break && self.has_pending_repair_keyframe()) {
                // 已丢失的参考帧不会自行恢复：除已有足够新修复 IDR 之后的增量外，其余后续 P 帧均直接丢弃。
                evicted.push(frame.header.frame_seq);
                self.metrics.dropped_backlog_frames =
                    self.metrics.dropped_backlog_frames.saturating_add(1);
                self.mark_reference_chain_broken(frame.header.frame_seq);
                return evicted;
            }
        }

        let effective_keepalive =
            (is_keepalive || frame.is_still_keepalive()) && !frame.is_keyframe();
        self.pending.push_back(PendingVideoEntry {
            frame,
            is_keepalive: effective_keepalive,
            route_epoch: epoch,
        });

        let mut dropped_overflow = false;
        while self.pending.len() > self.config.max_pending_frames {
            if let Some(pos) = self
                .pending
                .iter()
                .position(|item| !item.frame.is_keyframe())
            {
                if let Some(removed) = self.pending.remove(pos) {
                    let removed_seq = removed.frame.header.frame_seq;
                    evicted.push(removed_seq);
                    self.metrics.dropped_backlog_frames =
                        self.metrics.dropped_backlog_frames.saturating_add(1);
                    dropped_overflow = true;
                    self.mark_reference_chain_broken(removed_seq);
                }
                // 被淘汰的 P 帧之后的同链 P 帧均失去参考，需一并丢弃直到下一个关键帧；
                // 绝不再因队列前部仍有 IDR 而掩盖该断链标记。
                while pos < self.pending.len() && !self.pending[pos].frame.is_keyframe() {
                    if let Some(removed) = self.pending.remove(pos) {
                        let removed_seq = removed.frame.header.frame_seq;
                        evicted.push(removed_seq);
                        self.metrics.dropped_backlog_frames =
                            self.metrics.dropped_backlog_frames.saturating_add(1);
                        self.mark_reference_chain_broken(removed_seq);
                    }
                }
            } else if let Some(removed) = self.pending.pop_front() {
                evicted.push(removed.frame.header.frame_seq);
                self.metrics.dropped_backlog_frames =
                    self.metrics.dropped_backlog_frames.saturating_add(1);
                dropped_overflow = true;
            }
        }
        if dropped_overflow && !self.has_pending_keyframe() {
            self.drop_broke_reference_chain = true;
        }

        evicted
    }

    /// 在暂停边界锁定历史水印，供完整清理与 hub 暂停共用，避免两处水印算法漂移。
    fn lock_pause_watermark(&mut self) {
        let watermark = self
            .paused_watermark_seq
            .into_iter()
            .chain(self.max_seen_seq)
            .max()
            .unwrap_or(0);
        self.paused_watermark_seq = Some(watermark);
    }

    /// 完整清空预算暂停积压并解除首帧排空保护，同时使旧的延迟清理标记失效。
    ///
    /// 设计约束：在清理任何恢复帧之前锁定历史水印；空队列使用序号 0，保持首个正序号 IDR 可修复。
    pub fn clear_for_budget_pause(&mut self) {
        self.lock_pause_watermark();
        self.resume_cleanup_generation = None;
        self.pending.clear();
        self.abort_first_idr_stream_drain();
        self.drop_broke_reference_chain = false;
    }

    /// hub 进入暂停时推进队列代次、锁定水印并清空旧积压。
    ///
    /// 设计约束：只清理严格早于本次 generation 的恢复标记；相同或更新标记不得被旧暂停误删。
    pub fn on_hub_budget_pause(&mut self, generation: u64) {
        self.budget_generation = self.budget_generation.max(generation);
        self.lock_pause_watermark();
        if self
            .resume_cleanup_generation
            .is_some_and(|pending| pending < generation)
        {
            self.resume_cleanup_generation = None;
        }
        self.pending.clear();
        self.abort_first_idr_stream_drain();
        self.drop_broke_reference_chain = false;
    }

    /// hub 恢复时沿用暂停边界武装参考链，并把延迟清理标记绑定到本次 generation。
    pub fn on_hub_budget_resume(&mut self, generation: u64) {
        self.budget_generation = self.budget_generation.max(generation);
        self.arm_resume_reference_chain();
        self.resume_cleanup_generation = Some(generation);
    }

    /// 在暂停边界固定参考链水位并武装恢复，避免先到的恢复 IDR 把自己的修复门槛抬高。
    ///
    /// 设计约束：水印只消费一次；已有更严格的断链阈值仍取最大值，首帧排空保护必须解除。
    /// 延迟清理归属由 `on_hub_budget_resume` 显式绑定，不在通用武装中隐式修改。
    pub fn arm_resume_reference_chain(&mut self) {
        let watermark = self
            .paused_watermark_seq
            .take()
            .or(self.max_seen_seq)
            .unwrap_or(0);
        self.broken_after_seq = Some(
            self.broken_after_seq
                .map_or(watermark, |prev| prev.max(watermark)),
        );
        self.reference_chain_broken = true;
        self.drop_broke_reference_chain = true;
        self.abort_first_idr_stream_drain();
    }

    /// 记录预算打断导致的活跃流 reset，确保刚出队但未完整送出的修复 IDR 不会丢失恢复需求。
    ///
    /// 设计约束：这里只记录一次性需求，不提前改变参考链入队门禁；阈值统一在 prepare 阶段武装，
    /// 已有 hub 固定阈值必须原样保留，避免恢复后新帧抬高自己的修复门槛。
    pub(crate) fn mark_budget_pause_reset(&mut self) {
        self.drop_broke_reference_chain = true;
    }

    /// 将 reset 需求武装为参考链断链，但严格保留已有修复阈值。
    ///
    /// 与普通恢复武装的取舍不同：此路径不读取新到帧抬高已有阈值；仅当阈值完全缺失时才使用
    /// 暂停水印或当前最大序号，确保早到的待发修复 IDR 不会被二次武装误杀。
    pub(crate) fn arm_budget_reset_reference_chain(&mut self) {
        if self.broken_after_seq.is_none() {
            self.broken_after_seq =
                Some(self.paused_watermark_seq.or(self.max_seen_seq).unwrap_or(0));
        }
        self.reference_chain_broken = true;
        self.drop_broke_reference_chain = true;
    }

    /// 返回暂停水印是否尚未被 hub 或 sender 武装消费，用于避免重复武装抬高已经固定的修复阈值。
    pub(crate) fn has_paused_watermark(&self) -> bool {
        self.paused_watermark_seq.is_some()
    }

    /// 返回恢复后是否仍缺少可修复参考链的待发 IDR，供 sender 避免重复请求。
    pub(crate) fn needs_resume_keyframe(&self) -> bool {
        self.reference_chain_broken && !self.has_pending_repair_keyframe()
    }

    /// 仅在队列代次与发送循环期望值完全一致时出队，禁止旧循环消费新代次修复帧。
    ///
    /// 设计约束：代次检查与 `dequeue_for_sender` 处于同一个 backlog 临界区，失败时不得弹出帧、
    /// 修剪过期帧或提前确认参考链恢复。
    pub fn dequeue_for_sender_if_generation(
        &mut self,
        now: Instant,
        expected_generation: u64,
    ) -> Option<SenderDequeueOutcome> {
        if self.budget_generation != expected_generation {
            return None;
        }
        Some(self.dequeue_for_sender(now))
    }

    /// 按目标 generation 执行延迟清理，拒绝 stale sender 消费更新代次的恢复标记或帧。
    ///
    /// 设计取舍：队列已推进到更新代次时直接无操作；恢复标记完全匹配时仅删除固定阈值及以前的
    /// 旧帧并保留参考链阈值，其他情况回退完整清理。直接 sender 可通过此入口推进队列代次。
    pub fn cleanup_budget_pause_for_generation(&mut self, generation: u64) {
        if self.budget_generation > generation {
            return;
        }
        self.budget_generation = self.budget_generation.max(generation);
        if self.resume_cleanup_generation == Some(generation) {
            // arm_resume_reference_chain 已把暂停水印转化为固定参考链阈值，此处使用该阈值。
            let watermark = self
                .broken_after_seq
                .or(self.paused_watermark_seq)
                .unwrap_or(0);
            self.pending
                .retain(|entry| entry.frame.header.frame_seq > watermark);
            self.abort_first_idr_stream_drain();
            self.resume_cleanup_generation = None;
        } else {
            self.clear_for_budget_pause();
        }
    }

    /// 路由代次切换时隔离队列：单调更新当前代次，精准淘汰旧 epoch 待发帧并解除旧首帧排空保护。
    /// 若保留下来的新 epoch 帧中没有关键帧，则标记参考链断裂并抬高修复阈值，确保新链路不会放行无参考链约束的旧帧；
    /// 同时保留既有 `broken_after_seq` 的严格 `frame_seq >` 判定，待新 epoch 关键帧入队/出队时恢复。
    pub fn reset_for_route_epoch(&mut self, new_epoch: u64) {
        if new_epoch <= self.route_epoch {
            return;
        }
        self.route_epoch = new_epoch;
        let old_pending = std::mem::take(&mut self.pending);
        let mut retained = VecDeque::with_capacity(old_pending.len());
        let mut evicted_max_seq: Option<u64> = None;
        for entry in old_pending {
            if entry.route_epoch >= new_epoch {
                retained.push_back(entry);
            } else {
                let seq = entry.frame.header.frame_seq;
                evicted_max_seq = Some(evicted_max_seq.map_or(seq, |seen| seen.max(seq)));
            }
        }
        self.pending = retained;
        self.abort_first_idr_stream_drain();
        let retained_has_keyframe = self.pending.iter().any(|entry| entry.frame.is_keyframe());
        if !retained_has_keyframe {
            let mut repair_threshold = self.broken_after_seq;
            for candidate in [evicted_max_seq, self.max_seen_seq].into_iter().flatten() {
                repair_threshold =
                    Some(repair_threshold.map_or(candidate, |prev| prev.max(candidate)));
            }
            self.reference_chain_broken = true;
            self.broken_after_seq = repair_threshold;
            self.drop_broke_reference_chain = true;
        }
    }

    /// 剔除所有超过发送时效预算的陈旧帧，返回被剔除帧的序号集合。
    /// 任一关键帧或 P 帧被淘汰后，其后同链 P 帧同样不可解码，需连续清理直到下一个关键帧。
    pub fn prune_expired(&mut self, now: Instant) -> Vec<u64> {
        let mut expired_seqs = Vec::new();
        let mut retained = VecDeque::with_capacity(self.pending.len());
        let mut chain_broken = false;
        let mut old = std::mem::take(&mut self.pending);
        while let Some(entry) = old.pop_front() {
            if chain_broken && !entry.frame.is_keyframe() {
                let dropped_seq = entry.frame.header.frame_seq;
                expired_seqs.push(dropped_seq);
                self.metrics.dropped_expired_frames =
                    self.metrics.dropped_expired_frames.saturating_add(1);
                self.mark_reference_chain_broken(dropped_seq);
                continue;
            }
            let budget = self.frame_budget(&entry.frame);
            if now.saturating_duration_since(entry.frame.enqueued_at) > budget {
                let dropped_seq = entry.frame.header.frame_seq;
                expired_seqs.push(dropped_seq);
                self.metrics.dropped_expired_frames =
                    self.metrics.dropped_expired_frames.saturating_add(1);
                self.mark_reference_chain_broken(dropped_seq);
                chain_broken = true;
            } else {
                chain_broken = false;
                retained.push_back(entry);
            }
        }
        self.pending = retained;
        expired_seqs
    }

    /// 弹出下一帧应当发送的有效视频帧（弹出前自动清理过期帧）。
    pub fn pop_next(&mut self, now: Instant) -> Option<QueuedVideoFrame> {
        self.pop_next_with_kind(now).map(|(frame, _)| frame)
    }

    /// 弹出下一帧有效视频帧及其 `is_keepalive` 标记。
    pub fn pop_next_with_kind(&mut self, now: Instant) -> Option<(QueuedVideoFrame, bool)> {
        let _ = self.prune_expired(now);
        self.pending
            .pop_front()
            .map(|entry| (entry.frame, entry.is_keepalive))
    }

    /// 发送循环周期维护入口：在单次临界区内完成过期修剪、断链需求消费与队列快照采集。
    pub fn maintain_for_sender(&mut self, now: Instant) -> SenderQueueMaintenance {
        let _ = self.prune_expired(now);
        SenderQueueMaintenance {
            chain_broken: self.take_drop_idr_demand(),
            is_empty: self.is_empty(),
            oldest_pending_lag: self.oldest_pending_lag(now),
            first_idr_stream_draining: self.is_first_idr_stream_draining(),
        }
    }

    /// 发送侧原子出队与恢复裁决：在**同一个队列锁**内完成过期清理、取帧与断链需求归属判定。
    ///
    /// 仅当弹出的关键帧真正满足 `frame_seq > broken_after_seq` 并修复参考链时，才抑制并清除
    /// 待触发断链需求；否则必须保留/消费 `take_drop_idr_demand()` 并在结果中报告 `chain_broken = true`，
    /// 防止出队时刚过期的尾随增量因前面恰好存在旧 IDR 而永久丢失恢复需求。
    pub fn dequeue_for_sender(&mut self, now: Instant) -> SenderDequeueOutcome {
        let frame = self.pop_next_with_kind(now);
        let popped_keyframe_repairs = frame.as_ref().is_some_and(|(popped, _)| {
            popped.is_keyframe() && self.keyframe_repairs_reference_chain(popped)
        });
        let keyframe_repairs_chain = if popped_keyframe_repairs {
            let (popped, _) = frame.as_ref().expect("已确认弹出关键帧存在");
            self.acknowledge_reference_chain_keyframe(popped)
        } else {
            false
        };
        let chain_broken = if keyframe_repairs_chain {
            false
        } else {
            self.take_drop_idr_demand()
        };
        let oldest_pending_lag = self.oldest_pending_lag(now);
        SenderDequeueOutcome {
            frame,
            chain_broken,
            keyframe_repairs_chain,
            oldest_pending_lag,
        }
    }

    /// 判断当前待发队列是否已经饱和（需要抢占并 `reset()` 正在慢速发送的旧流）。
    /// 首帧完整 IDR 流在慢速链路排空期间，任何入队增量或新 IDR 都不得抢占该首帧流。
    pub fn should_preempt_in_flight(&self, in_flight_is_keyframe: bool) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
            return false;
        }
        if !in_flight_is_keyframe {
            return self.has_pending_keyframe()
                || self.pending.len() >= self.config.max_pending_frames;
        }
        self.has_pending_keyframe()
    }

    /// 判断在等待发送窗口或 ACK 阶段是否出现更新的 IDR 关键帧可合法接替当前流。
    pub fn should_preempt_awaiting_ack(&self) -> bool {
        if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
            return false;
        }
        self.has_pending_keyframe()
    }

    /// 计算单帧允许的最大滞留与传输时长预算（按微秒级实时 RTT、路径类型、帧字节体积与首帧保护动态伸缩）。
    pub fn frame_budget(&self, frame: &QueuedVideoFrame) -> Duration {
        let base_delta = self.config.frame_timeout;
        let base_kf = self
            .config
            .frame_timeout
            .saturating_mul(self.config.keyframe_timeout_multiplier);
        let size_kf_budget = if frame.is_keyframe() {
            self.large_keyframe_size_budget(frame)
        } else {
            Duration::ZERO
        };

        if self.current_rtt.is_zero() && self.current_path == TransportPathKind::DirectLan {
            return if frame.is_keyframe() {
                base_kf.max(size_kf_budget).min(MAX_KEYFRAME_BUDGET)
            } else {
                base_delta
            };
        }

        let is_relay_like = matches!(
            self.current_path,
            TransportPathKind::Relay | TransportPathKind::Connecting
        );

        if frame.is_keyframe() {
            let rtt_budget = self
                .current_rtt
                .saturating_mul(6)
                .saturating_add(Duration::from_millis(600));
            let mut budget = base_kf.max(rtt_budget).max(size_kf_budget);
            if is_relay_like {
                budget = budget.max(RELAY_MIN_KEYFRAME_BUDGET);
            }
            if !self.has_delivered_first_frame() && self.is_slow_or_relay_link() {
                budget = budget.max(FIRST_FRAME_SLOW_LINK_MIN_BUDGET);
            }
            budget.min(MAX_KEYFRAME_BUDGET)
        } else if is_relay_like {
            // Relay / Connecting 增量帧严格采用 160ms 耦合截止时间，绝不随高 RTT 膨胀到 1~2.5 秒。
            relay_delta_deadline()
        } else {
            let rtt_budget = self
                .current_rtt
                .saturating_mul(3)
                .saturating_add(Duration::from_millis(200));
            base_delta.max(rtt_budget).min(MAX_DELTA_BUDGET)
        }
    }

    /// 按大体积关键帧字节数与保守链路吞吐下限估算序列化 + Wi-Fi AWDL 重传宽限预算，
    /// 防止 4K / Retina 高细节 IDR（数百 KiB 至数 MiB）在首拍无线离信道期间被固定短预算腰斩；
    /// 有效码率底线与 `MIN_ENCODER_BITRATE_KBPS` 对齐，避免多屏低码率分摊时高估吞吐、低估序列化耗时。
    fn large_keyframe_size_budget(&self, frame: &QueuedVideoFrame) -> Duration {
        let frame_bytes = (frame.header.payload_len as usize).max(frame.payload.len());
        if frame_bytes < LARGE_KEYFRAME_THRESHOLD_BYTES {
            return Duration::ZERO;
        }
        let (conservative_kbps, margin) = match self.current_path {
            TransportPathKind::DirectLan => (LAN_CONSERVATIVE_IDR_KBPS, LAN_AWDL_KEYFRAME_MARGIN),
            TransportPathKind::DirectWan => (
                WAN_CONSERVATIVE_IDR_KBPS,
                self.current_rtt
                    .saturating_mul(4)
                    .saturating_add(Duration::from_millis(300)),
            ),
            TransportPathKind::Relay | TransportPathKind::Connecting => (
                RELAY_CONSERVATIVE_IDR_KBPS,
                self.current_rtt
                    .saturating_mul(6)
                    .saturating_add(Duration::from_millis(600)),
            ),
        };
        let effective_kbps = self
            .target_bitrate_kbps
            .map_or(conservative_kbps, |kbps| {
                u64::from(kbps).min(conservative_kbps)
            })
            .max(u64::from(nndesk_domain::stream::MIN_ENCODER_BITRATE_KBPS));
        let serialization_ms = ((frame_bytes as u64).saturating_mul(8)) / effective_kbps;
        Duration::from_millis(serialization_ms).saturating_add(margin)
    }

    /// 判断当前链路是否处于中继、建链中或较高跨网 RTT（`>= 40ms`）状态。
    fn is_slow_or_relay_link(&self) -> bool {
        matches!(
            self.current_path,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) || self.current_rtt >= SLOW_LINK_RTT_THRESHOLD
    }
}
