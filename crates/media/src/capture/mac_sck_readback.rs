//! macOS ScreenCaptureKit zero-copy `MetalAreaDownscaler` FFI wrapper and CPU compatibility path
//! pooled pixel readback submodule (a private submodule of `mac_sck`).
//!
//! @author kongweiguang

use std::{ffi::c_void, ptr};

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, PixelFormat},
};

use crate::{
    codec::mac_vt_ffi::{
        K_CV_PIXEL_BUFFER_LOCK_READ_ONLY, K_CV_PIXEL_FORMAT_TYPE_32BGRA,
        K_CV_PIXEL_FORMAT_TYPE_420F, K_CV_PIXEL_FORMAT_TYPE_420V, K_CV_PIXEL_FORMAT_TYPE_444F,
        K_CV_PIXEL_FORMAT_TYPE_444V, K_CV_PIXEL_FORMAT_TYPE_P010_FULL,
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO, SendCvPixelBuffer, cv_pixel_buffer_get_base_address,
        cv_pixel_buffer_get_base_address_of_plane, cv_pixel_buffer_get_bytes_per_row,
        cv_pixel_buffer_get_bytes_per_row_of_plane, cv_pixel_buffer_get_height_of_plane,
        cv_pixel_buffer_lock_base_address, cv_pixel_buffer_unlock_base_address,
    },
    frame_pool::FrameBufferPool,
};

unsafe extern "C" {
    fn nndesk_metal_scaler_create() -> *mut c_void;
    fn nndesk_metal_scaler_scale_420v(
        handle: *mut c_void,
        src_pixel_buffer: *mut c_void,
        dst_width: u32,
        dst_height: u32,
        grid_taps: i32,
    ) -> *mut c_void;
    fn nndesk_metal_scaler_destroy(handle: *mut c_void);
}

/// RAII wrapper of the Metal GPU two-plane area-average downscaler.
pub(super) struct MetalAreaDownscaler {
    raw: *mut c_void,
}

// SAFETY: `NNDeskMetalAreaDownscaler` serializes command encoding and buffer pool allocation
// internally with `NSLock`, so it can be held safely across threads.
unsafe impl Send for MetalAreaDownscaler {}

impl MetalAreaDownscaler {
    /// Tries to initialize the Metal downscaler (returns `None` without a usable Metal device,
    /// falling back gracefully to native size or SCK scaling).
    pub(super) fn try_new() -> Option<Self> {
        // SAFETY: the C ABI create function returns a null pointer on failure and a `+1` bridge
        // object on success.
        let raw = unsafe { nndesk_metal_scaler_create() };
        (!raw.is_null()).then_some(Self { raw })
    }

    /// Downscales the source `420v`/`420f` `IOSurface` by area average to `(dst_w, dst_h)` on the
    /// GPU, returning a separate `+1` `SendCvPixelBuffer`.
    pub(super) fn scale_420v(
        &self,
        src: &SendCvPixelBuffer,
        dst_w: u32,
        dst_h: u32,
        grid_taps: i32,
    ) -> Option<SendCvPixelBuffer> {
        // SAFETY: `self.raw` and `src.as_raw()` are both valid, and success returns a
        // `CVPixelBufferRef` already retained `+1`.
        let out_ptr = unsafe {
            nndesk_metal_scaler_scale_420v(self.raw, src.as_raw(), dst_w, dst_h, grid_taps)
        };
        SendCvPixelBuffer::from_owned(out_ptr)
    }
}

impl Drop for MetalAreaDownscaler {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: released in a pair with `nndesk_metal_scaler_create`.
            unsafe { nndesk_metal_scaler_destroy(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

/// Locks the `CVPixelBuffer` of a `MacZeroCopyFrame` and reads it back into `FrameBufferPool` to
/// build a generic `CapturedFrame` (only for the non-zero-copy `ScreenCapturer` compatibility
/// port).
pub(super) fn readback_pixel_buffer_to_captured_frame(
    pool: &FrameBufferPool,
    zc: super::MacZeroCopyFrame,
) -> Result<CapturedFrame, AppError> {
    let raw = zc.pixel_buffer.as_raw();
    // SAFETY: locked read-only and unlocked in a pair on every exit path.
    let lock_rc =
        unsafe { cv_pixel_buffer_lock_base_address(raw, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
    if lock_rc != 0 {
        return Err(AppError::Media(format!(
            "Failed to lock the SCK CVPixelBuffer: status={lock_rc}"
        )));
    }

    let copy_res = copy_locked_planes(pool, raw, zc.width, zc.height, zc.pixel_format_fourcc);

    // SAFETY: unlocks in a pair with the successful `cv_pixel_buffer_lock_base_address` above.
    unsafe { cv_pixel_buffer_unlock_base_address(raw, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };

    let (pixel_format, stride, data) = copy_res?;
    Ok(CapturedFrame {
        display_id: zc.display_id,
        width: zc.width,
        height: zc.height,
        stride,
        pixel_format,
        capture_timestamp_us: zc.capture_timestamp_us,
        dirty_rects: Vec::new(),
        data,
        cursor: zc.cursor,
    })
}

/// Copies a locked `CVPixelBuffer` (`BGRA` / `420v` / `444v` / `P010`) into `FrameBufferPool` by
/// pixel format.
fn copy_locked_planes(
    pool: &FrameBufferPool,
    image_buffer: *mut c_void,
    width: u32,
    height: u32,
    fourcc: u32,
) -> Result<(PixelFormat, u32, Vec<u8>), AppError> {
    match fourcc {
        K_CV_PIXEL_FORMAT_TYPE_32BGRA => {
            // SAFETY: `image_buffer` has been locked read-only by the caller.
            let base = unsafe { cv_pixel_buffer_get_base_address(image_buffer) };
            // SAFETY: as above.
            let src_stride = unsafe { cv_pixel_buffer_get_bytes_per_row(image_buffer) };
            let dst_stride = width
                .checked_mul(4)
                .ok_or_else(|| AppError::Media("SCK BGRA row width overflowed".to_owned()))?;
            let row_bytes = dst_stride as usize;
            let total_bytes = row_bytes
                .checked_mul(height as usize)
                .ok_or_else(|| AppError::Media("SCK BGRA frame size overflowed".to_owned()))?;
            if base.is_null() || src_stride < row_bytes {
                return Err(AppError::Media(
                    "Abnormal SCK BGRA CVPixelBuffer pointer or stride".to_owned(),
                ));
            }
            let mut pooled = pool.acquire_sized(total_bytes);
            // SAFETY: the source buffer contains at least `src_stride * height` readable bytes.
            let src = unsafe {
                std::slice::from_raw_parts(
                    base.cast::<u8>(),
                    src_stride.saturating_mul(height as usize),
                )
            };
            let dst = pooled.as_vec_mut();
            for row in 0..height as usize {
                dst[row * row_bytes..(row + 1) * row_bytes]
                    .copy_from_slice(&src[row * src_stride..row * src_stride + row_bytes]);
            }
            Ok((PixelFormat::Bgra8, dst_stride, pooled.into_vec()))
        }
        K_CV_PIXEL_FORMAT_TYPE_420V | K_CV_PIXEL_FORMAT_TYPE_420F => {
            let data = copy_biplanar_420_or_p010(pool, image_buffer, width, height, 1)?;
            Ok((PixelFormat::Nv12, width, data))
        }
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO | K_CV_PIXEL_FORMAT_TYPE_P010_FULL => {
            let data = copy_biplanar_420_or_p010(pool, image_buffer, width, height, 2)?;
            Ok((PixelFormat::P010, width.saturating_mul(2), data))
        }
        K_CV_PIXEL_FORMAT_TYPE_444V | K_CV_PIXEL_FORMAT_TYPE_444F => {
            let data = copy_biplanar_444_to_planar(pool, image_buffer, width, height)?;
            Ok((PixelFormat::Yuv444, width, data))
        }
        other => Err(AppError::Media(format!(
            "SCK returned an unsupported pixel format FourCC=0x{other:08X}"
        ))),
    }
}

/// Compactly copies two-plane `420v` (1B/sample) or `P010` (2B/sample) data into `FrameBufferPool`.
fn copy_biplanar_420_or_p010(
    pool: &FrameBufferPool,
    image_buffer: *mut c_void,
    width: u32,
    height: u32,
    bytes_per_sample: usize,
) -> Result<Vec<u8>, AppError> {
    let row_bytes = (width as usize).saturating_mul(bytes_per_sample);
    let y_rows = height as usize;
    let uv_rows = y_rows / 2;
    let y_len = row_bytes.saturating_mul(y_rows);
    let uv_len = row_bytes.saturating_mul(uv_rows);

    // SAFETY: `image_buffer` has been locked by the caller.
    unsafe {
        let y_ptr = cv_pixel_buffer_get_base_address_of_plane(image_buffer, 0);
        let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(image_buffer, 0);
        let y_plane_h = cv_pixel_buffer_get_height_of_plane(image_buffer, 0);
        let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(image_buffer, 1);
        let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(image_buffer, 1);
        let uv_plane_h = cv_pixel_buffer_get_height_of_plane(image_buffer, 1);
        if y_ptr.is_null()
            || uv_ptr.is_null()
            || y_stride < row_bytes
            || uv_stride < row_bytes
            || y_plane_h < y_rows
            || uv_plane_h < uv_rows
        {
            return Err(AppError::Media(
                "Abnormal SCK bi-planar CVPixelBuffer geometry or stride".to_owned(),
            ));
        }
        let mut pooled = pool.acquire_sized(y_len + uv_len);
        let dst = pooled.as_vec_mut();
        let (dst_y, dst_uv) = dst.split_at_mut(y_len);
        let src_y = std::slice::from_raw_parts(y_ptr.cast::<u8>(), y_stride * y_plane_h);
        for row in 0..y_rows {
            dst_y[row * row_bytes..(row + 1) * row_bytes]
                .copy_from_slice(&src_y[row * y_stride..row * y_stride + row_bytes]);
        }
        let src_uv = std::slice::from_raw_parts(uv_ptr.cast::<u8>(), uv_stride * uv_plane_h);
        for row in 0..uv_rows {
            dst_uv[row * row_bytes..(row + 1) * row_bytes]
                .copy_from_slice(&src_uv[row * uv_stride..row * uv_stride + row_bytes]);
        }
        Ok(pooled.into_vec())
    }
}

/// Deinterleaves two-plane `444v` (Plane 0=`Y`, Plane 1=interleaved `CbCr`) into contiguous three
/// planes `Y + U + V`.
fn copy_biplanar_444_to_planar(
    pool: &FrameBufferPool,
    image_buffer: *mut c_void,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, AppError> {
    let w = width as usize;
    let h = height as usize;
    let plane_len = w.saturating_mul(h);
    // SAFETY: `image_buffer` has been locked by the caller.
    unsafe {
        let y_ptr = cv_pixel_buffer_get_base_address_of_plane(image_buffer, 0);
        let y_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(image_buffer, 0);
        let y_plane_h = cv_pixel_buffer_get_height_of_plane(image_buffer, 0);
        let uv_ptr = cv_pixel_buffer_get_base_address_of_plane(image_buffer, 1);
        let uv_stride = cv_pixel_buffer_get_bytes_per_row_of_plane(image_buffer, 1);
        let uv_plane_h = cv_pixel_buffer_get_height_of_plane(image_buffer, 1);
        if y_ptr.is_null()
            || uv_ptr.is_null()
            || y_stride < w
            || uv_stride < w.saturating_mul(2)
            || y_plane_h < h
            || uv_plane_h < h
        {
            return Err(AppError::Media(
                "Abnormal SCK 444v CVPixelBuffer geometry or stride".to_owned(),
            ));
        }
        let mut pooled = pool.acquire_sized(plane_len.saturating_mul(3));
        let dst = pooled.as_vec_mut();
        let (dst_y, rest) = dst.split_at_mut(plane_len);
        let (dst_u, dst_v) = rest.split_at_mut(plane_len);
        let src_y = std::slice::from_raw_parts(y_ptr.cast::<u8>(), y_stride * y_plane_h);
        let src_uv = std::slice::from_raw_parts(uv_ptr.cast::<u8>(), uv_stride * uv_plane_h);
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
        Ok(pooled.into_vec())
    }
}
