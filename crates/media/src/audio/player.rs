//! 主控端与被控端虚拟麦注入共用的超低延迟自适应音频播放器（`CpalAudioPlayer`）：
//! 1. 解码/播放工作线程独占 `AdaptiveJitterBuffer`、`OpusDecoder`、有状态时钟漂移重采样器与全部 scratch，
//!    预解码为声卡原生采样率/声道的 `f32` PCM 后写入无锁 SPSC 环形缓冲；
//! 2. CPAL 实时输出回调严格 **零互斥锁、零堆分配、零 Opus 解码、零日志**：仅无锁弹出环形缓冲样本、
//!    执行原子静音/音量增益斜坡、真实欠载时 5ms 平滑淡出归零与恢复淡入，并更新原子消费/欠载计数；
//! 3. 工作线程依据过滤后的环形缓冲占用驱动 `StatefulResampler` 动态时钟漂移补偿（±500 ppm 稳态，
//!    轻度积压时 ±1000 ppm 追赶），即使标称 48kHz -> 48kHz 也能抵消两台 Mac 晶振漂移；
//! 4. 实时回调无锁旁路投递扬声器真实输出波形至 `AudioRenderReferenceTap`，驱动本地麦克风 WebRTC AEC3；
//! 5. 支持耳机/蓝牙热插拔自动无缝重建及按设备 ID/名称运行时热切换（保持静音与音量状态不丢失）。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cpal::{Stream, StreamConfig, traits::DeviceTrait};
use nndesk_application::{
    AppError,
    ports::media::{AudioFrame, AudioPlayer},
};
use tracing::{debug, info, warn};

pub use crate::audio::devices::{
    is_virtual_mic_render_endpoint_name, probe_virtual_mic_render_device,
};
use crate::audio::{
    AdaptiveJitterBuffer, AudioDeviceBrief, AudioHotRebindTracker, AudioRenderReferenceTap,
    DECLICK_CROSSFADE_MS, DEFAULT_AUDIO_REBIND_BACKOFF, JitterBufferStats, LockFreeAudioRingBuffer,
    MAX_CATCHUP_DRIFT_PPM, MAX_STEADY_DRIFT_PPM, RingStats, STREAM_AUDIO_CHANNELS,
    STREAM_AUDIO_SAMPLE_RATE, SpscConsumer, SpscProducer, StatefulResampler,
    cpal_stream::{CpalOutputErrorSink, build_f32_output_stream_from_device},
    default_playback_reference_tap,
    devices::{
        enumerate_audio_output_devices, normalize_device_selector, resolve_output_device,
        try_open_with_default_fallback,
    },
    monotonic_now_us,
    opus_codec::PlayerPacketDecoder,
};

/// 48kHz 到非标准声卡采样率重采样每次拉取的步进帧数（5ms = 240 frames/ch @ 48kHz）。
const RESAMPLE_PULL_FRAMES_48K: usize = 240;
/// 解码线程待解码网络音频包队列上限（64 帧 × 10ms = 640ms，满时丢弃最旧陈旧帧保留最新音频）。
const MAX_QUEUED_PLAYER_PACKETS: usize = 64;
/// 播放环形缓冲最小容量（16384 个 f32 样本：48kHz 双声道约 170ms，足以吸收突发与回调抖动）。
const PLAYBACK_RING_MIN_SAMPLES: usize = 16_384;
/// 设备切换前等待旧流完成 5ms 增益归零的上限；这是有意的硬件淡出窗口，不是错误重试退避。
const DEVICE_SWITCH_FADE_WAIT: Duration = Duration::from_millis(10);

/// 播放端共享无锁状态：SPSC 环形缓冲、原子静音/音量与统计计数，供实时回调与解码工作线程共享。
pub struct PlaybackSharedState {
    ring_stats: RingStats,
    ring_producer: Mutex<Option<SpscProducer>>,
    ring_consumer: Mutex<Option<SpscConsumer>>,
    reference_producer: Mutex<Option<SpscProducer>>,
    dst_rate: u32,
    dst_channels: usize,
    muted: AtomicBool,
    volume_bits: AtomicU32,
    callback_frames_max: AtomicUsize,
    callback_inflight_frames: AtomicUsize,
    consumed_frames: AtomicU64,
    playout_epoch_us: AtomicU64,
    playout_epoch_frame: AtomicU64,
    playout_initialized: AtomicBool,
    underrun_events: AtomicU64,
    reference_tap: Option<Arc<AudioRenderReferenceTap>>,
}

impl PlaybackSharedState {
    /// 创建共享播放状态并继承静音、音量与 AEC 参考流句柄。
    pub fn new(
        dst_rate: u32,
        dst_channels: usize,
        muted: bool,
        volume: f32,
        reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    ) -> Self {
        let safe_rate = dst_rate.max(8_000);
        let safe_ch = dst_channels.max(1);
        let volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (ring_producer, ring_consumer) =
            LockFreeAudioRingBuffer::with_min_capacity(PLAYBACK_RING_MIN_SAMPLES).split();
        let ring_stats = ring_producer.stats();
        let reference_producer = reference_tap.as_ref().and_then(|tap| tap.take_producer());
        Self {
            ring_stats,
            ring_producer: Mutex::new(Some(ring_producer)),
            ring_consumer: Mutex::new(Some(ring_consumer)),
            reference_producer: Mutex::new(reference_producer),
            dst_rate: safe_rate,
            dst_channels: safe_ch,
            muted: AtomicBool::new(muted),
            volume_bits: AtomicU32::new(volume.to_bits()),
            callback_frames_max: AtomicUsize::new(0),
            callback_inflight_frames: AtomicUsize::new(0),
            consumed_frames: AtomicU64::new(0),
            playout_epoch_us: AtomicU64::new(0),
            playout_epoch_frame: AtomicU64::new(0),
            playout_initialized: AtomicBool::new(false),
            underrun_events: AtomicU64::new(0),
            reference_tap,
        }
    }

    /// 返回只读环形统计入口；推入/弹出权只能通过一次性端点交接取得。
    pub fn ring(&self) -> &RingStats {
        &self.ring_stats
    }

    /// 交接唯一解码生产者（仅在工作线程启动时调用，实时回调不持锁）。
    pub fn take_ring_producer(&self) -> Option<SpscProducer> {
        self.ring_producer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 交接唯一实时消费者（仅在渲染器构造时调用，实时回调不持锁）。
    pub fn take_ring_consumer(&self) -> Option<SpscConsumer> {
        self.ring_consumer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 返回目标输出采样率（Hz）。
    pub const fn dst_rate(&self) -> u32 {
        self.dst_rate
    }

    /// 返回目标输出声道数。
    pub const fn dst_channels(&self) -> usize {
        self.dst_channels
    }

    /// 设置静音状态（实时回调仅原子读取）。
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// 设置播放音量（自动钳位至 `[0.0, 1.0]`，实时回调仅原子读取）。
    pub fn set_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.volume_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// 返回当前静音状态。
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// 返回当前音量。
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    /// 返回实时回调观测到的最大单次回调帧数（用于推算回调量子余量）。
    pub fn callback_frames_max(&self) -> usize {
        self.callback_frames_max.load(Ordering::Relaxed)
    }

    /// 返回当前已弹出、尚未完成的实时回调帧数，用于估算硬件播放滞后。
    pub fn callback_inflight_frames(&self) -> usize {
        self.callback_inflight_frames.load(Ordering::Acquire)
    }

    /// 返回实时回调累计从环形缓冲消费的每声道帧数。
    pub fn consumed_frames(&self) -> u64 {
        self.consumed_frames.load(Ordering::Relaxed)
    }

    /// 有环时以“已实际消费帧数 + 环形/in-flight 滞后”返回下一段 PCM 的硬件播放时刻；
    /// 空环时重新锚定到当前单调时间，避免硬件欠载后 consumed frames 停止前进而永久冻结时钟。
    pub fn hardware_playout_now_us(&self, now_us: u64, ring_lag_frames: usize) -> u64 {
        let consumed = self.consumed_frames();
        if !self.playout_initialized.load(Ordering::Acquire) || ring_lag_frames == 0 {
            self.playout_epoch_frame.store(consumed, Ordering::Relaxed);
            self.playout_epoch_us.store(now_us, Ordering::Relaxed);
            self.playout_initialized.store(true, Ordering::Release);
        }
        let epoch_us = self.playout_epoch_us.load(Ordering::Acquire);
        let epoch_frame = self.playout_epoch_frame.load(Ordering::Acquire);
        let elapsed_frames = consumed.saturating_sub(epoch_frame);
        let consumed_now_us = epoch_us
            .saturating_add(elapsed_frames.saturating_mul(1_000_000) / u64::from(self.dst_rate));
        consumed_now_us.saturating_add(
            (ring_lag_frames as u64).saturating_mul(1_000_000) / u64::from(self.dst_rate),
        )
    }

    /// 返回实时回调累计发生的真实环形缓冲欠载次数。
    pub fn underrun_events(&self) -> u64 {
        self.underrun_events.load(Ordering::Relaxed)
    }

    /// 返回绑定的 AEC 参考音频旁路句柄。
    pub fn reference_tap(&self) -> Option<&Arc<AudioRenderReferenceTap>> {
        self.reference_tap.as_ref()
    }
}

/// 实时音频渲染核心（由 CPAL 回调线程独占 `&mut self`）：
/// 零互斥锁、零堆分配、零解码；仅无锁拉取环形缓冲样本并完成增益斜坡、欠载淡出与恢复淡入。
pub struct RealtimeAudioRenderer {
    shared: Arc<PlaybackSharedState>,
    consumer: SpscConsumer,
    reference_producer: Option<SpscProducer>,
    fade_frames: usize,
    gain: f32,
    last_output: Vec<f32>,
    underrun_fade_start: Vec<f32>,
    underrun_fade_remaining: usize,
    resume_fade_start: Vec<f32>,
    resume_fade_pos: usize,
    in_underrun: bool,
}

impl RealtimeAudioRenderer {
    /// 创建绑定共享无锁状态的实时渲染器（所有临时缓冲在构造期一次性预分配）。
    pub fn new(shared: Arc<PlaybackSharedState>) -> Self {
        let consumer = shared
            .take_ring_consumer()
            .expect("PlaybackSharedState 的唯一实时消费者只能构造一次");
        let reference_producer = shared
            .reference_producer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let ch = shared.dst_channels;
        let fade_frames = ((shared.dst_rate as usize * DECLICK_CROSSFADE_MS) / 1000).max(1);
        let gain = if shared.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            f32::from_bits(shared.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
        };
        Self {
            shared,
            consumer,
            reference_producer,
            fade_frames,
            gain,
            last_output: vec![0.0; ch],
            underrun_fade_start: vec![0.0; ch],
            underrun_fade_remaining: 0,
            resume_fade_start: vec![0.0; ch],
            resume_fade_pos: fade_frames,
            in_underrun: false,
        }
    }

    /// 将输出切片填充为最终送往声卡的 `f32` 样本：
    /// 无锁拉取环形缓冲 -> 增益/静音 5ms 斜坡 -> 真实欠载 5ms 淡出归零 -> 恢复 5ms 淡入 -> 旁路 AEC 参考流。
    pub fn render_into_f32(&mut self, dst: &mut [f32]) {
        let shared = &self.shared;
        let ch = shared.dst_channels;
        let total_frames = dst.len() / ch;
        if total_frames == 0 {
            dst.fill(0.0);
            return;
        }
        shared
            .callback_frames_max
            .fetch_max(total_frames, Ordering::Relaxed);
        shared
            .callback_inflight_frames
            .store(total_frames, Ordering::Release);
        let muted = shared.muted.load(Ordering::Relaxed);
        let target_gain = if muted {
            0.0
        } else {
            f32::from_bits(shared.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
        };
        let popped_samples = self.consumer.pop_into_slice_frames(dst, ch);
        let valid_frames = (popped_samples / ch).min(total_frames);
        let fade_frames = self.fade_frames;
        let gain_step = 1.0 / fade_frames as f32;

        if valid_frames > 0 && self.in_underrun {
            self.in_underrun = false;
            self.underrun_fade_remaining = 0;
            self.resume_fade_start.copy_from_slice(&self.last_output);
            self.resume_fade_pos = 0;
        }
        for frame in 0..total_frames {
            let base = frame * ch;
            if self.gain < target_gain {
                self.gain = (self.gain + gain_step).min(target_gain);
            } else if self.gain > target_gain {
                self.gain = (self.gain - gain_step).max(target_gain);
            }
            if frame < valid_frames {
                if self.resume_fade_pos < fade_frames {
                    let alpha = (self.resume_fade_pos + 1) as f32 / fade_frames as f32;
                    self.resume_fade_pos += 1;
                    for c in 0..ch {
                        let raw = dst[base + c];
                        let target = (raw * self.gain).clamp(-1.0, 1.0);
                        let blended = self.resume_fade_start[c] * (1.0 - alpha) + target * alpha;
                        dst[base + c] = blended;
                        self.last_output[c] = blended;
                    }
                } else {
                    for c in 0..ch {
                        let out = (dst[base + c] * self.gain).clamp(-1.0, 1.0);
                        dst[base + c] = out;
                        self.last_output[c] = out;
                    }
                }
            } else {
                // 真实环形缓冲欠载：在第一个缺失帧处从最后有效输出样本启动 5ms 平滑淡出。
                if !self.in_underrun {
                    self.in_underrun = true;
                    self.underrun_fade_start.copy_from_slice(&self.last_output);
                    self.underrun_fade_remaining = fade_frames;
                    shared.underrun_events.fetch_add(1, Ordering::Relaxed);
                }
                if self.underrun_fade_remaining > 0 {
                    let gain_fade = self.underrun_fade_remaining as f32 / fade_frames as f32;
                    for c in 0..ch {
                        let out = (self.underrun_fade_start[c] * gain_fade).clamp(-1.0, 1.0);
                        dst[base + c] = out;
                        self.last_output[c] = out;
                    }
                    self.underrun_fade_remaining -= 1;
                } else {
                    for c in 0..ch {
                        dst[base + c] = 0.0;
                        self.last_output[c] = 0.0;
                    }
                }
            }
        }
        if total_frames * ch < dst.len() {
            dst[total_frames * ch..].fill(0.0);
        }

        shared
            .consumed_frames
            .fetch_add(valid_frames as u64, Ordering::Relaxed);
        let reference_active = shared
            .reference_tap
            .as_ref()
            .is_some_and(|tap| tap.prepare_render(shared.dst_rate));
        if reference_active && let Some(producer) = self.reference_producer.as_mut() {
            let _ = producer.push_downmixed_mono(dst, ch);
        }
        shared.callback_inflight_frames.store(0, Ordering::Release);
    }
}

impl Drop for RealtimeAudioRenderer {
    fn drop(&mut self) {
        // 仅在渲染器销毁的控制路径归还端点；实时渲染循环本身不获取任何锁。
        if let (Some(tap), Some(producer)) = (
            self.shared.reference_tap.as_ref(),
            self.reference_producer.take(),
        ) {
            tap.release_producer(producer);
        }
    }
}

/// 过滤型时钟漂移控制器：依据环形缓冲占用与目标水位的误差输出平滑 ppm 修正。
///
/// 设计原因：两台独立 Mac 的晶振漂移 20~200 ppm，长期运行必然周期性欠载或积压；
/// 通过 EWMA 滤波 + 慢积分项抵消稳态晶振差，比例项抑制瞬态偏差，死区与 ±500 ppm 稳态上限避免
/// 听感音高波动与边界振荡；轻度超额（>2.5ms）允许短时 ±1000 ppm 平滑追赶但绝不粗暴裁剪音频块。
pub struct PlaybackDriftController {
    target_frames: f64,
    filtered_error_frames: f64,
    integral_ppm: f64,
    last_update_us: Option<u64>,
    last_ppm: f64,
}

impl PlaybackDriftController {
    /// 按目标环形缓冲占用帧数创建漂移控制器。
    pub fn new(target_frames: f64) -> Self {
        Self {
            target_frames: target_frames.max(1.0),
            filtered_error_frames: 0.0,
            integral_ppm: 0.0,
            last_update_us: None,
            last_ppm: 0.0,
        }
    }

    /// 更新目标环形缓冲占用帧数。
    pub fn set_target_frames(&mut self, target_frames: f64) {
        self.target_frames = target_frames.max(1.0);
    }

    /// 返回目标环形缓冲占用帧数。
    pub fn target_frames(&self) -> f64 {
        self.target_frames
    }

    /// 返回最近一次输出的漂移补偿值（ppm）。
    pub fn current_ppm(&self) -> f64 {
        self.last_ppm
    }

    /// 输入当前环形缓冲占用帧数与单调时间戳，返回新的 ppm 补偿值（正值加速消耗积压）。
    pub fn update(&mut self, now_us: u64, occupancy_frames: f64) -> f64 {
        let dt_sec = match self.last_update_us {
            Some(prev) => ((now_us.saturating_sub(prev)) as f64 / 1_000_000.0).clamp(0.001, 0.25),
            None => 0.002,
        };
        self.last_update_us = Some(now_us);
        let error_frames = occupancy_frames - self.target_frames;
        let alpha = (dt_sec / 0.05).clamp(0.01, 0.5);
        self.filtered_error_frames += (error_frames - self.filtered_error_frames) * alpha;
        let filtered = self.filtered_error_frames;
        if filtered.abs() > 2.0 {
            self.integral_ppm = (self.integral_ppm + filtered * 0.1 * dt_sec)
                .clamp(-MAX_STEADY_DRIFT_PPM, MAX_STEADY_DRIFT_PPM);
        }
        let proportional_ppm = filtered;
        let raw_ppm = self.integral_ppm + proportional_ppm;
        let limit = if filtered.abs() > 120.0 {
            MAX_CATCHUP_DRIFT_PPM
        } else {
            MAX_STEADY_DRIFT_PPM
        };
        let ppm = if raw_ppm.is_finite() {
            raw_ppm.clamp(-limit, limit)
        } else {
            0.0
        };
        self.last_ppm = ppm;
        ppm
    }
}

/// 解码/播放工作线程独占的流水线：自适应抖动缓冲 -> 真 Opus 解码 -> 有状态重采样/混音。
pub struct PlaybackPipeline {
    jitter: AdaptiveJitterBuffer,
    decoder: PlayerPacketDecoder,
    resampler: StatefulResampler,
    dst_rate: u32,
    dst_channels: usize,
    src_rate: u32,
    src_channels: usize,
    pull_48k_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
}

impl PlaybackPipeline {
    /// 构建适配目标输出声卡采样率与声道数的解码抗抖动流水线（所有缓冲预分配）。
    pub fn new(dst_rate: u32, dst_channels: usize) -> Result<Self, AppError> {
        let safe_rate = dst_rate.max(8_000);
        let safe_ch = dst_channels.max(1);
        let src_rate = STREAM_AUDIO_SAMPLE_RATE;
        let src_ch = usize::from(STREAM_AUDIO_CHANNELS);
        Ok(Self {
            jitter: AdaptiveJitterBuffer::new(src_rate, src_ch),
            decoder: PlayerPacketDecoder::new_stereo()?,
            resampler: StatefulResampler::new(src_rate, src_ch, safe_rate, safe_ch),
            dst_rate: safe_rate,
            dst_channels: safe_ch,
            src_rate,
            src_channels: src_ch,
            pull_48k_scratch: vec![0.0; RESAMPLE_PULL_FRAMES_48K * src_ch],
            resampled_scratch: Vec::with_capacity(RESAMPLE_PULL_FRAMES_48K * safe_ch * 2),
        })
    }

    /// 推入到达的网络音频包（使用进程单调时钟）。
    pub fn push_frame(&mut self, frame: &AudioFrame) -> Result<(), AppError> {
        let now_us = monotonic_now_us();
        self.push_frame_at(frame, now_us)
    }

    /// 按显式到达时间推入网络音频包（供实时工作线程与确定性测试共用）。
    pub fn push_frame_at(&mut self, frame: &AudioFrame, now_us: u64) -> Result<(), AppError> {
        self.jitter.push_packet_at(
            frame.seq,
            frame.frame_ms,
            &frame.payload,
            now_us,
            &mut self.decoder,
        )
    }

    /// 按显式 stream generation 推包，供带会话代次的接收路径区分短重启与迟到旧包。
    pub fn push_frame_with_generation_at(
        &mut self,
        frame: &AudioFrame,
        now_us: u64,
        generation: u64,
    ) -> Result<(), AppError> {
        self.jitter.push_packet_with_generation_at(
            frame.seq,
            frame.frame_ms,
            &frame.payload,
            now_us,
            generation,
            &mut self.decoder,
        )
    }

    /// 更新抖动缓冲的硬件回调量子余量（48kHz 每声道帧数）。
    pub fn set_callback_quantum_frames(&mut self, frames_48k: usize) {
        self.jitter.set_callback_quantum_frames(frames_48k);
    }

    /// 返回抖动缓冲只读引用（供工作线程判断活动态与测试断言）。
    pub fn jitter(&self) -> &AdaptiveJitterBuffer {
        &self.jitter
    }

    /// 返回当前抖动缓冲统计快照。
    pub fn jitter_stats(&self) -> JitterBufferStats {
        self.jitter.stats()
    }

    /// 将解码/重采样后的 PCM 泵入无锁环形缓冲，直到达到目标占用或当前无更多可播放数据。
    /// 同时根据过滤后的环形缓冲占用更新时钟漂移补偿，驱动重采样比率平滑收敛。
    pub fn pump_into_ring(
        &mut self,
        ring: &mut SpscProducer,
        now_us: u64,
        target_ring_frames: usize,
        drift: &mut PlaybackDriftController,
    ) -> Result<usize, AppError> {
        self.pump_into_ring_with_inflight(ring, now_us, target_ring_frames, drift, 0)
    }

    /// 将解码/重采样后的 PCM 泵入无锁环形缓冲，并显式计入当前实时回调的 in-flight 帧数。
    pub fn pump_into_ring_with_inflight(
        &mut self,
        ring: &mut SpscProducer,
        now_us: u64,
        target_ring_frames: usize,
        drift: &mut PlaybackDriftController,
        callback_inflight_frames: usize,
    ) -> Result<usize, AppError> {
        self.pump_into_ring_inner(
            ring,
            now_us,
            target_ring_frames,
            drift,
            callback_inflight_frames,
            None,
        )
    }

    /// 使用调用方测量的硬件 consumed-frame 时钟泵送，避免 worker 墙钟替代真实播放进度。
    pub fn pump_into_ring_at_playout(
        &mut self,
        ring: &mut SpscProducer,
        now_us: u64,
        playout_now_us: u64,
        target_ring_frames: usize,
        drift: &mut PlaybackDriftController,
        callback_inflight_frames: usize,
    ) -> Result<usize, AppError> {
        self.pump_into_ring_inner(
            ring,
            now_us,
            target_ring_frames,
            drift,
            callback_inflight_frames,
            Some(playout_now_us),
        )
    }

    fn pump_into_ring_inner(
        &mut self,
        ring: &mut SpscProducer,
        now_us: u64,
        target_ring_frames: usize,
        drift: &mut PlaybackDriftController,
        callback_inflight_frames: usize,
        playout_override: Option<u64>,
    ) -> Result<usize, AppError> {
        let dst_ch = self.dst_channels;
        let base_target_frames = target_ring_frames.max(1);
        let rate_ratio = self.dst_rate as f64 / self.src_rate as f64;
        let initial_ring_frames = ring.available_read() / dst_ch;
        let initial_jitter_frames = self.jitter.total_queued_frames();
        let initial_occupancy = initial_jitter_frames as f64 * rate_ratio
            + initial_ring_frames.saturating_add(callback_inflight_frames) as f64;
        let combined_target =
            base_target_frames as f64 + self.jitter.target_delay_frames() as f64 * rate_ratio;
        // 只把“总积压超过 jitter+ring 联合目标”的部分移入 ring；正常预缓冲不动，
        // relay burst 的上游积压也不会因固定 30ms ring 目标而持续被 trim。
        let excess_frames = (initial_occupancy - combined_target).max(0.0).ceil() as usize;
        let capacity_frames = (ring.stats().capacity() / dst_ch).max(1);
        let target_frames = base_target_frames
            .saturating_add(excess_frames)
            .min(capacity_frames);
        let mut pushed_frames_total = 0usize;
        loop {
            let occ_frames = ring.available_read() / dst_ch;
            if occ_frames >= target_frames {
                break;
            }
            let needed_frames = target_frames - occ_frames;
            let want_input_frames = (needed_frames
                .saturating_mul(self.src_rate as usize)
                .div_ceil(self.dst_rate as usize))
            .clamp(1, RESAMPLE_PULL_FRAMES_48K);
            let slice_samples = want_input_frames * self.src_channels;
            // 默认测试/兼容路径用环形滞后估算；生产 worker 显式传入 consumed-frame 时钟。
            let playout_now_us = playout_override.unwrap_or_else(|| {
                let lag_frames =
                    (ring.available_read() / dst_ch).saturating_add(callback_inflight_frames);
                now_us.saturating_add(
                    (lag_frames as u64).saturating_mul(1_000_000) / u64::from(self.dst_rate),
                )
            });
            let written_48k_frames = self.jitter.pop_available_at(
                &mut self.pull_48k_scratch[..slice_samples],
                playout_now_us,
                &mut self.decoder,
            )?;
            if written_48k_frames == 0 {
                break;
            }
            let input_slice = &self.pull_48k_scratch[..written_48k_frames * self.src_channels];
            self.resampler
                .process(input_slice, &mut self.resampled_scratch);
            if self.resampled_scratch.is_empty() {
                break;
            }
            let pushed_samples = ring.push_slice_frames(&self.resampled_scratch, dst_ch);
            pushed_frames_total += pushed_samples / dst_ch;
            if pushed_samples < self.resampled_scratch.len() {
                break;
            }
        }

        let ring_frames = ring.available_read() / dst_ch;
        let jitter_frames = self.jitter.total_queued_frames();
        // 漂移控制必须看到上游重排包、已解码 PCM、SPSC 环形与 in-flight 回调的总积压，
        // 否则 faster sender 会先把 jitter Queue 撑爆并触发裁剪，环形水位却仍显示正常。
        let total_occupancy = jitter_frames as f64 * rate_ratio
            + (ring_frames.saturating_add(callback_inflight_frames)) as f64;
        let total_target =
            base_target_frames as f64 + self.jitter.target_delay_frames() as f64 * rate_ratio;
        drift.set_target_frames(total_target);
        let should_update_drift = !self.jitter.is_in_sustained_underrun()
            && (self.jitter.is_playing() || total_occupancy > 0.0);
        if should_update_drift {
            let ppm = drift.update(now_us, total_occupancy);
            self.resampler
                .set_drift_ppm_capped(ppm, MAX_CATCHUP_DRIFT_PPM);
        }
        Ok(pushed_frames_total)
    }
}

/// 解码工作线程与播放器句柄共享的运行期状态（包队列、停止信号与统计快照）。
#[derive(Clone, Debug)]
struct QueuedPlayerPacket {
    frame: AudioFrame,
    arrived_us: u64,
    generation: Option<u64>,
}

struct PlayerRuntime {
    playback: Arc<PlaybackSharedState>,
    output_errors: CpalOutputErrorSink,
    packets: Mutex<VecDeque<QueuedPlayerPacket>>,
    packet_cv: Condvar,
    stop: AtomicBool,
    dropped_packets: AtomicU64,
    pipeline_errors: AtomicU64,
    stats: Mutex<JitterBufferStats>,
}

impl PlayerRuntime {
    /// 创建运行期状态并初始化有界包队列与统计快照。
    fn new(playback: Arc<PlaybackSharedState>, output_errors: CpalOutputErrorSink) -> Self {
        Self {
            playback,
            output_errors,
            packets: Mutex::new(VecDeque::with_capacity(MAX_QUEUED_PLAYER_PACKETS)),
            packet_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            dropped_packets: AtomicU64::new(0),
            pipeline_errors: AtomicU64::new(0),
            stats: Mutex::new(JitterBufferStats::default()),
        }
    }

    /// 按接收入口的显式时间推包，避免 worker 批量排空时把整段 relay burst stamped 成同一时刻。
    fn push_frame_at(&self, frame: AudioFrame, arrived_us: u64) {
        self.enqueue_frame(frame, arrived_us, None);
    }

    fn push_frame_with_generation_at(&self, frame: AudioFrame, arrived_us: u64, generation: u64) {
        self.enqueue_frame(frame, arrived_us, Some(generation));
    }

    fn enqueue_frame(&self, frame: AudioFrame, arrived_us: u64, generation: Option<u64>) {
        let mut queue = self.packets.lock().unwrap_or_else(|p| p.into_inner());
        if queue.len() >= MAX_QUEUED_PLAYER_PACKETS {
            queue.pop_front();
            self.dropped_packets.fetch_add(1, Ordering::Relaxed);
        }
        queue.push_back(QueuedPlayerPacket {
            frame,
            arrived_us,
            generation,
        });
        drop(queue);
        self.packet_cv.notify_one();
    }

    /// 取出当前全部待解码包到复用缓冲，避免工作线程每轮重复分配。
    fn drain_packets(&self, out: &mut Vec<QueuedPlayerPacket>) {
        let mut queue = self.packets.lock().unwrap_or_else(|p| p.into_inner());
        while let Some(frame) = queue.pop_front() {
            out.push(frame);
        }
    }

    /// 返回最近一次工作线程发布的抖动缓冲统计快照。
    fn stats_snapshot(&self) -> JitterBufferStats {
        *self.stats.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// 计算目标环形缓冲占用帧数：至少 30ms 且覆盖两个最大硬件回调块，吸收回调与突发抖动。
fn compute_target_ring_frames(dst_rate: u32, callback_frames_max: usize) -> usize {
    let sr = dst_rate.max(8_000) as usize;
    let cb_frames = callback_frames_max.max(512).min(sr / 4);
    let thirty_ms = (sr * 30) / 1000;
    cb_frames.saturating_mul(2).max(thirty_ms).max(1)
}

/// 解码/播放工作线程主循环：排空包队列 -> 推入自适应抖动缓冲 -> 泵入无锁环形缓冲 -> 更新统计并等待唤醒。
fn run_playback_worker(runtime: Arc<PlayerRuntime>, mut pipeline: PlaybackPipeline) {
    let mut ring_producer = runtime
        .playback
        .take_ring_producer()
        .expect("PlaybackSharedState 的唯一解码生产者只能启动一次");
    let mut drift = PlaybackDriftController::new(0.0);
    let mut pending = Vec::with_capacity(MAX_QUEUED_PLAYER_PACKETS);
    let mut last_callback_margin = usize::MAX;
    while !runtime.stop.load(Ordering::Acquire) {
        if let Some(kind) = runtime.output_errors.take_pending() {
            // 实时回调只发布原子错误码；日志与格式化统一在这里的非实时工作线程完成。
            warn!(?kind, "CPAL 音频输出流报告异步错误");
        }
        let now_us = monotonic_now_us();
        pending.clear();
        runtime.drain_packets(&mut pending);
        for packet in pending.drain(..) {
            if runtime.stop.load(Ordering::Acquire) {
                break;
            }
            // 每包使用接收线程在入队时采样的时间，保留 relay burst 的真实到达抖动。
            if match packet.generation {
                Some(generation) => pipeline.push_frame_with_generation_at(
                    &packet.frame,
                    packet.arrived_us,
                    generation,
                ),
                None => pipeline.push_frame_at(&packet.frame, packet.arrived_us),
            }
            .is_err()
            {
                runtime.pipeline_errors.fetch_add(1, Ordering::Relaxed);
            }
        }

        let cb_frames_dst = runtime.playback.callback_frames_max();
        let cb_frames_48k = if cb_frames_dst > 0 {
            cb_frames_dst
                .saturating_mul(STREAM_AUDIO_SAMPLE_RATE as usize)
                .div_ceil(runtime.playback.dst_rate() as usize)
                .max(1)
        } else {
            0
        };
        if cb_frames_48k != last_callback_margin {
            pipeline.set_callback_quantum_frames(cb_frames_48k);
            last_callback_margin = cb_frames_48k;
        }
        let target_ring_frames =
            compute_target_ring_frames(runtime.playback.dst_rate(), cb_frames_dst);
        let callback_inflight_frames = runtime.playback.callback_inflight_frames();
        let ring_lag_frames = (ring_producer.available_read() / runtime.playback.dst_channels())
            .saturating_add(callback_inflight_frames);
        let playout_now_us = runtime
            .playback
            .hardware_playout_now_us(now_us, ring_lag_frames);
        if pipeline
            .pump_into_ring_at_playout(
                &mut ring_producer,
                now_us,
                playout_now_us,
                target_ring_frames,
                &mut drift,
                callback_inflight_frames,
            )
            .is_err()
        {
            runtime.pipeline_errors.fetch_add(1, Ordering::Relaxed);
        }

        {
            let stats = pipeline.jitter_stats();
            let mut guard = runtime.stats.lock().unwrap_or_else(|p| p.into_inner());
            *guard = stats;
        }

        let active = pipeline.jitter().is_playing()
            || pipeline.jitter().total_queued_frames() > 0
            || runtime.playback.ring().available_read() > 0;
        let queue = runtime.packets.lock().unwrap_or_else(|p| p.into_inner());
        if queue.is_empty() && !runtime.stop.load(Ordering::Acquire) {
            let timeout = if active {
                Duration::from_millis(2)
            } else {
                Duration::from_millis(10)
            };
            let _ = runtime
                .packet_cv
                .wait_timeout(queue, timeout)
                .unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// 一次已启动的播放会话：持有 CPAL 流、解码工作线程与运行期共享状态。
struct PlaybackSession {
    stream: Option<Stream>,
    runtime: Arc<PlayerRuntime>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for PlaybackSession {
    fn drop(&mut self) {
        // 先把旧流目标增益原子降到 0，并给实时回调一个完整 5ms 斜坡窗口，
        // 再释放流，避免设备切换时从非零样本直接跳变到新设备产生咔哒声。
        if self.stream.is_some() {
            self.runtime.playback.set_volume(0.0);
            thread::sleep(DEVICE_SWITCH_FADE_WAIT);
        }
        // 停止并释放 CPAL 实时流，确保回调不再访问共享状态，再唤醒并回收解码工作线程。
        self.stream = None;
        self.runtime.stop.store(true, Ordering::Release);
        {
            let _guard = self
                .runtime
                .packets
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.runtime.packet_cv.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// 基于 `cpal`、无锁实时回调、自适应 JitterBuffer 与设备热切换监听的低延迟音频播放器。
pub struct CpalAudioPlayer {
    session: Option<PlaybackSession>,
    rebind: AudioHotRebindTracker,
    selected_device: Option<String>,
    strict_fixed_endpoint: bool,
    muted: bool,
    volume: f32,
    reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    #[cfg(windows)]
    _wasapi_watcher: Option<crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher>,
}

// SAFETY: `CpalAudioPlayer` 封装已启动的后台 `cpal::Stream`、受管解码线程与受管 MTA 监听器。
unsafe impl Send for CpalAudioPlayer {}

impl CpalAudioPlayer {
    /// 按接收入口的显式单调时间播放一帧，供已带 ingress 时间戳的 viewer 队列调用。
    pub fn play_at(&mut self, frame: &AudioFrame, arrived_us: u64) -> Result<(), AppError> {
        self.play_internal(frame, arrived_us, None)
    }

    /// 按显式 stream generation 播放， generation 变化会在抖动缓冲中原子重置旧流。
    pub fn play_with_generation_at(
        &mut self,
        frame: &AudioFrame,
        arrived_us: u64,
        generation: u64,
    ) -> Result<(), AppError> {
        self.play_internal(frame, arrived_us, Some(generation))
    }

    fn play_internal(
        &mut self,
        frame: &AudioFrame,
        arrived_us: u64,
        generation: Option<u64>,
    ) -> Result<(), AppError> {
        self.maybe_rebind_stream();
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        if frame.payload.is_empty() || frame.channels == 0 || frame.sample_rate == 0 {
            return Ok(());
        }
        if let Some(generation) = generation {
            session
                .runtime
                .push_frame_with_generation_at(frame.clone(), arrived_us, generation);
        } else {
            session.runtime.push_frame_at(frame.clone(), arrived_us);
        }
        Ok(())
    }

    /// 打开系统默认音频输出设备并启动实时播放流，自动绑定进程默认 AEC3 参考旁路句柄与默认设备热切换监听。
    pub fn new() -> Result<Self, AppError> {
        Self::new_with_reference_tap(None, Some(default_playback_reference_tap()))
    }

    /// 按可选输出设备 ID/名称（`None` 或 `"default"` 跟随系统默认输出）打开播放器并挂接默认 AEC3 参考流。
    pub fn new_with_device(device_selector: Option<&str>) -> Result<Self, AppError> {
        Self::new_with_reference_tap(device_selector, Some(default_playback_reference_tap()))
    }

    /// 按可选输出设备选择器与显式 AEC3 参考音频句柄打开播放器（供多会话隔离或确定性测试使用）。
    pub fn new_with_reference_tap(
        device_selector: Option<&str>,
        reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    ) -> Result<Self, AppError> {
        let normalized = normalize_device_selector(device_selector);
        #[cfg(windows)]
        let (wasapi_watcher, epoch_handle) =
            match crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher::new_render_watcher()
            {
                Ok(w) => {
                    let handle = w.epoch_handle();
                    (Some(w), handle)
                }
                Err(err) => {
                    warn!("注册 WASAPI 播放设备监听器失败，仅依赖流失效回调热重建：{err}");
                    (None, Arc::new(AtomicU64::new(0)))
                }
            };
        #[cfg(not(windows))]
        let epoch_handle = Arc::new(AtomicU64::new(0));

        let rebind = AudioHotRebindTracker::new(epoch_handle, DEFAULT_AUDIO_REBIND_BACKOFF);
        let session = build_playback_session(
            normalized.as_deref(),
            false,
            1.0,
            reference_tap.clone(),
            rebind.invalidated_flag(),
        )?;

        Ok(Self {
            session: Some(session),
            rebind,
            selected_device: normalized,
            strict_fixed_endpoint: false,
            muted: false,
            volume: 1.0,
            reference_tap,
            #[cfg(windows)]
            _wasapi_watcher: wasapi_watcher,
        })
    }

    /// 按设备名精确打开指定音频输出端点（如被控端虚拟麦克风渲染端点 `CABLE Input`）。
    ///
    /// 安全铁律：
    /// - 名称为空或目标设备不存在时立即报错，**严禁回退至系统默认物理扬声器**；
    /// - 不订阅默认播放设备切换通知，也不向主控端 AEC 参考流写入样本。
    pub fn new_for_device_name(device_name: &str) -> Result<Self, AppError> {
        let trimmed = device_name.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media("音频输出设备名称不能为空".to_owned()));
        }
        let rebind =
            AudioHotRebindTracker::new(Arc::new(AtomicU64::new(0)), DEFAULT_AUDIO_REBIND_BACKOFF);
        let session =
            build_playback_session(Some(trimmed), false, 1.0, None, rebind.invalidated_flag())?;

        Ok(Self {
            session: Some(session),
            rebind,
            selected_device: Some(trimmed.to_owned()),
            strict_fixed_endpoint: true,
            muted: false,
            volume: 1.0,
            reference_tap: None,
            #[cfg(windows)]
            _wasapi_watcher: None,
        })
    }

    /// 运行时无缝热切换本地播放输出设备：
    /// 先只读验证目标设备存在（无效时不打断原流），随后显式先释放旧流句柄与旧解码线程再启动新流
    /// （内置新重采样器与 5ms 淡入斜坡），并递增 `AudioRenderReferenceTap` 代数通知本地麦克风 AEC3 重置声学参考延迟状态。
    pub fn select_device(&mut self, device_selector: Option<&str>) -> Result<(), AppError> {
        if self.strict_fixed_endpoint && device_selector.is_none_or(|s| s.trim().is_empty()) {
            return Err(AppError::Media(
                "虚拟麦克风专用播放器禁止切回默认物理扬声器".to_owned(),
            ));
        }
        let normalized = normalize_device_selector(device_selector);
        {
            let host = cpal::default_host();
            let _ = resolve_output_device(&host, normalized.as_deref())?;
        }

        // 先显式停止并关闭旧播放流句柄，防止同一声卡子端点句柄独占冲突。
        self.session = None;
        let new_session = build_playback_session(
            normalized.as_deref(),
            self.muted,
            self.volume,
            self.reference_tap.clone(),
            self.rebind.invalidated_flag(),
        )?;
        if let Some(t) = &self.reference_tap {
            t.notify_render_device_changed(new_session.runtime.playback.dst_rate());
        }
        self.session = Some(new_session);
        self.selected_device = normalized;
        self.rebind.record_rebind_success(Instant::now());
        Ok(())
    }

    /// 返回当前显式选定的输出设备标识符（`None` 表示跟随系统默认输出设备）。
    pub fn selected_device(&self) -> Option<&str> {
        self.selected_device.as_deref()
    }

    /// 返回当前播放器绑定的远端播放参考流句柄（供麦克风 AEC3 显式挂接）。
    pub fn reference_tap(&self) -> Option<Arc<AudioRenderReferenceTap>> {
        self.reference_tap.clone()
    }

    /// 返回内部自适应抗抖动缓冲统计快照（供监控与测试校验）。
    pub fn jitter_stats(&self) -> JitterBufferStats {
        self.session
            .as_ref()
            .map_or_else(JitterBufferStats::default, |session| {
                session.runtime.stats_snapshot()
            })
    }

    /// 返回因解码工作线程包队列满载而被丢弃的最旧音频帧累计数。
    pub fn dropped_audio_frames(&self) -> u64 {
        self.session.as_ref().map_or(0, |session| {
            session.runtime.dropped_packets.load(Ordering::Relaxed)
        })
    }

    /// 返回解码工作线程遇到的推包/播放泵错误累计数（错误不会终止工作线程）。
    pub fn pipeline_errors(&self) -> u64 {
        self.session.as_ref().map_or(0, |session| {
            session.runtime.pipeline_errors.load(Ordering::Relaxed)
        })
    }

    /// 主动触发一次播放设备热重绑检查。
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// 返回自创建以来成功完成的热重绑次数。
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    /// 若检测到默认设备切换或旧流失效，释放旧流并按原目标无缝重建且继承静音/音量设置。
    fn maybe_rebind_stream(&mut self) {
        let now = Instant::now();
        if !self
            .rebind
            .should_attempt_rebind(self.session.is_none(), now)
        {
            return;
        }
        let muted = self.muted;
        let volume = self.volume;
        let tap = self.reference_tap.clone();
        self.session = None;

        let allow_fallback = !self.strict_fixed_endpoint;
        let flag = self.rebind.invalidated_flag();
        match try_open_with_default_fallback(
            self.selected_device.as_deref(),
            allow_fallback,
            |target| build_playback_session(target, muted, volume, tap.clone(), Arc::clone(&flag)),
        ) {
            Ok((new_session, fell_back_to_default)) => {
                if fell_back_to_default {
                    info!(
                        previous = self.selected_device.as_deref().unwrap_or(""),
                        "已选定的播放输出设备已拔出离线，播放器已优雅回退至系统默认输出设备"
                    );
                    self.selected_device = None;
                }
                if let Some(t) = &tap {
                    t.notify_render_device_changed(new_session.runtime.playback.dst_rate());
                }
                let rate = new_session.runtime.playback.dst_rate();
                let channels = new_session.runtime.playback.dst_channels();
                self.session = Some(new_session);
                self.rebind.record_rebind_success(now);
                debug!(
                    rebind_count = self.rebind.rebind_count(),
                    rate,
                    channels,
                    target = self.selected_device.as_deref().unwrap_or("<default>"),
                    "音频播放流已无缝热重绑至目标输出设备"
                );
            }
            Err(err) => {
                self.rebind.record_rebind_failure(now);
                warn!("音频播放流热重绑暂未就绪，稍后自动重试：{err}");
            }
        }
    }
}

impl AudioPlayer for CpalAudioPlayer {
    fn play(&mut self, frame: &AudioFrame) -> Result<(), AppError> {
        self.play_at(frame, monotonic_now_us())
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some(session) = self.session.as_ref() {
            session.runtime.playback.set_muted(muted);
        }
    }

    fn set_volume(&mut self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.volume = clamped;
        if let Some(session) = self.session.as_ref() {
            session.runtime.playback.set_volume(clamped);
        }
    }

    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(enumerate_audio_output_devices())
    }

    fn select_device(&mut self, device_id: Option<&str>) -> Result<(), AppError> {
        Self::select_device(self, device_id)
    }
}

/// 在目标输出设备上构建并启动完整播放会话（预构建解码流水线 -> 启动解码工作线程 -> 启动 CPAL 无锁输出流）。
fn build_playback_session(
    target_device: Option<&str>,
    muted: bool,
    volume: f32,
    reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    invalidated: Arc<AtomicBool>,
) -> Result<PlaybackSession, AppError> {
    let host = cpal::default_host();
    let device = resolve_output_device(&host, target_device)?;
    let supported = device
        .default_output_config()
        .map_err(|err| AppError::Media(format!("获取音频输出设备配置失败：{err}")))?;
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    let dst_rate = stream_config.sample_rate;
    let dst_channels = usize::from(stream_config.channels).max(1);

    let playback = Arc::new(PlaybackSharedState::new(
        dst_rate,
        dst_channels,
        muted,
        volume,
        reference_tap,
    ));
    let pipeline = PlaybackPipeline::new(dst_rate, dst_channels)?;
    let output_errors = CpalOutputErrorSink::new(invalidated);
    let runtime = Arc::new(PlayerRuntime::new(
        Arc::clone(&playback),
        output_errors.clone(),
    ));
    let worker_runtime = Arc::clone(&runtime);
    let worker = thread::Builder::new()
        .name("nndesk-audio-decode".to_owned())
        .spawn(move || run_playback_worker(worker_runtime, pipeline))
        .map_err(|err| AppError::Media(format!("启动音频解码播放线程失败：{err}")))?;

    let mut renderer = RealtimeAudioRenderer::new(Arc::clone(&playback));
    let stream_result = build_f32_output_stream_from_device(
        &device,
        sample_format,
        stream_config,
        output_errors,
        move |data| renderer.render_into_f32(data),
    );
    match stream_result {
        Ok(stream) => Ok(PlaybackSession {
            stream: Some(stream),
            runtime,
            worker: Some(worker),
        }),
        Err(err) => {
            runtime.stop.store(true, Ordering::Release);
            {
                let _guard = runtime.packets.lock().unwrap_or_else(|p| p.into_inner());
                runtime.packet_cv.notify_all();
            }
            let _ = worker.join();
            Err(err)
        }
    }
}
