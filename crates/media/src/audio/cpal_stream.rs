//! Stream builder for multiple sample formats (`F32`/`I16`/`U16`/`I32`) and the 5ms anti-pop
//! fade-in ramp, shared by CPAL input capture and real-time output playback.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use cpal::{
    Device, SampleFormat, Stream, StreamConfig, SupportedStreamConfig,
    traits::{DeviceTrait, StreamTrait},
};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use nndesk_application::AppError;

pub(crate) use super::cpal_input::RawPcmCaptureChunk;
use super::cpal_input::{CaptureFramePool, MAX_QUEUED_RAW_PCM_CHUNKS};

/// CPAL output errors are published through an atomic slot, and the actual formatting/logging is
/// done by the playback worker thread in a non-real-time context.
#[derive(Clone)]
pub(crate) struct CpalOutputErrorSink {
    invalidated: Arc<AtomicBool>,
    pending: Arc<AtomicU32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CpalOutputErrorKind {
    DeviceInvalidated = 1,
    StreamFailure = 2,
}

impl CpalOutputErrorSink {
    pub(crate) fn new(invalidated: Arc<AtomicBool>) -> Self {
        Self {
            invalidated,
            pending: Arc::new(AtomicU32::new(0)),
        }
    }

    /// The real-time error callback only writes atomics, without formatting errors, allocating or
    /// logging.
    pub(crate) fn publish(&self, err: &cpal::Error) {
        let kind = if is_stream_device_invalidated(err) {
            self.invalidated.store(true, Ordering::Release);
            CpalOutputErrorKind::DeviceInvalidated
        } else {
            CpalOutputErrorKind::StreamFailure
        };
        self.pending.store(kind as u32, Ordering::Release);
    }

    /// A non-real-time thread reads and clears pending errors.
    pub(crate) fn take_pending(&self) -> Option<CpalOutputErrorKind> {
        match self.pending.swap(0, Ordering::AcqRel) {
            1 => Some(CpalOutputErrorKind::DeviceInvalidated),
            2 => Some(CpalOutputErrorKind::StreamFailure),
            _ => None,
        }
    }
}

/// Cap on the number of stack buffer samples for non-F32 output conversion.
pub(crate) const CONVERT_CHUNK_SAMPLES: usize = 4096;

/// Aligns the conversion block down to whole output frames; returning 0 means not even a single
/// frame fits in the fixed stack buffer.
pub(crate) fn output_conversion_chunk_samples(channels: usize) -> usize {
    let ch = channels.max(1);
    if ch > CONVERT_CHUNK_SAMPLES {
        return 0;
    }
    (CONVERT_CHUNK_SAMPLES / ch) * ch
}

use crate::audio::{STREAM_AUDIO_SAMPLE_RATE, StatefulResampler, is_stream_device_invalidated};

/// 5ms linear fade-in length after hot switching the capture device (240 frames/channel at 48kHz),
/// removing the click from DC offset jumps between different sound card ADCs.
pub(crate) const HOTSWAP_FADE_IN_FRAMES_48K: usize = 240;

/// Applies a `5ms` (240 frames/ch) `0.0 -> 1.0` linear fade-in ramp to the first interleaved `f32`
/// samples after a device hot switch or rebind.
pub(crate) fn apply_hotswap_fade_in(
    samples: &mut [f32],
    channels: usize,
    remaining_frames: &mut usize,
) {
    if *remaining_frames == 0 || samples.is_empty() || channels == 0 {
        return;
    }
    let total_frames = samples.len() / channels;
    let ramp_total = HOTSWAP_FADE_IN_FRAMES_48K as f32;
    for f in 0..total_frames {
        if *remaining_frames == 0 {
            break;
        }
        let progressed = HOTSWAP_FADE_IN_FRAMES_48K.saturating_sub(*remaining_frames) + 1;
        let gain = (progressed as f32 / ramp_total).clamp(0.0, 1.0);
        let base = f * channels;
        for ch in 0..channels {
            samples[base + ch] *= gain;
        }
        *remaining_frames -= 1;
    }
}

/// Starts a stateful resampling fixed-length framing input stream on the given `cpal::Device`
/// (covering the `F32`/`I16`/`U16`/`I32` sample formats).
/// The RT input callback only uses fixed stack conversion, resampling/staging capacity preallocated
/// at construction and the recyclable frame pool, never allocating heap memory or logging.
pub(crate) fn build_raw_pcm_input_stream_from_device(
    device: &Device,
    supported: SupportedStreamConfig,
    dst_channels: usize,
    frame_samples: usize,
    invalidated: Arc<AtomicBool>,
    stream_label: &'static str,
) -> Result<(Stream, Receiver<RawPcmCaptureChunk>, CpalOutputErrorSink), AppError> {
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();
    let src_rate = stream_config.sample_rate;
    let src_channels = usize::from(stream_config.channels);

    let (tx, rx) = bounded::<RawPcmCaptureChunk>(MAX_QUEUED_RAW_PCM_CHUNKS);
    let error_sink = CpalOutputErrorSink::new(invalidated);
    let err_cb = {
        let error_sink = error_sink.clone();
        move |err: cpal::Error| error_sink.publish(&err)
    };

    let mut acc = StatefulCaptureAccumulator::new(
        tx,
        src_rate,
        src_channels,
        dst_channels,
        frame_samples,
        stream_label,
    )?;
    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            stream_config,
            move |data: &[f32], _| acc.push_f32(data),
            err_cb,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            stream_config,
            move |data: &[i16], _| {
                push_converted_input(&mut acc, data, |sample| {
                    f32::from(sample) / f32::from(i16::MAX)
                });
            },
            err_cb,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            stream_config,
            move |data: &[u16], _| {
                push_converted_input(&mut acc, data, |sample| (f32::from(sample) / 32768.0) - 1.0);
            },
            err_cb,
            None,
        ),
        SampleFormat::I32 => device.build_input_stream(
            stream_config,
            move |data: &[i32], _| {
                push_converted_input(&mut acc, data, |sample| {
                    ((sample as f64) / f64::from(i32::MAX)) as f32
                });
            },
            err_cb,
            None,
        ),
        other => {
            return Err(AppError::Media(format!(
                "Unsupported {stream_label} capture sample format: {other:?}"
            )));
        }
    }
    .map_err(|err| {
        AppError::Media(format!(
            "Failed to build the cpal {stream_label} capture stream: {err}"
        ))
    })?;

    stream.play().map_err(|err| {
        AppError::Media(format!(
            "Failed to start the cpal {stream_label} capture stream: {err}"
        ))
    })?;
    Ok((stream, rx, error_sink))
}

/// Builds and starts a real-time render stream on the given output `cpal::Device` (compatible with
/// `F32`/`I16`/`U16`/`I32` sound card output formats).
pub(crate) fn build_f32_output_stream_from_device<F>(
    device: &Device,
    sample_format: SampleFormat,
    stream_config: StreamConfig,
    error_sink: CpalOutputErrorSink,
    mut render_cb: F,
) -> Result<Stream, AppError>
where
    F: FnMut(&mut [f32]) + Send + 'static,
{
    let err_cb = {
        let error_sink = error_sink.clone();
        move |err: cpal::Error| error_sink.publish(&err)
    };

    let output_channels = usize::from(stream_config.channels).max(1);
    let conversion_chunk = output_conversion_chunk_samples(output_channels);
    if conversion_chunk == 0 {
        return Err(AppError::Media(format!(
            "The audio output channel count {output_channels} exceeds the realtime conversion stack buffer capacity"
        )));
    }

    // Non-F32 output format conversion uses a fixed block buffer on the stack, ensuring zero heap
    // allocation inside the real-time callback without splitting channel frames.
    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            stream_config,
            move |data: &mut [f32], _| render_cb(data),
            err_cb,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            stream_config,
            move |data: &mut [i16], _| {
                let mut tmp = [0.0_f32; CONVERT_CHUNK_SAMPLES];
                for chunk in data.chunks_mut(conversion_chunk) {
                    let slice = &mut tmp[..chunk.len()];
                    render_cb(slice);
                    for (dst, &src) in chunk.iter_mut().zip(slice.iter()) {
                        *dst = (src.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
                    }
                }
            },
            err_cb,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            stream_config,
            move |data: &mut [u16], _| {
                let mut tmp = [0.0_f32; CONVERT_CHUNK_SAMPLES];
                for chunk in data.chunks_mut(conversion_chunk) {
                    let slice = &mut tmp[..chunk.len()];
                    render_cb(slice);
                    for (dst, &src) in chunk.iter_mut().zip(slice.iter()) {
                        let norm = (src.clamp(-1.0, 1.0) + 1.0) * 0.5;
                        *dst = (norm * f32::from(u16::MAX)).round() as u16;
                    }
                }
            },
            err_cb,
            None,
        ),
        SampleFormat::I32 => device.build_output_stream(
            stream_config,
            move |data: &mut [i32], _| {
                let mut tmp = [0.0_f32; CONVERT_CHUNK_SAMPLES];
                for chunk in data.chunks_mut(conversion_chunk) {
                    let slice = &mut tmp[..chunk.len()];
                    render_cb(slice);
                    for (dst, &src) in chunk.iter_mut().zip(slice.iter()) {
                        *dst =
                            (f64::from(src.clamp(-1.0, 1.0)) * f64::from(i32::MAX)).round() as i32;
                    }
                }
            },
            err_cb,
            None,
        ),
        other => {
            return Err(AppError::Media(format!(
                "Unsupported audio output sample format: {other:?}"
            )));
        }
    }
    .map_err(|err| {
        AppError::Media(format!(
            "Failed to build the cpal audio playback stream: {err}"
        ))
    })?;

    stream.play().map_err(|err| {
        AppError::Media(format!(
            "Failed to start the cpal audio playback stream: {err}"
        ))
    })?;
    Ok(stream)
}

/// Callback-side stateful continuous resampling and fixed-length 10ms framing accumulator.
/// The capacity of every mutable Vec is computed at construction from the worst-case single block
/// output; the callback only extends once capacity is proven sufficient, never relying on runtime
/// growth.
const CAPTURE_PENDING_FRAMES: usize = 8;
const MAX_CAPTURE_RESAMPLED_CHUNK_SAMPLES: usize = 65_536;
const MAX_CAPTURE_PENDING_SAMPLES: usize = 1024 * 1024;

struct StatefulCaptureAccumulator {
    tx: Sender<RawPcmCaptureChunk>,
    pool: Arc<CaptureFramePool>,
    resampler: StatefulResampler,
    src_channels: usize,
    chunk_samples: usize,
    frame_samples: usize,
    resampled_scratch: Vec<f32>,
    pending: Vec<f32>,
}

impl StatefulCaptureAccumulator {
    /// Initializes the stateful resampler, fixed frame pool and bounded staging; any format that
    /// cannot be proven allocation-free is refused when the stream is built.
    fn new(
        tx: Sender<RawPcmCaptureChunk>,
        src_rate: u32,
        src_channels: usize,
        dst_channels: usize,
        frame_samples: usize,
        stream_label: &'static str,
    ) -> Result<Self, AppError> {
        if src_rate == 0
            || src_channels == 0
            || dst_channels == 0
            || frame_samples == 0
            || !frame_samples.is_multiple_of(dst_channels)
        {
            return Err(AppError::Media(format!(
                "Invalid {stream_label} capture format: src_rate={src_rate}, src_channels={src_channels}, dst_channels={dst_channels}, frame_samples={frame_samples}"
            )));
        }
        let chunk_samples = output_conversion_chunk_samples(src_channels);
        if chunk_samples == 0 {
            return Err(AppError::Media(format!(
                "The {stream_label} capture channel count {src_channels} exceeds the fixed stack buffer capacity"
            )));
        }
        let chunk_frames = chunk_samples / src_channels;
        // The capture path does not enable drift compensation; an extra 0.1% and 4 frames of
        // headroom cover cross-block interpolation and reserve estimates.
        let min_step = (f64::from(src_rate) / f64::from(STREAM_AUDIO_SAMPLE_RATE)) * 0.999;
        if !min_step.is_finite() || min_step <= 0.0 {
            return Err(AppError::Media(format!(
                "Cannot compute a fixed resampling capacity for the {stream_label} capture sample rate"
            )));
        }
        let max_output_frames =
            ((chunk_frames as f64 / min_step).ceil() as usize).saturating_add(4);
        let resampled_capacity = max_output_frames.checked_mul(dst_channels).ok_or_else(|| {
            AppError::Media(format!("{stream_label} resampling capacity overflowed"))
        })?;
        if resampled_capacity > MAX_CAPTURE_RESAMPLED_CHUNK_SAMPLES {
            return Err(AppError::Media(format!(
                "The {stream_label} single-block resampling capacity {resampled_capacity} exceeds the realtime safety limit"
            )));
        }
        let pending_capacity = frame_samples
            .checked_mul(CAPTURE_PENDING_FRAMES)
            .and_then(|frames| frames.checked_add(resampled_capacity))
            .ok_or_else(|| {
                AppError::Media(format!("{stream_label} PCM staging capacity overflowed"))
            })?;
        if pending_capacity > MAX_CAPTURE_PENDING_SAMPLES {
            return Err(AppError::Media(format!(
                "The {stream_label} PCM staging capacity {pending_capacity} exceeds the realtime safety limit"
            )));
        }

        Ok(Self {
            tx,
            pool: CaptureFramePool::new(frame_samples),
            resampler: StatefulResampler::new(
                src_rate,
                src_channels,
                STREAM_AUDIO_SAMPLE_RATE,
                dst_channels,
            ),
            src_channels,
            chunk_samples,
            frame_samples,
            resampled_scratch: Vec::with_capacity(resampled_capacity),
            pending: Vec::with_capacity(pending_capacity),
        })
    }

    /// Cuts input of any length into fixed-size blocks, so the resampler's reserve always stays
    /// within the construction-time capacity.
    fn push_f32(&mut self, input: &[f32]) {
        for chunk in input.chunks(self.chunk_samples) {
            let complete_samples = (chunk.len() / self.src_channels) * self.src_channels;
            if complete_samples == 0 {
                continue;
            }
            self.resampler
                .process(&chunk[..complete_samples], &mut self.resampled_scratch);
            let produced = self.resampled_scratch.len();
            if !self.make_pending_room(produced) {
                continue;
            }
            // Capacity was proven in the previous step, so extend_from_slice does not allocate.
            self.pending.extend_from_slice(&self.resampled_scratch);
            self.emit_frames();
        }
    }

    /// Makes room for a whole frame of new output; when that cannot be met the current block is
    /// dropped rather than triggering Vec growth, keeping the RT callback free of heap allocation.
    fn make_pending_room(&mut self, incoming: usize) -> bool {
        if incoming == 0 {
            return true;
        }
        let capacity = self.pending.capacity();
        if incoming > capacity {
            return false;
        }
        let needed = self.pending.len().saturating_add(incoming);
        if needed <= capacity {
            return true;
        }
        let excess = needed - capacity;
        let complete_frames = self.pending.len() / self.frame_samples;
        let drop_frames = excess.div_ceil(self.frame_samples).min(complete_frames);
        if drop_frames > 0 {
            self.pending.drain(..drop_frames * self.frame_samples);
        }
        if self.pending.len().saturating_add(incoming) > capacity {
            // Last line of defence for the invariant: clear old staging and skip the current block,
            // never calling an extend that might allocate.
            self.pending.clear();
            return false;
        }
        true
    }

    /// Only borrows Vecs from the fixed pool and copies whole frames; when the pool is exhausted or
    /// downstream is full the audio is dropped, without allocating new Vecs.
    fn emit_frames(&mut self) {
        while self.pending.len() >= self.frame_samples {
            let Some(mut samples) = self.pool.checkout() else {
                self.pending.drain(..self.frame_samples);
                continue;
            };
            if samples.capacity() < self.frame_samples {
                // If the pool invariant is broken it would rather drop frames than ever reserve
                // inside the RT callback.
                self.pending.drain(..self.frame_samples);
                continue;
            }
            samples.clear();
            samples.extend_from_slice(&self.pending[..self.frame_samples]);
            self.pending.drain(..self.frame_samples);
            let chunk =
                RawPcmCaptureChunk::with_pool(samples, now_unix_micros(), Arc::clone(&self.pool));
            match self.tx.try_send(chunk) {
                Ok(()) => {}
                Err(TrySendError::Full(returned)) => drop(returned),
                Err(TrySendError::Disconnected(returned)) => drop(returned),
            }
        }
    }
}

/// Converts integer CPAL input block by block into a fixed stack buffer, entering the accumulator
/// only after whole channel frames; a trailing half frame is never committed.
fn push_converted_input<T: Copy>(
    acc: &mut StatefulCaptureAccumulator,
    input: &[T],
    convert: impl Fn(T) -> f32,
) {
    let mut scratch = [0.0_f32; CONVERT_CHUNK_SAMPLES];
    for chunk in input.chunks(acc.chunk_samples) {
        let complete_samples = (chunk.len() / acc.src_channels) * acc.src_channels;
        if complete_samples == 0 {
            continue;
        }
        for (dst, &src) in scratch[..complete_samples]
            .iter_mut()
            .zip(chunk[..complete_samples].iter())
        {
            *dst = convert(src);
        }
        acc.push_f32(&scratch[..complete_samples]);
    }
}

/// Returns the current UNIX timestamp in microseconds.
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

#[cfg(test)]
#[path = "../../tests/suites/cpal_input_callbacks.rs"]
mod cpal_input_callback_tests;
