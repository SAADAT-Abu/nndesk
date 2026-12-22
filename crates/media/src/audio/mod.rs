//! Ultra-low-latency audio subsystem:
//! - real Opus 10ms codec (system `Application::Audio` / voice `Application::Voip` + real in-band
//!   FEC + native PLC, DTX off);
//! - stateful phase-continuous resampler across callbacks (`StatefulResampler`, supporting
//!   +/-500/1000 ppm clock drift compensation) and a lock-free SPSC ring buffer;
//! - deadline-driven adaptive jitter buffer (initial 40ms / floor 20ms + callback margin / cap
//!   150ms) with a mandatory `5ms` linear crossfade against pops;
//! - the desktop feature (`desktop`) further enables the lock-free real-time playback
//!   callback/separate decode worker thread, Windows WASAPI Process Loopback and pure Rust WebRTC
//!   AEC3.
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

/// Process monotonic microsecond clock shared by audio network ingress, the decode worker and the
/// jitter buffer.
/// Every arrival timestamp must be sampled at the moment of receiving/enqueueing, never stamped
/// uniformly when the worker drains in batches.
pub fn monotonic_now_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_micros()
        .min(u128::from(u64::MAX)) as u64
}

/// Probes whether this machine has real system audio loopback capture capability (Windows WASAPI
/// render endpoint / macOS 14.2+ CoreAudio Tap / Linux `.monitor` source).
///
/// Safety constraint: on Windows only the default output device or an installed virtual speaker
/// output device is checked,
/// and **treating `default_input_device()` (the physical microphone) as a system audio loopback
/// endpoint is strictly forbidden**, so hosts without speakers never start secretly capturing the
/// microphone.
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

/// Probes whether this machine has an output audio endpoint usable for remote sound playback.
#[cfg(feature = "desktop")]
pub fn has_audio_playback_endpoint() -> bool {
    let host = cpal::default_host();
    host.default_output_device().is_some() || !enumerate_audio_output_devices().is_empty()
}

/// Minimum retry backoff interval for audio device hot rebinds (preventing busy waiting from
/// saturating the CPU when every audio output is unplugged).
pub const DEFAULT_AUDIO_REBIND_BACKOFF: Duration = Duration::from_millis(250);

/// Audio endpoint hot switch and failure rebuild state machine: aggregates the system default
/// device change generation and the stream failure flag uniformly,
/// with bounded backoff against jitter, shared by capture and playback and supporting deterministic
/// unit tests without hardware.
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
    /// Creates a hot rebind state machine bound to an external device change generation atomic
    /// counter.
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

    /// Returns the failure atomic flag handle shared with the stream error callback.
    pub fn invalidated_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.invalidated)
    }

    /// Marks the current audio stream as failed (such as `AUDCLNT_E_DEVICE_INVALIDATED` or a
    /// disconnected channel).
    pub fn mark_invalidated(&self) {
        self.invalidated.store(true, Ordering::Release);
    }

    /// Externally triggers one device change rebind check.
    pub fn bump_epoch(&self) {
        self.change_epoch.fetch_add(1, Ordering::Release);
    }

    /// Returns whether a rebind is needed now and the backoff window has passed (`stream_missing`
    /// being `true` means there is no active stream to recover).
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

    /// Records one successful rebind: syncs the latest generation, clears the failure flag and
    /// failure count, and increments the successful rebind count.
    pub fn record_rebind_success(&mut self, now: Instant) {
        self.observed_epoch = self.change_epoch.load(Ordering::Acquire);
        self.invalidated.store(false, Ordering::Release);
        self.last_attempt = Some(now);
        self.consecutive_failures = 0;
        self.rebind_count = self.rebind_count.saturating_add(1);
    }

    /// Records one rebind failure: keeps the pending rebind state and advances the backoff timer.
    pub fn record_rebind_failure(&mut self, now: Instant) {
        self.last_attempt = Some(now);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }

    /// Returns the cumulative number of successful hot rebinds since startup.
    pub fn rebind_count(&self) -> u64 {
        self.rebind_count
    }

    /// Returns the current number of consecutive rebind failures.
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

/// Matches error text ASCII case-insensitively without allocating, for reuse by the real-time error
/// callback.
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

/// Returns whether a `cpal::Error` represents an underlying audio endpoint failure/unplug
/// (including `AUDCLNT_E_DEVICE_INVALIDATED`).
#[cfg(feature = "desktop")]
pub fn is_stream_device_invalidated(err: &cpal::Error) -> bool {
    if matches!(
        err.kind(),
        cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated
    ) {
        return true;
    }
    // `message()` is a borrowed view; to_string/lowercasing allocations are forbidden here so the
    // real-time error callback can call it safely.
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

/// Unified internal streaming sample rate (48 kHz, aligned with the standard rate shared by Opus
/// and WASAPI shared mode).
pub const STREAM_AUDIO_SAMPLE_RATE: u32 = 48_000;
/// Channel count of the system loopback audio stream (stereo).
pub const STREAM_AUDIO_CHANNELS: u8 = 2;
/// Channel count of the microphone voice stream (mono).
pub const MIC_AUDIO_CHANNELS: u8 = 1;
/// Default frame length of legacy raw PCM16 auxiliary frames (5 ms, kept for frame length
/// computation and single packet PCM regression test compatibility; real Opus online uses
/// `OPUS_AUDIO_FRAME_MS = 10` uniformly).
pub const DEFAULT_AUDIO_FRAME_MS: u8 = 5;

/// Computes the number of interleaved sample points for a given sample rate, channel count and
/// frame length (per-channel frames x channels).
pub const fn samples_per_frame(sample_rate: u32, channels: u8, frame_ms: u8) -> usize {
    let frames_per_ch = (sample_rate as usize * frame_ms as usize) / 1000;
    frames_per_ch * (channels as usize)
}

/// Encodes `f32` (`[-1.0, 1.0]`) interleaved audio samples into a little-endian `i16` PCM byte
/// slice, with saturating limiting against overflow.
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

/// Decodes a little-endian `i16` PCM payload into `f32` (`[-1.0, 1.0]`) interleaved samples scaled
/// by volume.
pub fn decode_pcm16_le_to_f32(
    payload: &[u8],
    volume: f32,
    out: &mut Vec<f32>,
) -> Result<(), AppError> {
    if !payload.len().is_multiple_of(2) {
        return Err(AppError::Media(format!(
            "The PCM16 audio payload byte count must be even, actual {}",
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

/// Builds a standard 48kHz raw PCM16 `AudioFrame` packet (for local PCM helper tests and building
/// uncompressed frames).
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
