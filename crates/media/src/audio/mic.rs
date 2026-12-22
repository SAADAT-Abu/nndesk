//! The viewer's ultra-low-latency microphone capture, WebRTC AEC3 echo cancellation and mono real
//! Opus encoding engine (`CpalMicrophoneCapturer`):
//! 1. converts microphone input of any sample rate and mono/stereo smoothly into 48kHz mono 10ms
//!    (480 samples) frames through the stateful `StatefulResampler`;
//! 2. bridges the local `CpalAudioPlayer` playback reference audio stream
//!    (`AudioRenderReferenceTap`) in real time, removing loudspeaker echo and howling
//!    through pure Rust `sonora` + `sonora-aec3`;
//! 3. compresses with `OpusAudioEncoder::new_microphone_mono()` (`Application::Voip`, 48kHz, 1ch,
//!    56 kbps, in-band FEC, DTX off)
//!    into compact `MicAudio` payloads of about 70 bytes, supporting hot switching of the
//!    microphone by device ID/name.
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

/// Microphone capturer integrating WebRTC AEC3 echo cancellation, real Opus ultra-low-latency
/// encoding and hot switching.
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

// SAFETY: `CpalMicrophoneCapturer` wraps the started background `cpal::Stream`, a thread-safe
// `Receiver`,
// the pure computation `MicrophoneAecProcessor` / `OpusAudioEncoder` and a managed MTA listener,
// moved exclusively on the worker thread and reclaimed in order on `Drop`.
unsafe impl Send for CpalMicrophoneCapturer {}

impl CpalMicrophoneCapturer {
    /// Opens the system default microphone input device, automatically attaching the viewer's
    /// default playback reference audio stream to enable WebRTC AEC3 echo cancellation.
    ///
    /// Safety constraint: with no input device it errors immediately, never falling back to opening
    /// the speaker output loopback.
    pub fn new() -> Result<Self, AppError> {
        Self::new_with_aec(None, Some(default_playback_reference_tap()))
    }

    /// Starts capture on a given microphone device ID/name (`None` or `"default"` follows the
    /// system default microphone), keeping the default AEC3 reference stream.
    pub fn new_with_device(device_selector: Option<&str>) -> Result<Self, AppError> {
        Self::new_with_aec(device_selector, Some(default_playback_reference_tap()))
    }

    /// Creates a microphone capturer with AEC3 echo cancellation from a given microphone device
    /// selector and an optional explicit far-end playback reference handle.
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

    /// Hot switches the target microphone input device seamlessly at runtime:
    /// first only validates read-only that the target microphone exists (not interrupting the
    /// current stream when invalid), then explicitly closes the old stream handle, resets the AEC3
    /// acoustic delay filter and applies a 5ms fade-in against pops.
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

    /// Returns the currently explicitly locked microphone device identifier (`None` means following
    /// the system default input device).
    pub fn selected_device(&self) -> Option<&str> {
        self.selected_device.as_deref()
    }

    /// Dynamically adjusts the microphone mono Opus encoding bitrate (clamped automatically to
    /// `48~64 kbps`).
    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) {
        self.encoder.set_bitrate_bps(bitrate_bps);
    }

    /// Actively triggers one default microphone device hot rebind check.
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// Returns the number of hot rebinds completed successfully since creation.
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    /// If a default microphone switch or failed old stream is detected, releases the old stream and
    /// rebuilds seamlessly per the current selection policy.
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
    /// Explicitly stops and releases the underlying `cpal::Stream` first, ensuring the audio
    /// callback has fully stopped before reclaiming AEC3 and channel state.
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

/// Builds a fixed-length 10ms 48kHz mono stateful resampling capture stream on the target
/// microphone input device (falling back to an output device is strictly forbidden).
fn build_microphone_capture_stream(
    device_selector: Option<&str>,
    invalidated: Arc<AtomicBool>,
) -> Result<(Stream, Receiver<RawPcmCaptureChunk>, CpalOutputErrorSink), AppError> {
    let host = cpal::default_host();
    let device = resolve_input_device(&host, device_selector)?;
    let supported = device.default_input_config().map_err(|err| {
        AppError::Media(format!("Failed to get the microphone input config: {err}"))
    })?;
    build_raw_pcm_input_stream_from_device(
        &device,
        supported,
        usize::from(MIC_AUDIO_CHANNELS),
        OPUS_FRAME_SAMPLES_PER_CHANNEL,
        invalidated,
        "microphone",
    )
}
