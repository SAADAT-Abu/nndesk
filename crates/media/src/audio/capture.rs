//! Cross-platform system loopback audio capturer and factory:
//! - Windows prefers the native `WasapiLoopbackStream` (supporting Win10 20348+ process tree
//!   exclusion loopback, silent render keepalive,
//!   `AUDCLNT_BUFFERFLAGS_SILENT` zeroing and actively padding silent frames on a 10ms timeout);
//! - fully removes the high-risk privacy defect of falling back to open `default_input_device` and
//!   secretly capturing the physical microphone when there is no default output device;
//!   with no output device it only tries to bind an installed virtual speaker, otherwise it
//!   explicitly returns a no-playback-device state;
//! - output is uniformly encoded by `OpusAudioEncoder::new_system_stereo()` into 48kHz stereo 10ms
//!   ultra-low-latency real Opus frames,
//!   supporting precise selection by device ID/name and hot switching mid-session without stopping.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(windows)]
use cpal::traits::HostTrait;
use cpal::{Stream, traits::DeviceTrait};
use crossbeam_channel::Receiver;
use nndesk_application::{
    AppError,
    ports::media::{AudioCapturer, AudioFrame},
};
use tracing::{debug, info, warn};

pub(crate) use crate::audio::cpal_stream::{
    CpalOutputErrorSink, HOTSWAP_FADE_IN_FRAMES_48K, RawPcmCaptureChunk, apply_hotswap_fade_in,
    build_raw_pcm_input_stream_from_device,
};
#[cfg(windows)]
use crate::audio::devices::probe_virtual_speaker_output_device;
pub use crate::audio::mic::CpalMicrophoneCapturer;
use crate::audio::{
    AudioDeviceBrief, AudioHotRebindTracker, AudioRenderReferenceTap, DEFAULT_AUDIO_REBIND_BACKOFF,
    OPUS_AUDIO_FRAME_MS, OpusAudioEncoder, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE,
    devices::{
        enumerate_audio_output_devices, normalize_device_selector, resolve_output_device,
        try_open_with_default_fallback,
    },
    samples_per_frame,
};

/// Cross-platform system loopback and microphone audio capture factory.
pub struct AudioCapturerFactory;

impl AudioCapturerFactory {
    /// Creates the current platform's default system loopback audio capturer (producing 48kHz
    /// stereo 10ms real Opus frames).
    pub fn create_system_loopback() -> Result<Box<dyn AudioCapturer>, AppError> {
        Self::create_system_loopback_for_device(None)
    }

    /// Creates a system loopback audio capturer for an optional output device ID/name (`None` or
    /// `"default"` follows the default output device).
    pub fn create_system_loopback_for_device(
        device_selector: Option<&str>,
    ) -> Result<Box<dyn AudioCapturer>, AppError> {
        #[cfg(windows)]
        {
            Ok(Box::new(CpalAudioCapturer::new_with_device(
                device_selector,
            )?))
        }
        #[cfg(target_os = "macos")]
        {
            let _ = device_selector;
            Ok(Box::new(
                crate::audio::mac_coreaudio_tap::MacCoreAudioTapCapturer::new_system_loopback()?,
            ))
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Box::new(
                crate::audio::linux_audio::LinuxMonitorAudioCapturer::new_with_source(
                    device_selector,
                )?,
            ))
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = device_selector;
            Err(AppError::Media(
                "This platform has no system loopback audio capturer yet".to_owned(),
            ))
        }
    }

    /// Creates the viewer's default microphone input capturer (automatically attaching the default
    /// playback reference to enable WebRTC AEC3 echo cancellation + 10ms mono real Opus).
    pub fn create_microphone_input() -> Result<Box<dyn AudioCapturer>, AppError> {
        Ok(Box::new(CpalMicrophoneCapturer::new()?))
    }

    /// Creates an input capturer for a given microphone device ID/name (keeping AEC3 echo
    /// cancellation on the default playback reference).
    pub fn create_microphone_input_for_device(
        device_selector: Option<&str>,
    ) -> Result<Box<dyn AudioCapturer>, AppError> {
        Ok(Box::new(CpalMicrophoneCapturer::new_with_device(
            device_selector,
        )?))
    }

    /// Creates a microphone capturer with AEC3 echo cancellation for a given microphone device and
    /// explicit far-end playback reference handle.
    pub fn create_microphone_input_with_aec(
        device_selector: Option<&str>,
        reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    ) -> Result<Box<dyn AudioCapturer>, AppError> {
        Ok(Box::new(CpalMicrophoneCapturer::new_with_aec(
            device_selector,
            reference_tap,
        )?))
    }
}

/// Enum of the platform's underlying loopback backend handles.
enum LoopbackBackend {
    #[cfg(windows)]
    Wasapi(crate::audio::win_wasapi_loopback::WasapiLoopbackStream),
    Cpal {
        _stream: Stream,
        rx: Receiver<RawPcmCaptureChunk>,
        errors: CpalOutputErrorSink,
    },
}

/// System output audio loopback capturer (supporting hot switching of the target output device,
/// automatic rebuild on device failure and 10ms real Opus ultra-low-latency encoding).
pub struct CpalAudioCapturer {
    backend: Option<LoopbackBackend>,
    encoder: OpusAudioEncoder,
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

// SAFETY: the underlying WASAPI worker thread or the started `cpal::Stream` both pass PCM blocks
// over bounded thread-safe channels, and are stopped and reclaimed uniformly on drop.
unsafe impl Send for CpalAudioCapturer {}

impl CpalAudioCapturer {
    /// Starts loopback capture following the system default output device (with no physical output
    /// device it only binds a virtual speaker, never falling back to secretly capturing the
    /// physical microphone).
    pub fn new_system_loopback() -> Result<Self, AppError> {
        Self::new_with_device(None)
    }

    /// Starts loopback capture for a given output device ID or name (passing `None` or `"default"`
    /// follows the system default output device).
    pub fn new_with_device(device_selector: Option<&str>) -> Result<Self, AppError> {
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
                    warn!("注册 WASAPI 默认设备监听器失败，仅依赖流失效回调热重建：{err}");
                    (None, Arc::new(AtomicU64::new(0)))
                }
            };
        #[cfg(not(windows))]
        let epoch_handle = Arc::new(AtomicU64::new(0));

        let rebind = AudioHotRebindTracker::new(epoch_handle, DEFAULT_AUDIO_REBIND_BACKOFF);
        let encoder = OpusAudioEncoder::new_system_stereo()?;
        let backend = open_loopback_backend(normalized.as_deref(), rebind.invalidated_flag())?;

        Ok(Self {
            backend: Some(backend),
            encoder,
            opus_payload_scratch: Vec::with_capacity(256),
            seq: Arc::new(AtomicU32::new(1)),
            rebind,
            selected_device: normalized,
            fade_in_remaining: HOTSWAP_FADE_IN_FRAMES_48K,
            #[cfg(windows)]
            _wasapi_watcher: wasapi_watcher,
            sample_rate: STREAM_AUDIO_SAMPLE_RATE,
            channels: STREAM_AUDIO_CHANNELS,
        })
    }

    /// Hot switches the loopback capture's target output device at runtime (`None` or `"default"`
    /// goes back to following the system default speaker):
    /// first only validates read-only that the target output endpoint exists (not interrupting the
    /// current stream when invalid), then explicitly releases the old stream handle before starting
    /// the new stream and triggers a 5ms linear fade-in against pops.
    pub fn select_device(&mut self, device_selector: Option<&str>) -> Result<(), AppError> {
        let normalized = normalize_device_selector(device_selector);
        if let Some(target) = normalized.as_deref() {
            let host = cpal::default_host();
            let _ = resolve_output_device(&host, Some(target))?;
        }
        // First closes the old stream cleanly to release the underlying WASAPI/CPAL handles, then
        // starts the capture stream on the new endpoint.
        self.backend = None;
        let new_backend =
            open_loopback_backend(normalized.as_deref(), self.rebind.invalidated_flag())?;
        self.backend = Some(new_backend);
        self.selected_device = normalized;
        self.fade_in_remaining = HOTSWAP_FADE_IN_FRAMES_48K;
        self.rebind.record_rebind_success(Instant::now());
        Ok(())
    }

    /// Returns the currently explicitly locked output device identifier (`None` means following the
    /// system default output device).
    pub fn selected_device(&self) -> Option<&str> {
        self.selected_device.as_deref()
    }

    /// Dynamically adjusts the system audio Opus target bitrate (clamped automatically to
    /// `96~128 kbps`).
    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) {
        self.encoder.set_bitrate_bps(bitrate_bps);
    }

    /// Windows diagnostic helper: returns the currently effective native WASAPI loopback mode
    /// (process tree exclusion loopback or endpoint loopback).
    #[cfg(windows)]
    pub fn wasapi_loopback_mode(
        &self,
    ) -> Option<crate::audio::win_wasapi_loopback::WasapiLoopbackMode> {
        match &self.backend {
            Some(LoopbackBackend::Wasapi(s)) => Some(s.mode()),
            _ => None,
        }
    }

    /// Windows diagnostic helper: returns the cumulative count of old PCM blocks dropped because
    /// the native WASAPI capture queue was full.
    #[cfg(windows)]
    pub fn wasapi_dropped_chunks(&self) -> Option<u64> {
        match &self.backend {
            Some(LoopbackBackend::Wasapi(s)) => Some(s.dropped_chunks()),
            _ => None,
        }
    }

    /// Actively triggers one default audio device rebind check (for UI refreshes or integration
    /// tests).
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// Returns the number of hot rebinds completed successfully since creation.
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    /// If a device change or failed old stream is detected, releases the old stream and rebuilds
    /// the loopback backend per the current device selection policy.
    fn maybe_rebind_stream(&mut self) {
        let now = Instant::now();
        if !self
            .rebind
            .should_attempt_rebind(self.backend.is_none(), now)
        {
            return;
        }
        self.backend = None;
        let flag = self.rebind.invalidated_flag();
        match try_open_with_default_fallback(self.selected_device.as_deref(), true, |target| {
            open_loopback_backend(target, Arc::clone(&flag))
        }) {
            Ok((new_backend, fell_back_to_default)) => {
                if fell_back_to_default {
                    info!(
                        previous = self.selected_device.as_deref().unwrap_or(""),
                        "已选定的音频输出设备已拔出离线，系统环回采集已优雅回退至默认输出端点"
                    );
                    self.selected_device = None;
                }
                self.backend = Some(new_backend);
                self.fade_in_remaining = HOTSWAP_FADE_IN_FRAMES_48K;
                self.rebind.record_rebind_success(now);
                debug!(
                    rebind_count = self.rebind.rebind_count(),
                    target = self.selected_device.as_deref().unwrap_or("<default>"),
                    "系统音频环回采集流已完成无缝热重绑"
                );
            }
            Err(err) => {
                self.rebind.record_rebind_failure(now);
                warn!("系统音频环回采集流热重绑暂未就绪，稍后自动重试：{err}");
            }
        }
    }
}

impl AudioCapturer for CpalAudioCapturer {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u8 {
        self.channels
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError> {
        self.maybe_rebind_stream();
        let Some(backend) = &self.backend else {
            let sleep_ms = u64::from(timeout_ms).min(50);
            if sleep_ms > 0 {
                std::thread::sleep(Duration::from_millis(sleep_ms));
            }
            return Ok(None);
        };

        let timeout = Duration::from_millis(u64::from(timeout_ms));
        if let LoopbackBackend::Cpal { errors, .. } = backend
            && let Some(kind) = errors.take_pending()
        {
            warn!(?kind, "CPAL 环回音频输入流报告异步错误");
        }
        let recv_result = match backend {
            #[cfg(windows)]
            LoopbackBackend::Wasapi(s) => s
                .receiver()
                .recv_timeout(timeout)
                .map(|c| RawPcmCaptureChunk::new(c.samples, c.timestamp_us)),
            LoopbackBackend::Cpal { rx, .. } => rx.recv_timeout(timeout),
        };

        match recv_result {
            Ok(mut chunk) => {
                apply_hotswap_fade_in(
                    &mut chunk.samples,
                    usize::from(STREAM_AUDIO_CHANNELS),
                    &mut self.fade_in_remaining,
                );
                self.encoder
                    .encode_10ms_frame(&chunk.samples, &mut self.opus_payload_scratch)?;
                Ok(Some(AudioFrame {
                    seq: self.seq.fetch_add(1, Ordering::Relaxed),
                    timestamp_us: chunk.timestamp_us,
                    sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                    channels: STREAM_AUDIO_CHANNELS,
                    frame_ms: OPUS_AUDIO_FRAME_MS,
                    payload: self.opus_payload_scratch.clone(),
                }))
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                warn!("音频环回采集通道已断开，标记设备失效并准备热重绑");
                self.backend = None;
                self.rebind.mark_invalidated();
                Ok(None)
            }
        }
    }

    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(enumerate_audio_output_devices())
    }

    fn select_device(&mut self, device_id: Option<&str>) -> Result<(), AppError> {
        Self::select_device(self, device_id)
    }
}

/// Opens the platform output loopback backend: falling back to the physical microphone when there
/// is no output device is strictly forbidden!
fn open_loopback_backend(
    device_selector: Option<&str>,
    invalidated: Arc<AtomicBool>,
) -> Result<LoopbackBackend, AppError> {
    #[cfg(windows)]
    {
        // Resolves the WASAPI Endpoint ID of the target output device:
        // - with `None`, checks the system default output device; if there is no default physical
        //   output device, only tries to find a virtual speaker output device;
        // - with `Some(sel)`, resolves a friendly name or ID through the output device list into an
        //   exact WASAPI Endpoint ID.
        let host = cpal::default_host();
        let resolved_endpoint_id = if let Some(sel) = device_selector {
            let dev = resolve_output_device(&host, Some(sel))?;
            Some(dev.id().map(|d| d.id().to_owned()).map_err(|err| {
                AppError::Media(format!("Failed to read the output device WASAPI ID: {err}"))
            })?)
        } else if host.default_output_device().is_some() {
            None
        } else if let Some(virtual_spk) = probe_virtual_speaker_output_device() {
            Some(virtual_spk.id)
        } else {
            return Err(AppError::NotFound(
                "No audio output device or virtual speaker was detected on this computer (refused to fall back to capturing the physical microphone)".to_owned(),
            ));
        };

        if let Ok(wasapi_stream) = crate::audio::win_wasapi_loopback::WasapiLoopbackStream::start(
            resolved_endpoint_id.as_deref(),
            Arc::clone(&invalidated),
        ) {
            return Ok(LoopbackBackend::Wasapi(wasapi_stream));
        }
    }

    let host = cpal::default_host();
    let device = resolve_output_device(&host, device_selector)?;
    let supported = device.default_output_config().map_err(|err| {
        AppError::Media(format!(
            "Failed to get the audio output device config: {err}"
        ))
    })?;
    let frame_samples = samples_per_frame(
        STREAM_AUDIO_SAMPLE_RATE,
        STREAM_AUDIO_CHANNELS,
        OPUS_AUDIO_FRAME_MS,
    );
    let (stream, rx, errors) = build_raw_pcm_input_stream_from_device(
        &device,
        supported,
        usize::from(STREAM_AUDIO_CHANNELS),
        frame_samples,
        invalidated,
        "loopback audio",
    )?;
    Ok(LoopbackBackend::Cpal {
        _stream: stream,
        rx,
        errors,
    })
}
