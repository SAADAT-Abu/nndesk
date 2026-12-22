//! Cursor presentation negotiation and state sync wire types: per-stream binding isolates the
//! epoch, shape and normalized position.
//!
//! @author kongweiguang

use nndesk_domain::{CursorCaptureMode, CursorFallbackReason, CursorMode, CursorPresentation};
use serde::{Deserialize, Serialize};

/// Cap on a cursor bitmap's side length, so malformed payloads cannot inflate memory and render
/// textures.
pub const MAX_CURSOR_DIMENSION: u16 = 256;
/// Maximum RGBA32 cursor payload bytes (256 × 256 × 4).
pub const MAX_CURSOR_RGBA_BYTES: usize = 256 * 256 * 4;

/// Media stream the cursor belongs to plus its continuous binding generation, so old state cannot
/// pollute a new stream after a display switch or rebind.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorStreamScope {
    Display {
        display_id: u16,
        binding_generation: u64,
    },
    AppWindow {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
    },
}

/// Host cursor capture/presentation migration notice; the viewer must wait until the given video
/// frame is presented before switching.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorPresentationUpdate {
    pub stream: CursorStreamScope,
    pub epoch: u64,
    pub requested_mode: CursorMode,
    pub capture_mode: CursorCaptureMode,
    pub effective_mode: CursorPresentation,
    pub effective_from_frame_seq: u64,
    pub fallback_reason: Option<CursorFallbackReason>,
}

/// Separately transmitted RGBA32 cursor shape and hotspot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorBitmap {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba_pixels: Vec<u8>,
}

impl CursorBitmap {
    /// Validates side length, hotspot and exact RGBA byte count, rejecting out-of-bounds rendering
    /// and malformed oversized textures.
    pub fn validate(&self) -> Result<(), String> {
        if self.width == 0
            || self.height == 0
            || self.width > MAX_CURSOR_DIMENSION
            || self.height > MAX_CURSOR_DIMENSION
        {
            return Err(format!(
                "The cursor edge must be within 1..={MAX_CURSOR_DIMENSION}: {}x{}",
                self.width, self.height
            ));
        }
        if self.hotspot_x >= self.width || self.hotspot_y >= self.height {
            return Err("The cursor hotspot is outside the bitmap bounds".to_owned());
        }
        let expected = usize::from(self.width) * usize::from(self.height) * 4;
        if self.rgba_pixels.len() != expected {
            return Err(format!(
                "Cursor RGBA pixel length mismatch: expected {expected}, actual {}",
                self.rgba_pixels.len()
            ));
        }
        Ok(())
    }
}

/// Cursor position, visibility and optional shape delta within one stream and one epoch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorStateUpdate {
    pub stream: CursorStreamScope,
    pub epoch: u64,
    pub sequence: u64,
    pub visible: bool,
    pub x_norm: u16,
    pub y_norm: u16,
    pub shape_id: u64,
    pub shape: Option<CursorBitmap>,
}

impl CursorStateUpdate {
    /// The shape is only validated when a new bitmap is carried; position-only deltas do not resend
    /// pixels.
    pub fn validate(&self) -> Result<(), String> {
        match &self.shape {
            Some(shape) => shape.validate(),
            None => Ok(()),
        }
    }
}
