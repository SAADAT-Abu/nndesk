//! 主控端麦克风实时声学回声消除引擎（基于纯 Rust WebRTC `sonora` + `sonora-aec3`）：
//! 1. `AudioRenderReferenceTap`：在本地 `CpalAudioPlayer` 的实时输出回调中以零锁、零堆分配方式旁路捕获
//!    送往物理扬声器的远端参考音频流；
//! 2. `MicrophoneAecProcessor`：以 48kHz 10ms（480 samples）标准帧驱动三频带 QMF WebRTC AEC3、
//!    高通滤波与轻度降噪，彻底消除用户外放不戴耳机开麦时的扬声器回声与啸叫。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use nndesk_application::AppError;
use sonora::{
    AudioProcessing, Config, StreamConfig,
    config::{EchoCanceller, HighPassFilter, NoiseSuppression, NoiseSuppressionLevel},
};
use sonora_aec3::config::EchoCanceller3Config;

use crate::audio::{
    STREAM_AUDIO_SAMPLE_RATE,
    opus_codec::OPUS_FRAME_SAMPLES_PER_CHANNEL,
    resampler::StatefulResampler,
    ring_buffer::{LockFreeAudioRingBuffer, SpscConsumer, SpscProducer},
};

/// 远端播放参考流无锁环形缓冲容量（32768 个单声道样本 ≈ 680ms @ 48kHz，吸收采集/播放启动抖动）。
const RENDER_TAP_CAPACITY_SAMPLES: usize = 32_768;
/// 当参考缓冲积压超过 120ms（5760 样本）时快进消费陈旧参考帧，确保参考信号与当前声卡发声时刻对齐。
const MAX_RENDER_LAG_SAMPLES_48K: usize = OPUS_FRAME_SAMPLES_PER_CHANNEL * 12;

/// 进程级默认主控端扬声器参考流旁路中心（供同进程 `CpalAudioPlayer` 与 `CpalMicrophoneCapturer` 自动零配置桥接，
/// 同时也支持组合根或单测创建独立 `Arc<AudioRenderReferenceTap>` 显式隔离绑定）。
static DEFAULT_PLAYBACK_REFERENCE_TAP: OnceLock<Arc<AudioRenderReferenceTap>> = OnceLock::new();

/// 获取进程级默认的主控端远端播放参考音频旁路句柄。
pub fn default_playback_reference_tap() -> Arc<AudioRenderReferenceTap> {
    Arc::clone(
        DEFAULT_PLAYBACK_REFERENCE_TAP.get_or_init(|| Arc::new(AudioRenderReferenceTap::new())),
    )
}

/// 本地播放远端音频的无锁旁路采集点（连接 `CpalAudioPlayer` 输出回调 -> `MicrophoneAecProcessor` 参考输入）。
pub struct AudioRenderReferenceTap {
    producer: Mutex<Option<SpscProducer>>,
    consumer: Mutex<Option<SpscConsumer>>,
    sample_rate: AtomicU32,
    device_epoch: AtomicU64,
    active: AtomicBool,
}

impl Default for AudioRenderReferenceTap {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioRenderReferenceTap {
    /// 创建独立的远端播放参考音频无锁旁路缓冲。
    pub fn new() -> Self {
        let (producer, consumer) =
            LockFreeAudioRingBuffer::with_min_capacity(RENDER_TAP_CAPACITY_SAMPLES).split();
        Self {
            producer: Mutex::new(Some(producer)),
            consumer: Mutex::new(Some(consumer)),
            sample_rate: AtomicU32::new(STREAM_AUDIO_SAMPLE_RATE),
            device_epoch: AtomicU64::new(0),
            active: AtomicBool::new(false),
        }
    }

    /// 通知播放端已切换输出声卡或采样率，唤醒订阅侧 `MicrophoneAecProcessor` 自动重置参考延迟对齐状态。
    pub fn notify_render_device_changed(&self, new_sample_rate: u32) {
        if new_sample_rate > 0 {
            self.sample_rate.store(new_sample_rate, Ordering::Release);
        }
        self.device_epoch.fetch_add(1, Ordering::Release);
    }

    /// 返回当前输出设备切换代数。
    pub fn device_epoch(&self) -> u64 {
        self.device_epoch.load(Ordering::Acquire)
    }

    /// 交接唯一实时参考生产者；仅播放器/渲染器构造期调用，回调内不持锁。
    pub fn take_producer(&self) -> Option<SpscProducer> {
        self.producer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 交接唯一 AEC 参考消费者；仅处理器构造期调用。
    pub fn take_consumer(&self) -> Option<SpscConsumer> {
        self.consumer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 设备重绑后归还生产者，允许下一个播放会话复用同一个参考 tap。
    pub fn release_producer(&self, producer: SpscProducer) {
        let mut slot = self.producer.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(producer);
        }
    }

    /// 处理器销毁后归还消费者，避免重复重绑时泄漏端点。
    pub fn release_consumer(&self, consumer: SpscConsumer) {
        let mut slot = self.consumer.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(consumer);
        }
    }

    /// 实时回调只更新原子采样率并读取订阅状态，返回是否需要写参考样本。
    pub fn prepare_render(&self, sample_rate: u32) -> bool {
        if sample_rate > 0 {
            self.sample_rate.store(sample_rate, Ordering::Relaxed);
        }
        self.active.load(Ordering::Relaxed)
    }

    /// 标记当前是否有活跃麦克风回声消除器正在订阅参考音频（无麦克风开启时播放回调跳过拷贝零开销）。
    pub fn set_subscriber_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    /// 返回最近一次播放回调上报的采样率。
    pub fn current_sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed).max(8_000)
    }
}

/// 基于 WebRTC AEC3（`sonora` + `sonora-aec3`）的 48kHz 10ms 实时麦克风回声消除处理器。
pub struct MicrophoneAecProcessor {
    apm: AudioProcessing,
    reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    reference_consumer: Option<SpscConsumer>,
    observed_render_epoch: u64,
    render_resampler: StatefulResampler,
    raw_render_scratch: Vec<f32>,
    resampled_render_scratch: Vec<f32>,
    render_48k_fifo: Vec<f32>,
    render_frame_in: [f32; OPUS_FRAME_SAMPLES_PER_CHANNEL],
    render_frame_out: [f32; OPUS_FRAME_SAMPLES_PER_CHANNEL],
    capture_frame_out: [f32; OPUS_FRAME_SAMPLES_PER_CHANNEL],
}

impl MicrophoneAecProcessor {
    /// 创建绑定可选远端播放参考旁路句柄的 WebRTC AEC3 处理器（采样率 48kHz，单声道 10ms = 480 samples）。
    pub fn new(reference_tap: Option<Arc<AudioRenderReferenceTap>>) -> Self {
        let observed_render_epoch = reference_tap.as_ref().map_or(0, |tap| tap.device_epoch());
        let reference_consumer = reference_tap.as_ref().and_then(|tap| tap.take_consumer());
        if let Some(tap) = &reference_tap {
            tap.set_subscriber_active(true);
        }

        let config = Config {
            high_pass_filter: Some(HighPassFilter::default()),
            echo_canceller: Some(EchoCanceller::default()),
            noise_suppression: Some(NoiseSuppression {
                level: NoiseSuppressionLevel::Moderate,
                ..Default::default()
            }),
            ..Default::default()
        };

        let stream_cfg = StreamConfig::new(STREAM_AUDIO_SAMPLE_RATE, 1);
        let apm = AudioProcessing::builder()
            .config(config)
            .echo_canceller3_config(EchoCanceller3Config::default())
            .capture_config(stream_cfg)
            .render_config(stream_cfg)
            .build();

        Self {
            apm,
            reference_tap,
            reference_consumer,
            observed_render_epoch,
            render_resampler: StatefulResampler::new(
                STREAM_AUDIO_SAMPLE_RATE,
                1,
                STREAM_AUDIO_SAMPLE_RATE,
                1,
            ),
            raw_render_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES_PER_CHANNEL * 4),
            resampled_render_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES_PER_CHANNEL * 4),
            render_48k_fifo: Vec::with_capacity(OPUS_FRAME_SAMPLES_PER_CHANNEL * 8),
            render_frame_in: [0.0; OPUS_FRAME_SAMPLES_PER_CHANNEL],
            render_frame_out: [0.0; OPUS_FRAME_SAMPLES_PER_CHANNEL],
            capture_frame_out: [0.0; OPUS_FRAME_SAMPLES_PER_CHANNEL],
        }
    }

    /// 在麦克风或本地扬声器发生设备热切换后重置参考队列、重采样相位与 AEC3 自适应延迟滤波器。
    pub fn reset_for_device_change(&mut self) {
        if let Some(consumer) = self.reference_consumer.as_mut() {
            self.raw_render_scratch.clear();
            let _ = consumer.pop_into(&mut self.raw_render_scratch, RENDER_TAP_CAPACITY_SAMPLES);
        }
        if let Some(tap) = &self.reference_tap {
            self.observed_render_epoch = tap.device_epoch();
        }
        self.raw_render_scratch.clear();
        self.resampled_render_scratch.clear();
        self.render_48k_fifo.clear();
        self.render_resampler.reset();
        let cfg = StreamConfig::new(STREAM_AUDIO_SAMPLE_RATE, 1);
        self.apm.initialize(cfg, cfg, cfg, cfg);
    }

    /// 显式喂入一帧已知为 48kHz 单声道 10ms（480 samples）的远端参考信号（供离线回声消除单测与精确管线调用）。
    pub fn feed_render_frame_48k_mono(&mut self, render_480: &[f32]) -> Result<(), AppError> {
        if render_480.len() != OPUS_FRAME_SAMPLES_PER_CHANNEL {
            return Err(AppError::Media(format!(
                "AEC3 参考帧必须为 {} 个样本，实际 {}",
                OPUS_FRAME_SAMPLES_PER_CHANNEL,
                render_480.len()
            )));
        }
        self.render_frame_in.copy_from_slice(render_480);
        let src_channels: [&[f32]; 1] = [&self.render_frame_in];
        let mut dst_channels: [&mut [f32]; 1] = [&mut self.render_frame_out];
        self.apm
            .process_render_f32(&src_channels, &mut dst_channels)
            .map_err(|err| AppError::Media(format!("AEC3 处理远端参考帧失败：{err}")))
    }

    /// 拉取 `AudioRenderReferenceTap` 中的最新扬声器输出信号，并处理一帧 48kHz 单声道 10ms（480 samples）近端麦克风音频。
    pub fn process_capture_frame_48k_mono(
        &mut self,
        capture_480: &[f32],
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        if capture_480.len() != OPUS_FRAME_SAMPLES_PER_CHANNEL {
            return Err(AppError::Media(format!(
                "AEC3 麦克风帧必须为 {} 个样本，实际 {}",
                OPUS_FRAME_SAMPLES_PER_CHANNEL,
                capture_480.len()
            )));
        }

        self.pump_reference_tap_before_capture()?;

        let src_channels: [&[f32]; 1] = [capture_480];
        self.capture_frame_out.fill(0.0);
        {
            let mut dst_channels: [&mut [f32]; 1] = [&mut self.capture_frame_out];
            self.apm
                .process_capture_f32(&src_channels, &mut dst_channels)
                .map_err(|err| AppError::Media(format!("AEC3 处理麦克风采集帧失败：{err}")))?;
        }

        out.clear();
        out.reserve(OPUS_FRAME_SAMPLES_PER_CHANNEL);
        for &s in &self.capture_frame_out {
            out.push(if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            });
        }
        Ok(())
    }

    /// 返回底层 WebRTC 音频处理统计（含回声回波损耗增强 ERLE 与延迟估计，供质量监控与单测断言）。
    pub fn statistics(&self) -> sonora::AudioProcessingStats {
        self.apm.statistics().clone()
    }

    /// 从绑定的 `AudioRenderReferenceTap` 同步拉取远端播放样本并按 10ms 帧喂入 `process_render_f32`。
    fn pump_reference_tap_before_capture(&mut self) -> Result<(), AppError> {
        let Some(tap_arc) = self.reference_tap.clone() else {
            return Ok(());
        };
        if tap_arc.device_epoch() != self.observed_render_epoch {
            self.reset_for_device_change();
        }
        let tap = &tap_arc;
        let tap_rate = tap.current_sample_rate();
        self.render_resampler
            .ensure_format(tap_rate, 1, STREAM_AUDIO_SAMPLE_RATE, 1);

        self.raw_render_scratch.clear();
        let popped = self.reference_consumer.as_mut().map_or(0, |consumer| {
            consumer.pop_into(&mut self.raw_render_scratch, 8_192)
        });
        if popped > 0 {
            self.render_resampler
                .process(&self.raw_render_scratch, &mut self.resampled_render_scratch);
            self.render_48k_fifo
                .extend_from_slice(&self.resampled_render_scratch);
        }

        // 若播放端突发灌入过多历史样本，丢弃超龄头部样本保持参考信号实时对齐。
        if self.render_48k_fifo.len() > MAX_RENDER_LAG_SAMPLES_48K {
            let excess = self.render_48k_fifo.len() - OPUS_FRAME_SAMPLES_PER_CHANNEL * 2;
            let aligned =
                (excess / OPUS_FRAME_SAMPLES_PER_CHANNEL) * OPUS_FRAME_SAMPLES_PER_CHANNEL;
            self.render_48k_fifo.drain(..aligned);
        }

        // 严格按 1:1 帧率步进消费 10ms（480 样本）参考帧，吸收声卡 20ms 块回调抖动，
        // 杜绝一次喂多帧、下一拍插假零帧导致 AEC3 参考时间轴撕裂。
        if self.render_48k_fifo.len() >= OPUS_FRAME_SAMPLES_PER_CHANNEL {
            self.render_frame_in
                .copy_from_slice(&self.render_48k_fifo[..OPUS_FRAME_SAMPLES_PER_CHANNEL]);
            self.render_48k_fifo.drain(..OPUS_FRAME_SAMPLES_PER_CHANNEL);
            let src: [&[f32]; 1] = [&self.render_frame_in];
            let mut dst: [&mut [f32]; 1] = [&mut self.render_frame_out];
            self.apm
                .process_render_f32(&src, &mut dst)
                .map_err(|err| AppError::Media(format!("AEC3 同步参考帧失败：{err}")))?;
        } else {
            self.render_frame_in.fill(0.0);
            let src: [&[f32]; 1] = [&self.render_frame_in];
            let mut dst: [&mut [f32]; 1] = [&mut self.render_frame_out];
            let _ = self.apm.process_render_f32(&src, &mut dst);
        }
        Ok(())
    }
}

impl Drop for MicrophoneAecProcessor {
    fn drop(&mut self) {
        if let Some(tap) = &self.reference_tap {
            tap.set_subscriber_active(false);
            if let Some(consumer) = self.reference_consumer.take() {
                tap.release_consumer(consumer);
            }
        }
    }
}
