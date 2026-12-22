//! Ultra-low-latency real Opus codec engine based on pure Rust `opus1` (an equivalent port of RFC
//! 6716 / libopus 1.6.1):
//! - fixed sample rate of `48_000 Hz` and a standard frame length of `10 ms` (`480` samples per
//!   channel);
//! - system stereo uses `Application::Audio` (music/system sound quality first), and microphone
//!   voice uses `Application::Voip`
//!   (SILK/Hybrid in-band LBRR FEC actually takes effect); DTX is off so system music/ambient
//!   sound/voice tails are not chopped by gating into a warble;
//! - system stereo defaults to `112 kbps` (`96~128 kbps`), and microphone mono defaults to
//!   `56 kbps` (`48~64 kbps`);
//! - the decoder honestly distinguishes real in-band LBRR FEC (checking the TOC and LBRR flag
//!   first) from native PLC, never silently miscounting a CELT-only
//!   `decode_fec` fallback as FEC recovery.
//!
//! @author kongweiguang

use std::num::NonZeroU32;

use nndesk_application::AppError;
use opus1::{Application, Bitrate, Channels, InbandFec, OpusDecoder, OpusEncoder, SampleRate};

use crate::audio::STREAM_AUDIO_SAMPLE_RATE;
use crate::audio::jitter_buffer::JitterPacketDecoder;
#[cfg(feature = "desktop")]
use crate::audio::{decode_pcm16_le_to_f32, samples_per_frame};

/// Real Opus ultra-low-latency standard frame length (10 ms = 480 samples/ch @ 48kHz).
pub const OPUS_AUDIO_FRAME_MS: u8 = 10;
/// Per-channel sample points of a single 10ms Opus frame at 48kHz.
pub const OPUS_FRAME_SAMPLES_PER_CHANNEL: usize = 480;
/// Recommended bitrate floor for system stereo audio (96 kbps).
pub const OPUS_STEREO_MIN_BITRATE_BPS: u32 = 96_000;
/// Default bitrate for system stereo audio (112 kbps, balancing music detail with an ultra-small
/// packet size of ~140B/packet).
pub const OPUS_STEREO_DEFAULT_BITRATE_BPS: u32 = 112_000;
/// Recommended bitrate cap for system stereo audio (128 kbps).
pub const OPUS_STEREO_MAX_BITRATE_BPS: u32 = 128_000;
/// Recommended bitrate floor for microphone mono voice (48 kbps).
pub const OPUS_MONO_MIN_BITRATE_BPS: u32 = 48_000;
/// Default bitrate for microphone mono voice (56 kbps, only ~70B/packet on average).
pub const OPUS_MONO_DEFAULT_BITRATE_BPS: u32 = 56_000;
/// Recommended bitrate cap for microphone mono voice (64 kbps).
pub const OPUS_MONO_MAX_BITRATE_BPS: u32 = 64_000;
/// Maximum encode buffer for a single 10ms compressed Opus frame (far smaller than the 1200B QUIC
/// datagram MTU).
pub const MAX_OPUS_PACKET_BYTES: usize = 640;
/// Maximum per-channel sample capacity of a single frame the decoder supports (compatible with
/// 2.5ms ~ 20ms frame lengths, 20ms @ 48kHz = 960).
const MAX_DECODE_SAMPLES_PER_CH: usize = 960;

/// Real Opus ultra-low-latency audio encoder.
pub struct OpusAudioEncoder {
    inner: Box<OpusEncoder>,
    channels: u8,
    bitrate_bps: u32,
    application: Application,
    clean_pcm_scratch: Vec<f32>,
    packet_scratch: [u8; MAX_OPUS_PACKET_BYTES],
}

impl OpusAudioEncoder {
    /// Creates the host's system audio stereo encoder (`Application::Audio`, 48kHz, 2ch, 112kbps,
    /// in-band FEC, DTX off).
    ///
    /// Trade-off: system audio contains music/video/notification sounds and voice tails, so
    /// `Application::Audio` keeps full quality,
    /// and DTX is disabled so silence detection does not chop quiet sounds/tails into intermittent
    /// frames that warble at the far end.
    pub fn new_system_stereo() -> Result<Self, AppError> {
        Self::new_with_options(
            2,
            OPUS_STEREO_DEFAULT_BITRATE_BPS,
            Application::Audio,
            10,
            false,
        )
    }

    /// Creates the viewer's microphone mono encoder (`Application::Voip`, 48kHz, 1ch, 56kbps,
    /// in-band FEC, DTX off).
    ///
    /// Only voice mode through SILK/Hybrid can carry real low-bitrate LBRR redundant copies in
    /// later packets;
    /// DTX is disabled so speech pauses/tails are not cut off by gating and sound choppy.
    pub fn new_microphone_mono() -> Result<Self, AppError> {
        Self::new_with_options(
            1,
            OPUS_MONO_DEFAULT_BITRATE_BPS,
            Application::Voip,
            15,
            false,
        )
    }

    /// Creates a 48kHz Opus encoder with the given channels, bitrate and application mode
    /// (compatible with existing calls, DTX off by default).
    pub fn new_with_application(
        channels: u8,
        bitrate_bps: u32,
        application: Application,
        expected_loss_perc: u8,
    ) -> Result<Self, AppError> {
        Self::new_with_options(
            channels,
            bitrate_bps,
            application,
            expected_loss_perc,
            false,
        )
    }

    /// Creates a 48kHz Opus encoder with the given channels, bitrate, application mode, expected
    /// loss rate and DTX switch.
    pub fn new_with_options(
        channels: u8,
        bitrate_bps: u32,
        application: Application,
        expected_loss_perc: u8,
        dtx: bool,
    ) -> Result<Self, AppError> {
        let opus_ch = parse_opus_channels(channels)?;
        let clamped_bps = clamp_bitrate_for_channels(channels, bitrate_bps);
        // Puts the large encoder state directly on the heap, preventing deep call stack overflow.
        let mut inner = Box::new(
            OpusEncoder::new(SampleRate::Hz48000, opus_ch, application).map_err(|err| {
                AppError::Media(format!("Failed to initialize OpusEncoder: {err}"))
            })?,
        );
        let nz_bps = NonZeroU32::new(clamped_bps).unwrap_or(NonZeroU32::MIN);
        inner.set_bitrate(Bitrate::BitsPerSecond(nz_bps));
        inner.set_inband_fec(InbandFec::On);
        inner.set_dtx(dtx);
        inner
            .set_packet_loss_perc(expected_loss_perc.min(100))
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to set the expected Opus packet loss: {err}"
                ))
            })?;

        Ok(Self {
            inner,
            channels,
            bitrate_bps: clamped_bps,
            application,
            clean_pcm_scratch: Vec::with_capacity(
                OPUS_FRAME_SAMPLES_PER_CHANNEL * usize::from(channels),
            ),
            packet_scratch: [0u8; MAX_OPUS_PACKET_BYTES],
        })
    }

    /// Returns the current encoding channel count (`1` or `2`).
    pub const fn channels(&self) -> u8 {
        self.channels
    }

    /// Returns the currently effective target bitrate (bps).
    pub const fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    /// Returns the currently configured Opus application mode.
    pub const fn application(&self) -> Application {
        self.application
    }

    /// Returns whether in-band FEC is on.
    pub fn is_inband_fec_enabled(&self) -> bool {
        self.inner.inband_fec() != InbandFec::Off
    }

    /// Returns whether Opus DTX (discontinuous transmission) is on.
    pub fn is_dtx_enabled(&self) -> bool {
        self.inner.dtx()
    }

    /// Hot adjusts the target encoding bitrate dynamically (stereo clamped automatically to
    /// `96~128 kbps`, mono to `48~64 kbps`).
    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) {
        let clamped = clamp_bitrate_for_channels(self.channels, bitrate_bps);
        if let Some(nz) = NonZeroU32::new(clamped) {
            self.inner.set_bitrate(Bitrate::BitsPerSecond(nz));
            self.bitrate_bps = clamped;
        }
    }

    /// Encodes one 10ms frame (480 samples per channel) of interleaved `f32` PCM into a compact
    /// Opus byte packet in `out`.
    pub fn encode_10ms_frame(
        &mut self,
        pcm_f32: &[f32],
        out: &mut Vec<u8>,
    ) -> Result<(), AppError> {
        let expected_len = OPUS_FRAME_SAMPLES_PER_CHANNEL * usize::from(self.channels);
        if pcm_f32.len() != expected_len {
            return Err(AppError::Media(format!(
                "Opus 10ms encoding requires {} interleaved samples (ch={}), got {}",
                expected_len,
                self.channels,
                pcm_f32.len()
            )));
        }

        self.clean_pcm_scratch.clear();
        self.clean_pcm_scratch.extend(pcm_f32.iter().map(|&s| {
            if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        }));

        let encoded_len = self
            .inner
            .encode(
                &self.clean_pcm_scratch,
                OPUS_FRAME_SAMPLES_PER_CHANNEL,
                &mut self.packet_scratch,
            )
            .map_err(|err| AppError::Media(format!("Opus frame encoding failed: {err}")))?;
        if encoded_len == 0 || encoded_len > MAX_OPUS_PACKET_BYTES {
            return Err(AppError::Media(format!(
                "Abnormal Opus 10ms encoding output length: {encoded_len} bytes"
            )));
        }
        let packet = &self.packet_scratch[..encoded_len];
        // Checks that the actual frame duration declared by the encoded TOC is really 10ms (480
        // samples/ch @ 48kHz), so frame length mismatches cannot accumulate timeline drift.
        let declared_samples =
            opus1::packet::nb_samples(packet, SampleRate::Hz48000).map_err(|err| {
                AppError::Media(format!(
                    "Invalid Opus encoded packet TOC frame length: {err}"
                ))
            })?;
        if declared_samples != OPUS_FRAME_SAMPLES_PER_CHANNEL {
            return Err(AppError::Media(format!(
                "The Opus 10ms encoded packet declares a frame length of {declared_samples} samples/ch, expected {OPUS_FRAME_SAMPLES_PER_CHANNEL}"
            )));
        }

        out.clear();
        out.extend_from_slice(packet);
        Ok(())
    }
}

/// Real Opus ultra-low-latency audio decoder (supporting adaptive mono/stereo unpacking, in-band
/// FEC error recovery and native PLC interpolation).
pub struct OpusAudioDecoder {
    inner: Box<OpusDecoder>,
    channels: u8,
    pcm_scratch: Vec<f32>,
}

impl OpusAudioDecoder {
    /// Creates a 48kHz Opus decoder with the given output channel count (`1` or `2`).
    pub fn new(channels: u8) -> Result<Self, AppError> {
        let opus_ch = parse_opus_channels(channels)?;
        let inner = Box::new(
            OpusDecoder::new(SampleRate::Hz48000, opus_ch).map_err(|err| {
                AppError::Media(format!("Failed to initialize OpusDecoder: {err}"))
            })?,
        );
        Ok(Self {
            inner,
            channels,
            pcm_scratch: vec![0.0; MAX_DECODE_SAMPLES_PER_CH * usize::from(channels)],
        })
    }

    /// Returns the decoder's output channel count.
    pub const fn channels(&self) -> u8 {
        self.channels
    }

    /// Decodes one normally arrived Opus payload, writing the limited interleaved `f32` samples
    /// into `out` and returning the decoded samples per channel.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<usize, AppError> {
        if packet.is_empty() {
            return Err(AppError::Media(
                "Normal decoding does not accept empty Opus packets (call decode_plc for packet loss)".to_owned(),
            ));
        }
        let ch = usize::from(self.channels);
        let decoded_per_ch = self
            .inner
            .decode(packet, MAX_DECODE_SAMPLES_PER_CH, &mut self.pcm_scratch)
            .map_err(|err| AppError::Media(format!("Opus decoding failed: {err}")))?;
        copy_clamped_samples(&self.pcm_scratch[..decoded_per_ch * ch], out);
        Ok(decoded_per_ch)
    }

    /// Resets the decoder's internal history state (called on stream restart/sequence reset, so old
    /// stream audio and prediction state do not leak into the new stream).
    pub fn reset(&mut self) {
        self.inner.reset_state();
    }

    /// Checks whether a given Opus packet really carries an in-band LBRR FEC redundant copy.
    ///
    /// Design constraint: `opus1::packet::has_lbrr` returns `false` directly for CELT-only packets;
    /// only packets returning `true` may call `decode_fec`, otherwise libopus silently degrades
    /// into PLC,
    /// making the statistics misreport synthesized PLC as real FEC recovery.
    pub fn packet_has_inband_fec(packet: &[u8]) -> bool {
        !packet.is_empty() && opus1::packet::has_lbrr(packet).unwrap_or(false)
    }

    /// Recovers `frame_samples_per_ch` frames of audio into `out` using the in-band FEC data of the
    /// packet immediately after the lost one (`seq + 1`).
    ///
    /// If the later packet does not actually carry LBRR FEC redundancy (such as CELT-only packets),
    /// returns `Ok(0)` without calling `decode_fec`,
    /// leaving the jitter buffer to fall back honestly to PLC and count it separately.
    pub fn decode_fec(
        &mut self,
        next_packet: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<usize, AppError> {
        if !Self::packet_has_inband_fec(next_packet) {
            out.clear();
            return Ok(0);
        }
        let target = normalize_opus_plc_frame_size(frame_samples_per_ch);
        let ch = usize::from(self.channels);
        let decoded_per_ch = self
            .inner
            .decode_fec(next_packet, target, &mut self.pcm_scratch[..target * ch])
            .map_err(|err| AppError::Media(format!("Opus in-band FEC recovery failed: {err}")))?;
        copy_clamped_samples(&self.pcm_scratch[..decoded_per_ch * ch], out);
        Ok(decoded_per_ch)
    }

    /// Calls libopus native PLC (passing an empty packet `&[]`) to synthesize
    /// `frame_samples_per_ch` frames of smooth loss concealment waveform into `out`.
    pub fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<usize, AppError> {
        let target = normalize_opus_plc_frame_size(frame_samples_per_ch);
        let ch = usize::from(self.channels);
        let decoded_per_ch = self
            .inner
            .decode(&[], target, &mut self.pcm_scratch[..target * ch])
            .map_err(|err| {
                AppError::Media(format!(
                    "Opus PLC packet loss concealment synthesis failed: {err}"
                ))
            })?;
        copy_clamped_samples(&self.pcm_scratch[..decoded_per_ch * ch], out);
        Ok(decoded_per_ch)
    }
}

impl JitterPacketDecoder for OpusAudioDecoder {
    fn validate_packet_duration(&self, payload: &[u8], frame_ms: u8) -> Result<(), AppError> {
        let expected = (STREAM_AUDIO_SAMPLE_RATE as usize * usize::from(frame_ms) / 1000).max(1);
        let actual = opus1::packet::nb_samples(payload, SampleRate::Hz48000).map_err(|err| {
            AppError::Media(format!("Failed to parse the Opus TOC duration: {err}"))
        })?;
        if actual != expected {
            return Err(AppError::Media(format!(
                "The Opus TOC duration {actual} samples/ch does not match the wire frame_ms={frame_ms} (expected {expected})"
            )));
        }
        Ok(())
    }

    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        let _ = self.decode(payload, out)?;
        Ok(())
    }

    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        if next_payload.is_empty() {
            return Ok(false);
        }
        let n = self.decode_fec(next_payload, frame_samples_per_ch, out)?;
        Ok(n > 0)
    }

    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        let _ = Self::decode_plc(self, frame_samples_per_ch, out)?;
        Ok(())
    }

    fn reset(&mut self) {
        OpusAudioDecoder::reset(self);
    }
}

/// Adaptive payload decoder of the player: the main path decodes real Opus with FEC/PLC, while
/// staying compatible with fixed-length raw PCM16 frames injected directly by local unit tests.
#[cfg(feature = "desktop")]
pub(crate) struct PlayerPacketDecoder {
    opus: OpusAudioDecoder,
    pcm_mono_scratch: Vec<f32>,
}

#[cfg(feature = "desktop")]
impl PlayerPacketDecoder {
    /// Creates a player decoder with output fixed to 48kHz stereo (mono `MicAudio` Opus packets are
    /// upmixed natively to stereo by `opus1`).
    pub fn new_stereo() -> Result<Self, AppError> {
        Ok(Self {
            opus: OpusAudioDecoder::new(2)?,
            pcm_mono_scratch: Vec::new(),
        })
    }
}

#[cfg(feature = "desktop")]
impl JitterPacketDecoder for PlayerPacketDecoder {
    fn validate_packet_duration(&self, payload: &[u8], frame_ms: u8) -> Result<(), AppError> {
        let legacy_5ms_stereo_bytes =
            samples_per_frame(STREAM_AUDIO_SAMPLE_RATE, 2, 5) * std::mem::size_of::<i16>();
        if frame_ms == 5 && payload.len() == legacy_5ms_stereo_bytes {
            return Ok(());
        }
        self.opus.validate_packet_duration(payload, frame_ms)
    }

    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        // Unpacks as raw PCM16 only when the payload byte count exactly equals a 5ms 48kHz raw
        // PCM16 test frame (960B stereo);
        // real 10ms Opus packets are only 60~200B and never hit this unit test compatibility branch
        // by mistake.
        let legacy_5ms_stereo_bytes =
            samples_per_frame(STREAM_AUDIO_SAMPLE_RATE, 2, 5) * std::mem::size_of::<i16>();
        if payload.len() == legacy_5ms_stereo_bytes {
            decode_pcm16_le_to_f32(payload, 1.0, out)?;
            return Ok(());
        }
        let _ = self.opus.decode(payload, out)?;
        let _ = &self.pcm_mono_scratch;
        Ok(())
    }

    fn decode_inband_fec(
        &mut self,
        next_payload: &[u8],
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        let legacy_5ms_stereo_bytes =
            samples_per_frame(STREAM_AUDIO_SAMPLE_RATE, 2, 5) * std::mem::size_of::<i16>();
        if next_payload.is_empty() || next_payload.len() == legacy_5ms_stereo_bytes {
            return Ok(false);
        }
        self.opus
            .decode_inband_fec(next_payload, frame_samples_per_ch, out)
    }

    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        let _ = self.opus.decode_plc(frame_samples_per_ch, out)?;
        Ok(())
    }

    fn reset(&mut self) {
        self.opus.reset();
    }
}

/// Validates and maps the channel count to `opus1::Channels`.
fn parse_opus_channels(channels: u8) -> Result<Channels, AppError> {
    match channels {
        1 => Ok(Channels::Mono),
        2 => Ok(Channels::Stereo),
        other => Err(AppError::Media(format!(
            "Opus only supports mono (1) or stereo (2), got channels={other}"
        ))),
    }
}

/// Clamps the bitrate to the engineering range for the channel layout (mono `48~64 kbps`, stereo
/// `96~128 kbps`).
const fn clamp_bitrate_for_channels(channels: u8, bitrate_bps: u32) -> u32 {
    if channels == 1 {
        if bitrate_bps < OPUS_MONO_MIN_BITRATE_BPS {
            OPUS_MONO_MIN_BITRATE_BPS
        } else if bitrate_bps > OPUS_MONO_MAX_BITRATE_BPS {
            OPUS_MONO_MAX_BITRATE_BPS
        } else {
            bitrate_bps
        }
    } else if bitrate_bps < OPUS_STEREO_MIN_BITRATE_BPS {
        OPUS_STEREO_MIN_BITRATE_BPS
    } else if bitrate_bps > OPUS_STEREO_MAX_BITRATE_BPS {
        OPUS_STEREO_MAX_BITRATE_BPS
    } else {
        bitrate_bps
    }
}

/// Aligns any requested frame length to a whole multiple of the 2.5ms (120 samples @ 48kHz) allowed
/// by libopus PLC (preferring 480 = 10ms).
const fn normalize_opus_plc_frame_size(frame_samples_per_ch: usize) -> usize {
    match frame_samples_per_ch {
        0..=180 => 120,
        181..=360 => 240,
        361..=720 => 480,
        _ => 960,
    }
}

/// Soft-limits decoded float samples to `[-1.0, 1.0]` and writes them into `out`.
fn copy_clamped_samples(src: &[f32], out: &mut Vec<f32>) {
    out.clear();
    out.reserve(src.len());
    for &s in src {
        out.push(if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        });
    }
}
