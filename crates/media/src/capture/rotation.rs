//! Pure Rust coordinate, dirty rect and BGRA pixel transforms for DXGI display rotation.
//!
//! This has no dependency on Windows types, so every platform reuses the same clockwise restoration
//! math; raw DXGI enums are normalized only at the boundary.
//!
//! @author kongweiguang

use nndesk_application::{AppError, ports::media::DirtyRect};

/// Clockwise rotation of the DXGI desktop surface relative to the upright desktop.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum DisplayRotation {
    #[default]
    Identity,
    Rotate90,
    Rotate180,
    Rotate270,
}

/// Normalizes the rotation using the duplication description as the authoritative source, falling
/// back to the output description only when UNSPECIFIED.
///
/// Unknown enums must be refused explicitly, so new driver values are not silently interpreted as
/// the wrong direction; when both are specified and disagree, the duplication value is kept and the
/// caller told to log a diagnosis.
pub fn resolve_dxgi_rotation(
    dupl_raw: i32,
    output_raw: i32,
) -> Result<(DisplayRotation, bool), i32> {
    /// Splits a single raw enum into "unspecified" or a domain rotation, returning unknown values
    /// as-is for diagnosis.
    fn specified(raw: i32) -> Result<Option<DisplayRotation>, i32> {
        match raw {
            0 => Ok(None),
            1 => Ok(Some(DisplayRotation::Identity)),
            2 => Ok(Some(DisplayRotation::Rotate90)),
            3 => Ok(Some(DisplayRotation::Rotate180)),
            4 => Ok(Some(DisplayRotation::Rotate270)),
            unknown => Err(unknown),
        }
    }

    // Both raw values are validated first, so the authoritative branch cannot accidentally swallow
    // an unknown enum returned by the other interface.
    let dupl = specified(dupl_raw)?;
    let output = specified(output_raw)?;
    let (rotation, mismatched) = match (dupl, output) {
        (Some(dupl), Some(output)) => (dupl, dupl != output),
        (Some(dupl), None) => (dupl, false),
        (None, Some(output)) => (output, false),
        (None, None) => (DisplayRotation::Identity, false),
    };
    Ok((rotation, mismatched))
}

/// Returns the size after clockwise restoration; 90/270 degrees only swap width and height, without
/// scaling or cropping.
pub const fn rotated_dimensions(
    src_width: u32,
    src_height: u32,
    rotation: DisplayRotation,
) -> (u32, u32) {
    match rotation {
        DisplayRotation::Identity | DisplayRotation::Rotate180 => (src_width, src_height),
        DisplayRotation::Rotate90 | DisplayRotation::Rotate270 => (src_height, src_width),
    }
}

/// Maps upright target pixels back to unrotated source pixels, so the CPU and HLSL keep exactly the
/// same nearest-neighbour coordinate contract.
pub const fn map_dst_pixel_to_src(
    dst_x: u32,
    dst_y: u32,
    src_width: u32,
    src_height: u32,
    rotation: DisplayRotation,
) -> (u32, u32) {
    match rotation {
        DisplayRotation::Identity => (dst_x, dst_y),
        DisplayRotation::Rotate90 => (dst_y, src_height.saturating_sub(1).saturating_sub(dst_x)),
        DisplayRotation::Rotate180 => (
            src_width.saturating_sub(1).saturating_sub(dst_x),
            src_height.saturating_sub(1).saturating_sub(dst_y),
        ),
        DisplayRotation::Rotate270 => (src_width.saturating_sub(1).saturating_sub(dst_y), dst_x),
    }
}

/// Clips a half-open dirty rect in the source coordinate system, then transforms it forward into
/// the upright coordinate system.
///
/// Rotating `x1/y1` directly rather than the rect width and height is what keeps odd sizes and
/// single-pixel boundaries strictly consistent with per-pixel reverse mapping.
pub fn rotate_dirty_rect(
    rect: DirtyRect,
    src_width: u32,
    src_height: u32,
    rotation: DisplayRotation,
) -> Option<DirtyRect> {
    let x0 = rect.x.min(src_width);
    let y0 = rect.y.min(src_height);
    let x1 = rect.x.saturating_add(rect.width).min(src_width);
    let y1 = rect.y.saturating_add(rect.height).min(src_height);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }

    let (x, y, width, height) = match rotation {
        DisplayRotation::Identity => (x0, y0, x1 - x0, y1 - y0),
        DisplayRotation::Rotate90 => (src_height - y1, x0, y1 - y0, x1 - x0),
        DisplayRotation::Rotate180 => (src_width - x1, src_height - y1, x1 - x0, y1 - y0),
        DisplayRotation::Rotate270 => (y0, src_width - x1, y1 - y0, x1 - x0),
    };
    Some(DirtyRect {
        x,
        y,
        width,
        height,
    })
}

/// Copies BGRA with any source/target stride and restores the orientation clockwise, without
/// modifying any color bytes.
///
/// Buffer length is checked as "the last row only needs valid pixel bytes", allowing D3D11
/// `RowPitch` trailing padding to be present or absent; on failure the target buffer is not
/// written.
pub fn rotate_bgra_cpu(
    src: &[u8],
    src_stride: usize,
    src_width: u32,
    src_height: u32,
    rotation: DisplayRotation,
    dst: &mut [u8],
    dst_stride: usize,
) -> Result<(u32, u32), AppError> {
    if src_width == 0 || src_height == 0 {
        return Err(AppError::Media(
            "The rotated BGRA size cannot be zero".to_owned(),
        ));
    }
    let (dst_width, dst_height) = rotated_dimensions(src_width, src_height, rotation);
    let src_row_bytes = (src_width as usize)
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("Rotated BGRA source row bytes overflowed".to_owned()))?;
    let dst_row_bytes = (dst_width as usize)
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("Rotated BGRA target row bytes overflowed".to_owned()))?;
    if src_stride < src_row_bytes || dst_stride < dst_row_bytes {
        return Err(AppError::Media(format!(
            "Rotated BGRA stride too small: src={src_stride}/{src_row_bytes}, dst={dst_stride}/{dst_row_bytes}"
        )));
    }
    let src_required = (src_height as usize - 1)
        .checked_mul(src_stride)
        .and_then(|bytes| bytes.checked_add(src_row_bytes))
        .ok_or_else(|| {
            AppError::Media("Rotated BGRA source buffer length overflowed".to_owned())
        })?;
    let dst_required = (dst_height as usize - 1)
        .checked_mul(dst_stride)
        .and_then(|bytes| bytes.checked_add(dst_row_bytes))
        .ok_or_else(|| {
            AppError::Media("Rotated BGRA target buffer length overflowed".to_owned())
        })?;
    if src.len() < src_required || dst.len() < dst_required {
        return Err(AppError::Media(format!(
            "Rotated BGRA buffer too small: src={}/{src_required}, dst={}/{dst_required}",
            src.len(),
            dst.len()
        )));
    }

    // Identity is the common fast path, copying row by row while keeping the padding of both
    // strides, without per-pixel overhead.
    if rotation == DisplayRotation::Identity {
        for y in 0..src_height as usize {
            let src_start = y * src_stride;
            let dst_start = y * dst_stride;
            dst[dst_start..dst_start + src_row_bytes]
                .copy_from_slice(&src[src_start..src_start + src_row_bytes]);
        }
        return Ok((dst_width, dst_height));
    }

    for dst_y in 0..dst_height {
        for dst_x in 0..dst_width {
            let (src_x, src_y) =
                map_dst_pixel_to_src(dst_x, dst_y, src_width, src_height, rotation);
            let src_start = src_y as usize * src_stride + src_x as usize * 4;
            let dst_start = dst_y as usize * dst_stride + dst_x as usize * 4;
            dst[dst_start..dst_start + 4].copy_from_slice(&src[src_start..src_start + 4]);
        }
    }
    Ok((dst_width, dst_height))
}
