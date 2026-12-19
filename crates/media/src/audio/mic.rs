//! 主控端超低延迟麦克风采集、WebRTC AEC3 回声消除与单声道真 Opus 编码引擎（`CpalMicrophoneCapturer`）：
//! 1. 通过有状态 `StatefulResampler` 将任意采样率与单/双声道麦克风输入平滑转换为 48kHz 单声道 10ms（480 samples）帧；
//! 2. 实时桥接本地 `CpalAudioPlayer` 播放参考音频流（`AudioRenderReferenceTap`），经纯 Rust `sonora` + `sonora-aec3`
//!    消除外放扬声器回声与啸叫；
//! 3. 经 `OpusAudioEncoder::new_microphone_mono()`（`Application::Voip`、48kHz、1ch、56 kbps、In-band FEC、DTX 关闭）
//!    压缩为约 70 字节的紧凑 `MicAudio` 载荷，并支持按设备 ID/名称热切换麦克风。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use cpal::{Stream, traits::DeviceTrait};
use crossbeam_channel::Receiver;
use nndesk_application::{
    AppError,
    ports::media::{AudioCapturer, AudioFrame},
};
use tracing::{debug, info, warn};

use crate::audio::{
    AudioDeviceBrief, AudioHotRebindTracker, AudioRenderReferenceTap, DEFAULT_AUDIO_REBIND_BACKOFF,
    MIC_AUDIO_CHANNELS, MicrophoneAecProcessor, OPUS_AUDIO_FRAME_MS,
    OPUS_FRAME_SAMPLES_PER_CHANNEL, OpusAudioEncoder, STREAM_AUDIO_SAMPLE_RATE,
    capture::{
        CpalOutputErrorSink, HOTSWAP_FADE_IN_FRAMES_48K, RawPcmCaptureChunk, apply_hotswap_fade_in,
        build_raw_pcm_input_stream_from_device,
    },
    default_playback_reference_tap,
    devices::{
        enumerate_audio_input_devices, normalize_device_selector, resolve_input_device,
        try_open_with_default_fallback,
    },
};

/// 集成 WebRTC AEC3 回声消除、真 Opus 超低延迟编码与热切换能力的麦克风采集器。
pub struct CpalMicrophoneCapturer {
    stream: Option<Stream>,
    rx: Receiver<RawPcmCaptureChunk>,
    error_sink: CpalOutputErrorSink,
    aec: MicrophoneAecProcessor,
    encoder: OpusAudioEncoder,
    clean_pcm_scratch: Vec<f32>,
    opus_payload_scratch: Vec<u8>,
    seq: Arc<AtomicU32>,
    rebind: AudioHotRebindTracker,
    selected_device: Option<String>,
    fade_in_remaining: usize,
    #[cfg(windows)]
    _wasapi_watcher: Option<crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher>,
    sample_rate: u32,
    channels: u8,
}

// SAFETY: `CpalMicrophoneCapturer` 封装后台已启动的 `cpal::Stream`、线程安全 `Receiver`、
// 纯计算 `MicrophoneAecProcessor` / `OpusAudioEncoder` 及受管 MTA 监听器，在工作线程独占移动并在 `Drop` 时有序回收。
unsafe impl Send for CpalMicrophoneCapturer {}

impl CpalMicrophoneCapturer {
    /// 打开系统默认麦克风输入设备，自动接入默认主控端播放参考音频流启用 WebRTC AEC3 回声消除。
    ///
    /// 安全约束：无输入设备时立即报错，绝不回退打开扬声器输出环回。
    pub fn new() -> Result<Self, AppError> {
        Self::new_with_aec(None, Some(default_playback_reference_tap()))
    }

    /// 按指定麦克风设备 ID/名称（`None` 或 `"default"` 跟随系统默认麦克风）启动采集并保留默认 AEC3 参考流。
    pub fn new_with_device(device_selector: Option<&str>) -> Result<Self, AppError> {
        Self::new_with_aec(device_selector, Some(default_playback_reference_tap()))
    }

    /// 按指定麦克风设备选择器与可选显式远端播放参考流句柄创建带 AEC3 回声消除的麦克风采集器。
    pub fn new_with_aec(
        device_selector: Option<&str>,
        reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    ) -> Result<Self, AppError> {
        let normalized = normalize_device_selector(device_selector);
        #[cfg(windows)]
        let (wasapi_watcher, epoch_handle) =
            match crate::audio::win_wasapi_notify::WasapiDefaultDeviceWatcher::new_capture_watcher()
            {
                Ok(w) => {
                    let handle = w.epoch_handle();
                    (Some(w), handle)
                }
                Err(err) => {
                    warn!("注册 WASAPI 默认麦克风监听器失败，仅依赖流失效回调热重建：{err}");
                    (None, Arc::new(AtomicU64::new(0)))
                }
            };
        #[cfg(not(windows))]
        let epoch_handle = Arc::new(AtomicU64::new(0));

        let rebind = AudioHotRebindTracker::new(epoch_handle, DEFAULT_AUDIO_REBIND_BACKOFF);
        let encoder = OpusAudioEncoder::new_microphone_mono()?;
        let aec = MicrophoneAecProcessor::new(reference_tap);
        let (stream, rx, error_sink) =
            build_microphone_capture_stream(normalized.as_deref(), rebind.invalidated_flag())?;

        Ok(Self {
            stream: Some(stream),
            rx,
            error_sink,
            aec,
            encoder,
            clean_pcm_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES_PER_CHANNEL),
            opus_payload_scratch: Vec::with_capacity(128),
            seq: Arc::new(AtomicU32::new(1)),
            rebind,
            selected_device: normalized,
            fade_in_remaining: HOTSWAP_FADE_IN_FRAMES_48K,
            #[cfg(windows)]
            _wasapi_watcher: wasapi_watcher,
            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: MIC_AUDIO_CHANNELS,
        })
    }

    /// 运行时无缝热切换目标麦克风输入设备：
    /// 先只读校验目标麦克风存在（无效时不打断当前流），随后显式关闭旧流句柄、重置 AEC3 声学延迟滤波器并施加 5ms 淡入防爆音。
    pub fn select_device(&mut self, device_selector: Option<&str>) -> Result<(), AppError> {
        let normalized = normalize_device_selector(device_selector);
        {
            let host = cpal::default_host();
            let _ = resolve_input_device(&host, normalized.as_deref())?;
        }
        self.stream = None;
        let (new_stream, new_rx, new_error_sink) =
            build_microphone_capture_stream(normalized.as_deref(), self.rebind.invalidated_flag())?;
        self.aec.reset_for_device_change();
        self.fade_in_remaining = HOTSWAP_FADE_IN_FRAMES_48K;
        self.stream = Some(new_stream);
        self.rx = new_rx;
        self.error_sink = new_error_sink;
        self.selected_device = normalized;
        self.rebind.record_rebind_success(Instant::now());
        Ok(())
    }

    /// 返回当前显式锁定的麦克风设备标识符（`None` 表示跟随系统默认输入设备）。
    pub fn selected_device(&self) -> Option<&str> {
        self.selected_device.as_deref()
    }

    /// 动态调整麦克风单声道 Opus 编码码率（自动钳位在 `48~64 kbps`）。
    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) {
        self.encoder.set_bitrate_bps(bitrate_bps);
    }

    /// 主动触发一次默认麦克风设备热重绑检查。
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// 返回自创建以来成功完成的热重绑次数。
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    /// 若检测到默认麦克风切换或旧流失效，释放旧流并按当前选择策略无缝重建。
    fn maybe_rebind_stream(&mut self) {
        let now = Instant::now();
        if !self
            .rebind
            .should_attempt_rebind(self.stream.is_none(), now)
        {
            return;
        }
        self.stream = None;
        let flag = self.rebind.invalidated_flag();
        match try_open_with_default_fallback(self.selected_device.as_deref(), true, |target| {
            build_microphone_capture_stream(target, Arc::clone(&flag))
        }) {
            Ok(((new_stream, new_rx, new_error_sink), fell_back_to_default)) => {
                if fell_back_to_default {
                    info!(
                        previous = self.selected_device.as_deref().unwrap_or(""),
                        "已选定的麦克风设备已拔出离线，麦克风采集已优雅回退至系统默认输入设备"
                    );
                    self.selected_device = None;
                }
                self.aec.reset_for_device_change();
                self.fade_in_remaining = HOTSWAP_FADE_IN_FRAMES_48K;
                self.stream = Some(new_stream);
                self.rx = new_rx;
                self.error_sink = new_error_sink;
                self.rebind.record_rebind_success(now);
                debug!(
                    rebind_count = self.rebind.rebind_count(),
                    target = self.selected_device.as_deref().unwrap_or("<default>"),
                    "麦克风采集流已无缝热重绑至目标输入设备"
                );
            }
            Err(err) => {
                self.rebind.record_rebind_failure(now);
                warn!("麦克风采集流热重绑暂未就绪，稍后自动重试：{err}");
            }
        }
    }
}

impl Drop for CpalMicrophoneCapturer {
    /// 显式先停止并释放底层 `cpal::Stream`，确保音频回调彻底停止后再回收 AEC3 与通道状态。
    fn drop(&mut self) {
        self.stream = None;
    }
}

impl AudioCapturer for CpalMicrophoneCapturer {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u8 {
        self.channels
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError> {
        self.maybe_rebind_stream();
        if let Some(kind) = self.error_sink.take_pending() {
            warn!(?kind, "CPAL 麦克风输入流报告异步错误");
        }
        if self.stream.is_none() {
            let sleep_ms = u64::from(timeout_ms).min(50);
            if sleep_ms > 0 {
                std::thread::sleep(Duration::from_millis(sleep_ms));
            }
            return Ok(None);
        }
        let timeout = Duration::from_millis(u64::from(timeout_ms));
        match self.rx.recv_timeout(timeout) {
            Ok(chunk) => {
                self.aec
                    .process_capture_frame_48k_mono(&chunk.samples, &mut self.clean_pcm_scratch)?;
                apply_hotswap_fade_in(
                    &mut self.clean_pcm_scratch,
                    usize::from(MIC_AUDIO_CHANNELS),
                    &mut self.fade_in_remaining,
                );
                self.encoder
                    .encode_10ms_frame(&self.clean_pcm_scratch, &mut self.opus_payload_scratch)?;
                Ok(Some(AudioFrame {
                    seq: self.seq.fetch_add(1, Ordering::Relaxed),
                    timestamp_us: chunk.timestamp_us,
                    sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                    channels: MIC_AUDIO_CHANNELS,
                    frame_ms: OPUS_AUDIO_FRAME_MS,
                    payload: self.opus_payload_scratch.clone(),
                }))
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                warn!("麦克风采集通道已断开，标记设备失效并准备热重绑");
                self.stream = None;
                self.rebind.mark_invalidated();
                Ok(None)
            }
        }
    }

    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(enumerate_audio_input_devices())
    }

    fn select_device(&mut self, device_id: Option<&str>) -> Result<(), AppError> {
        Self::select_device(self, device_id)
    }
}

/// 在目标麦克风输入设备上构建定长 10ms 48kHz 单声道有状态重采样采集流（严禁回退输出设备）。
fn build_microphone_capture_stream(
    device_selector: Option<&str>,
    invalidated: Arc<AtomicBool>,
) -> Result<(Stream, Receiver<RawPcmCaptureChunk>, CpalOutputErrorSink), AppError> {
    let host = cpal::default_host();
    let device = resolve_input_device(&host, device_selector)?;
    let supported = device
        .default_input_config()
        .map_err(|err| AppError::Media(format!("获取麦克风输入配置失败：{err}")))?;
    build_raw_pcm_input_stream_from_device(
        &device,
        supported,
        usize::from(MIC_AUDIO_CHANNELS),
        OPUS_FRAME_SAMPLES_PER_CHANNEL,
        invalidated,
        "麦克风",
    )
}
