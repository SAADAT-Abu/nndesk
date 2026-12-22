//! Color space matrix/quantization range and invariant checks of NV12 / I420 / YUV444 plane layouts
//! and strides.
//!
//! @author kongweiguang

use nndesk_application::AppError;
use yuvutils_rs::{YuvRange, YuvStandardMatrix};

/// Combination of color matrix and quantization range, recommending `Bt709Limited` (the hardware
/// codec standard) and `Bt709Full` (PC full range) by default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum ColorSpace {
    #[default]
    Bt709Limited,
    Bt709Full,
    Bt601Limited,
    Bt601Full,
}

impl ColorSpace {
    /// Maps to the matrix standard and value range of `yuvutils-rs`.
    pub const fn to_yuvutils(self) -> (YuvStandardMatrix, YuvRange) {
        match self {
            Self::Bt709Limited => (YuvStandardMatrix::Bt709, YuvRange::Limited),
            Self::Bt709Full => (YuvStandardMatrix::Bt709, YuvRange::Full),
            Self::Bt601Limited => (YuvStandardMatrix::Bt601, YuvRange::Limited),
            Self::Bt601Full => (YuvStandardMatrix::Bt601, YuvRange::Full),
        }
    }
}

/// Compact or aligned NV12 plane layout descriptor (the Y plane followed immediately by the
/// interleaved UV plane).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Nv12Layout {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub uv_stride: u32,
    pub y_len: usize,
    pub uv_len: usize,
    pub total_len: usize,
}

impl Nv12Layout {
    /// Builds and validates an NV12 layout from the given width, height and row stride (4:2:0
    /// requires positive even width and height).
    pub fn with_strides(
        width: u32,
        height: u32,
        y_stride: u32,
        uv_stride: u32,
    ) -> Result<Self, AppError> {
        validate_420_dimensions(width, height)?;
        if y_stride < width {
            return Err(AppError::Media(format!(
                "NV12 y_stride ({y_stride}) is smaller than the width ({width})"
            )));
        }
        if uv_stride < width {
            return Err(AppError::Media(format!(
                "NV12 uv_stride ({uv_stride}) is smaller than the width ({width})"
            )));
        }
        let y_len = checked_plane_bytes(y_stride, height)?;
        let uv_len = checked_plane_bytes(uv_stride, height / 2)?;
        let total_len = y_len.checked_add(uv_len).ok_or_else(|| {
            AppError::Media("NV12 buffer length calculation overflowed".to_owned())
        })?;
        Ok(Self {
            width,
            height,
            y_stride,
            uv_stride,
            y_len,
            uv_len,
            total_len,
        })
    }

    /// Builds a compact NV12 layout without row padding.
    pub fn packed(width: u32, height: u32) -> Result<Self, AppError> {
        Self::with_strides(width, height, width, width)
    }
}

/// I420 (YUV420p) three-plane layout descriptor, supporting separate strides consistent with
/// OpenH264 decode output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct I420Layout {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub u_stride: u32,
    pub v_stride: u32,
    pub y_len: usize,
    pub u_len: usize,
    pub v_len: usize,
    pub total_len: usize,
}

impl I420Layout {
    /// Builds and validates an I420 layout from the given three plane strides.
    pub fn with_strides(
        width: u32,
        height: u32,
        y_stride: u32,
        u_stride: u32,
        v_stride: u32,
    ) -> Result<Self, AppError> {
        validate_420_dimensions(width, height)?;
        let chroma_w = width / 2;
        let chroma_h = height / 2;
        if y_stride < width || u_stride < chroma_w || v_stride < chroma_w {
            return Err(AppError::Media(format!(
                "Invalid I420 stride: width={width}, strides=({y_stride}, {u_stride}, {v_stride})"
            )));
        }
        let y_len = checked_plane_bytes(y_stride, height)?;
        let u_len = checked_plane_bytes(u_stride, chroma_h)?;
        let v_len = checked_plane_bytes(v_stride, chroma_h)?;
        let total_len = y_len
            .checked_add(u_len)
            .and_then(|v| v.checked_add(v_len))
            .ok_or_else(|| {
                AppError::Media("I420 buffer length calculation overflowed".to_owned())
            })?;
        Ok(Self {
            width,
            height,
            y_stride,
            u_stride,
            v_stride,
            y_len,
            u_len,
            v_len,
            total_len,
        })
    }

    /// Builds a compact I420 layout without padding.
    pub fn packed(width: u32, height: u32) -> Result<Self, AppError> {
        Self::with_strides(width, height, width, width / 2, width / 2)
    }
}

/// YUV444 (full chroma three-plane) layout descriptor, used by the office true color mode to keep
/// red/blue thin text sharp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Yuv444Layout {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub u_stride: u32,
    pub v_stride: u32,
    pub y_len: usize,
    pub u_len: usize,
    pub v_len: usize,
    pub total_len: usize,
}

impl Yuv444Layout {
    /// Builds and validates a YUV444 three-plane layout from the given strides.
    pub fn with_strides(
        width: u32,
        height: u32,
        y_stride: u32,
        u_stride: u32,
        v_stride: u32,
    ) -> Result<Self, AppError> {
        validate_nonzero_dimensions(width, height)?;
        if y_stride < width || u_stride < width || v_stride < width {
            return Err(AppError::Media(format!(
                "Invalid YUV444 stride: width={width}, strides=({y_stride}, {u_stride}, {v_stride})"
            )));
        }
        let y_len = checked_plane_bytes(y_stride, height)?;
        let u_len = checked_plane_bytes(u_stride, height)?;
        let v_len = checked_plane_bytes(v_stride, height)?;
        let total_len = y_len
            .checked_add(u_len)
            .and_then(|v| v.checked_add(v_len))
            .ok_or_else(|| {
                AppError::Media("YUV444 buffer length calculation overflowed".to_owned())
            })?;
        Ok(Self {
            width,
            height,
            y_stride,
            u_stride,
            v_stride,
            y_len,
            u_len,
            v_len,
            total_len,
        })
    }

    /// Builds a compact YUV444 layout without padding.
    pub fn packed(width: u32, height: u32) -> Result<Self, AppError> {
        Self::with_strides(width, height, width, width, width)
    }
}

/// Validates a basic non-zero width and height.
pub(crate) fn validate_nonzero_dimensions(width: u32, height: u32) -> Result<(), AppError> {
    if width == 0 || height == 0 {
        return Err(AppError::Media(format!(
            "The image size cannot be zero: {width}x{height}"
        )));
    }
    Ok(())
}

/// Validates the even positive size that 4:2:0 chroma subsampling requires.
pub(crate) fn validate_420_dimensions(width: u32, height: u32) -> Result<(), AppError> {
    validate_nonzero_dimensions(width, height)?;
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(AppError::Media(format!(
            "YUV420/NV12 requires even width and height, actual {width}x{height}"
        )));
    }
    Ok(())
}

/// Computes a single plane's byte count safely, so huge strides cannot trigger arithmetic overflow.
pub(crate) fn checked_plane_bytes(stride: u32, rows: u32) -> Result<usize, AppError> {
    (stride as usize).checked_mul(rows as usize).ok_or_else(|| {
        AppError::Media(format!(
            "Plane byte count calculation overflowed: {stride} * {rows}"
        ))
    })
}

/// Validates the BGRA row stride and returns the total bytes the target buffer needs.
pub(crate) fn validate_bgra_stride(
    width: u32,
    height: u32,
    bgra_stride: u32,
) -> Result<usize, AppError> {
    validate_nonzero_dimensions(width, height)?;
    let min_stride = width
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("BGRA width stride overflowed".to_owned()))?;
    if bgra_stride < min_stride {
        return Err(AppError::Media(format!(
            "BGRA stride ({bgra_stride}) is smaller than the minimum row width ({min_stride})"
        )));
    }
    checked_plane_bytes(bgra_stride, height)
}

/// Validates that the source BGRA slice meets the stride and height bounds.
pub(crate) fn validate_bgra_slice(
    bgra: &[u8],
    width: u32,
    height: u32,
    bgra_stride: u32,
) -> Result<(), AppError> {
    let required = validate_bgra_stride(width, height, bgra_stride)?;
    if bgra.len() < required {
        return Err(AppError::Media(format!(
            "The BGRA source buffer is too short: actual {}, expected at least {required}",
            bgra.len()
        )));
    }
    Ok(())
}
