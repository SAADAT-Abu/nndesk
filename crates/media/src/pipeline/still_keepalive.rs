//! 被控端画面动转静 30fps 画质收敛、1~2fps 超低体积静态保活脉冲 P 帧状态机
//! 与首帧 `WAIT_TIMEOUT` 初始桌面快照兜底合成模块。
//!
//! 设计原因与约束（根治静置永久卡死）：
//! 1. 画面由动态转入静止时，先以 `30fps`（`33ms`）重编缓存纹理完成文字锐度 QP 收敛；
//! 2. 残差收敛后自动切入 `1~2fps`（默认 `750ms`）超低体积静态保活重复 P 帧并打上 `FrameFlags::STILL_KEEPALIVE`：
//!    - 让硬编解码管线、QUIC 流窗口与 NAT 映射持续温热永不饿死；
//!    - 通知 ABR 维持 `IdleHold` 冻结态，严禁在空闲期把码率盲目推满到 45~120 Mbps；
//!    - 保活拍严禁调用 `request_keyframe()` 发大体积 IDR，防止撑爆慢速 Relay 中继；
//! 3. 启动、切屏或 `AccessLost` 重建瞬间若首帧即返回 `Unchanged`（`WAIT_TIMEOUT`），立即合成初始快照写入静帧缓存
//!    并 `0ms` 产出带内联 `VPS/SPS/PPS` 的首帧 IDR，确保任何静止时刻收到 `RequestIdr` 均能瞬时恢复。
//!
//! @author kongweiguang

use std::{
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::{Sender, TrySendError};
use nndesk_application::ports::media::{
    CapturedFrame, DisplayInfo, EncodedFrame, EncodedPacketMeta, PixelFormat, ScreenCapturer,
};
use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use tracing::{info, warn};

use crate::{frame_pool::FrameBufferPool, pipeline::cursor_mailbox::CursorModeControl};

/// 画面从动态转为静止后自动补编的最大细化 P 帧数量。
pub const STILL_FRAME_REFINEMENT_COUNT: u8 = 6;

/// 画面由动转静后的 30fps 文字清晰度 QP 收敛间隔（33ms）。
pub const STILL_FRAME_REFINEMENT_INTERVAL: Duration = Duration::from_millis(33);

/// 静帧细化提前收敛门槛（字节）：当细化 P 帧载荷缩减至 `<= 2 KiB` 时表明编码参考帧残差已收敛。
pub const STILL_REFINEMENT_CONVERGED_BYTES: usize = 2_048;

/// 默认静态保活重复 P 帧发送间隔（750ms ≈ 1.33fps，处于 1~2fps 黄金区间且避开 300ms 细化排空检测窗口）。
pub const DEFAULT_STILL_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(750);

/// 采集返回 `Unchanged` 时媒体循环应执行的动作决策。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnchangedEncodeAction {
    /// 启动、切屏或 `AccessLost` 后尚无静帧缓存，立即抓取初始桌面快照并强制编码首帧 IDR。
    BootstrapInitialSnapshotIdr,
    /// 静止期间收到 `RequestIdr`，立即复用现有静帧缓存 `0ms` 重编 IDR 关键帧。
    ImmediateIdrFromCache,
    /// 动转静初期按 30fps 补编常规细化 P 帧（洗清运动模糊）。
    RefinementPFrame,
    /// 细化收敛后按 1~2fps 发送带 `FrameFlags::STILL_KEEPALIVE` 的极小体积重复 P 帧（绝不请求 IDR）。
    KeepalivePFrame,
    /// 当前无需补编，继续低功耗休眠。
    IdleNoop,
}

/// 跨帧维护动转静细化、静态保活节拍与单调递增微秒时间戳的状态机。
#[derive(Clone, Debug)]
pub struct StillPacingTracker {
    has_emitted_initial_frame: bool,
    refinements_left: u8,
    in_keepalive: bool,
    keepalive_interval: Duration,
    last_encoded_at: Instant,
    last_timestamp_us: u64,
}

impl StillPacingTracker {
    /// 创建指定保活周期的静帧收敛与脉冲保活状态机。
    pub fn new(keepalive_interval: Duration, now: Instant) -> Self {
        Self {
            has_emitted_initial_frame: false,
            refinements_left: 0,
            in_keepalive: false,
            keepalive_interval,
            last_encoded_at: now,
            last_timestamp_us: 0,
        }
    }

    /// 返回当前是否已收敛进入 1~2fps 静态保活脉冲阶段。
    pub const fn is_in_keepalive(&self) -> bool {
        self.in_keepalive
    }

    /// 推进并返回严格单调递增的帧微秒时间戳，防止重编静帧时相同 PTS 导致硬件 MFT 丢帧或码控异常。
    pub fn next_monotonic_timestamp_us(&mut self, candidate_us: u64) -> u64 {
        let base = if candidate_us == 0 {
            now_unix_micros_fallback()
        } else {
            candidate_us
        };
        let next = if base <= self.last_timestamp_us {
            self.last_timestamp_us.saturating_add(1_000)
        } else {
            base
        };
        self.last_timestamp_us = next;
        next
    }

    /// 生成用于重编缓存静帧的新鲜单调微秒时间戳。
    pub fn fresh_reencode_timestamp_us(&mut self) -> u64 {
        let now_us = now_unix_micros_fallback();
        self.next_monotonic_timestamp_us(now_us)
    }

    /// 记录成功编码了一帧真实动态桌面帧，重置 30fps 细化轮数并退出静态保活态。
    pub fn on_motion_frame(&mut self, now: Instant) {
        self.has_emitted_initial_frame = true;
        self.refinements_left = STILL_FRAME_REFINEMENT_COUNT;
        self.in_keepalive = false;
        self.last_encoded_at = now;
    }

    /// 在切屏、设备重建或 `AccessLost` 时重置状态，使下一拍若遇 `WAIT_TIMEOUT` 能立即触发初始快照 IDR。
    pub fn on_reset(&mut self) {
        self.has_emitted_initial_frame = false;
        self.refinements_left = 0;
        self.in_keepalive = false;
    }

    /// 在采集返回 `Unchanged` 时裁决本轮应当执行的编码动作。
    pub fn poll_unchanged_action(
        &self,
        pending_idr: bool,
        has_cached_frame: bool,
        now: Instant,
    ) -> UnchangedEncodeAction {
        if !has_cached_frame {
            if !self.has_emitted_initial_frame || pending_idr {
                return UnchangedEncodeAction::BootstrapInitialSnapshotIdr;
            }
            return UnchangedEncodeAction::IdleNoop;
        }
        if pending_idr {
            return UnchangedEncodeAction::ImmediateIdrFromCache;
        }
        let elapsed = now.saturating_duration_since(self.last_encoded_at);
        if self.refinements_left > 0 {
            if elapsed >= STILL_FRAME_REFINEMENT_INTERVAL {
                return UnchangedEncodeAction::RefinementPFrame;
            }
            return UnchangedEncodeAction::IdleNoop;
        }
        if !self.keepalive_interval.is_zero() && elapsed >= self.keepalive_interval {
            return UnchangedEncodeAction::KeepalivePFrame;
        }
        UnchangedEncodeAction::IdleNoop
    }

    /// 记录完成了初始桌面快照 IDR 或静止期缓存 IDR 重编。
    pub fn complete_idr_dispatch(&mut self, start_refinement: bool, now: Instant) {
        self.has_emitted_initial_frame = true;
        self.last_encoded_at = now;
        if start_refinement {
            self.refinements_left = STILL_FRAME_REFINEMENT_COUNT;
            self.in_keepalive = false;
        } else if self.refinements_left == 0 {
            self.in_keepalive = true;
        }
    }

    /// 记录完成了一次 30fps 静帧细化 P 帧，当体积收敛至 `<= 2 KiB` 或轮数耗尽时转入静态保活态。
    pub fn complete_refinement(&mut self, encoded_bytes: usize, now: Instant) {
        self.last_encoded_at = now;
        if encoded_bytes <= STILL_REFINEMENT_CONVERGED_BYTES || self.refinements_left <= 1 {
            self.refinements_left = 0;
            self.in_keepalive = true;
        } else {
            self.refinements_left = self.refinements_left.saturating_sub(1);
        }
    }

    /// 记录完成了一次 1~2fps 静态保活重复 P 帧。
    pub fn complete_keepalive(&mut self, now: Instant) {
        self.in_keepalive = true;
        self.last_encoded_at = now;
    }
}

/// 为通用 `ScreenCapturer` 在首帧 `Unchanged` 场景下合成与目标显示器尺寸匹配的初始兜底 BGRA8 帧
///（Windows 平台优先尝试 GDI 桌面真实截图，非 Windows 或受限会话回退中性深灰帧）。
pub fn synthesize_initial_bgra_snapshot(
    capturer: &dyn ScreenCapturer,
    display_id: u16,
    fallback_width: u32,
    fallback_height: u32,
    pool: Option<&FrameBufferPool>,
) -> CapturedFrame {
    let displays = capturer.displays().unwrap_or_default();
    let matched: Option<&DisplayInfo> = displays
        .iter()
        .find(|d| d.id == display_id)
        .or_else(|| displays.iter().find(|d| d.is_primary))
        .or_else(|| displays.first());

    #[cfg(windows)]
    if let Some(info) = matched {
        let temp_pool;
        let active_pool = match pool {
            Some(p) => p,
            None => {
                temp_pool = FrameBufferPool::new(4, 32 * 1024 * 1024);
                &temp_pool
            }
        };
        return crate::capture::win_dxgi_bridge::capture_gdi_desktop_snapshot_bgra(
            info,
            active_pool,
        );
    }

    let raw_w = matched
        .map(|d| d.width)
        .filter(|&w| w > 0)
        .unwrap_or(fallback_width.max(320));
    let raw_h = matched
        .map(|d| d.height)
        .filter(|&h| h > 0)
        .unwrap_or(fallback_height.max(240));
    let width = (raw_w & !1).max(2);
    let height = (raw_h & !1).max(2);
    let stride = width * 4;
    let total_bytes = (stride as usize) * (height as usize);
    let mut data = match pool {
        Some(p) => p.acquire_sized(total_bytes).into_vec(),
        None => vec![0u8; total_bytes],
    };
    for px in data.as_chunks_mut::<4>().0 {
        *px = [24, 26, 30, 255];
    }

    CapturedFrame {
        display_id: matched.map_or(display_id, |d| d.id),
        width,
        height,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: now_unix_micros_fallback(),
        dirty_rects: Vec::new(),
        data,
        cursor: None,
    }
}

/// 获取当前系统 UNIX 微秒时间戳。
fn now_unix_micros_fallback() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| (d.as_micros() as u64).max(1))
}

/// 被控端媒体管线实时统计快照（供 CPU 与 VRAM 两条管线共享）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostMediaStats {
    pub encoded_frames: u64,
    pub keyframes: u64,
    pub keepalive_frames: u64,
    pub unchanged_polls: u64,
    pub access_lost_events: u64,
    pub dropped_encoded_packets: u64,
    pub last_encode_time_us: u32,
}

pub(crate) struct SharedHostCounters {
    pub(crate) encoded_frames: AtomicU64,
    pub(crate) keyframes: AtomicU64,
    pub(crate) keepalive_frames: AtomicU64,
    pub(crate) unchanged_polls: AtomicU64,
    pub(crate) access_lost_events: AtomicU64,
    pub(crate) dropped_encoded_packets: AtomicU64,
    pub(crate) last_encode_time_us: AtomicU32,
    pub(crate) next_frame_seq: AtomicU64,
    pub(crate) in_keepalive: AtomicBool,
    pub(crate) consecutive_access_lost_polls: AtomicU64,
    /// 原子打包最近真实采集帧的 `(display_id: u16 << 48 | width: u24 << 24 | height: u24)`，`0` 表示尚未采集。
    pub(crate) captured_dims_packed: AtomicU64,
}

impl SharedHostCounters {
    /// 创建初始化完成的原子计数器集合，并记录起始帧序号供热重建续接。
    pub(crate) fn new(initial_frame_seq: u64) -> Self {
        Self {
            encoded_frames: AtomicU64::new(0),
            keyframes: AtomicU64::new(0),
            keepalive_frames: AtomicU64::new(0),
            unchanged_polls: AtomicU64::new(0),
            access_lost_events: AtomicU64::new(0),
            dropped_encoded_packets: AtomicU64::new(0),
            last_encode_time_us: AtomicU32::new(0),
            next_frame_seq: AtomicU64::new(initial_frame_seq.max(1)),
            in_keepalive: AtomicBool::new(false),
            consecutive_access_lost_polls: AtomicU64::new(0),
            captured_dims_packed: AtomicU64::new(0),
        }
    }

    /// 记录一次采集访问丢失（锁屏/安全桌面/显示器休眠过渡态）并按节流周期输出结构化告警，
    /// 让运维与测试能够明确区分「延迟恢复等待」与「采集管线卡死」。
    pub(crate) fn record_capture_access_lost(&self) -> u64 {
        self.access_lost_events.fetch_add(1, Ordering::Relaxed);
        let streak = self
            .consecutive_access_lost_polls
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if streak == 1 || streak.is_multiple_of(25) {
            warn!(
                consecutive_access_lost_polls = streak,
                "被控端屏幕采集处于 AccessLost 延迟恢复等待（可能处于锁屏/安全桌面或显示器休眠），将持续重试直至桌面恢复"
            );
        }
        streak
    }

    /// 记录一次正常采集轮询（真实帧或静态 Unchanged），若此前处于延迟恢复态则清零并输出恢复日志。
    pub(crate) fn record_capture_healthy(&self) {
        let previous = self.consecutive_access_lost_polls.swap(0, Ordering::AcqRel);
        if previous > 0 {
            info!(
                previous_lost_polls = previous,
                "被控端屏幕采集已从 AccessLost 延迟恢复等待中恢复"
            );
        }
    }

    /// 原子写入最近一帧真实采集的 `(display_id, width, height)`，供宿主机控制面检测静默分辨率回退。
    pub(crate) fn set_captured_dimensions(&self, display_id: u16, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let packed = (u64::from(display_id) << 48)
            | (u64::from(width & 0x00FF_FFFF) << 24)
            | u64::from(height & 0x00FF_FFFF);
        self.captured_dims_packed.store(packed, Ordering::Release);
    }

    /// 在切屏或 `AccessLost` 时清除最近采集尺寸记录，避免旧屏尺寸干扰新屏拓扑核验。
    pub(crate) fn clear_captured_dimensions(&self) {
        self.captured_dims_packed.store(0, Ordering::Release);
    }

    /// 无锁读取最近一帧真实采集的 `(display_id, width, height)`；尚未采集时返回 `None`。
    pub(crate) fn captured_dimensions(&self) -> Option<(u16, u32, u32)> {
        let packed = self.captured_dims_packed.load(Ordering::Acquire);
        if packed == 0 {
            return None;
        }
        let display_id = (packed >> 48) as u16;
        let width = ((packed >> 24) & 0x00FF_FFFF) as u32;
        let height = (packed & 0x00FF_FFFF) as u32;
        (width > 0 && height > 0).then_some((display_id, width, height))
    }

    /// 导出当前只读统计快照。
    pub(crate) fn snapshot(&self) -> HostMediaStats {
        HostMediaStats {
            encoded_frames: self.encoded_frames.load(Ordering::Relaxed),
            keyframes: self.keyframes.load(Ordering::Relaxed),
            keepalive_frames: self.keepalive_frames.load(Ordering::Relaxed),
            unchanged_polls: self.unchanged_polls.load(Ordering::Relaxed),
            access_lost_events: self.access_lost_events.load(Ordering::Relaxed),
            dropped_encoded_packets: self.dropped_encoded_packets.load(Ordering::Relaxed),
            last_encode_time_us: self.last_encode_time_us.load(Ordering::Relaxed),
        }
    }
}

/// 编码产物投递输入上下文（消除 CPU 与 VRAM 两条被控端管线的重复帧头打标与通道投递逻辑）。
pub(crate) struct PacketDispatchInput<'a> {
    pub(crate) codec: VideoCodecKind,
    pub(crate) display_id: u16,
    pub(crate) capture_timestamp_us: u64,
    pub(crate) meta: EncodedPacketMeta,
    pub(crate) is_keepalive: bool,
    pub(crate) payload: Vec<u8>,
    /// 媒体层 sidecar epoch，避免修改 application/domain 的公开采集与编码帧类型。
    pub(crate) cursor_capture_epoch: u64,
    pub(crate) cursor_mode: Option<&'a CursorModeControl>,
    pub(crate) encoded_tx: &'a Sender<EncodedFrame>,
    pub(crate) counters: &'a SharedHostCounters,
}

/// 编码产物投递结果。
pub(crate) enum PacketDispatchOutcome {
    Sent,
    StaleEpochNeedsIdr,
    ChannelFullNeedsIdr,
    Disconnected,
}

/// 统一构建 28 字节 `VideoFrameHeader`（写入 `encode_time_us` 与 `STILL_KEEPALIVE`）、更新计数器并投递输出队列。
pub(crate) fn dispatch_encoded_packet(
    frame_seq: &mut u64,
    pending_idr_reencode: &mut bool,
    non_kf_attempts: &mut u8,
    input: PacketDispatchInput<'_>,
) -> PacketDispatchOutcome {
    // 短锁覆盖最终 epoch 检查、序号分配、边界发布和 try_send；陈旧异步产物在计数前退出。
    let _epoch_guard = input
        .cursor_mode
        .and_then(|control| control.lock_epoch(input.cursor_capture_epoch));
    if input.cursor_mode.is_some() && _epoch_guard.is_none() {
        return PacketDispatchOutcome::StaleEpochNeedsIdr;
    }

    let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
    if input.meta.is_keyframe {
        flags = flags.with(FrameFlags::KEY_FRAME);
        input.counters.keyframes.fetch_add(1, Ordering::Relaxed);
    } else if input.is_keepalive {
        flags = flags.with(FrameFlags::STILL_KEEPALIVE);
        input
            .counters
            .keepalive_frames
            .fetch_add(1, Ordering::Relaxed);
    }
    if input.meta.is_hdr10 {
        flags = flags.with(FrameFlags::HDR10);
    }
    if input.meta.is_chroma_444 {
        flags = flags.with(FrameFlags::CHROMA_444);
    }
    let encoded_frame_seq = *frame_seq;
    let header = VideoFrameHeader::new(
        encoded_frame_seq,
        input.capture_timestamp_us,
        input.display_id,
        WireVideoCodec::from_domain(input.codec),
        flags,
        input.payload.len() as u32,
    )
    .with_encode_time_us(input.meta.encode_time_us);

    *frame_seq = frame_seq.saturating_add(1);
    input
        .counters
        .next_frame_seq
        .store(*frame_seq, Ordering::Release);
    input
        .counters
        .last_encode_time_us
        .store(input.meta.encode_time_us, Ordering::Relaxed);
    input
        .counters
        .encoded_frames
        .fetch_add(1, Ordering::Relaxed);

    // 每条管线只有一个编码生产者，消费者只会释放槽位；先确认有容量，再紧邻 try_send 发布边界，
    // 避免队列满时把尚未交付的帧序号错误地发布为迁移边界。
    let queue_has_capacity = input
        .encoded_tx
        .capacity()
        .is_none_or(|capacity| input.encoded_tx.len() < capacity);
    if queue_has_capacity && let Some(control) = input.cursor_mode {
        control
            .boundary()
            .publish_encoded(input.cursor_capture_epoch, encoded_frame_seq);
    }

    match input.encoded_tx.try_send(EncodedFrame {
        header,
        payload: input.payload,
    }) {
        Ok(()) => {
            if input.meta.is_keyframe {
                *pending_idr_reencode = false;
                *non_kf_attempts = 0;
            } else if *pending_idr_reencode {
                *non_kf_attempts = non_kf_attempts.saturating_add(1);
                if *non_kf_attempts >= 3 {
                    *pending_idr_reencode = false;
                    *non_kf_attempts = 0;
                }
            }
            PacketDispatchOutcome::Sent
        }
        Err(TrySendError::Full(_)) => {
            input
                .counters
                .dropped_encoded_packets
                .fetch_add(1, Ordering::Relaxed);
            *pending_idr_reencode = true;
            *non_kf_attempts = 0;
            PacketDispatchOutcome::ChannelFullNeedsIdr
        }
        Err(TrySendError::Disconnected(_)) => PacketDispatchOutcome::Disconnected,
    }
}

/// 编码管线结构签名（分辨率/色度/位深）：仅当该签名变化时热重配才需刷新 IDR。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EncoderPipelineShape {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) chroma: nndesk_domain::ChromaSubsampling,
    pub(crate) color_depth: nndesk_domain::ColorDepth,
}

impl EncoderPipelineShape {
    pub(crate) fn from_config(cfg: &nndesk_application::ports::media::EncoderConfig) -> Self {
        Self {
            width: cfg.width,
            height: cfg.height,
            chroma: cfg.chroma,
            color_depth: cfg.color_depth,
        }
    }
}

/// 将实测采集帧尺寸对齐到正偶数，并与当前活跃采集尺寸比对：
/// - 返回 `true` 表示流中途发生了实际分辨率/DPI 跳变（需清空静帧缓存并在首帧强制发出带新参数集的 IDR）；
/// - 同步刷新 `last_pipeline_shape` 中的宽高，杜绝后续 ABR `Reconfigure` 携带旧初始尺寸触发编码器反复重建抖动。
pub(crate) fn track_captured_dimensions(
    captured_dimensions: &mut Option<(u32, u32)>,
    last_pipeline_shape: &mut Option<EncoderPipelineShape>,
    raw_width: u32,
    raw_height: u32,
) -> bool {
    let aligned = ((raw_width & !1).max(2), (raw_height & !1).max(2));
    let mid_stream_changed = captured_dimensions.is_some_and(|prev| prev != aligned);
    *captured_dimensions = Some(aligned);
    if let Some(shape) = last_pipeline_shape {
        shape.width = aligned.0;
        shape.height = aligned.1;
    }
    mid_stream_changed
}

/// 用当前活跃采集尺寸覆盖外部 `Reconfigure` 指令中的旧协商宽高，防止 ABR 周期调码率把新分辨率打回初始尺寸。
pub(crate) fn pin_reconfigure_to_captured_dimensions(
    cfg: &mut nndesk_application::ports::media::EncoderConfig,
    captured_dimensions: Option<(u32, u32)>,
) {
    if let Some((cap_w, cap_h)) = captured_dimensions {
        cfg.width = cap_w;
        cfg.height = cap_h;
    }
}

/// 按目标帧间隔分片睡眠限速，以 4ms 短片循环同时监听 `stop_flag` 与控制指令通道。
pub(crate) fn sleep_for_frame_pacing<C>(
    tick_start: Instant,
    frame_interval: Duration,
    stop_flag: &AtomicBool,
    cmd_rx: &crossbeam_channel::Receiver<C>,
) {
    while !stop_flag.load(Ordering::Acquire) && cmd_rx.is_empty() {
        let elapsed = tick_start.elapsed();
        if elapsed >= frame_interval {
            break;
        }
        let step = (frame_interval - elapsed).min(Duration::from_millis(4));
        std::thread::sleep(step);
    }
}

/// 根据目标帧率计算期望帧间隔（限制在 1..=240 Hz 合法区间）。
pub(crate) fn target_frame_interval(target_fps: u16) -> Duration {
    let fps = u64::from(target_fps.clamp(1, 240));
    Duration::from_micros(1_000_000 / fps)
}
