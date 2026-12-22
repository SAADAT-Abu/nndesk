//! macOS CoreVideo `CVPixelBuffer` pixel buffer wrapping and decode output color conversion module
//! (split out of `mac_vt_ffi.rs`):
//! covers both encode input (`420v` / `P010` / two-plane 4:4:4 `444v`) and decode output (`420v` /
//! `444v` / `P010` / `BGRA` -> `BGRA8`),
//! reusing external scratch buffers throughout to keep zero heap allocation in steady state.
//!
//! @author kongweiguang

use std::ptr;

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, PixelFormat},
};

use super::{
    CfDictBuilder, CfRef, CfTypeRef, CvPixelBufferRef, K_CF_ALLOCATOR_DEFAULT,
    K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY, K_CV_PIXEL_FORMAT_TYPE_32BGRA,
    K_CV_PIXEL_FORMAT_TYPE_420F, K_CV_PIXEL_FORMAT_TYPE_420V, K_CV_PIXEL_FORMAT_TYPE_444F,
    K_CV_PIXEL_FORMAT_TYPE_444V, K_CV_PIXEL_FORMAT_TYPE_P010_FULL,
    K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO, cv_pixel_buffer_create, cv_pixel_buffer_get_base_address,
    cv_pixel_buffer_get_base_address_of_plane, cv_pixel_buffer_get_bytes_per_row,
    cv_pixel_buffer_get_bytes_per_row_of_plane, cv_pixel_buffer_get_height,
    cv_pixel_buffer_get_height_of_plane, cv_pixel_buffer_get_pixel_format_type,
    cv_pixel_buffer_get_width, cv_pixel_buffer_lock_base_address,
    cv_pixel_buffer_unlock_base_address,
};
use crate::color::{
    ColorSpace, I420Layout, Nv12Layout, P010Layout, Yuv444Layout, bgra_to_nv12_into,
    bgra_to_yuv444_into, i420_to_nv12_into, nv12_planes_to_bgra_into_with_scratch,
    p010_to_bgra_into, yuv444_to_bgra_into,
};

/// Set of reusable scratch buffers for decode output pixel conversion (held heap-stable by
/// `MacVtDecoder`, with zero reallocation across frames).
#[derive(Default)]
pub struct VtDecodeScratchBuffers {
    pub uv_scratch: Vec<u8>,
    pub yuv444_scratch: Vec<u8>,
    pub p010_scratch: Vec<u8>,
    pub p010_u16_scratch: Vec<u16>,
}

/// Wraps a CPU capture frame (BGRA / NV12 / I420 / YUV444 / P010) into an `IOSurface`-backed
/// `CVPixelBuffer` for VideoToolbox encoding:
/// - with `expect_444 = true` it is wrapped as two-plane `444v` (Plane 0 is `Y`, Plane 1 is
///   full-resolution interleaved `CbCr`);
/// - with `expect_10bit = true` and `P010` input it is wrapped as `x420`; everything else is
///   wrapped as `420v`.
pub fn create_pixel_buffer_from_frame(
    frame: &CapturedFrame,
    expect_10bit: bool,
    expect_444: bool,
    yuv_scratch: &mut Vec<u8>,
) -> Result<CfRef, AppError> {
    let width = frame.width;
    let height = frame.height;
    if width == 0
        || height == 0
        || (!expect_444 && (!width.is_multiple_of(2) || !height.is_multiple_of(2)))
    {
        return Err(AppError::Media(format!(
            "Invalid VideoToolbox input frame resolution (expect_444={expect_444}): {width}x{height}"
        )));
    }

    let use_p010 = expect_10bit && frame.pixel_format == PixelFormat::P010;
    let cv_format = if use_p010 {
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO
    } else if expect_444 {
        K_CV_PIXEL_FORMAT_TYPE_444V
    } else {
        K_CV_PIXEL_FORMAT_TYPE_420V
    };

    let pb = allocate_iosurface_pixel_buffer(width, height, cv_format)?;
    // SAFETY: locks the `CVPixelBuffer` to write planes and unlocks in a pair on every exit branch.
    let lock_st = unsafe { cv_pixel_buffer_lock_base_address(pb.as_mut_ptr(), 0) };
    if lock_st != 0 {
        return Err(AppError::Media(format!(
            "CVPixelBufferLockBaseAddress failed: status={lock_st}"
        )));
    }

    let fill_res = if expect_444 && !use_p010 {
        fill_locked_444v_planes(pb.as_mut_ptr(), frame, yuv_scratch)
    } else {
        fill_locked_420_or_p010_planes(pb.as_mut_ptr(), frame, use_p010, yuv_scratch)
    };

    // SAFETY: unlocks in a pair with the successful `cv_pixel_buffer_lock_base_address` above.
    unsafe { cv_pixel_buffer_unlock_base_address(pb.as_mut_ptr(), 0) };
    fill_res?;
    Ok(pb)
}

/// Creates a hardware-compatible `CVPixelBuffer` with a `kCVPixelBufferIOSurfacePropertiesKey`
/// dictionary.
fn allocate_iosurface_pixel_buffer(
    width: u32,
    height: u32,
    cv_format: u32,
) -> Result<CfRef, AppError> {
    let io_surface = CfDictBuilder::new(0)?;
    let mut attrs = CfDictBuilder::new(1)?;
    // SAFETY: read-only access to system static key constants.
    let io_key = unsafe { K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY };
    attrs.set_raw(io_key, io_surface.as_dict());
    drop(io_surface);

    let mut pb_raw: CvPixelBufferRef = ptr::null_mut();
    // SAFETY: the output pointer is valid, and the returned object is taken over and released by
    // `CfRef`.
    let status = unsafe {
        cv_pixel_buffer_create(
            K_CF_ALLOCATOR_DEFAULT,
            width as usize,
            height as usize,
            cv_format,
            attrs.as_dict(),
            &mut pb_raw,
        )
    };
    if status != 0 || pb_raw.is_null() {
        return Err(AppError::Media(format!(
            "CVPixelBufferCreate failed: status={status}, fmt=0x{cv_format:08X}, {width}x{height}"
        )));
    }
    CfRef::from_owned(pb_raw as CfTypeRef)
        .ok_or_else(|| AppError::Media("CVPixelBufferCreate returned a null handle".to_owned()))
}

/// Writes a `Yuv444` or `Bgra8` frame into locked two-plane `444v` (Plane 0: `Y`, Plane 1:
/// interleaved `CbCr` at `width*2` bytes/row).
fn fill_locked_444v_planes(
    pb: CvPixelBufferRef,
    frame: &CapturedFrame,
    yuv_scratch: &mut Vec<u8>,
) -> Result<(), AppError> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let layout = Yuv444Layout::packed(frame.width, frame.height)?;
    let planar: &[u8] = match frame.pixel_format {
        PixelFormat::Yuv444 => {
            if frame.data.len() < layout.total_len {
                return Err(AppError::Media(
                    "The YUV444 input buffer is too short".to_owned(),
                ));
            }
            &frame.data
        }
        PixelFormat::Bgra8 => {
            bgra_to_yuv444_into(
                &frame.data,
                frame.stride,
                layout,
                ColorSpace::Bt709Limited,
                yuv_scratch,
            )?;
            yuv_scratch.as_slice()
        }
        other => {
            return Err(AppError::Media(format!(
                "VideoToolbox 4:4:4 encoding does not support direct conversion from {other:?} yet"
            )));
        }
    };

    let (src_y, rest) = planar.split_at(layout.y_len);
    let (src_u, src_v) = rest.split_at(layout.u_len);
    // SAFETY: `pb` is locked writable, with both plane pointers and row stride bounds checked
    // strictly.
    unsafe {
        let dst_y_ptr = cv_pixel_buffer_get_base_address_of_plane(pb, 0);
        let dst_y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 0);
        let dst_uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pb, 1);
        let dst_uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 1);
        if dst_y_ptr.is_null() || dst_uv_ptr.is_null() || dst_y_stride < w || dst_uv_stride < w * 2
        {
            return Err(AppError::Media(
                "Abnormal 444v CVPixelBuffer plane stride".to_owned(),
            ));
        }
        let dst_y = std::slice::from_raw_parts_mut(dst_y_ptr.cast::<u8>(), dst_y_stride * h);
        let dst_uv = std::slice::from_raw_parts_mut(dst_uv_ptr.cast::<u8>(), dst_uv_stride * h);
        for row in 0..h {
            dst_y[row * dst_y_stride..row * dst_y_stride + w]
                .copy_from_slice(&src_y[row * w..(row + 1) * w]);
            let u_row = &src_u[row * w..(row + 1) * w];
            let v_row = &src_v[row * w..(row + 1) * w];
            let uv_out = &mut dst_uv[row * dst_uv_stride..row * dst_uv_stride + w * 2];
            for col in 0..w {
                uv_out[col * 2] = u_row[col];
                uv_out[col * 2 + 1] = v_row[col];
            }
        }
    }
    Ok(())
}

/// Fills an `Nv12` / `P010` / `Bgra8` / `I420` frame into a locked two-plane `420v` or `x420`
/// buffer.
fn fill_locked_420_or_p010_planes(
    pb: CvPixelBufferRef,
    frame: &CapturedFrame,
    use_p010: bool,
    nv12_scratch: &mut Vec<u8>,
) -> Result<(), AppError> {
    let width = frame.width;
    let height = frame.height;
    let src_bytes: &[u8] = if use_p010 {
        &frame.data
    } else {
        match frame.pixel_format {
            PixelFormat::Nv12 => &frame.data,
            PixelFormat::Bgra8 => {
                let layout = Nv12Layout::packed(width, height)?;
                bgra_to_nv12_into(
                    &frame.data,
                    frame.stride,
                    layout,
                    ColorSpace::Bt709Limited,
                    nv12_scratch,
                )?;
                nv12_scratch.as_slice()
            }
            PixelFormat::I420 => {
                let src_layout = I420Layout::packed(width, height)?;
                let dst_layout = Nv12Layout::packed(width, height)?;
                i420_to_nv12_into(&frame.data, src_layout, dst_layout, nv12_scratch)?;
                nv12_scratch.as_slice()
            }
            other => {
                return Err(AppError::Media(format!(
                    "The VideoToolbox 4:2:0 encoder does not support input {other:?} yet"
                )));
            }
        }
    };

    let row_bytes = if use_p010 {
        (width as usize) * 2
    } else {
        width as usize
    };
    let src_stride = match frame.pixel_format {
        PixelFormat::Nv12 | PixelFormat::P010 => (frame.stride as usize).max(row_bytes),
        _ => row_bytes,
    };
    let y_rows = height as usize;
    let uv_rows = y_rows / 2;
    let src_y_len = src_stride
        .checked_mul(y_rows)
        .ok_or_else(|| AppError::Media("Source frame Y plane size overflowed".to_owned()))?;
    let src_uv_len = src_stride
        .checked_mul(uv_rows)
        .ok_or_else(|| AppError::Media("Source frame UV plane size overflowed".to_owned()))?;
    if src_bytes.len() < src_y_len.saturating_add(src_uv_len) {
        return Err(AppError::Media(
            "Not enough source frame bi-planar data".to_owned(),
        ));
    }

    // SAFETY: `pb` is locked writable, and the source slice bounds were checked above.
    unsafe {
        let dst_y_ptr = cv_pixel_buffer_get_base_address_of_plane(pb, 0);
        let dst_y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 0);
        let dst_uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pb, 1);
        let dst_uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pb, 1);
        if dst_y_ptr.is_null()
            || dst_uv_ptr.is_null()
            || dst_y_stride < row_bytes
            || dst_uv_stride < row_bytes
        {
            return Err(AppError::Media(
                "Abnormal CVPixelBuffer bi-planar pointer or stride".to_owned(),
            ));
        }
        let (src_y, src_uv) = src_bytes.split_at(src_y_len);
        let dst_y = std::slice::from_raw_parts_mut(dst_y_ptr.cast::<u8>(), dst_y_stride * y_rows);
        for row in 0..y_rows {
            dst_y[row * dst_y_stride..row * dst_y_stride + row_bytes]
                .copy_from_slice(&src_y[row * src_stride..row * src_stride + row_bytes]);
        }
        let dst_uv =
            std::slice::from_raw_parts_mut(dst_uv_ptr.cast::<u8>(), dst_uv_stride * uv_rows);
        for row in 0..uv_rows {
            dst_uv[row * dst_uv_stride..row * dst_uv_stride + row_bytes]
                .copy_from_slice(&src_uv[row * src_stride..row * src_stride + row_bytes]);
        }
    }
    Ok(())
}

/// Converts a locked decode output `CVPixelBuffer` (`420v`/`420f`, `444v`/`444f`, `x420`/`xf20` or
/// `32BGRA`)
/// into a compact `BGRA8` buffer and returns `(width, height)`.
///
/// # Safety
/// The caller must guarantee `pixel_buffer` is a valid object already locked through
/// `CVPixelBufferLockBaseAddress(..., ReadOnly)`.
pub unsafe fn convert_decoded_pixel_buffer_to_bgra(
    pixel_buffer: CvPixelBufferRef,
    scratch: &mut VtDecodeScratchBuffers,
    dst_bgra: &mut Vec<u8>,
) -> Result<(u32, u32), AppError> {
    // SAFETY: the caller has successfully locked `pixel_buffer` in read-only mode.
    unsafe {
        let width = cv_pixel_buffer_get_width(pixel_buffer) as u32;
        let height = cv_pixel_buffer_get_height(pixel_buffer) as u32;
        let format = cv_pixel_buffer_get_pixel_format_type(pixel_buffer);
        let bgra_stride = width
            .checked_mul(4)
            .ok_or_else(|| AppError::Media("BGRA stride overflowed".to_owned()))?;

        match format {
            K_CV_PIXEL_FORMAT_TYPE_420V | K_CV_PIXEL_FORMAT_TYPE_420F => {
                let y_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 0);
                let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 1);
                let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 0) as u32;
                let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 1) as u32;
                let y_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 0);
                let uv_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 1);
                if y_ptr.is_null() || uv_ptr.is_null() {
                    return Err(AppError::Media(
                        "The NV12 CVPixelBuffer plane pointer is null".to_owned(),
                    ));
                }
                let layout = Nv12Layout::with_strides(width, height, y_stride, uv_stride)?;
                let y_slice = std::slice::from_raw_parts(
                    y_ptr.cast::<u8>(),
                    (y_stride as usize).saturating_mul(y_rows),
                );
                let uv_slice = std::slice::from_raw_parts(
                    uv_ptr.cast::<u8>(),
                    (uv_stride as usize).saturating_mul(uv_rows),
                );
                let cs = if format == K_CV_PIXEL_FORMAT_TYPE_420F {
                    ColorSpace::Bt709Full
                } else {
                    ColorSpace::Bt709Limited
                };
                nv12_planes_to_bgra_into_with_scratch(
                    y_slice,
                    uv_slice,
                    layout,
                    cs,
                    bgra_stride,
                    &mut scratch.uv_scratch,
                    dst_bgra,
                )?;
                Ok((width, height))
            }
            K_CV_PIXEL_FORMAT_TYPE_444V | K_CV_PIXEL_FORMAT_TYPE_444F => {
                convert_444_biplanar_to_bgra(
                    pixel_buffer,
                    width,
                    height,
                    bgra_stride,
                    format == K_CV_PIXEL_FORMAT_TYPE_444F,
                    &mut scratch.yuv444_scratch,
                    dst_bgra,
                )?;
                Ok((width, height))
            }
            K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO | K_CV_PIXEL_FORMAT_TYPE_P010_FULL => {
                let y_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 0);
                let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 1);
                let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 0) as u32;
                let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 1) as u32;
                let y_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 0);
                let uv_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 1);
                if y_ptr.is_null() || uv_ptr.is_null() {
                    return Err(AppError::Media(
                        "The P010 CVPixelBuffer plane pointer is null".to_owned(),
                    ));
                }
                let layout = P010Layout::with_byte_strides(width, height, y_stride, uv_stride)?;
                if (y_stride as usize).saturating_mul(y_rows) < layout.y_len
                    || (uv_stride as usize).saturating_mul(uv_rows) < layout.uv_len
                {
                    return Err(AppError::Media(
                        "The P010 CVPixelBuffer plane length is insufficient".to_owned(),
                    ));
                }
                scratch.p010_scratch.clear();
                scratch.p010_scratch.reserve(layout.total_len);
                scratch
                    .p010_scratch
                    .extend_from_slice(std::slice::from_raw_parts(
                        y_ptr.cast::<u8>(),
                        layout.y_len,
                    ));
                scratch
                    .p010_scratch
                    .extend_from_slice(std::slice::from_raw_parts(
                        uv_ptr.cast::<u8>(),
                        layout.uv_len,
                    ));
                let cs = if format == K_CV_PIXEL_FORMAT_TYPE_P010_FULL {
                    ColorSpace::Bt709Full
                } else {
                    ColorSpace::Bt709Limited
                };
                p010_to_bgra_into(
                    &scratch.p010_scratch,
                    layout,
                    cs,
                    bgra_stride,
                    &mut scratch.p010_u16_scratch,
                    dst_bgra,
                )?;
                Ok((width, height))
            }
            K_CV_PIXEL_FORMAT_TYPE_32BGRA => {
                let base = cv_pixel_buffer_get_base_address(pixel_buffer);
                let src_stride = cv_pixel_buffer_get_bytes_per_row(pixel_buffer);
                let row_bytes = bgra_stride as usize;
                if base.is_null() || src_stride < row_bytes {
                    return Err(AppError::Media(
                        "Abnormal BGRA CVPixelBuffer pointer or stride".to_owned(),
                    ));
                }
                let src = std::slice::from_raw_parts(
                    base.cast::<u8>(),
                    src_stride.saturating_mul(height as usize),
                );
                let dst_len = row_bytes.saturating_mul(height as usize);
                if dst_bgra.len() != dst_len {
                    dst_bgra.resize(dst_len, 0);
                }
                for row in 0..height as usize {
                    dst_bgra[row * row_bytes..(row + 1) * row_bytes]
                        .copy_from_slice(&src[row * src_stride..row * src_stride + row_bytes]);
                }
                Ok((width, height))
            }
            other => Err(AppError::Media(format!(
                "VideoToolbox decoding output an unsupported pixel format FourCC=0x{other:08X}"
            ))),
        }
    }
}

/// Deinterleaves two-plane 4:4:4 (`444v` / `444f`) into reused scratch space and converts it to
/// `BGRA8` through SIMD `yuv444_to_bgra_into`.
unsafe fn convert_444_biplanar_to_bgra(
    pixel_buffer: CvPixelBufferRef,
    width: u32,
    height: u32,
    bgra_stride: u32,
    is_full_range: bool,
    yuv444_scratch: &mut Vec<u8>,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    let w = width as usize;
    let h = height as usize;
    // SAFETY: the caller has locked `pixel_buffer` read-only.
    unsafe {
        let y_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 0);
        let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(pixel_buffer, 1);
        let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 0);
        let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(pixel_buffer, 1);
        let y_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 0);
        let uv_rows = cv_pixel_buffer_get_height_of_plane(pixel_buffer, 1);
        if y_ptr.is_null()
            || uv_ptr.is_null()
            || y_stride < w
            || uv_stride < w.saturating_mul(2)
            || y_rows < h
            || uv_rows < h
        {
            return Err(AppError::Media(
                "Abnormal 444v/444f CVPixelBuffer geometry or stride".to_owned(),
            ));
        }
        let layout = Yuv444Layout::packed(width, height)?;
        if yuv444_scratch.len() != layout.total_len {
            yuv444_scratch.resize(layout.total_len, 0);
        }
        let (dst_y, rest) = yuv444_scratch.split_at_mut(layout.y_len);
        let (dst_u, dst_v) = rest.split_at_mut(layout.u_len);
        let src_y = std::slice::from_raw_parts(y_ptr.cast::<u8>(), y_stride * y_rows);
        let src_uv = std::slice::from_raw_parts(uv_ptr.cast::<u8>(), uv_stride * uv_rows);
        for row in 0..h {
            dst_y[row * w..(row + 1) * w]
                .copy_from_slice(&src_y[row * y_stride..row * y_stride + w]);
            let uv_row = &src_uv[row * uv_stride..row * uv_stride + w * 2];
            let u_out = &mut dst_u[row * w..(row + 1) * w];
            let v_out = &mut dst_v[row * w..(row + 1) * w];
            for col in 0..w {
                u_out[col] = uv_row[col * 2];
                v_out[col] = uv_row[col * 2 + 1];
            }
        }
        let cs = if is_full_range {
            ColorSpace::Bt709Full
        } else {
            ColorSpace::Bt709Limited
        };
        yuv444_to_bgra_into(yuv444_scratch, layout, cs, bgra_stride, dst_bgra)
    }
}
