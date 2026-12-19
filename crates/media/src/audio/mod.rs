//! 超低延迟音频子系统：
//! - 真 Opus 10ms（系统 `Application::Audio` / 语音 `Application::Voip` + 真 In-band FEC + 原生 PLC，DTX 关闭）编解码；
//! - 跨回调有状态相位连续重采样器（`StatefulResampler`，支持 ±500/1000 ppm 时钟漂移补偿）与无锁 SPSC 环形缓冲；
//! - 截止时间驱动的自适应抗抖动缓冲（初始 40ms / 下限 20ms+回调余量 / 上限 150ms）与强制 `5ms` 线性交叉淡化防爆音；
//! - 桌面特性（`desktop`）下进一步启用无锁实时播放回调/独立解码工作线程、Windows WASAPI Process Loopback、纯 Rust WebRTC AEC3。
//!
//! @author kongweiguang

#[cfg(feature = "desktop")]
pub mod aec;
#[cfg(feature = "desktop")]
pub mod capture;
#[cfg(feature = "desktop")]
pub(crate) mod cpal_input;
#[cfg(feature = "desktop")]
pub(crate) mod cpal_stream;
#[cfg(feature = "desktop")]
pub mod devices;
pub mod jitter_buffer;
#[cfg(all(feature = "desktop", target_os = "linux"))]
pub mod linux_audio;
#[cfg(feature = "desktop")]
pub mod mac_coreaudio_tap;
#[cfg(feature = "desktop")]
pub mod mic;
pub mod opus_codec;
#[cfg(feature = "desktop")]
pub mod player;
pub mod resampler;
pub mod ring_buffer;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_wasapi_activate;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_wasapi_keepalive;
#[cfg(all(feature = "desktop", windows))]
pub mod win_wasapi_loopback;
#[cfg(all(feature = "desktop", windows))]
pub mod win_wasapi_notify;

#[cfg(feature = "desktop")]
pub use aec::{AudioRenderReferenceTap, MicrophoneAecProcessor, default_playback_reference_tap};
#[cfg(feature = "desktop")]
pub use devices::{
    AudioDeviceBrief, AudioDeviceInfo, PairedVirtualMicRoute, VirtualAudioFamily,
    classify_virtual_audio_family, deduplicate_audio_devices, enumerate_audio_input_devices,
    enumerate_audio_output_devices, enumerate_paired_virtual_mic_devices,
    has_paired_virtual_mic_endpoint, is_virtual_mic_render_endpoint_name,
    is_virtual_speaker_endpoint_name, normalize_device_selector, probe_paired_virtual_mic,
    probe_virtual_mic_render_device, probe_virtual_speaker_output_device,
    resolve_paired_virtual_mic_devices, try_open_with_default_fallback,
};
pub use jitter_buffer::{
    AdaptiveJitterBuffer, DECLICK_CROSSFADE_MS, DEFAULT_INITIAL_TARGET_MS, DEFAULT_MAX_BUFFER_MS,
    DEFAULT_MAX_TARGET_MS, DEFAULT_MIN_TARGET_MS, DEFAULT_PREBUFFER_MS, DEFAULT_TRIM_TARGET_MS,
    JitterBufferStats, JitterPacketDecoder, MAX_CONSECUTIVE_PLC,
};
#[cfg(feature = "desktop")]
pub use mic::CpalMicrophoneCapturer;
pub use opus_codec::{
    MAX_OPUS_PACKET_BYTES, OPUS_AUDIO_FRAME_MS, OPUS_FRAME_SAMPLES_PER_CHANNEL,
    OPUS_MONO_DEFAULT_BITRATE_BPS, OPUS_MONO_MAX_BITRATE_BPS, OPUS_MONO_MIN_BITRATE_BPS,
    OPUS_STEREO_DEFAULT_BITRATE_BPS, OPUS_STEREO_MAX_BITRATE_BPS, OPUS_STEREO_MIN_BITRATE_BPS,
    OpusAudioDecoder, OpusAudioEncoder,
};
pub use resampler::{
    MAX_CATCHUP_DRIFT_PPM, MAX_STEADY_DRIFT_PPM, StatefulResampler, resample_and_remix_f32,
};
pub use ring_buffer::{LockFreeAudioRingBuffer, RingStats, SpscConsumer, SpscProducer};

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(feature = "desktop")]
use cpal::traits::HostTrait;
use nndesk_application::{AppError, ports::media::AudioFrame};

/// 音频网络 ingress、解码 worker 与抖动缓冲共用的进程单调微秒时钟。
/// 所有到达时间戳都必须在接收/入队瞬间采样，不能在 worker 批量排空时统一补 stamp。
pub fn monotonic_now_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_micros()
        .min(u128::from(u64::MAX)) as u64
}

/// 探测本机是否存在真实的系统音频环回采集能力（Windows WASAPI 渲染端点 / macOS 14.2+ CoreAudio Tap / Linux `.monitor` 源）。
///
/// 安全约束：Windows 下仅检查默认输出设备或已安装的虚拟扬声器输出设备，
/// **严禁将 `default_input_device()`（物理麦克风）视作系统音频环回端点**，防止无音箱主机误启偷采麦克风。
#[cfg(feature = "desktop")]
pub fn has_audio_capture_endpoint() -> bool {
    #[cfg(windows)]
    {
        let host = cpal::default_host();
        host.default_output_device().is_some() || probe_virtual_speaker_output_device().is_some()
    }
    #[cfg(target_os = "macos")]
    {
        mac_coreaudio_tap::is_coreaudio_tap_available()
    }
    #[cfg(target_os = "linux")]
    {
        linux_audio::has_linux_monitor_audio_source()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// 探测本机是否存在可用于远程声音播放的输出音频端点。
#[cfg(feature = "desktop")]
pub fn has_audio_playback_endpoint() -> bool {
    let host = cpal::default_host();
    host.default_output_device().is_some() || !enumerate_audio_output_devices().is_empty()
}

/// 音频设备热重绑最小重试退避间隔（防止全部音频输出拔出时忙等占满 CPU）。
pub const DEFAULT_AUDIO_REBIND_BACKOFF: Duration = Duration::from_millis(250);

/// 音频端点热切换与失效重建状态机：统一聚合系统默认设备变更代数与流失效标志，
/// 配合有界退避防抖动，供采集端与播放端共用并支持无硬件确定性单测。
#[derive(Debug)]
pub struct AudioHotRebindTracker {
    change_epoch: Arc<AtomicU64>,
    invalidated: Arc<AtomicBool>,
    observed_epoch: u64,
    last_attempt: Option<Instant>,
    backoff: Duration,
    rebind_count: u64,
    consecutive_failures: u32,
}

impl AudioHotRebindTracker {
    /// 创建绑定外部设备变更代数原子计数器的热重绑状态机。
    pub fn new(change_epoch: Arc<AtomicU64>, backoff: Duration) -> Self {
        let observed_epoch = change_epoch.load(Ordering::Acquire);
        Self {
            change_epoch,
            invalidated: Arc::new(AtomicBool::new(false)),
            observed_epoch,
            last_attempt: None,
            backoff,
            rebind_count: 0,
            consecutive_failures: 0,
        }
    }

    /// 返回流错误回调共享的失效原子标志句柄。
    pub fn invalidated_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.invalidated)
    }

    /// 标记当前音频流已失效（如 `AUDCLNT_E_DEVICE_INVALIDATED` 或通道断开）。
    pub fn mark_invalidated(&self) {
        self.invalidated.store(true, Ordering::Release);
    }

    /// 外部主动触发一次设备变更重绑检查。
    pub fn bump_epoch(&self) {
        self.change_epoch.fetch_add(1, Ordering::Release);
    }

    /// 判断当前是否需要重绑且已满足退避窗口（`stream_missing` 为 `true` 表示当前无活跃流待恢复）。
    pub fn should_attempt_rebind(&self, stream_missing: bool, now: Instant) -> bool {
        let current_epoch = self.change_epoch.load(Ordering::Acquire);
        let dirty = stream_missing
            || current_epoch != self.observed_epoch
            || self.invalidated.load(Ordering::Acquire);
        if !dirty {
            return false;
        }
        match self.last_attempt {
            Some(prev) => now.saturating_duration_since(prev) >= self.backoff,
            None => true,
        }
    }

    /// 记录一次成功重绑：同步最新代数、清零失效标志与失败计数，并递增成功重绑次数。
    pub fn record_rebind_success(&mut self, now: Instant) {
        self.observed_epoch = self.change_epoch.load(Ordering::Acquire);
        self.invalidated.store(false, Ordering::Release);
        self.last_attempt = Some(now);
        self.consecutive_failures = 0;
        self.rebind_count = self.rebind_count.saturating_add(1);
    }

    /// 记录一次重绑失败：保留待重绑状态并推进退避计时器。
    pub fn record_rebind_failure(&mut self, now: Instant) {
        self.last_attempt = Some(now);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }

    /// 返回自启动以来累计成功热重绑的次数。
    pub fn rebind_count(&self) -> u64 {
        self.rebind_count
    }

    /// 返回当前连续重绑失败次数。
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

/// 不分配地按 ASCII 大小写不敏感匹配错误文本，供实时错误回调复用。
#[cfg(feature = "desktop")]
pub(crate) fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let needle = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// 判断 `cpal::Error` 是否代表底层音频端点失效/拔出（含 `AUDCLNT_E_DEVICE_INVALIDATED`）。
#[cfg(feature = "desktop")]
pub fn is_stream_device_invalidated(err: &cpal::Error) -> bool {
    if matches!(
        err.kind(),
        cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated
    ) {
        return true;
    }
    // `message()` 是借用视图；禁止在这里 to_string/低级化分配，实时错误回调才能安全调用。
    let Some(msg) = err.message() else {
        return false;
    };
    #[cfg(windows)]
    {
        win_wasapi_notify::is_wasapi_device_invalidated_error(msg)
    }
    #[cfg(not(windows))]
    {
        contains_ascii_case_insensitive(msg, "invalidated")
            || contains_ascii_case_insensitive(msg, "no longer available")
    }
}

/// 统一内部串流采样率（48 kHz，与 Opus 及 WASAPI 共享模式标准速率对齐）。
pub const STREAM_AUDIO_SAMPLE_RATE: u32 = 48_000;
/// 系统环回音频串流声道数（双声道立体声）。
pub const STREAM_AUDIO_CHANNELS: u8 = 2;
/// 麦克风语音串流声道数（单声道）。
pub const MIC_AUDIO_CHANNELS: u8 = 1;
/// 传统裸 PCM16 辅助帧默认帧长（5 ms，保留供帧长计算与单包 PCM 回归测试兼容；线上真 Opus 统一使用 `OPUS_AUDIO_FRAME_MS = 10`）。
pub const DEFAULT_AUDIO_FRAME_MS: u8 = 5;

/// 计算指定采样率、声道数与帧长对应的交错采样点数（每声道帧数 × 声道数）。
pub const fn samples_per_frame(sample_rate: u32, channels: u8, frame_ms: u8) -> usize {
    let frames_per_ch = (sample_rate as usize * frame_ms as usize) / 1000;
    frames_per_ch * (channels as usize)
}

/// 将 `f32`（`[-1.0, 1.0]`）交错音频样本编码为小端 `i16` PCM 字节切片，防溢出饱和限幅。
pub fn encode_f32_to_pcm16_le(samples: &[f32], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(samples.len() * 2);
    for &sample in samples {
        let clamped = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let quantized = (clamped * f32::from(i16::MAX)).round() as i16;
        out.extend_from_slice(&quantized.to_le_bytes());
    }
}

/// 将小端 `i16` PCM 载荷解码为 `f32`（`[-1.0, 1.0]`）交错样本并按音量缩放。
pub fn decode_pcm16_le_to_f32(
    payload: &[u8],
    volume: f32,
    out: &mut Vec<f32>,
) -> Result<(), AppError> {
    if !payload.len().is_multiple_of(2) {
        return Err(AppError::Media(format!(
            "PCM16 音频载荷字节数必须为偶数，实际为 {}",
            payload.len()
        )));
    }
    let gain = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.0
    };
    out.clear();
    out.reserve(payload.len() / 2);
    let (chunks, _) = payload.as_chunks::<2>();
    for chunk in chunks {
        let sample = i16::from_le_bytes(*chunk);
        out.push((f32::from(sample) / f32::from(i16::MAX)) * gain);
    }
    Ok(())
}

/// 构造标准 48kHz 裸 PCM16 `AudioFrame` 封装包（供本地 PCM 辅助测试与非压缩帧构建使用）。
pub fn build_pcm_audio_frame(
    seq: u32,
    timestamp_us: u64,
    channels: u8,
    frame_ms: u8,
    pcm_f32: &[f32],
) -> AudioFrame {
    let mut payload = Vec::with_capacity(pcm_f32.len() * 2);
    encode_f32_to_pcm16_le(pcm_f32, &mut payload);
    AudioFrame {
        seq,
        timestamp_us,
        sample_rate: STREAM_AUDIO_SAMPLE_RATE,
        channels,
        frame_ms,
        payload,
    }
}
