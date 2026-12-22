//! Color space conversion from high bit depth 10-bit `P010` (SIMD `yuvutils-rs::p010_to_bgra`) and
//! 4:4:4 `AYUV` (`[V, U, Y, A]`)
//! to render-side `BGRA8`, strictly checking size, stride and buffer bounds to avoid color casts
//! and out-of-bounds reads.
//!
//! @author kongweiguang

use nndesk_application::AppError;
use yuvutils_rs::{YuvBiPlanarImage, YuvConversionMode, p010_to_bgra};

use crate::color::layout::{ColorSpace, validate_bgra_stride};

/// 10-bit semi-planar `P010` frame layout (2 bytes per sample, little-endian, high-bit aligned: a
/// `Y` plane + a half-height interleaved `UV` plane).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct P010Layout {
    pub width: u32,
    pub height: u32,
    pub y_stride_bytes: u32,
    pub uv_stride_bytes: u32,
    pub y_len: usize,
    pub uv_len: usize,
    pub total_len: usize,
}

impl P010Layout {
    /// Builds a compact `P010` layout without extra row padding (requiring positive even width and
    /// height).
    pub fn packed(width: u32, height: u32) -> Result<Self, AppError> {
        let row_bytes = width
            .checked_mul(2)
            .ok_or_else(|| AppError::Media("P010 row byte width overflowed".to_owned()))?;
        Self::with_byte_strides(width, height, row_bytes, row_bytes)
    }

    /// Builds a `P010` layout with a custom byte row stride, strictly checking even alignment and
    /// no multiplication overflow.
    pub fn with_byte_strides(
        width: u32,
        height: u32,
        y_stride_bytes: u32,
        uv_stride_bytes: u32,
    ) -> Result<Self, AppError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(AppError::Media(format!(
                "P010 requires a positive even resolution, actual {width}x{height}"
            )));
        }
        let min_row_bytes = width
            .checked_mul(2)
            .ok_or_else(|| AppError::Media("P010 row byte width overflowed".to_owned()))?;
        if y_stride_bytes < min_row_bytes
            || uv_stride_bytes < min_row_bytes
            || !y_stride_bytes.is_multiple_of(2)
            || !uv_stride_bytes.is_multiple_of(2)
        {
            return Err(AppError::Media(format!(
                "Invalid P010 stride: y_stride={y_stride_bytes}, uv_stride={uv_stride_bytes}, min={min_row_bytes}"
            )));
        }
        let y_len = (y_stride_bytes as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| AppError::Media("P010 Y plane byte length overflowed".to_owned()))?;
        let uv_len = (uv_stride_bytes as usize)
            .checked_mul((height / 2) as usize)
            .ok_or_else(|| AppError::Media("P010 UV plane byte length overflowed".to_owned()))?;
        let total_len = y_len
            .checked_add(uv_len)
            .ok_or_else(|| AppError::Media("P010 total byte length overflowed".to_owned()))?;
        Ok(Self {
            width,
            height,
            y_stride_bytes,
            uv_stride_bytes,
            y_len,
            uv_len,
            total_len,
        })
    }
}

/// Packed 4:4:4 `AYUV` frame layout (4 bytes per pixel `[V, U, Y, A]`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AyuvLayout {
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub total_len: usize,
}

impl AyuvLayout {
    /// Builds an `AYUV` layout with a custom byte row stride and checks the bounds.
    pub fn with_stride(width: u32, height: u32, stride_bytes: u32) -> Result<Self, AppError> {
        if width == 0 || height == 0 {
            return Err(AppError::Media(format!(
                "AYUV requires a positive resolution, actual {width}x{height}"
            )));
        }
        let min_row = width
            .checked_mul(4)
            .ok_or_else(|| AppError::Media("AYUV row byte count overflowed".to_owned()))?;
        if stride_bytes < min_row {
            return Err(AppError::Media(format!(
                "AYUV stride {stride_bytes} is smaller than the minimum row width {min_row}"
            )));
        }
        let total_len = (stride_bytes as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| AppError::Media("AYUV total byte count overflowed".to_owned()))?;
        Ok(Self {
            width,
            height,
            stride_bytes,
            total_len,
        })
    }
}

/// Converts contiguously stored 10-bit `P010` (little-endian, high-bit aligned) into `BGRA8`
/// through SIMD `p010_to_bgra`,
/// reusing `u16_scratch` to avoid repeated per-frame heap allocation.
pub fn p010_to_bgra_into(
    p010_bytes: &[u8],
    layout: P010Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    u16_scratch: &mut Vec<u16>,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if p010_bytes.len() < layout.total_len {
        return Err(AppError::Media(format!(
            "The P010 buffer is too short: actual={}, expected>={}",
            p010_bytes.len(),
            layout.total_len
        )));
    }
    let dst_len = validate_bgra_stride(layout.width, layout.height, bgra_stride)?;
    dst_bgra.resize(dst_len, 0);

    let w = layout.width as usize;
    let h = layout.height as usize;
    let uv_h = h / 2;
    let compact_y_elems = w * h;
    let compact_uv_elems = w * uv_h;
    u16_scratch.clear();
    u16_scratch.reserve(compact_y_elems + compact_uv_elems);

    let y_row_bytes = w * 2;
    let y_stride = layout.y_stride_bytes as usize;
    for row in 0..h {
        let row_slice = &p010_bytes[row * y_stride..row * y_stride + y_row_bytes];
        let (chunks, _) = row_slice.as_chunks::<2>();
        u16_scratch.extend(chunks.iter().map(|c| u16::from_le_bytes(*c)));
    }

    let uv_base = &p010_bytes[layout.y_len..];
    let uv_stride = layout.uv_stride_bytes as usize;
    for row in 0..uv_h {
        let row_slice = &uv_base[row * uv_stride..row * uv_stride + y_row_bytes];
        let (chunks, _) = row_slice.as_chunks::<2>();
        u16_scratch.extend(chunks.iter().map(|c| u16::from_le_bytes(*c)));
    }

    let (y_u16, uv_u16) = u16_scratch.split_at(compact_y_elems);
    let image = YuvBiPlanarImage {
        y_plane: y_u16,
        y_stride: layout.width,
        uv_plane: uv_u16,
        uv_stride: layout.width,
        width: layout.width,
        height: layout.height,
    };
    let (matrix, range) = color_space.to_yuvutils();
    p010_to_bgra(
        &image,
        dst_bgra,
        bgra_stride,
        range,
        matrix,
        YuvConversionMode::Balanced,
    )
    .map_err(|err| AppError::Media(format!("P010 -> BGRA color conversion failed: {err}")))
}

/// Converts packed 4:4:4 `AYUV` (`[V, U, Y, A]` per pixel) losslessly into `BGRA8` with the inverse
/// matrix of the given `ColorSpace`
/// (BT.709 / BT.601, Limited / Full).
pub fn ayuv_to_bgra_into(
    ayuv_bytes: &[u8],
    layout: AyuvLayout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    let min_src_len = (layout.height as usize)
        .saturating_sub(1)
        .checked_mul(layout.stride_bytes as usize)
        .and_then(|v| v.checked_add((layout.width as usize) * 4))
        .ok_or_else(|| AppError::Media("AYUV source length calculation overflowed".to_owned()))?;
    if ayuv_bytes.len() < min_src_len {
        return Err(AppError::Media(format!(
            "The AYUV buffer is too short: actual={}, expected>={min_src_len}",
            ayuv_bytes.len()
        )));
    }
    let dst_len = validate_bgra_stride(layout.width, layout.height, bgra_stride)?;
    dst_bgra.resize(dst_len, 0);

    // Exact ITU-R inverse matrix coefficients matching all four color space combinations of BT.709
    // / BT.601 and Limited / Full
    let (limited, cr_to_r, cb_to_g, cr_to_g, cb_to_b) = match color_space {
        ColorSpace::Bt709Limited => (true, 1.5748f32, 0.187_324f32, 0.468_124f32, 1.8556f32),
        ColorSpace::Bt709Full => (false, 1.5748f32, 0.187_324f32, 0.468_124f32, 1.8556f32),
        ColorSpace::Bt601Limited => (true, 1.402f32, 0.344_136f32, 0.714_136f32, 1.772f32),
        ColorSpace::Bt601Full => (false, 1.402f32, 0.344_136f32, 0.714_136f32, 1.772f32),
    };
    let src_stride = layout.stride_bytes as usize;
    let dst_row_stride = bgra_stride as usize;
    let w = layout.width as usize;
    let h = layout.height as usize;

    for row in 0..h {
        let src_row = &ayuv_bytes[row * src_stride..row * src_stride + w * 4];
        let dst_row = &mut dst_bgra[row * dst_row_stride..row * dst_row_stride + w * 4];
        for col in 0..w {
            let off = col * 4;
            let v = f32::from(src_row[off]);
            let u = f32::from(src_row[off + 1]);
            let y = f32::from(src_row[off + 2]);

            let (c, d, e) = if limited {
                (
                    (y - 16.0) * (255.0 / 219.0),
                    (u - 128.0) * (255.0 / 224.0),
                    (v - 128.0) * (255.0 / 224.0),
                )
            } else {
                (y, u - 128.0, v - 128.0)
            };

            let r = (c + cr_to_r * e).clamp(0.0, 255.0).round() as u8;
            let g = (c - cb_to_g * d - cr_to_g * e).clamp(0.0, 255.0).round() as u8;
            let b = (c + cb_to_b * d).clamp(0.0, 255.0).round() as u8;

            dst_row[off] = b;
            dst_row[off + 1] = g;
            dst_row[off + 2] = r;
            dst_row[off + 3] = 255;
        }
    }
    Ok(())
}
