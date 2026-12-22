//! Forward-compatible tolerant decoding of Plane 0 control frames: reuses
//! `nndesk-protocol::try_decode_control_frame_tolerant`
//! to recognize and safely skip unknown `ControlMessage` variants appended by newer peers, while
//! keeping the frame length cap and errors for corrupted known variants.
//!
//! @author kongweiguang

use nndesk_application::AppError;
use nndesk_protocol::{
    ControlMessage, MAX_CONTROL_MESSAGE_DISCRIMINANT, ProtocolError,
    try_decode_control_frame_tolerant,
};

const LENGTH_PREFIX_BYTES: usize = 4;

/// Result of tolerant control frame decoding.
#[derive(Debug)]
pub enum ControlFrameDecode {
    /// A control message known locally was decoded successfully.
    Known(ControlMessage),
    /// The peer sent an extension variant unknown to this local version (carrying its
    /// discriminant); the caller should log a `warn!`, skip it and read the next frame.
    UnknownVariant(u32),
}

/// Encodes an unsigned varint (LEB128) by `postcard` rules, for tests to build unknown
/// high-discriminant extension frames.
pub fn encode_varint_u32(mut value: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

/// Decodes a `postcard` varint `u32`; returns `None` when the input is incomplete or longer than 5
/// bytes.
pub fn decode_varint_u32(bytes: &[u8]) -> Option<u32> {
    let mut value: u64 = 0;
    for (index, byte) in bytes.iter().take(5).enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return u32::try_from(value).ok();
        }
    }
    None
}

/// Returns the total number of `ControlMessage` variants known to the local protocol version
/// (`0..=MAX_CONTROL_MESSAGE_DISCRIMINANT`).
pub const fn known_control_variant_count() -> u32 {
    MAX_CONTROL_MESSAGE_DISCRIMINANT + 1
}

/// Tolerantly decodes one complete `[4B length prefix][postcard payload]` control frame:
/// - known variants return `Known(msg)` normally;
/// - newer extension variants with discriminant `> MAX_CONTROL_MESSAGE_DISCRIMINANT` return
///   `UnknownVariant(tag)`;
/// - malformed known variant fields, trailing garbage or insufficient length keep the original
///   protocol error disconnect semantics.
pub fn decode_control_frame_tolerant(framed: &[u8]) -> Result<ControlFrameDecode, AppError> {
    match try_decode_control_frame_tolerant(framed)? {
        Some((Some(message), consumed)) if consumed == framed.len() => {
            Ok(ControlFrameDecode::Known(message))
        }
        Some((None, consumed)) if consumed == framed.len() => {
            let tag = framed
                .get(LENGTH_PREFIX_BYTES..)
                .and_then(decode_varint_u32)
                .unwrap_or(known_control_variant_count());
            Ok(ControlFrameDecode::UnknownVariant(tag))
        }
        Some((_, consumed)) => Err(AppError::Protocol(ProtocolError::InvalidPayload {
            reason: format!(
                "The control frame has extra trailing bytes: consumed {consumed}, total length {}",
                framed.len()
            ),
        })),
        None => Err(AppError::Protocol(ProtocolError::BufferTooShort {
            expected: LENGTH_PREFIX_BYTES,
            actual: framed.len(),
        })),
    }
}
