//! Stateful linear resampler and channel mixer with phase continuity across callbacks
//! (`StatefulResampler`).
//!
//! Root-cause design notes:
//! the old stateless `resample_and_remix_f32` recomputed the step by rounding `dst_frames`
//! independently in every 5~10ms callback,
//! and truncated the tail with `.min(src_frames - 1)` and cleared the phase on the next callback,
//! so `44.1kHz -> 48kHz`
//! produced a periodic phase jump at about 100 callback boundaries per second (a 100Hz harmonic
//! noise floor).
//! This module uses an exact `f64` ratio step, keeping the fractional phase remainder and the
//! previous block's last frame history sample across blocks, so the output of any block sequence
//! stays mathematically equivalent to continuous resampling of the whole stream.
//!
//! @author kongweiguang

/// Steady-state clock drift compensation cap (+/-500 ppm, about +/-0.05% pitch change, inaudible to
/// the human ear).
/// Two independent devices (such as a Mac Studio and a MacBook Air) typically drift 20~200 ppm at a
/// nominal 48kHz.
pub const MAX_STEADY_DRIFT_PPM: f64 = 500.0;
/// Light backlog catch-up cap (+/-1000 ppm): used only briefly when the buffer is slightly over,
/// preventing long-term pitch offset.
pub const MAX_CATCHUP_DRIFT_PPM: f64 = 1_000.0;

/// Stateful linear resampler and channel mixer across callbacks.
#[derive(Clone, Debug)]
pub struct StatefulResampler {
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    /// Nominal source/target sample rate step `src_rate / dst_rate`, not jittering with callback
    /// block size.
    nominal_step: f64,
    /// Dynamic clock drift compensation (ppm): positive values speed up playback (larger step,
    /// fewer target frames produced, consuming input backlog faster),
    /// negative values slow down playback (smaller step, more target frames produced, building up
    /// buffer).
    drift_ppm: f64,
    /// Floating source frame position of the next target frame to output, in the current input
    /// block's local coordinates;
    /// when `has_prev == true` it may be in `(-1.0, 0.0)`, meaning interpolation between
    /// `prev_frame` and frame 0 of this block.
    local_pos: f64,
    /// The previous callback block's last frame, already mixed to `dst_channels` (corresponding to
    /// local coordinate `-1` of the current block).
    prev_frame: Vec<f32>,
    has_prev: bool,
}

impl StatefulResampler {
    /// Creates a stateful resampler from the given source format to the target format.
    pub fn new(src_rate: u32, src_channels: usize, dst_rate: u32, dst_channels: usize) -> Self {
        let safe_src_rate = src_rate.max(1);
        let safe_dst_rate = dst_rate.max(1);
        let safe_dst_ch = dst_channels.max(1);
        Self {
            src_rate,
            src_channels,
            dst_rate,
            dst_channels,
            nominal_step: f64::from(safe_src_rate) / f64::from(safe_dst_rate),
            drift_ppm: 0.0,
            local_pos: 0.0,
            prev_frame: vec![0.0; safe_dst_ch],
            has_prev: false,
        }
    }

    /// Returns the currently configured source sample rate and channel count.
    pub const fn source_format(&self) -> (u32, usize) {
        (self.src_rate, self.src_channels)
    }

    /// Returns the currently configured target sample rate and channel count.
    pub const fn target_format(&self) -> (u32, usize) {
        (self.dst_rate, self.dst_channels)
    }

    /// Returns the currently effective clock drift compensation value (ppm).
    pub fn drift_ppm(&self) -> f64 {
        self.drift_ppm
    }

    /// Sets the steady-state clock drift compensation (ppm; positive speeds up playback to consume
    /// backlog, negative slows down to build buffer), clamped to +/-500 ppm.
    pub fn set_drift_ppm(&mut self, ppm: f64) {
        self.set_drift_ppm_capped(ppm, MAX_STEADY_DRIFT_PPM);
    }

    /// Sets drift compensation with an explicit cap (clamped to +/-1000 ppm), for a faster yet
    /// still smooth ratio when catching up on light backlog.
    pub fn set_drift_ppm_capped(&mut self, ppm: f64, max_abs_ppm: f64) {
        let limit = max_abs_ppm.clamp(0.0, MAX_CATCHUP_DRIFT_PPM);
        self.drift_ppm = if ppm.is_finite() {
            ppm.clamp(-limit, limit)
        } else {
            0.0
        };
    }

    /// Computes the currently effective source frame step: positive ppm speeds up playback ->
    /// larger step -> fewer target frames per input frame, consuming backlog.
    fn effective_step(&self) -> f64 {
        self.nominal_step * (1.0 + self.drift_ppm * 1e-6)
    }

    /// When the device sample rate or channel count changes after a hot rebind, updates the config
    /// in place and resets history state; keeps continuous phase when the format is unchanged.
    pub fn ensure_format(
        &mut self,
        src_rate: u32,
        src_channels: usize,
        dst_rate: u32,
        dst_channels: usize,
    ) {
        if self.src_rate != src_rate
            || self.src_channels != src_channels
            || self.dst_rate != dst_rate
            || self.dst_channels != dst_channels
        {
            *self = Self::new(src_rate, src_channels, dst_rate, dst_channels);
        }
    }

    /// Clears the trailing history samples and phase accumulator (for stream interruption
    /// reconnects or explicit flushes), keeping the converged drift compensation setting.
    pub fn reset(&mut self) {
        self.local_pos = 0.0;
        self.prev_frame.fill(0.0);
        self.has_prev = false;
    }

    /// Processes a batch of interleaved `f32` input samples, writing the resampled and mixed result
    /// into `out` (clearing `out` first) and updating the cross-block continuity state.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if input.is_empty()
            || self.src_channels == 0
            || self.dst_channels == 0
            || self.src_rate == 0
            || self.dst_rate == 0
        {
            return;
        }
        let src_frames = input.len() / self.src_channels;
        if src_frames == 0 {
            return;
        }

        let step = self.effective_step();
        let drift_active = self.drift_ppm != 0.0;

        // Fast path for the same sample rate without drift compensation: no interpolation needed,
        // passing through with zero phase loss or pure channel mixing.
        // Once drift compensation is enabled (even if src_rate == dst_rate == 48kHz), it must take
        // the float interpolation path to add/remove sub-sample phase smoothly.
        if self.src_rate == self.dst_rate && !drift_active {
            if self.src_channels == self.dst_channels {
                out.extend_from_slice(&input[..src_frames * self.src_channels]);
            } else {
                out.reserve(src_frames * self.dst_channels);
                for frame_idx in 0..src_frames {
                    for ch in 0..self.dst_channels {
                        out.push(remix_channel_sample(
                            input,
                            frame_idx,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        ));
                    }
                }
            }
            let last = src_frames - 1;
            for ch in 0..self.dst_channels {
                self.prev_frame[ch] =
                    remix_channel_sample(input, last, self.src_channels, self.dst_channels, ch);
            }
            self.local_pos = 0.0;
            self.has_prev = true;
            return;
        }

        let estimated_out_frames = ((src_frames as f64 / step).ceil() as usize).saturating_add(2);
        out.reserve(estimated_out_frames * self.dst_channels);

        if !self.has_prev {
            self.local_pos = 0.0;
        }

        let max_valid_pos = (src_frames - 1) as f64;
        let mut pos = self.local_pos;

        while pos <= max_valid_pos {
            if pos < 0.0 {
                // Interpolation across the callback boundary: the left endpoint is the previous
                // block's last frame `prev_frame` (coordinate -1.0), the right endpoint is frame 0
                // of this block (coordinate 0.0).
                let frac = (pos + 1.0).clamp(0.0, 1.0) as f32;
                for ch in 0..self.dst_channels {
                    let s0 = self.prev_frame[ch];
                    let s1 =
                        remix_channel_sample(input, 0, self.src_channels, self.dst_channels, ch);
                    out.push(s0 + (s1 - s0) * frac);
                }
            } else {
                let idx0 = pos.floor() as usize;
                if idx0 >= src_frames - 1 {
                    for ch in 0..self.dst_channels {
                        out.push(remix_channel_sample(
                            input,
                            src_frames - 1,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        ));
                    }
                } else {
                    let idx1 = idx0 + 1;
                    let frac = (pos - (idx0 as f64)) as f32;
                    for ch in 0..self.dst_channels {
                        let s0 = remix_channel_sample(
                            input,
                            idx0,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        );
                        let s1 = remix_channel_sample(
                            input,
                            idx1,
                            self.src_channels,
                            self.dst_channels,
                            ch,
                        );
                        out.push(s0 + (s1 - s0) * frac);
                    }
                }
            }
            pos += step;
        }

        // Records this block's last frame and shifts the local coordinate into the next block's
        // coordinate system (`pos - src_frames` falls in `(-1.0, step)`).
        let last_frame = src_frames - 1;
        for ch in 0..self.dst_channels {
            self.prev_frame[ch] =
                remix_channel_sample(input, last_frame, self.src_channels, self.dst_channels, ch);
        }
        self.local_pos = pos - (src_frames as f64);
        self.has_prev = true;
    }
}

/// Helper for resampling and channel mixing of a single whole buffer (for offline frame conversion
/// and single-block compatibility tests; streaming callbacks should use `StatefulResampler`).
///
/// Constraint: uses an exact float ratio and keeps a fixed-length ratio at the head and tail
/// boundaries, guaranteeing a single 10ms `44.1kHz -> 48kHz` block produces exactly `480` frames.
pub fn resample_and_remix_f32(
    input: &[f32],
    src_rate: u32,
    src_channels: usize,
    dst_rate: u32,
    dst_channels: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    if input.is_empty() || src_channels == 0 || dst_channels == 0 || src_rate == 0 || dst_rate == 0
    {
        return;
    }
    let src_frames = input.len() / src_channels;
    if src_frames == 0 {
        return;
    }
    if src_rate == dst_rate && src_channels == dst_channels {
        out.extend_from_slice(&input[..src_frames * src_channels]);
        return;
    }

    let dst_frames =
        ((src_frames as u64 * u64::from(dst_rate)) / u64::from(src_rate)).max(1) as usize;
    out.reserve(dst_frames * dst_channels);
    let step = f64::from(src_rate) / f64::from(dst_rate);

    for df in 0..dst_frames {
        let pos = (df as f64) * step;
        let idx0 = (pos.floor() as usize).min(src_frames - 1);
        let idx1 = (idx0 + 1).min(src_frames - 1);
        let frac = (pos - (idx0 as f64)).clamp(0.0, 1.0) as f32;

        for ch in 0..dst_channels {
            let s0 = remix_channel_sample(input, idx0, src_channels, dst_channels, ch);
            let s1 = remix_channel_sample(input, idx1, src_channels, dst_channels, ch);
            out.push(s0 + (s1 - s0) * frac);
        }
    }
}

use std::f32::consts::FRAC_1_SQRT_2;

/// Extracts or mixes a single sample by source and target channel topology (following the ITU-R
/// BS.775 surround standard matrix):
/// - `5.1 (6ch)` / `7.1 (8ch)` / `4.0` downmixed to stereo: keeps the front left/right main
///   channels, and mixes the center `FC` (`-3 dB`) and
///   rear/side surrounds `BL/BR/SL/SR` (`-3 dB`) into the corresponding channels (skipping `LFE` to
///   avoid sub-bass cancellation), fixing lost dialogue in 5.1/7.1 films;
/// - mono/stereo upmixed to `5.1 (6ch)` / `7.1 (8ch)` playback endpoints: only drives front
///   `FL (ch0)` and `FR (ch1)`,
///   with the remaining `FC / LFE / surround` strictly set to `0.0`, preventing the left channel
///   bleeding into the subwoofer and skewing the sound image;
/// - multichannel downmixed to mono (Opus microphone / AEC3 reference): averages all valid
///   channels, preventing one-sided mics or a mute center voice.
#[inline]
pub(crate) fn remix_channel_sample(
    input: &[f32],
    frame: usize,
    src_channels: usize,
    dst_channels: usize,
    dst_ch: usize,
) -> f32 {
    let base = frame * src_channels;
    if dst_channels == 1 {
        return downmix_frame_to_mono(&input[base..base + src_channels]);
    }
    if dst_channels == 2 {
        let (left, right) = downmix_or_upmix_frame_to_stereo(&input[base..base + src_channels]);
        return if dst_ch == 0 { left } else { right };
    }
    // The target is multichannel (4ch / 5.1 6ch / 7.1 8ch and so on):
    if src_channels == dst_channels {
        return input[base + dst_ch];
    }
    if src_channels <= 2 {
        return match dst_ch {
            0 => input[base],
            1 => {
                if src_channels == 2 {
                    input[base + 1]
                } else {
                    input[base]
                }
            }
            _ => 0.0,
        };
    }
    if dst_ch < src_channels {
        input[base + dst_ch]
    } else {
        0.0
    }
}

/// Converts a single frame slice of any channel count to stereo `(L, R)` per ITU-R BS.775, with
/// anti-clipping limiting.
#[inline]
fn downmix_or_upmix_frame_to_stereo(frame_samples: &[f32]) -> (f32, f32) {
    match frame_samples.len() {
        0 => (0.0, 0.0),
        1 => (frame_samples[0], frame_samples[0]),
        2 => (frame_samples[0], frame_samples[1]),
        3 => {
            // 3.0: [FL, FR, FC]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + c).clamp(-1.0, 1.0),
                (frame_samples[1] + c).clamp(-1.0, 1.0),
            )
        }
        4 => {
            // 4.0 Quad: [FL, FR, BL, BR]
            (
                (frame_samples[0] + frame_samples[2] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + frame_samples[3] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        5 => {
            // 5.0: [FL, FR, FC, BL, BR]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + c + frame_samples[3] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + c + frame_samples[4] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        6 => {
            // 5.1 Surround (WAVEFORMATEXTENSIBLE): [FL, FR, FC, LFE, BL, BR]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + c + frame_samples[4] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + c + frame_samples[5] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        7 => {
            // 6.1 Surround: [FL, FR, FC, LFE, BC, SL, SR]
            let mid = (frame_samples[2] + frame_samples[4] * FRAC_1_SQRT_2) * FRAC_1_SQRT_2;
            (
                (frame_samples[0] + mid + frame_samples[5] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
                (frame_samples[1] + mid + frame_samples[6] * FRAC_1_SQRT_2).clamp(-1.0, 1.0),
            )
        }
        _ => {
            // 7.1 Surround and higher: [FL, FR, FC, LFE, BL, BR, SL, SR, ...]
            let c = frame_samples[2] * FRAC_1_SQRT_2;
            let l = frame_samples[0] + c + (frame_samples[4] + frame_samples[6]) * FRAC_1_SQRT_2;
            let r = frame_samples[1] + c + (frame_samples[5] + frame_samples[7]) * FRAC_1_SQRT_2;
            (l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0))
        }
    }
}

/// Downmixes a single frame slice of any channel count into a mono sample (preserving stereo and
/// the 5.1/7.1 center and surround energy).
#[inline]
pub(crate) fn downmix_frame_to_mono(frame_samples: &[f32]) -> f32 {
    match frame_samples.len() {
        0 => 0.0,
        1 => frame_samples[0],
        2 => 0.5 * (frame_samples[0] + frame_samples[1]),
        _ => {
            let (l, r) = downmix_or_upmix_frame_to_stereo(frame_samples);
            (0.5 * (l + r)).clamp(-1.0, 1.0)
        }
    }
}
