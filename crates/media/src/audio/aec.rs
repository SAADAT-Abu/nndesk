//! Real-time acoustic echo cancellation engine for the viewer's microphone (based on pure Rust
//! WebRTC `sonora` + `sonora-aec3`):
//! 1. `AudioRenderReferenceTap`: in the real-time output callback of the local `CpalAudioPlayer`,
//!    captures on the side, lock-free and with zero heap allocation,
//!    the far-end reference audio stream sent to the physical speakers;
//! 2. `MicrophoneAecProcessor`: drives three-band QMF WebRTC AEC3 with standard 48kHz 10ms (480
//!    samples) frames,
//!    plus high-pass filtering and light noise suppression, fully removing speaker echo and howling
//!    when the user plays out loud without headphones with the mic on.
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

/// Capacity of the lock-free ring buffer for the far-end playback reference (32768 mono samples ~=
/// 680ms @ 48kHz, absorbing capture/playback startup jitter).
const RENDER_TAP_CAPACITY_SAMPLES: usize = 32_768;
/// When the reference buffer backlog exceeds 120ms (5760 samples), stale reference frames are
/// skipped so the reference signal aligns with the moment the sound card actually plays.
const MAX_RENDER_LAG_SAMPLES_48K: usize = OPUS_FRAME_SAMPLES_PER_CHANNEL * 12;

/// Process-wide default viewer speaker reference tap hub (for zero-config automatic bridging of
/// `CpalAudioPlayer` and `CpalMicrophoneCapturer` in the same process,
/// while also letting the composition root or unit tests create a separate
/// `Arc<AudioRenderReferenceTap>` for explicitly isolated binding).
static DEFAULT_PLAYBACK_REFERENCE_TAP: OnceLock<Arc<AudioRenderReferenceTap>> = OnceLock::new();

/// Gets the process-wide default far-end playback reference audio tap handle of the viewer.
pub fn default_playback_reference_tap() -> Arc<AudioRenderReferenceTap> {
    Arc::clone(
        DEFAULT_PLAYBACK_REFERENCE_TAP.get_or_init(|| Arc::new(AudioRenderReferenceTap::new())),
    )
}

/// Lock-free tap point of locally played far-end audio (connecting the `CpalAudioPlayer` output
/// callback -> `MicrophoneAecProcessor` reference input).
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
    /// Creates a separate lock-free tap buffer for far-end playback reference audio.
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

    /// Notifies that the player switched output sound card or sample rate, waking the subscribing
    /// `MicrophoneAecProcessor` to reset its reference delay alignment automatically.
    pub fn notify_render_device_changed(&self, new_sample_rate: u32) {
        if new_sample_rate > 0 {
            self.sample_rate.store(new_sample_rate, Ordering::Release);
        }
        self.device_epoch.fetch_add(1, Ordering::Release);
    }

    /// Returns the current output device switch generation.
    pub fn device_epoch(&self) -> u64 {
        self.device_epoch.load(Ordering::Acquire)
    }

    /// Hands over the single real-time reference producer; called only while constructing the
    /// player/renderer, holding no lock in the callback.
    pub fn take_producer(&self) -> Option<SpscProducer> {
        self.producer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// Hands over the single AEC reference consumer; called only while constructing the processor.
    pub fn take_consumer(&self) -> Option<SpscConsumer> {
        self.consumer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// Returns the producer after a device rebind, letting the next playback session reuse the same
    /// reference tap.
    pub fn release_producer(&self, producer: SpscProducer) {
        let mut slot = self.producer.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(producer);
        }
    }

    /// Returns the consumer after the processor is destroyed, so repeated rebinds do not leak
    /// endpoints.
    pub fn release_consumer(&self, consumer: SpscConsumer) {
        let mut slot = self.consumer.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(consumer);
        }
    }

    /// The real-time callback only updates the atomic sample rate and reads the subscription state,
    /// returning whether reference samples need to be written.
    pub fn prepare_render(&self, sample_rate: u32) -> bool {
        if sample_rate > 0 {
            self.sample_rate.store(sample_rate, Ordering::Relaxed);
        }
        self.active.load(Ordering::Relaxed)
    }

    /// Marks whether an active microphone echo canceller is currently subscribing to the reference
    /// audio (with no mic open, the playback callback skips the copy at zero cost).
    pub fn set_subscriber_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    /// Returns the sample rate last reported by the playback callback.
    pub fn current_sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed).max(8_000)
    }
}

/// Real-time 48kHz 10ms microphone echo cancellation processor based on WebRTC AEC3 (`sonora` +
/// `sonora-aec3`).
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
    /// Creates a WebRTC AEC3 processor bound to an optional far-end playback reference tap handle
    /// (48kHz sample rate, mono 10ms = 480 samples).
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

    /// Resets the reference queue, resampling phase and AEC3 adaptive delay filter after a
    /// microphone or local speaker device hot switch.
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

    /// Explicitly feeds one far-end reference frame known to be 48kHz mono 10ms (480 samples) (for
    /// offline echo cancellation unit tests and precise pipeline calls).
    pub fn feed_render_frame_48k_mono(&mut self, render_480: &[f32]) -> Result<(), AppError> {
        if render_480.len() != OPUS_FRAME_SAMPLES_PER_CHANNEL {
            return Err(AppError::Media(format!(
                "The AEC3 reference frame must have {} samples, actual {}",
                OPUS_FRAME_SAMPLES_PER_CHANNEL,
                render_480.len()
            )));
        }
        self.render_frame_in.copy_from_slice(render_480);
        let src_channels: [&[f32]; 1] = [&self.render_frame_in];
        let mut dst_channels: [&mut [f32]; 1] = [&mut self.render_frame_out];
        self.apm
            .process_render_f32(&src_channels, &mut dst_channels)
            .map_err(|err| {
                AppError::Media(format!(
                    "AEC3 failed to process the far-end reference frame: {err}"
                ))
            })
    }

    /// Pulls the latest speaker output signal from `AudioRenderReferenceTap` and processes one
    /// 48kHz mono 10ms (480 samples) frame of near-end microphone audio.
    pub fn process_capture_frame_48k_mono(
        &mut self,
        capture_480: &[f32],
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        if capture_480.len() != OPUS_FRAME_SAMPLES_PER_CHANNEL {
            return Err(AppError::Media(format!(
                "The AEC3 microphone frame must have {} samples, actual {}",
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
                .map_err(|err| {
                    AppError::Media(format!(
                        "AEC3 failed to process the microphone capture frame: {err}"
                    ))
                })?;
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

    /// Returns the underlying WebRTC audio processing statistics (including echo return loss
    /// enhancement ERLE and delay estimates, for quality monitoring and unit test assertions).
    pub fn statistics(&self) -> sonora::AudioProcessingStats {
        self.apm.statistics().clone()
    }

    /// Synchronously pulls far-end playback samples from the bound `AudioRenderReferenceTap` and
    /// feeds them into `process_render_f32` in 10ms frames.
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

        // If the player suddenly pours in too many historical samples, over-age head samples are
        // dropped to keep the reference signal aligned in real time.
        if self.render_48k_fifo.len() > MAX_RENDER_LAG_SAMPLES_48K {
            let excess = self.render_48k_fifo.len() - OPUS_FRAME_SAMPLES_PER_CHANNEL * 2;
            let aligned =
                (excess / OPUS_FRAME_SAMPLES_PER_CHANNEL) * OPUS_FRAME_SAMPLES_PER_CHANNEL;
            self.render_48k_fifo.drain(..aligned);
        }

        // Consumes 10ms (480 sample) reference frames stepping strictly 1:1 with the frame rate,
        // absorbing the sound card's 20ms block callback jitter,
        // so feeding several frames at once and inserting fake zero frames on the next tick cannot
        // tear the AEC3 reference timeline.
        if self.render_48k_fifo.len() >= OPUS_FRAME_SAMPLES_PER_CHANNEL {
            self.render_frame_in
                .copy_from_slice(&self.render_48k_fifo[..OPUS_FRAME_SAMPLES_PER_CHANNEL]);
            self.render_48k_fifo.drain(..OPUS_FRAME_SAMPLES_PER_CHANNEL);
            let src: [&[f32]; 1] = [&self.render_frame_in];
            let mut dst: [&mut [f32]; 1] = [&mut self.render_frame_out];
            self.apm.process_render_f32(&src, &mut dst).map_err(|err| {
                AppError::Media(format!("AEC3 failed to sync the reference frame: {err}"))
            })?;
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
