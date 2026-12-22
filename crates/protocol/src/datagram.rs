//! Compact binary codec for Plane 1 ultra-low-latency QUIC datagrams: mouse movement, real Opus
//! bidirectional audio and telemetry RTT/encode time probes.
//!
//! @author kongweiguang

use crate::{error::ProtocolError, frame::MAX_DATAGRAM_BYTES};

const TAG_MOUSE_MOVE: u8 = 0x01;
const TAG_MOUSE_RELATIVE: u8 = 0x02;
const TAG_OPUS_AUDIO: u8 = 0x03;
const TAG_TELEMETRY_PING: u8 = 0x04;
const TAG_TELEMETRY_PONG: u8 = 0x05;
const TAG_MIC_AUDIO: u8 = 0x06;

/// Plane 1 ultra-low-latency QUIC datagram wire packet: carries coalesced mouse moves, relative
/// game deltas, real Opus audio and RTT/frame time probes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DatagramPacket {
    MouseMove {
        seq: u32,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    },
    MouseRelative {
        seq: u32,
        dx: i16,
        dy: i16,
    },
    OpusAudio {
        seq: u32,
        timestamp_us: u64,
        channels: u8,
        frame_ms: u8,
        payload: Vec<u8>,
    },
    TelemetryPing {
        seq: u64,
        client_ts_us: u64,
    },
    /// v3 telemetry response packet: besides the RTT timestamps, also piggybacks the host's latest
    /// per-frame encode time `host_encode_us` as a fallback to refresh the HUD `ms frm.`.
    TelemetryPong {
        seq: u64,
        client_ts_us: u64,
        host_rx_us: u64,
        host_encode_us: u32,
    },
    /// Low-latency microphone audio packet captured on the viewer (with AEC3 echo cancellation +
    /// real Opus encoding) and pushed to the host.
    MicAudio {
        seq: u32,
        timestamp_us: u64,
        channels: u8,
        frame_ms: u8,
        payload: Vec<u8>,
    },
}

impl DatagramPacket {
    /// Writes the datagram into a reusable buffer in fixed-length compact big-endian binary,
    /// avoiding extra allocations for high-frequency audio and mouse moves.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ProtocolError> {
        out.clear();
        match self {
            Self::MouseMove {
                seq,
                display_id,
                x_norm,
                y_norm,
            } => {
                out.reserve(11);
                out.push(TAG_MOUSE_MOVE);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&display_id.to_be_bytes());
                out.extend_from_slice(&x_norm.to_be_bytes());
                out.extend_from_slice(&y_norm.to_be_bytes());
            }
            Self::MouseRelative { seq, dx, dy } => {
                out.reserve(9);
                out.push(TAG_MOUSE_RELATIVE);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&dx.to_be_bytes());
                out.extend_from_slice(&dy.to_be_bytes());
            }
            Self::OpusAudio {
                seq,
                timestamp_us,
                channels,
                frame_ms,
                payload,
            } => {
                encode_audio_datagram(
                    out,
                    TAG_OPUS_AUDIO,
                    *seq,
                    *timestamp_us,
                    *channels,
                    *frame_ms,
                    payload,
                )?;
            }
            Self::TelemetryPing { seq, client_ts_us } => {
                out.reserve(17);
                out.push(TAG_TELEMETRY_PING);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&client_ts_us.to_be_bytes());
            }
            Self::TelemetryPong {
                seq,
                client_ts_us,
                host_rx_us,
                host_encode_us,
            } => {
                out.reserve(29);
                out.push(TAG_TELEMETRY_PONG);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&client_ts_us.to_be_bytes());
                out.extend_from_slice(&host_rx_us.to_be_bytes());
                out.extend_from_slice(&host_encode_us.to_be_bytes());
            }
            Self::MicAudio {
                seq,
                timestamp_us,
                channels,
                frame_ms,
                payload,
            } => {
                encode_audio_datagram(
                    out,
                    TAG_MIC_AUDIO,
                    *seq,
                    *timestamp_us,
                    *channels,
                    *frame_ms,
                    payload,
                )?;
            }
        }
        Ok(())
    }

    /// Convenience encoding into a new byte vector, for tests and non-extreme hot paths.
    pub fn to_bytes(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut out = Vec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// Parses a single QUIC datagram byte slice, strictly validating packet length, tag and audio
    /// payload bounds.
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.is_empty() {
            return Err(ProtocolError::BufferTooShort {
                expected: 1,
                actual: 0,
            });
        }
        if bytes.len() > MAX_DATAGRAM_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: MAX_DATAGRAM_BYTES,
                actual: bytes.len(),
            });
        }
        match bytes[0] {
            TAG_MOUSE_MOVE => {
                require_exact_len(bytes, 11)?;
                Ok(Self::MouseMove {
                    seq: u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes")),
                    display_id: u16::from_be_bytes(bytes[5..7].try_into().expect("2 bytes")),
                    x_norm: u16::from_be_bytes(bytes[7..9].try_into().expect("2 bytes")),
                    y_norm: u16::from_be_bytes(bytes[9..11].try_into().expect("2 bytes")),
                })
            }
            TAG_MOUSE_RELATIVE => {
                require_exact_len(bytes, 9)?;
                Ok(Self::MouseRelative {
                    seq: u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes")),
                    dx: i16::from_be_bytes(bytes[5..7].try_into().expect("2 bytes")),
                    dy: i16::from_be_bytes(bytes[7..9].try_into().expect("2 bytes")),
                })
            }
            TAG_OPUS_AUDIO => {
                let (seq, timestamp_us, channels, frame_ms, payload) =
                    decode_audio_datagram(bytes)?;
                Ok(Self::OpusAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                })
            }
            TAG_TELEMETRY_PING => {
                require_exact_len(bytes, 17)?;
                Ok(Self::TelemetryPing {
                    seq: u64::from_be_bytes(bytes[1..9].try_into().expect("8 bytes")),
                    client_ts_us: u64::from_be_bytes(bytes[9..17].try_into().expect("8 bytes")),
                })
            }
            TAG_TELEMETRY_PONG => {
                require_exact_len(bytes, 29)?;
                Ok(Self::TelemetryPong {
                    seq: u64::from_be_bytes(bytes[1..9].try_into().expect("8 bytes")),
                    client_ts_us: u64::from_be_bytes(bytes[9..17].try_into().expect("8 bytes")),
                    host_rx_us: u64::from_be_bytes(bytes[17..25].try_into().expect("8 bytes")),
                    host_encode_us: u32::from_be_bytes(bytes[25..29].try_into().expect("4 bytes")),
                })
            }
            TAG_MIC_AUDIO => {
                let (seq, timestamp_us, channels, frame_ms, payload) =
                    decode_audio_datagram(bytes)?;
                Ok(Self::MicAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                })
            }
            unknown => Err(ProtocolError::InvalidTag {
                kind: "datagram",
                tag: unknown,
            }),
        }
    }
}

/// Encodes a system audio or microphone audio datagram into a reusable buffer, sharing the channel
/// and frame length checks (multiples of 2.5ms plus the standard 5/10/20/40/60ms).
fn encode_audio_datagram(
    out: &mut Vec<u8>,
    tag: u8,
    seq: u32,
    timestamp_us: u64,
    channels: u8,
    frame_ms: u8,
    payload: &[u8],
) -> Result<(), ProtocolError> {
    if channels == 0 || channels > 8 {
        return Err(ProtocolError::InvalidPayload {
            reason: "The audio channel count must be between 1 and 8".to_owned(),
        });
    }
    if !matches!(frame_ms, 5 | 10 | 20 | 40 | 60) {
        return Err(ProtocolError::InvalidPayload {
            reason: "Only 5/10/20/40/60ms audio frame durations are supported".to_owned(),
        });
    }
    let total_len = 17 + payload.len();
    if total_len > MAX_DATAGRAM_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_DATAGRAM_BYTES,
            actual: total_len,
        });
    }
    let payload_len = u16::try_from(payload.len()).map_err(|_| ProtocolError::PayloadTooLarge {
        max: MAX_DATAGRAM_BYTES,
        actual: total_len,
    })?;
    out.reserve(total_len);
    out.push(tag);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&timestamp_us.to_be_bytes());
    out.push(channels);
    out.push(frame_ms);
    out.extend_from_slice(&payload_len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// Decodes a system audio or microphone audio datagram, strictly validating header length,
/// channels, frame length and exact payload bounds.
fn decode_audio_datagram(bytes: &[u8]) -> Result<(u32, u64, u8, u8, Vec<u8>), ProtocolError> {
    if bytes.len() < 17 {
        return Err(ProtocolError::BufferTooShort {
            expected: 17,
            actual: bytes.len(),
        });
    }
    let seq = u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes"));
    let timestamp_us = u64::from_be_bytes(bytes[5..13].try_into().expect("8 bytes"));
    let channels = bytes[13];
    let frame_ms = bytes[14];
    let payload_len = u16::from_be_bytes(bytes[15..17].try_into().expect("2 bytes")) as usize;
    if channels == 0 || channels > 8 {
        return Err(ProtocolError::InvalidPayload {
            reason: "The audio channel count must be between 1 and 8".to_owned(),
        });
    }
    if !matches!(frame_ms, 5 | 10 | 20 | 40 | 60) {
        return Err(ProtocolError::InvalidPayload {
            reason: "Only 5/10/20/40/60ms audio frame durations are supported".to_owned(),
        });
    }
    require_exact_len(bytes, 17 + payload_len)?;
    Ok((seq, timestamp_us, channels, frame_ms, bytes[17..].to_vec()))
}

/// Enforces the exact length of a fixed-length datagram, so trailing garbage bytes cannot hide
/// protocol errors.
fn require_exact_len(bytes: &[u8], expected: usize) -> Result<(), ProtocolError> {
    if bytes.len() < expected {
        return Err(ProtocolError::BufferTooShort {
            expected,
            actual: bytes.len(),
        });
    }
    if bytes.len() > expected {
        return Err(ProtocolError::InvalidPayload {
            reason: format!(
                "The datagram contains extra trailing bytes: expected {expected}, actual {}",
                bytes.len()
            ),
        });
    }
    Ok(())
}
