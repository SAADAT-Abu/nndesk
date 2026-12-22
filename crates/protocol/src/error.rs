//! Wire protocol codec error types, guarding against truncated packets, illegal tags, unknown flag
//! bits and oversized payloads.
//!
//! @author kongweiguang

use thiserror::Error;

/// NNDesk wire protocol codec errors.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum ProtocolError {
    /// The input buffer is too short to parse the fixed header or payload.
    #[error("Protocol buffer too short: need at least {expected} bytes, got {actual} bytes")]
    BufferTooShort { expected: usize, actual: usize },

    /// The frame header declares a length above the safety cap; memory is not allocated, preventing
    /// OOM DoS.
    #[error("Protocol payload too large: limit {max} bytes, got {actual} bytes")]
    PayloadTooLarge { max: usize, actual: usize },

    /// Encountered an unknown packet type tag or unknown codec enum value.
    #[error("Unknown protocol tag: {kind}={tag:#04x}")]
    InvalidTag { kind: &'static str, tag: u8 },

    /// The frame header contains reserved flag bits not defined by the current protocol version.
    #[error("Contains undefined reserved flag bits: {bits:#04x}")]
    InvalidFlags { bits: u8 },

    /// Incompatible protocol major version.
    #[error("Incompatible protocol version: expected {expected}, got {actual}")]
    UnsupportedVersion { expected: u16, actual: u16 },

    /// A field inside the payload violates a consistency constraint (e.g. cursor pixel bytes do not
    /// match width and height).
    #[error("Invalid protocol payload field: {reason}")]
    InvalidPayload { reason: String },

    /// `postcard` serialization or deserialization failed.
    #[error("Structured protocol encoding/decoding failed: {0}")]
    Codec(String),
}
