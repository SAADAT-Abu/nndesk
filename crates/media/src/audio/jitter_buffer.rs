//! Adaptive audio jitter buffer (`AdaptiveJitterBuffer`) and 5ms linear crossfade anti-pop engine
//! (Declick):
//! 1. a lightweight ordered reorder window based on unwrapped `seq` numbers, absorbing out-of-order
//!    arrival and duplicates of QUIC datagrams;
//! 2. adaptive playout delay really based on arrival jitter (RFC 3550 EWMA jitter + peak arrival
//!    delay + hardware callback quantum margin):
//!    initial 40ms, floor `20ms + callback_margin`, cap 150ms; it expands immediately on jitter
//!    surges/late packets/underruns, and shrinks slowly after sustained stability;
//! 3. packet playout deadlines are anchored on the sender's sample/sequence timeline: **PLC is
//!    never synthesized and the expected sequence never advanced before a packet's real playout
//!    deadline**,
//!    removing at the root the problem of slightly late valid packets being misjudged as late and
//!    dropped under 30ms burst arrivals + 512/1024-frame sound card callbacks;
//! 4. bounded consecutive PLC (`MAX_CONSECUTIVE_PLC`) runs only when the packet is still missing at
//!    its deadline, fading smoothly to silence over 5ms after a sustained gap,
//!    and fading in smoothly over 5ms when arrivals resume, with no hard step pops throughout;
//! 5. excess backlog triggers crossfade trimming only beyond the adaptive cap
//!    `max(target + 60ms, 120ms)`, using a preallocated scratch
//!    to trim exactly the target frame count (no heap allocation per trim, no over-trimming by an
//!    extra fade window).
//!
//! @author kongweiguang

use std::collections::{BTreeMap, VecDeque};

use super::monotonic_now_us;
use nndesk_application::AppError;

/// Default startup prebuffer/minimum delay baseline (20 ms).
pub const DEFAULT_PREBUFFER_MS: usize = 20;
/// Default maximum allowed buffer watermark (60 ms, kept as a compatibility constant; the real
/// adaptive cap is computed dynamically by `upper_trim_frames`).
pub const DEFAULT_MAX_BUFFER_MS: usize = 60;
/// Default target watermark to fall back to after excess trimming (35 ms, kept as a compatibility
/// constant; the adaptive implementation falls back to the dynamic target delay).
pub const DEFAULT_TRIM_TARGET_MS: usize = 35;
/// Adaptive initial target delay (40 ms, covering 30ms burst arrivals and sound card callback
/// jitter).
pub const DEFAULT_INITIAL_TARGET_MS: usize = 40;
/// Adaptive maximum target delay (150 ms).
pub const DEFAULT_MAX_TARGET_MS: usize = 150;
/// Adaptive minimum target delay baseline (20 ms, plus the hardware callback quantum margin).
pub const DEFAULT_MIN_TARGET_MS: usize = 20;
/// Mandatory anti-pop linear crossfade window length (5 ms = exactly 240 samples/ch at 48kHz).
pub const DECLICK_CROSSFADE_MS: usize = 5;
/// Maximum packet count of the reorder window.
const MAX_REORDER_WINDOW_PACKETS: usize = 64;
/// Maximum consecutive PLC frames generated during a burst gap (3 x 10ms = 30ms), after which it
/// fades smoothly to zero and waits for a new prebuffer.
pub const MAX_CONSECUTIVE_PLC: usize = 3;
/// Sequence jump re-anchoring threshold: if a sender rebind resets the sequence and the offset
/// exceeds this window, it re-anchors after confirmation instead of deadlocking and dropping
/// packets.
const SEQ_RESET_THRESHOLD: i32 = 120;
/// After no new packets for longer than this (300ms), the first packet jumping outside the sequence
/// range can be treated directly as a stream restart without waiting for a second packet to
/// confirm.
const RESTART_GAP_US: u64 = 300_000;
/// Sustained stable duration required for adaptive shrinking (500ms).
const STABLE_SHRINK_US: u64 = 500_000;
/// Minimum interval of adaptive shrinking (200ms) and single shrink step (1ms).
const SHRINK_INTERVAL_US: u64 = 200_000;
/// Extra margin of the excess trim cap relative to the target delay (60ms).
const TRIM_HEADROOM_MS: usize = 60;
/// Absolute floor of the excess trim cap (120ms), avoiding frequent trims with small target delays.
const TRIM_FLOOR_MS: usize = 120;

/// Audio frame decoding strategy interface driven by `AdaptiveJitterBuffer` (supporting real Opus
/// FEC/PLC and test decoders).
pub trait JitterPacketDecoder {
    /// Checks that the wire `frame_ms` matches the payload's actual duration before changing the
    /// sequence, arrival anchor or playout timeline.
    /// Raw PCM test decoders may keep the default implementation; real Opus decoders must check the
    /// TOC.
    fn validate_packet_duration(&self, _payload: &[u8], _frame_ms: u8) -> Result<(), AppError> {
        Ok(())
    }

    /// Decodes one normally arrived packet payload, writing interleaved `f32` samples (sample rate
    /// and channels fixed by the decoder) into `out`.
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError>;

    /// Tries to recover the current lost packet using the in-band FEC information carried by the
    /// immediately following packet (`seq + 1`);
    /// on successful recovery writes into `out` and returns `Ok(true)`; returns `Ok(false)` when
    /// unsupported or there is no real FEC data.
    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError>;

    /// Calls the decoder's native packet loss concealment (PLC) to synthesize
    /// `frame_samples_per_ch` frames of smooth transition waveform into `out`.
    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError>;

    /// Resets the decoder's history state; called when a stream restart/sequence reset is
    /// confirmed, so old stream state does not leak into the new stream.
    fn reset(&mut self) {}
}

/// An undecoded packet waiting to be reordered inside the jitter buffer.
#[derive(Clone, Debug)]
struct QueuedPacket {
    frame_ms: u8,
    payload: Vec<u8>,
}

/// Pending stream restart candidate packet: a single packet jumping far back in sequence may be a
/// very late old packet, so the stream state is only really reset once the next consecutive
/// sequence confirms it.
#[derive(Clone, Debug)]
struct RestartProbe {
    raw_seq: u32,
    frame_ms: u8,
    payload: Vec<u8>,
    arrival_us: u64,
    /// Without a generation, only large sequence jumps allow the old two-packet confirmation; short
    /// back jumps must wait for an explicit generation.
    allow_legacy_confirmation: bool,
}

/// Jitter buffer runtime statistics (for diagnostic logs and deterministic unit test assertions).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JitterBufferStats {
    pub received_packets: u64,
    pub reordered_packets: u64,
    pub late_dropped_packets: u64,
    /// Frames really recovered through in-band LBRR FEC (CELT-only PLC fallbacks are never
    /// counted).
    pub fec_recovered_frames: u64,
    pub plc_concealed_frames: u64,
    pub underrun_events: u64,
    pub overrun_trim_events: u64,
    /// Number of confirmed sender stream sequence resets.
    pub sequence_resets: u64,
    /// Number of times sustained underrun entered the smooth fade-out silent state.
    pub sustained_underrun_events: u64,
    /// Number of malformed audio packets received but failing to decode (recovered by the PLC
    /// fallback without interrupting the stream).
    pub decode_errors: u64,
}

/// Adaptive jitter buffer and 5ms crossfade anti-pop processor.
pub struct AdaptiveJitterBuffer {
    sample_rate: u32,
    channels: usize,
    prebuffer_frames: usize,
    min_target_frames: usize,
    initial_target_frames: usize,
    max_target_frames: usize,
    target_frames: usize,
    fade_frames: usize,
    callback_quantum_frames: usize,
    default_frame_samples_per_ch: usize,
    frame_duration_us: u64,
    reorder_map: BTreeMap<i64, QueuedPacket>,
    pcm_queue: VecDeque<f32>,
    anchor_raw_seq: Option<u32>,
    generation: Option<u64>,
    anchor_unwrapped: i64,
    stream_anchor_seq: i64,
    anchor_arrival_us: u64,
    anchor_playout_us: u64,
    expected_seq: Option<i64>,
    restart_probe: Option<RestartProbe>,
    playing: bool,
    in_sustained_underrun: bool,
    consecutive_plc: usize,
    /// The last linear sample value output on each channel (before external volume), used for the
    /// 5ms smooth ramps on underrun/recovery.
    last_output_frame: Vec<f32>,
    /// Underrun fade start point and number of fade frames already applied (`fade_frames` means
    /// faded down to `0.0`).
    underrun_fade_start: Vec<f32>,
    underrun_fade_pos: usize,
    /// Startup/recovery crossfade-in start point and frames already applied (`< fade_frames` means
    /// in the 5ms crossfade-in period).
    resume_fade_start: Vec<f32>,
    resume_fade_pos: usize,
    decode_scratch: Vec<f32>,
    trim_scratch: Vec<f32>,
    fec_payload_scratch: Vec<u8>,
    /// RFC 3550 EWMA arrival jitter (microseconds) and the latest arrival time/sequence.
    jitter_us: f64,
    last_jitter_arrival_us: Option<u64>,
    last_jitter_seq: Option<i64>,
    /// Minimum arrival transit time and peak excess delay relative to the sender's sequence
    /// timeline (microseconds).
    min_transit_us: i64,
    peak_transit_us: f64,
    last_packet_arrival_us: u64,
    last_instability_us: u64,
    last_shrink_us: u64,
    /// Virtual playout clock used by the legacy pull-style `pop_samples` (advanced by frames
    /// popped).
    legacy_now_us: Option<u64>,
    stats: JitterBufferStats,
}

impl AdaptiveJitterBuffer {
    /// Creates the default adaptive jitter buffer (initial target 40ms / floor 20ms+callback_margin
    /// / cap 150ms / 5ms Declick).
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        Self::build(
            sample_rate,
            channels,
            DEFAULT_PREBUFFER_MS,
            DEFAULT_INITIAL_TARGET_MS,
            DEFAULT_MAX_TARGET_MS,
        )
    }

    /// Creates a jitter buffer with custom watermarks in milliseconds (compatible with old calls:
    /// prebuffer is the minimum delay baseline, max_buffer the target cap).
    pub fn with_watermarks(
        sample_rate: u32,
        channels: usize,
        prebuffer_ms: usize,
        max_buffer_ms: usize,
        _trim_target_ms: usize,
    ) -> Self {
        let initial_ms = DEFAULT_INITIAL_TARGET_MS.max(prebuffer_ms);
        let max_ms = max_buffer_ms.max(initial_ms);
        Self::build(sample_rate, channels, prebuffer_ms, initial_ms, max_ms)
    }

    /// Internal constructor: initializes the adaptive target delay, preallocated buffers and 5ms
    /// Declick state uniformly.
    fn build(
        sample_rate: u32,
        channels: usize,
        prebuffer_ms: usize,
        initial_ms: usize,
        max_ms: usize,
    ) -> Self {
        let sr = sample_rate.max(8_000) as usize;
        let ch = channels.max(1);
        let fade_frames = ((sr * DECLICK_CROSSFADE_MS) / 1000).max(1);
        let prebuffer_frames = ((sr * prebuffer_ms) / 1000).max(fade_frames);
        let min_target_frames = prebuffer_frames.max((sr * DEFAULT_MIN_TARGET_MS) / 1000);
        let initial_target_frames = ((sr * initial_ms) / 1000).max(min_target_frames);
        let max_target_frames = ((sr * max_ms) / 1000).max(initial_target_frames);
        let default_frame_samples_per_ch = (sr * 10) / 1000;
        let capacity_frames = max_target_frames + (sr * TRIM_FLOOR_MS) / 1000 + fade_frames * 4;
        Self {
            sample_rate: sr as u32,
            channels: ch,
            prebuffer_frames,
            min_target_frames,
            initial_target_frames,
            max_target_frames,
            target_frames: initial_target_frames,
            fade_frames,
            callback_quantum_frames: 0,
            default_frame_samples_per_ch,
            frame_duration_us: 10_000,
            reorder_map: BTreeMap::new(),
            pcm_queue: VecDeque::with_capacity(capacity_frames * ch),
            anchor_raw_seq: None,
            generation: None,
            anchor_unwrapped: 0,
            stream_anchor_seq: 0,
            anchor_arrival_us: 0,
            anchor_playout_us: 0,
            expected_seq: None,
            restart_probe: None,
            playing: false,
            in_sustained_underrun: false,
            consecutive_plc: 0,
            last_output_frame: vec![0.0; ch],
            underrun_fade_start: vec![0.0; ch],
            underrun_fade_pos: fade_frames,
            resume_fade_start: vec![0.0; ch],
            resume_fade_pos: fade_frames,
            decode_scratch: Vec::with_capacity(default_frame_samples_per_ch * ch * 2),
            trim_scratch: vec![0.0; fade_frames * ch],
            fec_payload_scratch: Vec::with_capacity(256),
            jitter_us: 0.0,
            last_jitter_arrival_us: None,
            last_jitter_seq: None,
            min_transit_us: i64::MAX,
            peak_transit_us: 0.0,
            last_packet_arrival_us: 0,
            last_instability_us: 0,
            last_shrink_us: 0,
            legacy_now_us: None,
            stats: JitterBufferStats::default(),
        }
    }

    /// Returns the current cumulative statistics snapshot.
    pub const fn stats(&self) -> JitterBufferStats {
        self.stats
    }

    /// Returns the per-channel frame count of the 5ms Declick window (`240` at 48kHz).
    pub const fn declick_fade_frames(&self) -> usize {
        self.fade_frames
    }

    /// Returns the per-channel frames currently cached in the decoded PCM queue.
    pub fn buffered_pcm_frames(&self) -> usize {
        self.pcm_queue.len() / self.channels
    }

    /// Returns the total cached frames of packets pending decode in the reorder window plus decoded
    /// PCM (excluding the downstream SPSC ring).
    pub fn total_queued_frames(&self) -> usize {
        self.total_available_frames()
    }

    /// Returns the current adaptive target delay (per-channel frames).
    pub const fn target_delay_frames(&self) -> usize {
        self.target_frames
    }

    /// Returns the current adaptive target delay (milliseconds).
    pub fn target_delay_ms(&self) -> f32 {
        (self.target_frames as f64 * 1000.0 / f64::from(self.sample_rate)) as f32
    }

    /// Returns the current estimated arrival jitter (milliseconds).
    pub fn jitter_ms(&self) -> f32 {
        (self.jitter_us / 1000.0) as f32
    }

    /// Returns the current hardware callback quantum margin (per-channel frames at 48kHz).
    pub const fn callback_quantum_frames(&self) -> usize {
        self.callback_quantum_frames
    }

    /// Returns the adaptive excess trim cap (frames): `max(target + 60ms, 120ms)`.
    pub fn upper_trim_frames(&self) -> usize {
        let sr = self.sample_rate as usize;
        (self.target_frames + (sr * TRIM_HEADROOM_MS) / 1000)
            .max((sr * TRIM_FLOOR_MS) / 1000)
            .max(self.target_frames + self.fade_frames * 2)
    }

    /// Updates the margin corresponding to the hardware output callback quantum (per-channel frames
    /// at 48kHz), raising the minimum/initial target delay accordingly.
    ///
    /// Design: 512/1024-frame CoreAudio/CPAL callback blocks are larger than 10ms audio frames, so
    /// the callback block duration must be counted in
    /// the minimum target delay, otherwise a callback crossing a packet boundary would trigger PLC
    /// wrongly before the next packet arrives.
    pub fn set_callback_quantum_frames(&mut self, frames_48k: usize) {
        self.callback_quantum_frames = frames_48k;
        let sr = self.sample_rate as usize;
        self.min_target_frames = self
            .prebuffer_frames
            .max((sr * DEFAULT_MIN_TARGET_MS) / 1000 + frames_48k);
        self.initial_target_frames =
            ((sr * DEFAULT_INITIAL_TARGET_MS) / 1000).max(self.min_target_frames);
        self.max_target_frames = self
            .max_target_frames
            .max(self.initial_target_frames)
            .max(self.min_target_frames);
        self.target_frames = self
            .target_frames
            .clamp(self.min_target_frames, self.max_target_frames);
        self.recompute_anchor_playout();
    }

    /// Returns whether playback has started.
    pub const fn is_playing(&self) -> bool {
        self.playing
    }

    /// Returns whether it is currently in the sustained underrun fade-out/silent state waiting to
    /// recover.
    pub const fn is_in_sustained_underrun(&self) -> bool {
        self.in_sustained_underrun
    }

    /// Pushes an arrived network audio frame (using the process monotonic clock as the arrival
    /// time).
    pub fn push_packet<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        decoder: &mut D,
    ) -> Result<(), AppError> {
        let now_us = monotonic_now_us();
        self.push_packet_at(seq, frame_ms, payload, now_us, decoder)
    }

    /// Pushes a network audio frame with an explicit arrival timestamp (microseconds); used by
    /// deterministic timing tests and the real-time worker thread.
    pub fn push_packet_at<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        self.push_packet_internal(seq, frame_ms, payload, now_us, None, decoder)
    }

    /// Pushes a packet with an explicit stream generation. A generation change is an authoritative
    /// restart boundary,
    /// telling a real short `100 -> 1` restart apart from consecutive late old packets in a healthy
    /// stream.
    pub fn push_packet_with_generation_at<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        generation: u64,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        self.push_packet_internal(seq, frame_ms, payload, now_us, Some(generation), decoder)
    }

    fn push_packet_internal<D: JitterPacketDecoder>(
        &mut self,
        seq: u32,
        frame_ms: u8,
        payload: &[u8],
        now_us: u64,
        generation: Option<u64>,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if payload.is_empty() {
            return Ok(());
        }
        self.stats.received_packets += 1;
        // The decoder supports at most 20ms per packet; 0 or overlong frame_ms is refused, so
        // malformed datagrams cannot
        // stretch the PLC/staging buffers to illegal sizes or break the sender timeline.
        if frame_ms == 0 || frame_ms > 20 {
            self.stats.decode_errors += 1;
            return Ok(());
        }
        if decoder.validate_packet_duration(payload, frame_ms).is_err() {
            // Packets whose metadata disagrees with the TOC are refused before
            // begin_stream/sequence unwrapping, so they can never pollute the timeline.
            self.stats.decode_errors += 1;
            return Ok(());
        }

        if let Some(next_generation) = generation {
            let generation_changed = self.generation != Some(next_generation);
            if generation_changed && self.anchor_raw_seq.is_some() {
                // An explicit generation is the only identity boundary that tells a short restart
                // from late old packets unambiguously.
                self.generation = Some(next_generation);
                self.begin_stream(seq, now_us, decoder, true);
                self.enqueue_packet_internal(i64::from(seq), frame_ms, payload, now_us, decoder)?;
                return Ok(());
            }
            self.generation = Some(next_generation);
        }

        // 1. First handle a pending stream restart candidate: the restart is confirmed only when
        //    the next consecutive sequence arrives, and a single very late old packet never resets
        //    a healthy stream.
        if self.restart_probe.is_some() {
            let is_continuation = self
                .restart_probe
                .as_ref()
                .is_some_and(|p| seq == p.raw_seq.wrapping_add(1));
            if is_continuation && self.anchor_raw_seq.is_some() {
                let probe = self
                    .restart_probe
                    .take()
                    .expect("restart probe checked above");
                if !probe.allow_legacy_confirmation {
                    // Without a generation a short back jump cannot be told apart from consecutive
                    // late old packets: it would rather drop the candidate
                    // than ever reset a healthy stream by mistake.
                    self.stats.late_dropped_packets += 2;
                    return Ok(());
                }
                self.begin_stream(probe.raw_seq, probe.arrival_us, decoder, true);
                self.enqueue_packet_internal(
                    i64::from(probe.raw_seq),
                    probe.frame_ms,
                    &probe.payload,
                    probe.arrival_us,
                    decoder,
                )?;
                // The current packet continues through the regular unwrapping path below (now
                // consecutive with the new anchor).
            } else if let Some(prev_raw) = self.anchor_raw_seq {
                let delta = seq.wrapping_sub(prev_raw) as i32;
                if (-SEQ_RESET_THRESHOLD..=SEQ_RESET_THRESHOLD).contains(&delta) {
                    // A healthy stream received a normally sequenced packet: drop the earlier late
                    // candidate.
                    self.restart_probe = None;
                    self.stats.late_dropped_packets += 1;
                }
            }
        }

        // 2. The first packet initializes the new stream anchor.
        if self.anchor_raw_seq.is_none() {
            self.begin_stream(seq, now_us, decoder, false);
            self.enqueue_packet_internal(i64::from(seq), frame_ms, payload, now_us, decoder)?;
            return Ok(());
        }

        // A short back jump (e.g. 100 -> 1) first enters an unconfirmable candidate, never handled
        // directly as an ordinary out-of-order packet;
        // only an explicit generation or the later large jump/long gap paths can confirm a restart.
        let short_delta = seq.wrapping_sub(self.anchor_raw_seq.unwrap_or(seq)) as i32;
        let short_candidate = self.anchor_unwrapped + i64::from(short_delta);
        let short_expected = self.expected_seq.unwrap_or(self.anchor_unwrapped);
        if short_delta < 0
            && (-SEQ_RESET_THRESHOLD..=SEQ_RESET_THRESHOLD).contains(&short_delta)
            && short_candidate < short_expected - MAX_REORDER_WINDOW_PACKETS as i64
        {
            if self.restart_probe.take().is_some() {
                self.stats.late_dropped_packets += 1;
            }
            self.restart_probe = Some(RestartProbe {
                raw_seq: seq,
                frame_ms,
                payload: payload.to_vec(),
                arrival_us: now_us,
                allow_legacy_confirmation: false,
            });
            return Ok(());
        }

        // 3. Sequence unwrapping and stream restart/late decisions.
        let prev_raw = self.anchor_raw_seq.unwrap_or(seq);
        let delta = seq.wrapping_sub(prev_raw) as i32;
        let unwrapped = if (-SEQ_RESET_THRESHOLD..=SEQ_RESET_THRESHOLD).contains(&delta) {
            if self.restart_probe.take().is_some() {
                self.stats.late_dropped_packets += 1;
            }
            let candidate = self.anchor_unwrapped + i64::from(delta);
            if delta > 0 {
                self.anchor_raw_seq = Some(seq);
                self.anchor_unwrapped = candidate;
            }
            candidate
        } else {
            let candidate = self.anchor_unwrapped + i64::from(delta);
            let expected = self.expected_seq.unwrap_or(self.anchor_unwrapped);
            if candidate < expected - MAX_REORDER_WINDOW_PACKETS as i64 {
                // A large sequence fallback: possibly a very late old packet, or the sender
                // restarting at a smaller starting sequence.
                if now_us.saturating_sub(self.last_packet_arrival_us) >= RESTART_GAP_US {
                    if self.restart_probe.take().is_some() {
                        self.stats.late_dropped_packets += 1;
                    }
                    self.begin_stream(seq, now_us, decoder, true);
                    self.enqueue_packet_internal(
                        i64::from(seq),
                        frame_ms,
                        payload,
                        now_us,
                        decoder,
                    )?;
                    return Ok(());
                }
                if self.restart_probe.is_some() {
                    self.restart_probe = None;
                    self.stats.late_dropped_packets += 1;
                }
                self.restart_probe = Some(RestartProbe {
                    raw_seq: seq,
                    frame_ms,
                    payload: payload.to_vec(),
                    arrival_us: now_us,
                    allow_legacy_confirmation: true,
                });
                return Ok(());
            }
            // A large forward sequence jump (recovering after long loss/a gap): accepted as a
            // future packet without resetting stream state.
            if self.restart_probe.take().is_some() {
                self.stats.late_dropped_packets += 1;
            }
            if delta > 0 {
                self.anchor_raw_seq = Some(seq);
                self.anchor_unwrapped = candidate;
            }
            candidate
        };

        // 4. Sequence numbers already played/concealed (very late old packets) are dropped
        //    directly, and the jitter target raised slightly to prevent repeats;
        //    but during the startup prebuffer period (before any frame has been decoded/played), an
        //    out-of-order first packet with an earlier sequence may backfill and correct the
        //    startup anchor.
        if let Some(exp) = self.expected_seq
            && unwrapped < exp
        {
            if !self.playing
                && self.buffered_pcm_frames() == 0
                && exp - unwrapped <= MAX_REORDER_WINDOW_PACKETS as i64
            {
                self.expected_seq = Some(unwrapped);
                if unwrapped < self.stream_anchor_seq {
                    self.stream_anchor_seq = unwrapped;
                }
            } else {
                self.stats.late_dropped_packets += 1;
                self.note_instability(now_us, 5);
                return Ok(());
            }
        }

        // 5. Recovery from sustained underrun: accept the new packet and reset the recovery fade-in
        //    state; if the sequence jumped forward, align directly to the new packet.
        if self.in_sustained_underrun {
            if let Some(exp) = self.expected_seq
                && unwrapped > exp
            {
                self.expected_seq = Some(unwrapped);
                self.reorder_map.retain(|&k, _| k >= unwrapped);
            }
            self.in_sustained_underrun = false;
            self.consecutive_plc = 0;
            self.resume_fade_start
                .copy_from_slice(&self.last_output_frame);
            self.resume_fade_pos = 0;
        } else if !self.playing
            && self.pcm_queue.is_empty()
            && self.reorder_map.is_empty()
            && let Some(exp) = self.expected_seq
            && unwrapped > exp
        {
            // The first packet with a forward sequence jump in the empty buffer state: used
            // directly as the new startup anchor, skipping a pointless wait over the silent period
            // already elapsed.
            self.expected_seq = Some(unwrapped);
        }

        self.enqueue_packet_internal(unwrapped, frame_ms, payload, now_us, decoder)
    }

    /// Pushes a packet with an unwrapped sequence: updates arrival jitter/adaptive target, enters
    /// the reorder window, decodes in order when conditions are met and trims excess backlog.
    fn enqueue_packet_internal<D: JitterPacketDecoder>(
        &mut self,
        unwrapped: i64,
        frame_ms: u8,
        payload: &[u8],
        arrival_us: u64,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if frame_ms > 0 {
            self.default_frame_samples_per_ch =
                ((self.sample_rate as usize) * usize::from(frame_ms) / 1000).max(1);
            self.frame_duration_us = u64::from(frame_ms) * 1000;
        }
        self.last_packet_arrival_us = arrival_us;
        self.update_jitter_and_target(unwrapped, arrival_us, arrival_us);

        if let Some(exp) = self.expected_seq
            && unwrapped != exp
        {
            self.stats.reordered_packets += 1;
        }
        self.reorder_map
            .entry(unwrapped)
            .or_insert_with(|| QueuedPacket {
                frame_ms: frame_ms.max(1),
                payload: payload.to_vec(),
            });

        // Caps the reorder window's memory: only the farthest future packets are dropped, never
        // consuming/advancing the expected sequence early before the deadline.
        while self.reorder_map.len() > MAX_REORDER_WINDOW_PACKETS {
            let Some((&furthest, _)) = self.reorder_map.last_key_value() else {
                break;
            };
            if Some(furthest) == self.expected_seq {
                break;
            }
            self.reorder_map.remove(&furthest);
            self.stats.late_dropped_packets += 1;
        }

        // Only decodes out of the window once playing or once the adaptive target prebuffer is
        // full, leaving enough reorder window for out-of-order first packets at startup.
        if self.playing || self.total_available_frames() >= self.target_frames {
            self.drain_in_order_packets(decoder)?;
            self.trim_overrun_with_crossfade();
        }
        Ok(())
    }

    /// Legacy pull-style pop of interleaved `f32` playback samples filling the whole `dst` (for
    /// mobile and synchronous test callers):
    /// internally uses a virtual playout clock advanced by popped frames, keeping
    /// deadline/PLC/fade-out semantics consistent with the real timeline.
    pub fn pop_samples<D: JitterPacketDecoder>(
        &mut self,
        dst: &mut [f32],
        decoder: &mut D,
    ) -> Result<(), AppError> {
        if dst.is_empty() {
            return Ok(());
        }
        let ch = self.channels;
        let requested_frames = dst.len() / ch;
        if requested_frames == 0 {
            dst.fill(0.0);
            return Ok(());
        }
        let start_now = self.legacy_now_us.unwrap_or(self.anchor_playout_us);
        let mut produced = 0usize;
        while produced < requested_frames {
            let now_us = start_now.saturating_add(
                (produced as u64).saturating_mul(1_000_000) / u64::from(self.sample_rate),
            );
            let slice = &mut dst[produced * ch..];
            let written = self.pop_available_at(slice, now_us, decoder)?;
            if written == 0 {
                break;
            }
            produced += written;
        }
        if produced < requested_frames {
            for sample in &mut dst[produced * ch..] {
                *sample = 0.0;
            }
        }
        // Even when a hardware callback has no playable samples this time, real time has still
        // passed; the virtual clock must advance by
        // the whole requested frame count, otherwise during underrun now_us stays before the same
        // deadline forever and PLC/recovery stall permanently.
        self.legacy_now_us = Some(start_now.saturating_add(
            (requested_frames as u64).saturating_mul(1_000_000) / u64::from(self.sample_rate),
        ));
        Ok(())
    }

    /// Pops the samples that can be played right now from the jitter buffer (using the process
    /// monotonic clock as the playout time).
    pub fn pop_available<D: JitterPacketDecoder>(
        &mut self,
        dst: &mut [f32],
        decoder: &mut D,
    ) -> Result<usize, AppError> {
        let now_us = monotonic_now_us();
        self.pop_available_at(dst, now_us, decoder)
    }

    /// Pops playable samples at the explicit playout time `now_us`, returning the per-channel
    /// frames actually written.
    ///
    /// Core invariants:
    /// - playback starts only when `now_us >= anchor_playout_us` and enough target prebuffer has
    ///   accumulated;
    /// - if the next expected packet has not arrived and `now_us < deadline(expected)`, it stops
    ///   returning immediately (waits), never generating PLC or advancing the sequence early;
    /// - bounded FEC/PLC only runs when `now_us >= deadline(expected)`, fading smoothly to silence
    ///   beyond `MAX_CONSECUTIVE_PLC`.
    pub fn pop_available_at<D: JitterPacketDecoder>(
        &mut self,
        dst: &mut [f32],
        now_us: u64,
        decoder: &mut D,
    ) -> Result<usize, AppError> {
        let ch = self.channels;
        let requested_frames = dst.len() / ch;
        if requested_frames == 0 {
            dst.fill(0.0);
            return Ok(0);
        }
        let mut produced = 0usize;
        while produced < requested_frames {
            if !self.playing {
                if self.anchor_raw_seq.is_some()
                    && now_us >= self.anchor_playout_us
                    && self.total_available_frames() >= self.target_frames
                {
                    // When the prebuffer completes later than the original anchor, the old timeline
                    // has not actually played yet; re-anchor at this real startup moment,
                    // so worker/relay queueing delay is not miscounted as elapsed audio and PLC
                    // triggered early.
                    // anchor_arrival is only used by recompute_anchor_playout; adjusting it lets
                    // later target changes keep this rebase.
                    if now_us > self.anchor_playout_us {
                        let target_us = (self.target_frames as u64).saturating_mul(1_000_000)
                            / u64::from(self.sample_rate);
                        self.anchor_arrival_us = now_us.saturating_sub(target_us);
                        self.recompute_anchor_playout();
                    }
                    if self.pcm_queue.is_empty() {
                        self.drain_in_order_packets(decoder)?;
                    }
                    // If the first expected packet was lost at startup: bounded PLC runs once its
                    // deadline arrives;
                    // when consecutive losses reach the cap it jumps to the earliest valid packet
                    // in the reorder window, avoiding waiting forever for the first packet.
                    loop {
                        if self.buffered_pcm_frames() > 0 {
                            break;
                        }
                        let Some(exp) = self.expected_seq else {
                            break;
                        };
                        if now_us < self.packet_deadline_us(exp) {
                            break;
                        }
                        if self.consecutive_plc < MAX_CONSECUTIVE_PLC {
                            self.conceal_or_advance_one(decoder, now_us)?;
                        } else if let Some((&next, _)) = self.reorder_map.first_key_value() {
                            self.expected_seq = Some(next);
                            self.consecutive_plc = 0;
                            self.drain_in_order_packets(decoder)?;
                        } else {
                            break;
                        }
                    }
                    if self.buffered_pcm_frames() == 0 {
                        break;
                    }
                    self.playing = true;
                    self.in_sustained_underrun = false;
                    self.consecutive_plc = 0;
                    self.resume_fade_start
                        .copy_from_slice(&self.last_output_frame);
                    self.resume_fade_pos = 0;
                } else {
                    break;
                }
            }

            if self.pcm_queue.len() < ch {
                self.drain_in_order_packets(decoder)?;
            }
            if self.pcm_queue.len() >= ch {
                while produced < requested_frames && self.pcm_queue.len() >= ch {
                    let base = produced * ch;
                    let fade_in_alpha = if self.resume_fade_pos < self.fade_frames {
                        let alpha = (self.resume_fade_pos + 1) as f32 / (self.fade_frames as f32);
                        self.resume_fade_pos += 1;
                        Some(alpha)
                    } else {
                        None
                    };
                    for c in 0..ch {
                        let raw = self.pcm_queue.pop_front().unwrap_or(0.0);
                        let smoothed = match fade_in_alpha {
                            Some(alpha) => self.resume_fade_start[c] * (1.0 - alpha) + raw * alpha,
                            None => raw,
                        };
                        dst[base + c] = smoothed;
                        self.last_output_frame[c] = smoothed;
                    }
                    produced += 1;
                }
                continue;
            }

            // The decoded PCM queue is exhausted.
            if self.in_sustained_underrun {
                if self.underrun_fade_pos < self.fade_frames {
                    self.underrun_fade_pos += 1;
                    let gain = 1.0 - (self.underrun_fade_pos as f32 / self.fade_frames as f32);
                    let base = produced * ch;
                    for c in 0..ch {
                        let value = self.underrun_fade_start[c] * gain;
                        dst[base + c] = value;
                        self.last_output_frame[c] = value;
                    }
                    produced += 1;
                    continue;
                }
                break;
            }

            let Some(exp) = self.expected_seq else {
                break;
            };
            let deadline_us = self.packet_deadline_us(exp);
            if now_us < deadline_us {
                // The packet has not reached its playout deadline: wait instead of synthesizing
                // PLC/advancing expected_seq early.
                break;
            }
            if self.consecutive_plc >= MAX_CONSECUTIVE_PLC {
                self.enter_sustained_underrun(now_us);
                continue;
            }
            self.conceal_or_advance_one(decoder, now_us)?;
            if self.pcm_queue.len() < ch {
                break;
            }
        }

        if produced * ch < dst.len() {
            for sample in &mut dst[produced * ch..] {
                *sample = 0.0;
            }
        }
        Ok(produced)
    }

    /// Resets/initializes the timeline and every buffer state of a stream (also resetting decoder
    /// history when a restart is confirmed).
    fn begin_stream<D: JitterPacketDecoder>(
        &mut self,
        raw_seq: u32,
        arrival_us: u64,
        decoder: &mut D,
        is_restart: bool,
    ) {
        if is_restart {
            self.stats.sequence_resets += 1;
            decoder.reset();
            // A stream restart fully clears the previous stream's last output level, so the fade-in
            // start point does not carry old stream audio samples.
            self.last_output_frame.fill(0.0);
        }
        let unwrapped = i64::from(raw_seq);
        self.anchor_raw_seq = Some(raw_seq);
        self.anchor_unwrapped = unwrapped;
        self.stream_anchor_seq = unwrapped;
        self.anchor_arrival_us = arrival_us;
        self.expected_seq = Some(unwrapped);
        self.target_frames = self.initial_target_frames;
        self.recompute_anchor_playout();
        self.reorder_map.clear();
        self.pcm_queue.clear();
        self.restart_probe = None;
        self.playing = false;
        self.in_sustained_underrun = false;
        self.consecutive_plc = 0;
        self.jitter_us = 0.0;
        self.last_jitter_arrival_us = None;
        self.last_jitter_seq = None;
        self.min_transit_us = i64::MAX;
        self.peak_transit_us = 0.0;
        self.last_packet_arrival_us = arrival_us;
        self.last_instability_us = arrival_us;
        self.last_shrink_us = arrival_us;
        self.legacy_now_us = None;
        self.underrun_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.underrun_fade_pos = self.fade_frames;
        self.resume_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.resume_fade_pos = self.fade_frames;
        self.default_frame_samples_per_ch = (self.sample_rate as usize * 10) / 1000;
        self.frame_duration_us = 10_000;
    }

    /// Recomputes the stream anchor's startup playout time from the current target delay
    /// (`anchor_arrival + target_delay`).
    fn recompute_anchor_playout(&mut self) {
        if self.anchor_raw_seq.is_some() {
            let target_us =
                (self.target_frames as u64).saturating_mul(1_000_000) / u64::from(self.sample_rate);
            self.anchor_playout_us = self.anchor_arrival_us.saturating_add(target_us);
        }
    }

    /// Computes the playout deadline of a given send sequence:
    /// `anchor_playout_us + (seq - anchor_seq) * frame_duration_us`.
    fn packet_deadline_us(&self, seq: i64) -> u64 {
        let delta = seq.saturating_sub(self.stream_anchor_seq).max(0) as u64;
        self.anchor_playout_us
            .saturating_add(delta.saturating_mul(self.frame_duration_us))
    }

    /// Updates the RFC 3550 EWMA arrival jitter, peak arrival delay and adaptive target delay.
    ///
    /// Expansion takes effect immediately (jitter peaks/late packets/underruns), while shrinking
    /// only happens by 1ms every 200ms after 500ms of sustained stability,
    /// so the target delay does not oscillate at the boundary causing repeated underruns/trims.
    fn update_jitter_and_target(&mut self, unwrapped: i64, arrival_us: u64, now_us: u64) {
        let seq_delta = unwrapped.saturating_sub(self.stream_anchor_seq).max(0);
        let sender_offset_us = seq_delta.saturating_mul(self.frame_duration_us as i64);
        let transit_us = (arrival_us as i64).saturating_sub(sender_offset_us);
        if self.min_transit_us == i64::MAX || transit_us < self.min_transit_us {
            self.min_transit_us = transit_us;
        }
        let delay_us = (transit_us - self.min_transit_us).max(0) as f64;
        self.peak_transit_us = (self.peak_transit_us - 1_000.0).max(0.0).max(delay_us);

        if let (Some(prev_arrival), Some(prev_seq)) =
            (self.last_jitter_arrival_us, self.last_jitter_seq)
            && unwrapped > prev_seq
        {
            let arrival_delta_us = arrival_us.saturating_sub(prev_arrival) as f64;
            let sender_delta_us = ((unwrapped - prev_seq) as f64) * (self.frame_duration_us as f64);
            let d = (arrival_delta_us - sender_delta_us).abs();
            self.jitter_us += (d - self.jitter_us) / 16.0;
        }
        if self.last_jitter_seq.is_none_or(|prev| unwrapped > prev) {
            self.last_jitter_seq = Some(unwrapped);
            self.last_jitter_arrival_us = Some(arrival_us);
        }

        let jitter_margin_us = (2.0 * self.jitter_us).max(self.peak_transit_us);
        let margin_frames =
            ((jitter_margin_us * f64::from(self.sample_rate)) / 1_000_000.0).ceil() as usize;
        let desired = (self.min_target_frames + margin_frames)
            .clamp(self.min_target_frames, self.max_target_frames);
        let old_target = self.target_frames;
        if desired > self.target_frames {
            self.target_frames = desired;
            self.last_instability_us = now_us;
        } else if self.target_frames > desired
            && now_us.saturating_sub(self.last_instability_us) >= STABLE_SHRINK_US
            && now_us.saturating_sub(self.last_shrink_us) >= SHRINK_INTERVAL_US
        {
            let step = ((self.sample_rate as usize) / 1000).max(1);
            self.target_frames = self.target_frames.saturating_sub(step).max(desired);
            self.last_shrink_us = now_us;
        }
        if self.target_frames != old_target {
            self.recompute_anchor_playout();
        }
    }

    /// Records one instability event (late packet/underrun/PLC), raising the target delay slightly
    /// at once and resetting the stability shrink timer.
    fn note_instability(&mut self, now_us: u64, extra_ms: usize) {
        self.last_instability_us = now_us;
        let extra_frames = (self.sample_rate as usize * extra_ms) / 1000;
        let raised = self
            .target_frames
            .saturating_add(extra_frames)
            .min(self.max_target_frames);
        if raised > self.target_frames {
            self.target_frames = raised;
            self.recompute_anchor_playout();
        }
    }

    /// Estimates the total per-channel frames available from decoded PCM frames plus packets
    /// pending decode in the reorder window.
    fn total_available_frames(&self) -> usize {
        let queued_pkt_frames: usize = self
            .reorder_map
            .values()
            .map(|p| (self.sample_rate as usize * usize::from(p.frame_ms)) / 1000)
            .sum();
        self.buffered_pcm_frames() + queued_pkt_frames
    }

    /// Decodes every consecutive `expected_seq` packet in the reorder window in turn and pushes it
    /// into `pcm_queue`.
    /// When a malformed packet fails to decode, PLC covers it and it is counted, never propagating
    /// an error to the caller to interrupt the whole audio stream.
    fn drain_in_order_packets<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        while let Some(exp) = self.expected_seq {
            let Some(pkt) = self.reorder_map.remove(&exp) else {
                break;
            };
            self.decode_scratch.clear();
            let decoded_ok = decoder
                .decode_packet(&pkt.payload, &mut self.decode_scratch)
                .is_ok()
                && !self.decode_scratch.is_empty();
            if decoded_ok {
                self.consecutive_plc = 0;
            } else {
                self.stats.decode_errors += 1;
                self.decode_scratch.clear();
                // When the PLC fallback for a malformed packet also fails, the decoder is reset and
                // equal-length silence filled,
                // keeping expected_seq and the playout timeline moving, so a single bad packet can
                // never stall the whole stream.
                if decoder
                    .decode_plc(self.default_frame_samples_per_ch, &mut self.decode_scratch)
                    .is_err()
                    || self.decode_scratch.is_empty()
                {
                    self.stats.decode_errors += 1;
                    decoder.reset();
                    self.decode_scratch.clear();
                    self.decode_scratch
                        .resize(self.default_frame_samples_per_ch * self.channels, 0.0);
                }
                self.stats.plc_concealed_frames += 1;
                self.consecutive_plc += 1;
            }
            self.pcm_queue.extend(self.decode_scratch.iter().copied());
            self.expected_seq = Some(exp + 1);
        }
        Ok(())
    }

    /// Runs one real FEC recovery or bounded native PLC concealment for the currently missing
    /// `expected_seq` at its deadline and advances the expected sequence.
    fn conceal_or_advance_one<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
        now_us: u64,
    ) -> Result<(), AppError> {
        let Some(exp) = self.expected_seq else {
            return Ok(());
        };
        self.decode_scratch.clear();
        let recovered_via_fec = if let Some(next_pkt) = self.reorder_map.get(&(exp + 1)) {
            self.fec_payload_scratch.clear();
            self.fec_payload_scratch
                .extend_from_slice(&next_pkt.payload);
            let samples_per_ch =
                ((self.sample_rate as usize) * usize::from(next_pkt.frame_ms) / 1000).max(1);
            match decoder.decode_inband_fec(
                &self.fec_payload_scratch,
                samples_per_ch,
                &mut self.decode_scratch,
            ) {
                Ok(recovered) => recovered,
                Err(_) => {
                    // Corrupted FEC data only counts as an error and falls back to PLC; it cannot
                    // stop later packets from playing.
                    self.stats.decode_errors += 1;
                    false
                }
            }
        } else {
            false
        };

        if recovered_via_fec && !self.decode_scratch.is_empty() {
            self.stats.fec_recovered_frames += 1;
            self.consecutive_plc = 0;
        } else {
            self.decode_scratch.clear();
            if decoder
                .decode_plc(self.default_frame_samples_per_ch, &mut self.decode_scratch)
                .is_err()
                || self.decode_scratch.is_empty()
            {
                self.stats.decode_errors += 1;
                decoder.reset();
                self.decode_scratch.clear();
                self.decode_scratch
                    .resize(self.default_frame_samples_per_ch * self.channels, 0.0);
            }
            self.stats.plc_concealed_frames += 1;
            self.consecutive_plc += 1;
            self.note_instability(now_us, 5);
        }

        self.pcm_queue.extend(self.decode_scratch.iter().copied());
        self.expected_seq = Some(exp + 1);
        Ok(())
    }

    /// Enters the sustained underrun state: stops generating PLC, fades linearly to silence over
    /// 5ms from the last output sample, and waits for later packets to fade back in.
    fn enter_sustained_underrun(&mut self, now_us: u64) {
        if self.in_sustained_underrun {
            return;
        }
        self.in_sustained_underrun = true;
        self.stats.sustained_underrun_events += 1;
        self.stats.underrun_events += 1;
        self.underrun_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.underrun_fade_pos = 0;
        self.resume_fade_pos = self.fade_frames;
        self.note_instability(now_us, 10);
    }

    /// When buffered samples exceed the adaptive cap, does a 5ms crossfade with the preallocated
    /// scratch and trims exactly `trim_frames` frames net.
    ///
    /// Correct trim semantics: linearly blend the head `A[0..fade]` with `B[trim..trim+fade]` after
    /// skipping `trim_frames`,
    /// delete `old[0..trim+fade]`, then put the blended `fade` frames back at the head; the final
    /// queue length = original length - trim_frames,
    /// fully fixing the old implementation's defect of draining `fade + trim_frames` and trimming
    /// an extra 5ms window.
    fn trim_overrun_with_crossfade(&mut self) {
        let pcm_frames = self.buffered_pcm_frames();
        let upper = self.upper_trim_frames();
        if pcm_frames <= upper {
            return;
        }
        let fade = self.fade_frames;
        if pcm_frames <= fade {
            return;
        }
        let desired_drop = pcm_frames.saturating_sub(self.target_frames);
        let max_drop = pcm_frames.saturating_sub(fade);
        let trim_frames = desired_drop.min(max_drop);
        if trim_frames == 0 {
            return;
        }

        let ch = self.channels;
        let denom = (fade + 1) as f32;
        for f in 0..fade {
            let alpha = ((f + 1) as f32) / denom;
            let a_base = f * ch;
            let b_base = (trim_frames + f) * ch;
            for c in 0..ch {
                let sample_a = self.pcm_queue[a_base + c];
                let sample_b = self.pcm_queue[b_base + c];
                self.trim_scratch[f * ch + c] = sample_a * (1.0 - alpha) + sample_b * alpha;
            }
        }

        self.pcm_queue.drain(..(trim_frames + fade) * ch);
        for f in (0..fade).rev() {
            for c in (0..ch).rev() {
                self.pcm_queue.push_front(self.trim_scratch[f * ch + c]);
            }
        }
        self.stats.overrun_trim_events += 1;
    }
}
