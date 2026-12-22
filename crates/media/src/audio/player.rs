//! Ultra-low-latency adaptive audio player shared by the viewer and the host's virtual mic
//! injection (`CpalAudioPlayer`):
//! 1. the decode/playback worker thread exclusively owns the `AdaptiveJitterBuffer`, `OpusDecoder`,
//!    stateful clock drift resampler and all scratch,
//!    predecoding into `f32` PCM at the sound card's native sample rate/channels before writing to
//!    the lock-free SPSC ring buffer;
//! 2. the CPAL real-time output callback is strictly **mutex-free, heap-allocation-free,
//!    Opus-decode-free and log-free**: it only pops ring buffer samples lock-free,
//!    applies atomic mute/volume gain ramps, a 5ms smooth fade to zero on real underrun and a fade
//!    back in on recovery, and updates atomic consumed/underrun counts;
//! 3. the worker thread drives `StatefulResampler` dynamic clock drift compensation from the
//!    filtered ring buffer occupancy (+/-500 ppm steady state,
//!    +/-1000 ppm catch-up on light backlog), cancelling crystal drift between two Macs even at a
//!    nominal 48kHz -> 48kHz;
//! 4. the real-time callback posts the speaker's real output waveform lock-free on the side to
//!    `AudioRenderReferenceTap`, driving the local microphone's WebRTC AEC3;
//! 5. supports automatic seamless rebuild on headset/Bluetooth hot plug and runtime hot switching
//!    by device ID/name (keeping mute and volume state).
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

/// Step frames per pull when resampling 48kHz to non-standard sound card sample rates (5ms = 240
/// frames/ch @ 48kHz).
const RESAMPLE_PULL_FRAMES_48K: usize = 240;
/// Cap of the decode thread's pending network audio packet queue (64 frames x 10ms = 640ms; when
/// full the oldest stale frames are dropped to keep the newest audio).
const MAX_QUEUED_PLAYER_PACKETS: usize = 64;
/// Minimum capacity of the playback ring buffer (16384 f32 samples: about 170ms at 48kHz stereo,
/// enough to absorb bursts and callback jitter).
const PLAYBACK_RING_MIN_SAMPLES: usize = 16_384;
/// Cap on waiting for the old stream to finish its 5ms gain-to-zero before a device switch; this is
/// an intentional hardware fade window, not an error retry backoff.
const DEVICE_SWITCH_FADE_WAIT: Duration = Duration::from_millis(10);

/// Playback-side shared lock-free state: the SPSC ring buffer, atomic mute/volume and statistics
/// counters, shared by the real-time callback and the decode worker thread.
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
    /// Creates the shared playback state, inheriting mute, volume and the AEC reference stream
    /// handle.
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

    /// Returns the read-only ring statistics entry; push/pop rights can only be obtained through
    /// the one-time endpoint handover.
    pub fn ring(&self) -> &RingStats {
        &self.ring_stats
    }

    /// Hands over the single decode producer (called only when the worker thread starts; the
    /// real-time callback holds no lock).
    pub fn take_ring_producer(&self) -> Option<SpscProducer> {
        self.ring_producer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// Hands over the single real-time consumer (called only when constructing the renderer; the
    /// real-time callback holds no lock).
    pub fn take_ring_consumer(&self) -> Option<SpscConsumer> {
        self.ring_consumer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// Returns the target output sample rate (Hz).
    pub const fn dst_rate(&self) -> u32 {
        self.dst_rate
    }

    /// Returns the target output channel count.
    pub const fn dst_channels(&self) -> usize {
        self.dst_channels
    }

    /// Sets the mute state (the real-time callback only reads it atomically).
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Sets the playback volume (clamped automatically to `[0.0, 1.0]`; the real-time callback only
    /// reads it atomically).
    pub fn set_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.volume_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// Returns the current mute state.
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Returns the current volume.
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    /// Returns the largest single callback frame count observed by the real-time callback (used to
    /// derive the callback quantum margin).
    pub fn callback_frames_max(&self) -> usize {
        self.callback_frames_max.load(Ordering::Relaxed)
    }

    /// Returns the real-time callback frames currently popped but not yet completed, used to
    /// estimate hardware playback lag.
    pub fn callback_inflight_frames(&self) -> usize {
        self.callback_inflight_frames.load(Ordering::Acquire)
    }

    /// Returns the cumulative per-channel frames the real-time callback has consumed from the ring
    /// buffer.
    pub fn consumed_frames(&self) -> u64 {
        self.consumed_frames.load(Ordering::Relaxed)
    }

    /// With data in the ring, returns the hardware playout time of the next PCM chunk as "frames
    /// actually consumed + ring/in-flight lag";
    /// with an empty ring it re-anchors at the current monotonic time, so after a hardware underrun
    /// consumed frames stopping does not freeze the clock forever.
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

    /// Returns the cumulative number of real ring buffer underruns in the real-time callback.
    pub fn underrun_events(&self) -> u64 {
        self.underrun_events.load(Ordering::Relaxed)
    }

    /// Returns the bound AEC reference audio tap handle.
    pub fn reference_tap(&self) -> Option<&Arc<AudioRenderReferenceTap>> {
        self.reference_tap.as_ref()
    }
}

/// Real-time audio render core (`&mut self` owned exclusively by the CPAL callback thread):
/// mutex-free, heap-allocation-free and decode-free; it only pulls ring buffer samples lock-free
/// and applies gain ramps, underrun fade-out and recovery fade-in.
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
    /// Creates a real-time renderer bound to the shared lock-free state (all temporary buffers
    /// preallocated once at construction).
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

    /// Fills the output slice with the final `f32` samples sent to the sound card:
    /// lock-free ring pull -> 5ms gain/mute ramp -> 5ms fade to zero on real underrun -> 5ms
    /// fade-in on recovery -> AEC reference tap.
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
                // Real ring buffer underrun: starts a 5ms smooth fade-out from the last valid
                // output sample at the first missing frame.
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
        // Endpoints are only returned on the control path when the renderer is destroyed; the
        // real-time render loop itself takes no lock.
        if let (Some(tap), Some(producer)) = (
            self.shared.reference_tap.as_ref(),
            self.reference_producer.take(),
        ) {
            tap.release_producer(producer);
        }
    }
}

/// Filtering clock drift controller: outputs a smooth ppm correction from the error between ring
/// buffer occupancy and the target watermark.
///
/// Design: two independent Macs drift 20~200 ppm, so long runs inevitably underrun or back up
/// periodically;
/// EWMA filtering + a slow integral term cancel the steady crystal difference, the proportional
/// term suppresses transient deviation, and a dead zone plus the +/-500 ppm steady cap avoid
/// audible pitch wobble and boundary oscillation; light excess (>2.5ms) allows a brief +/-1000 ppm
/// smooth catch-up but never crudely trims audio blocks.
pub struct PlaybackDriftController {
    target_frames: f64,
    filtered_error_frames: f64,
    integral_ppm: f64,
    last_update_us: Option<u64>,
    last_ppm: f64,
}

impl PlaybackDriftController {
    /// Creates a drift controller with the target ring buffer occupancy in frames.
    pub fn new(target_frames: f64) -> Self {
        Self {
            target_frames: target_frames.max(1.0),
            filtered_error_frames: 0.0,
            integral_ppm: 0.0,
            last_update_us: None,
            last_ppm: 0.0,
        }
    }

    /// Updates the target ring buffer occupancy in frames.
    pub fn set_target_frames(&mut self, target_frames: f64) {
        self.target_frames = target_frames.max(1.0);
    }

    /// Returns the target ring buffer occupancy in frames.
    pub fn target_frames(&self) -> f64 {
        self.target_frames
    }

    /// Returns the drift compensation value output most recently (ppm).
    pub fn current_ppm(&self) -> f64 {
        self.last_ppm
    }

    /// Takes the current ring buffer occupancy in frames and a monotonic timestamp, returning the
    /// new ppm compensation (positive values speed up consuming backlog).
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

/// Pipeline owned exclusively by the decode/playback worker thread: adaptive jitter buffer -> real
/// Opus decode -> stateful resampling/mixing.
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
    /// Builds the decode and jitter pipeline adapted to the target output sound card's sample rate
    /// and channel count (all buffers preallocated).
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

    /// Pushes an arrived network audio packet (using the process monotonic clock).
    pub fn push_frame(&mut self, frame: &AudioFrame) -> Result<(), AppError> {
        let now_us = monotonic_now_us();
        self.push_frame_at(frame, now_us)
    }

    /// Pushes a network audio packet at an explicit arrival time (shared by the real-time worker
    /// thread and deterministic tests).
    pub fn push_frame_at(&mut self, frame: &AudioFrame, now_us: u64) -> Result<(), AppError> {
        self.jitter.push_packet_at(
            frame.seq,
            frame.frame_ms,
            &frame.payload,
            now_us,
            &mut self.decoder,
        )
    }

    /// Pushes a packet with an explicit stream generation, so receive paths with session
    /// generations can tell short restarts from late old packets.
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

    /// Updates the jitter buffer's hardware callback quantum margin (per-channel frames at 48kHz).
    pub fn set_callback_quantum_frames(&mut self, frames_48k: usize) {
        self.jitter.set_callback_quantum_frames(frames_48k);
    }

    /// Returns a read-only reference to the jitter buffer (for the worker thread to judge activity
    /// and for test assertions).
    pub fn jitter(&self) -> &AdaptiveJitterBuffer {
        &self.jitter
    }

    /// Returns the current jitter buffer statistics snapshot.
    pub fn jitter_stats(&self) -> JitterBufferStats {
        self.jitter.stats()
    }

    /// Pumps decoded/resampled PCM into the lock-free ring buffer until the target occupancy is
    /// reached or no more playable data is available.
    /// It also updates clock drift compensation from the filtered ring buffer occupancy, driving
    /// the resampling ratio to converge smoothly.
    pub fn pump_into_ring(
        &mut self,
        ring: &mut SpscProducer,
        now_us: u64,
        target_ring_frames: usize,
        drift: &mut PlaybackDriftController,
    ) -> Result<usize, AppError> {
        self.pump_into_ring_with_inflight(ring, now_us, target_ring_frames, drift, 0)
    }

    /// Pumps decoded/resampled PCM into the lock-free ring buffer, explicitly counting the current
    /// real-time callback's in-flight frames.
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

    /// Pumps using the hardware consumed-frame clock measured by the caller, so the worker wall
    /// clock does not stand in for real playback progress.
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
        // Only the part where "total backlog exceeds the combined jitter+ring target" moves into
        // the ring; normal prebuffering is untouched,
        // and upstream backlog from relay bursts is not trimmed continually because of a fixed 30ms
        // ring target.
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
            // The default test/compatibility path estimates with ring lag; the production worker
            // passes the consumed-frame clock explicitly.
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
        // Drift control must see the total backlog of upstream reorder packets, decoded PCM, the
        // SPSC ring and in-flight callbacks,
        // otherwise a faster sender would first overflow the jitter queue and trigger trimming
        // while the ring watermark still looks normal.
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

/// Runtime state shared by the decode worker thread and the player handle (packet queue, stop
/// signal and statistics snapshot).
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
    /// Creates the runtime state, initializing the bounded packet queue and statistics snapshot.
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

    /// Pushes packets at the explicit time of the receive entry, so a worker draining in batches
    /// does not stamp a whole relay burst with the same moment.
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

    /// Takes all current packets pending decode into a reused buffer, so the worker thread does not
    /// reallocate every round.
    fn drain_packets(&self, out: &mut Vec<QueuedPlayerPacket>) {
        let mut queue = self.packets.lock().unwrap_or_else(|p| p.into_inner());
        while let Some(frame) = queue.pop_front() {
            out.push(frame);
        }
    }

    /// Returns the jitter buffer statistics snapshot most recently published by the worker thread.
    fn stats_snapshot(&self) -> JitterBufferStats {
        *self.stats.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Computes the target ring buffer occupancy in frames: at least 30ms and covering two maximum
/// hardware callback blocks, absorbing callback and burst jitter.
fn compute_target_ring_frames(dst_rate: u32, callback_frames_max: usize) -> usize {
    let sr = dst_rate.max(8_000) as usize;
    let cb_frames = callback_frames_max.max(512).min(sr / 4);
    let thirty_ms = (sr * 30) / 1000;
    cb_frames.saturating_mul(2).max(thirty_ms).max(1)
}

/// Main loop of the decode/playback worker thread: drain the packet queue -> push into the adaptive
/// jitter buffer -> pump into the lock-free ring buffer -> update statistics and wait for a wakeup.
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
            // The real-time callback only publishes atomic error codes; logging and formatting are
            // done uniformly here on the non-real-time worker thread.
            warn!(?kind, "CPAL 音频输出流报告异步错误");
        }
        let now_us = monotonic_now_us();
        pending.clear();
        runtime.drain_packets(&mut pending);
        for packet in pending.drain(..) {
            if runtime.stop.load(Ordering::Acquire) {
                break;
            }
            // Each packet uses the time sampled by the receive thread at enqueue, preserving the
            // real arrival jitter of relay bursts.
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

/// One started playback session: holds the CPAL stream, the decode worker thread and the runtime
/// shared state.
struct PlaybackSession {
    stream: Option<Stream>,
    runtime: Arc<PlayerRuntime>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for PlaybackSession {
    fn drop(&mut self) {
        // First lowers the old stream's target gain atomically to 0 and gives the real-time
        // callback a full 5ms ramp window,
        // then releases the stream, so a device switch does not jump straight from non-zero samples
        // to the new device and click.
        if self.stream.is_some() {
            self.runtime.playback.set_volume(0.0);
            thread::sleep(DEVICE_SWITCH_FADE_WAIT);
        }
        // Stops and releases the CPAL real-time stream, ensuring the callback no longer touches
        // shared state, then wakes and reclaims the decode worker thread.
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

/// Low-latency audio player based on `cpal`, a lock-free real-time callback, an adaptive
/// JitterBuffer and device hot switch listening.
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

// SAFETY: `CpalAudioPlayer` wraps the started background `cpal::Stream`, a managed decode thread
// and a managed MTA listener.
unsafe impl Send for CpalAudioPlayer {}

impl CpalAudioPlayer {
    /// Plays a frame at the explicit monotonic time of the receive entry, for viewer queues that
    /// already carry ingress timestamps.
    pub fn play_at(&mut self, frame: &AudioFrame, arrived_us: u64) -> Result<(), AppError> {
        self.play_internal(frame, arrived_us, None)
    }

    /// Plays with an explicit stream generation; a generation change atomically resets the old
    /// stream in the jitter buffer.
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

    /// Opens the system default audio output device and starts the real-time playback stream,
    /// automatically binding the process default AEC3 reference tap handle and default device hot
    /// switch listening.
    pub fn new() -> Result<Self, AppError> {
        Self::new_with_reference_tap(None, Some(default_playback_reference_tap()))
    }

    /// Opens the player by an optional output device ID/name (`None` or `"default"` follows the
    /// system default output), attaching the default AEC3 reference stream.
    pub fn new_with_device(device_selector: Option<&str>) -> Result<Self, AppError> {
        Self::new_with_reference_tap(device_selector, Some(default_playback_reference_tap()))
    }

    /// Opens the player with an optional output device selector and an explicit AEC3 reference
    /// audio handle (for multi-session isolation or deterministic tests).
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

    /// Opens a given audio output endpoint precisely by device name (such as the host's virtual
    /// microphone render endpoint `CABLE Input`).
    ///
    /// Iron safety rules:
    /// - with an empty name or a missing target device it errors immediately, and **falling back to
    ///   the system default physical speaker is strictly forbidden**;
    /// - it does not subscribe to default playback device switch notifications, nor write samples
    ///   into the viewer's AEC reference stream.
    pub fn new_for_device_name(device_name: &str) -> Result<Self, AppError> {
        let trimmed = device_name.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media(
                "The audio output device name cannot be empty".to_owned(),
            ));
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

    /// Hot switches the local playback output device seamlessly at runtime:
    /// first only validates read-only that the target device exists (not interrupting the original
    /// stream when invalid), then explicitly releases the old stream handle and old decode thread
    /// before starting the new stream
    /// (with a new resampler and a 5ms fade-in ramp), and increments the `AudioRenderReferenceTap`
    /// generation to notify the local microphone AEC3 to reset its acoustic reference delay state.
    pub fn select_device(&mut self, device_selector: Option<&str>) -> Result<(), AppError> {
        if self.strict_fixed_endpoint && device_selector.is_none_or(|s| s.trim().is_empty()) {
            return Err(AppError::Media(
                "The virtual microphone dedicated player must not switch back to the default physical speaker".to_owned(),
            ));
        }
        let normalized = normalize_device_selector(device_selector);
        {
            let host = cpal::default_host();
            let _ = resolve_output_device(&host, normalized.as_deref())?;
        }

        // Explicitly stops and closes the old playback stream handle first, preventing exclusive
        // handle conflicts on the same sound card sub-endpoint.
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

    /// Returns the currently explicitly selected output device identifier (`None` means following
    /// the system default output device).
    pub fn selected_device(&self) -> Option<&str> {
        self.selected_device.as_deref()
    }

    /// Returns the far-end playback reference stream handle bound to this player (for the
    /// microphone AEC3 to attach explicitly).
    pub fn reference_tap(&self) -> Option<Arc<AudioRenderReferenceTap>> {
        self.reference_tap.clone()
    }

    /// Returns the internal adaptive jitter buffer statistics snapshot (for monitoring and test
    /// validation).
    pub fn jitter_stats(&self) -> JitterBufferStats {
        self.session
            .as_ref()
            .map_or_else(JitterBufferStats::default, |session| {
                session.runtime.stats_snapshot()
            })
    }

    /// Returns the cumulative count of oldest audio frames dropped because the decode worker
    /// thread's packet queue was full.
    pub fn dropped_audio_frames(&self) -> u64 {
        self.session.as_ref().map_or(0, |session| {
            session.runtime.dropped_packets.load(Ordering::Relaxed)
        })
    }

    /// Returns the cumulative count of push/playback pump errors the decode worker thread hit
    /// (errors do not terminate the worker thread).
    pub fn pipeline_errors(&self) -> u64 {
        self.session.as_ref().map_or(0, |session| {
            session.runtime.pipeline_errors.load(Ordering::Relaxed)
        })
    }

    /// Actively triggers one playback device hot rebind check.
    pub fn trigger_device_rebind(&self) {
        self.rebind.bump_epoch();
    }

    /// Returns the number of hot rebinds completed successfully since creation.
    pub fn rebind_count(&self) -> u64 {
        self.rebind.rebind_count()
    }

    /// If a default device switch or failed old stream is detected, releases the old stream and
    /// rebuilds seamlessly for the original target, inheriting the mute/volume settings.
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

/// Builds and starts a complete playback session on the target output device (prebuild the decode
/// pipeline -> start the decode worker thread -> start the lock-free CPAL output stream).
fn build_playback_session(
    target_device: Option<&str>,
    muted: bool,
    volume: f32,
    reference_tap: Option<Arc<AudioRenderReferenceTap>>,
    invalidated: Arc<AtomicBool>,
) -> Result<PlaybackSession, AppError> {
    let host = cpal::default_host();
    let device = resolve_output_device(&host, target_device)?;
    let supported = device.default_output_config().map_err(|err| {
        AppError::Media(format!(
            "Failed to get the audio output device config: {err}"
        ))
    })?;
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
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to start the audio decode playback thread: {err}"
            ))
        })?;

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
