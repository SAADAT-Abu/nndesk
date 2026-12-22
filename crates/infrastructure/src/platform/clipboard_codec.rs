//! Clipboard text/image coding, adaptive compression of `>4MiB` large images, lossless chunk
//! reassembly and canonical BLAKE3 content digests (the anti-loopback state machine is in
//! clipboard_suppressor).
//!
//! Design points:
//! - regular control frames are limited to `MAX_CLIPBOARD_CONTROL_BYTES (3.8 MiB < 4 MiB)`, and 4K
//!   desktop screenshots first try
//!   `CompressionType::Best + FilterType::Adaptive` lossless high compression through
//!   `encode_rgba_to_png_fitting_budget`,
//!   scaling down proportionally and progressively when still over the limit, ending the old defect
//!   of large >4MiB images failing and dropping the clipboard;
//! - it also provides the lossless chunking protocol `ClipboardImageChunk` +
//!   `ClipboardChunkAssembler` (supporting chunked transfer of original images up to `32 MiB` with
//!   BLAKE3 verification).
//!
//! @author kongweiguang

use std::{collections::BTreeMap, io::Cursor};

use image::{
    DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits, RgbaImage,
    codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder},
    imageops::FilterType as ResizeFilter,
};
use nndesk_application::ports::system::ClipboardPayload;
use serde::{Deserialize, Serialize};

use crate::error::InfraError;

/// Upper bound of the fixed wrapping overhead inside a serialized `ControlMessage::ClipboardUpdate`
/// frame apart from the content itself:
/// the 4-byte big-endian length prefix + the `postcard` enum discriminant + the `ClipboardPayload`
/// discriminant and string/byte length headers.
/// 64 bytes leaves enough headroom, so "net content budget + wrapping" never exceeds the 4 MiB wire
/// frame cap.
pub const CLIPBOARD_CONTROL_FRAME_OVERHEAD_BYTES: usize = 64;

/// Net byte budget of the clipboard payload within a single Plane 0 control frame
/// (the 4 MiB wire cap, from the same source as `nndesk_protocol::MAX_CONTROL_FRAME_BYTES`).
///
/// Design: early on the content itself was allowed up to the full 4 MiB, so text/PNG of exactly 4
/// MiB would exceed the frame cap through the extra length prefix and
/// `postcard` header after serialization, making the async send always fail and the poll pump
/// wrongly exit as on a fatal error. Here the
/// wrapping overhead is subtracted at the source, so "a payload passing this cap check can always
/// be encoded into a single frame".
pub const MAX_CLIPBOARD_PAYLOAD_BYTES: usize =
    4 * 1024 * 1024 - CLIPBOARD_CONTROL_FRAME_OVERHEAD_BYTES;
/// Single-packet PNG safe budget (about 3.85 MiB) after reserving headroom for the outer
/// `ControlMessage` length and enum header.
pub const SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES: usize = 3_850 * 1024;
/// Maximum total bytes of a lossless clipboard PNG allowed in chunked mode (32 MiB).
pub const MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Default chunk size of a single large clipboard image chunk (1 MiB).
pub const DEFAULT_CLIPBOARD_IMAGE_CHUNK_BYTES: usize = 1024 * 1024;

const MAX_CLIPBOARD_IMAGE_EDGE: u32 = 8192;
const MAX_CLIPBOARD_IMAGE_PIXELS: usize = 33_554_432;
const TEXT_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:text:v1:";
const IMAGE_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:rgba:v1:";

/// Normalizes text line endings on any platform to Unix `LF` (`\n`).
pub fn normalize_clipboard_line_endings(text: &str) -> String {
    if !text.as_bytes().contains(&b'\r') {
        return text.to_owned();
    }
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(ch);
        }
    }
    normalized
}

/// Returns whether a clipboard payload can be safely encoded into a single
/// `ControlMessage::ClipboardUpdate` control frame.
///
/// Design constraint: the send side (poll pump / pre-paste sync) must check the budget with it
/// before queuing, logging a structured warning when over the limit and
/// keeping the poll task alive, rather than letting an async framing failure break the whole sync
/// chain.
pub fn clipboard_payload_fits_control_frame(payload: &ClipboardPayload) -> bool {
    let len = match payload {
        ClipboardPayload::Text(text) => text.len(),
        ClipboardPayload::ImagePng(png) => png.len(),
    };
    len <= MAX_CLIPBOARD_PAYLOAD_BYTES
}

/// Runs cross-platform normalization on a clipboard payload.
pub fn normalize_clipboard_payload(payload: ClipboardPayload) -> ClipboardPayload {
    match payload {
        ClipboardPayload::Text(text) => {
            ClipboardPayload::Text(normalize_clipboard_line_endings(&text))
        }
        ClipboardPayload::ImagePng(png) => ClipboardPayload::ImagePng(png),
    }
}

/// Computes the canonical `blake3` content digest of a clipboard payload.
pub fn canonical_clipboard_digest(payload: &ClipboardPayload) -> Result<blake3::Hash, InfraError> {
    let mut hasher = blake3::Hasher::new();
    match payload {
        ClipboardPayload::Text(text) => {
            if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                return Err(InfraError::Clipboard {
                    reason: "Clipboard text exceeds the maximum allowed length".to_owned(),
                });
            }
            let normalized = normalize_clipboard_line_endings(text);
            hasher.update(TEXT_DIGEST_DOMAIN);
            hasher.update(normalized.as_bytes());
        }
        ClipboardPayload::ImagePng(png) => {
            let (width, height, rgba) = decode_png_to_rgba(png)?;
            hasher.update(IMAGE_DIGEST_DOMAIN);
            hasher.update(&width.to_le_bytes());
            hasher.update(&height.to_le_bytes());
            hasher.update(&rgba);
        }
    }
    Ok(hasher.finalize())
}

/// Encodes an RGBA8 pixel buffer into a standard PNG byte stream.
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, InfraError> {
    encode_rgba_with_compression(
        width,
        height,
        rgba,
        CompressionType::Default,
        PngFilterType::Adaptive,
    )
}

/// Encodes a high resolution (such as 4K) RGBA8 image that may exceed 4 MiB and adaptively
/// compresses it within the target byte budget `max_bytes`:
/// 1. first runs standard lossless PNG encoding;
/// 2. if over the limit, uses `CompressionType::Best + PngFilterType::Adaptive` maximum lossless
///    compression;
/// 3. if a high-noise photo is still over the limit, scales it down progressively with high quality
///    in steps of `0.85` (at most 5 rounds), keeping the remote clipboard reliably usable.
pub fn encode_rgba_to_png_fitting_budget(
    width: u32,
    height: u32,
    rgba: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, InfraError> {
    let budget = max_bytes.max(16 * 1024);
    let fast_png = encode_rgba_to_png(width, height, rgba)?;
    if fast_png.len() <= budget {
        return Ok(fast_png);
    }

    let best_lossless = encode_rgba_with_compression(
        width,
        height,
        rgba,
        CompressionType::Best,
        PngFilterType::Adaptive,
    )?;
    if best_lossless.len() <= budget {
        return Ok(best_lossless);
    }

    let base_img =
        RgbaImage::from_raw(width, height, rgba.to_vec()).ok_or_else(|| InfraError::Clipboard {
            reason: "Failed to build the RGBA image matrix".to_owned(),
        })?;
    let mut dyn_img = DynamicImage::ImageRgba8(base_img);
    let mut cur_w = width;
    let mut cur_h = height;

    for _ in 0..6 {
        cur_w = ((u64::from(cur_w) * 82) / 100).max(64) as u32;
        cur_h = ((u64::from(cur_h) * 82) / 100).max(64) as u32;
        dyn_img = dyn_img.resize_exact(cur_w, cur_h, ResizeFilter::Triangle);
        let scaled_rgba = dyn_img.to_rgba8();
        let candidate = encode_rgba_with_compression(
            scaled_rgba.width(),
            scaled_rgba.height(),
            scaled_rgba.as_raw(),
            CompressionType::Best,
            PngFilterType::Adaptive,
        )?;
        if candidate.len() <= budget {
            return Ok(candidate);
        }
    }

    Err(InfraError::Clipboard {
        reason: format!(
            "The oversized clipboard image still exceeds the single-packet limit of {budget} bytes after multi-level compression"
        ),
    })
}

fn encode_rgba_with_compression(
    width: u32,
    height: u32,
    rgba: &[u8],
    compression: CompressionType,
    filter: PngFilterType,
) -> Result<Vec<u8>, InfraError> {
    validate_image_dimensions(width, height)?;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| InfraError::Clipboard {
            reason: "Clipboard image size calculation overflowed".to_owned(),
        })?;
    if rgba.len() != expected {
        return Err(InfraError::Clipboard {
            reason: format!(
                "RGBA buffer length mismatch: expected {expected} bytes, actual {} bytes",
                rgba.len()
            ),
        });
    }

    let mut out = Cursor::new(Vec::new());
    let encoder = PngEncoder::new_with_quality(&mut out, compression, filter);
    encoder
        .write_image(rgba, width, height, ExtendedColorType::Rgba8)
        .map_err(|err| InfraError::Clipboard {
            reason: format!("Failed to encode the clipboard PNG image: {err}"),
        })?;
    Ok(out.into_inner())
}

/// Decodes a PNG byte stream into `(width, height, rgba8)`, injecting `Limits` before decoding to
/// defend against decompression bombs.
pub fn decode_png_to_rgba(png: &[u8]) -> Result<(u32, u32, Vec<u8>), InfraError> {
    if png.is_empty() || png.len() > MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES {
        return Err(InfraError::Clipboard {
            reason: format!(
                "Invalid clipboard PNG length ({} bytes, allowed 1..={MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES})",
                png.len()
            ),
        });
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_CLIPBOARD_IMAGE_EDGE);
    limits.max_image_height = Some(MAX_CLIPBOARD_IMAGE_EDGE);
    limits.max_alloc = Some((MAX_CLIPBOARD_IMAGE_PIXELS as u64) * 4);

    let mut header_reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    header_reader.limits(limits.clone());
    let (width, height) = header_reader
        .into_dimensions()
        .map_err(|err| InfraError::Clipboard {
            reason: format!("Failed to read the clipboard PNG header size: {err}"),
        })?;
    validate_image_dimensions(width, height)?;

    let mut decoder = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    decoder.limits(limits);
    let decoded = decoder.decode().map_err(|err| InfraError::Clipboard {
        reason: format!("Failed to decode the clipboard PNG image: {err}"),
    })?;
    let actual_w = decoded.width();
    let actual_h = decoded.height();
    validate_image_dimensions(actual_w, actual_h)?;
    Ok((actual_w, actual_h, decoded.into_rgba8().into_raw()))
}

fn validate_image_dimensions(width: u32, height: u32) -> Result<(), InfraError> {
    if width == 0 || height == 0 {
        return Err(InfraError::Clipboard {
            reason: "Clipboard image width and height cannot be 0".to_owned(),
        });
    }
    if width > MAX_CLIPBOARD_IMAGE_EDGE || height > MAX_CLIPBOARD_IMAGE_EDGE {
        return Err(InfraError::Clipboard {
            reason: format!(
                "Clipboard image size {width}x{height} exceeds the per-side limit {MAX_CLIPBOARD_IMAGE_EDGE}"
            ),
        });
    }
    let total_pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| InfraError::Clipboard {
            reason: "Clipboard image total pixel count overflowed".to_owned(),
        })?;
    if total_pixels > MAX_CLIPBOARD_IMAGE_PIXELS {
        return Err(InfraError::Clipboard {
            reason: format!(
                "Clipboard image total pixels {total_pixels} exceed the safety limit {MAX_CLIPBOARD_IMAGE_PIXELS}"
            ),
        });
    }
    Ok(())
}

/// Description of a chunk of a lossless `>4MiB` large clipboard image.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClipboardImageChunk {
    pub transfer_id: u64,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub total_bytes: u32,
    pub expected_blake3: [u8; 32],
    pub data: Vec<u8>,
}

/// Splits any large image PNG byte stream `<= 32 MiB` into a list of chunks with a fixed cap, with
/// a full BLAKE3 integrity digest attached.
pub fn split_clipboard_image_chunks(
    transfer_id: u64,
    png_bytes: &[u8],
    chunk_size: usize,
) -> Result<Vec<ClipboardImageChunk>, InfraError> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES {
        return Err(InfraError::Clipboard {
            reason: format!(
                "Invalid length of the clipboard image to chunk ({} bytes, limit {MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES})",
                png_bytes.len()
            ),
        });
    }
    let step = chunk_size.clamp(4096, SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES);
    let expected_blake3 = *blake3::hash(png_bytes).as_bytes();
    let total_bytes = png_bytes.len() as u32;
    let raw_slices: Vec<&[u8]> = png_bytes.chunks(step).collect();
    let total_chunks = raw_slices.len() as u32;

    Ok(raw_slices
        .into_iter()
        .enumerate()
        .map(|(idx, slice)| ClipboardImageChunk {
            transfer_id,
            chunk_index: idx as u32,
            total_chunks,
            total_bytes,
            expected_blake3,
            data: slice.to_vec(),
        })
        .collect())
}

/// Receiver-side large clipboard image chunk reassembler: supports dedup of out-of-order arrivals,
/// a total byte boundary gate and full BLAKE3 verification.
#[derive(Default)]
pub struct ClipboardChunkAssembler {
    active_transfer_id: Option<u64>,
    total_chunks: u32,
    total_bytes: u32,
    expected_blake3: [u8; 32],
    parts: BTreeMap<u32, Vec<u8>>,
    accumulated_bytes: usize,
}

impl ClipboardChunkAssembler {
    /// Builds an empty chunk reassembler.
    pub fn new() -> Self {
        Self::default()
    }

    /// Pushes one chunk; returns `Ok(None)` until all have arrived, and the complete PNG byte
    /// stream once all are in and pass the BLAKE3 check.
    pub fn push_chunk(
        &mut self,
        chunk: ClipboardImageChunk,
    ) -> Result<Option<Vec<u8>>, InfraError> {
        if chunk.total_chunks == 0
            || chunk.chunk_index >= chunk.total_chunks
            || chunk.total_bytes == 0
            || (chunk.total_bytes as usize) > MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES
        {
            return Err(InfraError::Clipboard {
                reason: "Clipboard image chunk header metadata out of bounds".to_owned(),
            });
        }

        if self.active_transfer_id != Some(chunk.transfer_id) {
            self.active_transfer_id = Some(chunk.transfer_id);
            self.total_chunks = chunk.total_chunks;
            self.total_bytes = chunk.total_bytes;
            self.expected_blake3 = chunk.expected_blake3;
            self.parts.clear();
            self.accumulated_bytes = 0;
        } else if self.total_chunks != chunk.total_chunks
            || self.total_bytes != chunk.total_bytes
            || self.expected_blake3 != chunk.expected_blake3
        {
            return Err(InfraError::Clipboard {
                reason: "Clipboard chunk metadata for the same transfer_id is inconsistent"
                    .to_owned(),
            });
        }

        if let std::collections::btree_map::Entry::Vacant(slot) =
            self.parts.entry(chunk.chunk_index)
        {
            let next_total = self.accumulated_bytes.saturating_add(chunk.data.len());
            if next_total > chunk.total_bytes as usize {
                self.parts.clear();
                self.active_transfer_id = None;
                return Err(InfraError::Clipboard {
                    reason: "Clipboard image chunks exceed the declared total length".to_owned(),
                });
            }
            self.accumulated_bytes = next_total;
            slot.insert(chunk.data);
        }

        if self.parts.len() < self.total_chunks as usize {
            return Ok(None);
        }

        let mut assembled = Vec::with_capacity(self.total_bytes as usize);
        for part in self.parts.values() {
            assembled.extend_from_slice(part);
        }
        self.parts.clear();
        self.active_transfer_id = None;
        self.accumulated_bytes = 0;

        if assembled.len() != self.total_bytes as usize {
            return Err(InfraError::Clipboard {
                reason: "The reassembled clipboard image byte count does not match the declared total length".to_owned(),
            });
        }
        if blake3::hash(&assembled).as_bytes() != &self.expected_blake3 {
            return Err(InfraError::Clipboard {
                reason: "The reassembled clipboard image failed the BLAKE3 integrity check"
                    .to_owned(),
            });
        }
        Ok(Some(assembled))
    }
}
