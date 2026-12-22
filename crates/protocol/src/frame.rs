//! Hot-path fixed-length binary video frame header and end-to-end codec time calculation (zero
//! serde overhead, zero heap allocation when parsing).
//!
//! @author kongweiguang

use nndesk_domain::VideoCodecKind;

use crate::error::ProtocolError;

/// NNDesk QUIC TLS 1.3 ALPN identifier.
pub const PROTOCOL_ALPN: &[u8] = b"nndesk/1";
/// Standalone apps never fall back to the desktop protocol; older hosts refuse at the TLS layer.
pub const APP_PROTOCOL_ALPN: &[u8] = b"nndesk-app/1";
/// Current protocol major version: v3 adds real Opus capability separation, real monitor models and
/// system DPI, multiple virtual display slots and multi-display window subscriptions,
/// the 28-byte video frame header with per-frame encode time, and the contract for up to 5 named
/// persistent terminal sessions.
/// Because `postcard` is positional and v2 raw PCM16 was mislabelled `supports_opus_audio = true`,
/// the version was bumped to v3 explicitly to stop mixed old/new connections from blasting white
/// noise.
pub const PROTOCOL_VERSION: u16 = 3;
/// Fixed header size of the video uni-stream (28 bytes big-endian, including a 4-byte encode time
/// in microseconds).
pub const VIDEO_FRAME_HEADER_SIZE: usize = 28;
/// Cap on a single encoded video frame payload (32 MiB), so a malicious length field cannot cause
/// unbounded allocation on the receiver.
pub const MAX_VIDEO_PAYLOAD_BYTES: u32 = 32 * 1024 * 1024;
/// Safe payload cap for a single QUIC datagram (1200 bytes), compatible with typical network path
/// MTUs.
pub const MAX_DATAGRAM_BYTES: usize = 1200;

const VALID_FRAME_FLAGS_MASK: u8 = FrameFlags::KEY_FRAME
    | FrameFlags::HDR10
    | FrameFlags::CHROMA_444
    | FrameFlags::END_OF_ACCESS_UNIT
    | FrameFlags::STILL_KEEPALIVE;

/// Video frame flag bitmask, supporting combined keyframe, HDR10, 4:4:4, end-of-access-unit and
/// static keepalive pulse markers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct FrameFlags(u8);

impl FrameFlags {
    pub const NONE: u8 = 0;
    pub const KEY_FRAME: u8 = 1 << 0;
    pub const HDR10: u8 = 1 << 1;
    pub const CHROMA_444: u8 = 1 << 2;
    pub const END_OF_ACCESS_UNIT: u8 = 1 << 3;
    /// Marker for low-size keepalive repeated P-frames at 1-2fps while the picture is static,
    /// telling ABR to hold `IdleHold` instead of blindly raising the bitrate.
    pub const STILL_KEEPALIVE: u8 = 1 << 4;

    /// Builds a flag set from a raw byte, strictly rejecting bad packets with undefined reserved
    /// bits.
    pub fn from_bits(bits: u8) -> Result<Self, ProtocolError> {
        if bits & !VALID_FRAME_FLAGS_MASK != 0 {
            return Err(ProtocolError::InvalidFlags { bits });
        }
        Ok(Self(bits))
    }

    /// Returns the empty flag set.
    pub const fn empty() -> Self {
        Self(Self::NONE)
    }

    /// Returns the raw byte bitmap.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Combines one or more defined flag bits.
    pub const fn with(self, flag: u8) -> Self {
        Self(self.0 | (flag & VALID_FRAME_FLAGS_MASK))
    }

    /// Returns whether the current frame is an IDR keyframe.
    pub const fn is_key_frame(self) -> bool {
        (self.0 & Self::KEY_FRAME) != 0
    }

    /// Returns whether the current frame carries 10-bit HDR10 color.
    pub const fn is_hdr10(self) -> bool {
        (self.0 & Self::HDR10) != 0
    }

    /// Returns whether the current frame uses YUV 4:4:4 true color encoding.
    pub const fn is_chroma_444(self) -> bool {
        (self.0 & Self::CHROMA_444) != 0
    }

    /// Returns whether the current packet ends a complete access unit.
    pub const fn is_end_of_access_unit(self) -> bool {
        (self.0 & Self::END_OF_ACCESS_UNIT) != 0
    }

    /// Returns whether the current frame is a low-size keepalive repeat during a static picture.
    pub const fn is_still_keepalive(self) -> bool {
        (self.0 & Self::STILL_KEEPALIVE) != 0
    }
}

/// Single-byte wire codec identifier, decoupling external wire numbering from the domain enum's
/// declaration order.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum WireVideoCodec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

impl WireVideoCodec {
    /// Parses a single-byte wire code into a strongly typed codec, rejecting unknown values.
    pub fn from_byte(byte: u8) -> Result<Self, ProtocolError> {
        match byte {
            1 => Ok(Self::H264),
            2 => Ok(Self::Hevc),
            3 => Ok(Self::Av1),
            other => Err(ProtocolError::InvalidTag {
                kind: "video_codec",
                tag: other,
            }),
        }
    }

    /// Converts to the domain layer `VideoCodecKind`.
    pub const fn into_domain(self) -> VideoCodecKind {
        match self {
            Self::H264 => VideoCodecKind::H264,
            Self::Hevc => VideoCodecKind::Hevc,
            Self::Av1 => VideoCodecKind::Av1,
        }
    }

    /// Maps the domain layer `VideoCodecKind` to its stable wire byte.
    pub const fn from_domain(kind: VideoCodecKind) -> Self {
        match kind {
            VideoCodecKind::H264 => Self::H264,
            VideoCodecKind::Hevc => Self::Hevc,
            VideoCodecKind::Av1 => Self::Av1,
        }
    }
}

/// Fixed 28-byte big-endian header of the video uni-stream, encoded with zero heap allocation on
/// the hot path, carrying the remote encode time per frame to compute the real `ms frm.`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoFrameHeader {
    pub frame_seq: u64,
    pub capture_timestamp_us: u64,
    pub display_id: u16,
    pub codec: u8,
    pub flags: u8,
    pub payload_len: u32,
    /// Host per-frame encode time (microseconds); added to the local decode time it gives the real
    /// `frame_delay_ms`, unaffected by clock skew between machines.
    pub encode_time_us: u32,
}

impl VideoFrameHeader {
    /// Builds a video frame header from strongly typed fields (default `encode_time_us = 0`,
    /// injectable via the chained `with_encode_time_us`).
    pub const fn new(
        frame_seq: u64,
        capture_timestamp_us: u64,
        display_id: u16,
        codec: WireVideoCodec,
        flags: FrameFlags,
        payload_len: u32,
    ) -> Self {
        Self {
            frame_seq,
            capture_timestamp_us,
            display_id,
            codec: codec as u8,
            flags: flags.bits(),
            payload_len,
            encode_time_us: 0,
        }
    }

    /// Chains in the host's per-frame encode time in microseconds, for the viewer HUD to compute
    /// end-to-end `ms frm.`.
    pub const fn with_encode_time_us(mut self, encode_time_us: u32) -> Self {
        self.encode_time_us = encode_time_us;
        self
    }

    /// Validates the header's codec type, flag bits and payload length cap; the sender and receiver
    /// share the same invariant.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        WireVideoCodec::from_byte(self.codec)?;
        FrameFlags::from_bits(self.flags)?;
        if self.payload_len > MAX_VIDEO_PAYLOAD_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: MAX_VIDEO_PAYLOAD_BYTES as usize,
                actual: self.payload_len as usize,
            });
        }
        Ok(())
    }

    /// Returns the strongly typed video codec.
    pub fn codec_kind(&self) -> Result<VideoCodecKind, ProtocolError> {
        Ok(WireVideoCodec::from_byte(self.codec)?.into_domain())
    }

    /// Returns the strongly typed frame flags.
    pub fn frame_flags(&self) -> Result<FrameFlags, ProtocolError> {
        FrameFlags::from_bits(self.flags)
    }

    /// Writes the 28-byte header big-endian into a caller-provided fixed-length array, with no heap
    /// allocation.
    pub fn encode_into(
        &self,
        dst: &mut [u8; VIDEO_FRAME_HEADER_SIZE],
    ) -> Result<(), ProtocolError> {
        self.validate()?;
        dst[0..8].copy_from_slice(&self.frame_seq.to_be_bytes());
        dst[8..16].copy_from_slice(&self.capture_timestamp_us.to_be_bytes());
        dst[16..18].copy_from_slice(&self.display_id.to_be_bytes());
        dst[18] = self.codec;
        dst[19] = self.flags;
        dst[20..24].copy_from_slice(&self.payload_len.to_be_bytes());
        dst[24..28].copy_from_slice(&self.encode_time_us.to_be_bytes());
        Ok(())
    }

    /// Encodes into a 28-byte array on the stack, ready to submit to QUIC `write_all`.
    pub fn to_bytes(&self) -> Result<[u8; VIDEO_FRAME_HEADER_SIZE], ProtocolError> {
        let mut buf = [0u8; VIDEO_FRAME_HEADER_SIZE];
        self.encode_into(&mut buf)?;
        Ok(buf)
    }

    /// Parses a video frame header from the first 28 bytes of any byte slice without allocation and
    /// validates every constraint.
    pub fn decode(src: &[u8]) -> Result<Self, ProtocolError> {
        if src.len() < VIDEO_FRAME_HEADER_SIZE {
            return Err(ProtocolError::BufferTooShort {
                expected: VIDEO_FRAME_HEADER_SIZE,
                actual: src.len(),
            });
        }
        let header = Self {
            frame_seq: u64::from_be_bytes(src[0..8].try_into().expect("8-byte slice")),
            capture_timestamp_us: u64::from_be_bytes(src[8..16].try_into().expect("8-byte slice")),
            display_id: u16::from_be_bytes(src[16..18].try_into().expect("2-byte slice")),
            codec: src[18],
            flags: src[19],
            payload_len: u32::from_be_bytes(src[20..24].try_into().expect("4-byte slice")),
            encode_time_us: u32::from_be_bytes(src[24..28].try_into().expect("4-byte slice")),
        };
        header.validate()?;
        Ok(header)
    }
}

/// Computes the real frame processing time `frame_delay_ms` (`ms frm.`) from the remote per-frame
/// encode time and the local decode time (both in microseconds).
pub fn compute_frame_delay_ms(encode_time_us: u32, decode_time_us: u32) -> f32 {
    (u64::from(encode_time_us).saturating_add(u64::from(decode_time_us)) as f32) / 1_000.0
}
