//! High-performance SIMD color space conversion based on `yuvutils-rs` (BGRA <-> NV12 / I420 /
//! YUV444),
//! strictly checking strides and the BT.709 matrix/range to avoid color casts and blurry small text
//! on the remote desktop.
//!
//! @author kongweiguang

pub mod high_fidelity;
pub mod layout;

use nndesk_application::AppError;
use yuvutils_rs::{
    BufferStoreMut, YuvBiPlanarImage, YuvBiPlanarImageMut, YuvConversionMode, YuvPlanarImage,
    YuvPlanarImageMut, bgra_to_yuv_nv12, bgra_to_yuv420, bgra_to_yuv444, yuv_nv12_to_bgra,
    yuv420_to_bgra, yuv444_to_bgra,
};

pub use high_fidelity::{AyuvLayout, P010Layout, ayuv_to_bgra_into, p010_to_bgra_into};
pub use layout::{ColorSpace, I420Layout, Nv12Layout, Yuv444Layout};
use layout::{validate_bgra_slice, validate_bgra_stride};

/// Converts a BGRA8 picture through SIMD into a contiguously stored NV12 (Y + interleaved UV)
/// buffer, reusing the target `dst_nv12` with zero extra allocation.
/// Handles any aligned row stride (when `uv_stride > width` it automatically avoids the strict
/// interleaved chroma length check in `yuvutils-rs 0.8.3`).
pub fn bgra_to_nv12_into(
    bgra: &[u8],
    bgra_stride: u32,
    layout: Nv12Layout,
    color_space: ColorSpace,
    dst_nv12: &mut Vec<u8>,
) -> Result<(), AppError> {
    validate_bgra_slice(bgra, layout.width, layout.height, bgra_stride)?;
    dst_nv12.resize(layout.total_len, 0);
    let (y_plane, uv_plane) = dst_nv12.split_at_mut(layout.y_len);
    let (matrix, range) = color_space.to_yuvutils();

    if layout.uv_stride == layout.width {
        let mut target = YuvBiPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(y_plane),
            y_stride: layout.y_stride,
            uv_plane: BufferStoreMut::Borrowed(&mut uv_plane[..layout.uv_len]),
            uv_stride: layout.uv_stride,
            width: layout.width,
            height: layout.height,
        };
        bgra_to_yuv_nv12(
            &mut target,
            bgra,
            bgra_stride,
            range,
            matrix,
            YuvConversionMode::Balanced,
        )
        .map_err(|err| AppError::Media(format!("BGRA -> NV12 color conversion failed: {err}")))
    } else {
        let chroma_h = (layout.height / 2) as usize;
        let width_usize = layout.width as usize;
        let mut uv_compact = vec![0u8; width_usize * chroma_h];
        let mut target = YuvBiPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(y_plane),
            y_stride: layout.y_stride,
            uv_plane: BufferStoreMut::Borrowed(&mut uv_compact),
            uv_stride: layout.width,
            width: layout.width,
            height: layout.height,
        };
        bgra_to_yuv_nv12(
            &mut target,
            bgra,
            bgra_stride,
            range,
            matrix,
            YuvConversionMode::Balanced,
        )
        .map_err(|err| AppError::Media(format!("BGRA -> NV12 color conversion failed: {err}")))?;
        let dst_stride = layout.uv_stride as usize;
        for row in 0..chroma_h {
            uv_plane[row * dst_stride..row * dst_stride + width_usize]
                .copy_from_slice(&uv_compact[row * width_usize..(row + 1) * width_usize]);
        }
        Ok(())
    }
}

/// Converts NV12 (separate or contiguous Y / UV planes) through SIMD into a BGRA8 buffer,
/// supporting any aligned row stride,
/// and reuses the capacity of the caller's `uv_scratch` and `dst_bgra` to remove per-frame aligned
/// UV rearrangement heap allocation and repeated zeroing.
///
/// Design notes and trade-offs:
/// - when `layout.uv_stride != layout.width` (such as macOS IOSurface 64B aligned or D3D11 256B
///   aligned strides),
///   the caller's reused `uv_scratch` stages the compact UV plane, achieving zero heap allocation
///   in steady state;
/// - if `dst_bgra.len() == dst_len` (such as a buffer pool reusing an already initialized length),
///   the whole-frame `resize` zero fill write-through is skipped, reaching maximum throughput with
///   zero `unsafe`.
pub fn nv12_planes_to_bgra_into_with_scratch(
    y_plane: &[u8],
    uv_plane: &[u8],
    layout: Nv12Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    uv_scratch: &mut Vec<u8>,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if y_plane.len() < layout.y_len || uv_plane.len() < layout.uv_len {
        return Err(AppError::Media(format!(
            "NV12 plane length is insufficient: y={} (expected>={}), uv={} (expected>={})",
            y_plane.len(),
            layout.y_len,
            uv_plane.len(),
            layout.uv_len
        )));
    }
    let dst_len = validate_bgra_stride(layout.width, layout.height, bgra_stride)?;
    if dst_bgra.len() != dst_len {
        dst_bgra.resize(dst_len, 0);
    }
    let (matrix, range) = color_space.to_yuvutils();

    if layout.uv_stride == layout.width {
        let image = YuvBiPlanarImage {
            y_plane: &y_plane[..layout.y_len],
            y_stride: layout.y_stride,
            uv_plane: &uv_plane[..layout.uv_len],
            uv_stride: layout.uv_stride,
            width: layout.width,
            height: layout.height,
        };
        yuv_nv12_to_bgra(
            &image,
            dst_bgra,
            bgra_stride,
            range,
            matrix,
            YuvConversionMode::Balanced,
        )
        .map_err(|err| AppError::Media(format!("NV12 -> BGRA color conversion failed: {err}")))
    } else {
        let chroma_h = (layout.height / 2) as usize;
        let width_usize = layout.width as usize;
        let src_stride = layout.uv_stride as usize;
        let compact_len = width_usize.saturating_mul(chroma_h);
        if uv_scratch.len() != compact_len {
            uv_scratch.resize(compact_len, 0);
        }
        for row in 0..chroma_h {
            uv_scratch[row * width_usize..(row + 1) * width_usize]
                .copy_from_slice(&uv_plane[row * src_stride..row * src_stride + width_usize]);
        }
        let image = YuvBiPlanarImage {
            y_plane: &y_plane[..layout.y_len],
            y_stride: layout.y_stride,
            uv_plane: &uv_scratch[..compact_len],
            uv_stride: layout.width,
            width: layout.width,
            height: layout.height,
        };
        yuv_nv12_to_bgra(
            &image,
            dst_bgra,
            bgra_stride,
            range,
            matrix,
            YuvConversionMode::Balanced,
        )
        .map_err(|err| AppError::Media(format!("NV12 -> BGRA color conversion failed: {err}")))
    }
}

/// Converts NV12 (separate or contiguous Y / UV planes) through SIMD into a BGRA8 buffer,
/// supporting any aligned row stride.
pub fn nv12_planes_to_bgra_into(
    y_plane: &[u8],
    uv_plane: &[u8],
    layout: Nv12Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    let mut uv_scratch = Vec::new();
    nv12_planes_to_bgra_into_with_scratch(
        y_plane,
        uv_plane,
        layout,
        color_space,
        bgra_stride,
        &mut uv_scratch,
        dst_bgra,
    )
}

/// Converts a contiguously stored NV12 buffer into BGRA8.
pub fn nv12_to_bgra_into(
    nv12: &[u8],
    layout: Nv12Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if nv12.len() < layout.total_len {
        return Err(AppError::Media(format!(
            "The NV12 buffer is too short: actual {}, expected at least {}",
            nv12.len(),
            layout.total_len
        )));
    }
    let (y_plane, uv_plane) = nv12.split_at(layout.y_len);
    nv12_planes_to_bgra_into(
        y_plane,
        &uv_plane[..layout.uv_len],
        layout,
        color_space,
        bgra_stride,
        dst_bgra,
    )
}

/// Converts BGRA8 through SIMD into contiguously stored I420 (Y + U + V), for OpenH264 software
/// encoding to consume directly.
pub fn bgra_to_i420_into(
    bgra: &[u8],
    bgra_stride: u32,
    layout: I420Layout,
    color_space: ColorSpace,
    dst_i420: &mut Vec<u8>,
) -> Result<(), AppError> {
    validate_bgra_slice(bgra, layout.width, layout.height, bgra_stride)?;
    dst_i420.resize(layout.total_len, 0);
    let (y_plane, rest) = dst_i420.split_at_mut(layout.y_len);
    let (u_plane, v_plane) = rest.split_at_mut(layout.u_len);
    let (matrix, range) = color_space.to_yuvutils();
    let mut target = YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y_plane),
        y_stride: layout.y_stride,
        u_plane: BufferStoreMut::Borrowed(u_plane),
        u_stride: layout.u_stride,
        v_plane: BufferStoreMut::Borrowed(&mut v_plane[..layout.v_len]),
        v_stride: layout.v_stride,
        width: layout.width,
        height: layout.height,
    };
    bgra_to_yuv420(
        &mut target,
        bgra,
        bgra_stride,
        range,
        matrix,
        YuvConversionMode::Balanced,
    )
    .map_err(|err| AppError::Media(format!("BGRA -> I420 color conversion failed: {err}")))
}

/// Converts three-plane I420 (allowing any separate strides, such as OpenH264 decode output)
/// through SIMD into BGRA8.
pub fn i420_planes_to_bgra_into(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    layout: I420Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if y_plane.len() < layout.y_len || u_plane.len() < layout.u_len || v_plane.len() < layout.v_len
    {
        return Err(AppError::Media(format!(
            "I420 plane length is insufficient: y={}/{}, u={}/{}, v={}/{}",
            y_plane.len(),
            layout.y_len,
            u_plane.len(),
            layout.u_len,
            v_plane.len(),
            layout.v_len
        )));
    }
    let dst_len = validate_bgra_stride(layout.width, layout.height, bgra_stride)?;
    dst_bgra.resize(dst_len, 0);
    let (matrix, range) = color_space.to_yuvutils();
    let image = YuvPlanarImage {
        y_plane: &y_plane[..layout.y_len],
        y_stride: layout.y_stride,
        u_plane: &u_plane[..layout.u_len],
        u_stride: layout.u_stride,
        v_plane: &v_plane[..layout.v_len],
        v_stride: layout.v_stride,
        width: layout.width,
        height: layout.height,
    };
    yuv420_to_bgra(&image, dst_bgra, bgra_stride, range, matrix)
        .map_err(|err| AppError::Media(format!("I420 -> BGRA color conversion failed: {err}")))
}

/// Converts a contiguously stored I420 buffer into BGRA8.
pub fn i420_to_bgra_into(
    i420: &[u8],
    layout: I420Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if i420.len() < layout.total_len {
        return Err(AppError::Media(format!(
            "The I420 buffer is too short: actual {}, expected at least {}",
            i420.len(),
            layout.total_len
        )));
    }
    let (y_plane, rest) = i420.split_at(layout.y_len);
    let (u_plane, v_plane) = rest.split_at(layout.u_len);
    i420_planes_to_bgra_into(
        y_plane,
        u_plane,
        &v_plane[..layout.v_len],
        layout,
        color_space,
        bgra_stride,
        dst_bgra,
    )
}

/// Converts BGRA8 through SIMD into full chroma YUV444 (Y + U + V), preventing blurry red/blue text
/// in code and documents.
pub fn bgra_to_yuv444_into(
    bgra: &[u8],
    bgra_stride: u32,
    layout: Yuv444Layout,
    color_space: ColorSpace,
    dst_yuv444: &mut Vec<u8>,
) -> Result<(), AppError> {
    validate_bgra_slice(bgra, layout.width, layout.height, bgra_stride)?;
    dst_yuv444.resize(layout.total_len, 0);
    let (y_plane, rest) = dst_yuv444.split_at_mut(layout.y_len);
    let (u_plane, v_plane) = rest.split_at_mut(layout.u_len);
    let (matrix, range) = color_space.to_yuvutils();
    let mut target = YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y_plane),
        y_stride: layout.y_stride,
        u_plane: BufferStoreMut::Borrowed(u_plane),
        u_stride: layout.u_stride,
        v_plane: BufferStoreMut::Borrowed(&mut v_plane[..layout.v_len]),
        v_stride: layout.v_stride,
        width: layout.width,
        height: layout.height,
    };
    bgra_to_yuv444(
        &mut target,
        bgra,
        bgra_stride,
        range,
        matrix,
        YuvConversionMode::Balanced,
    )
    .map_err(|err| AppError::Media(format!("BGRA -> YUV444 color conversion failed: {err}")))
}

/// Converts contiguously stored YUV444 three planes through SIMD into BGRA8.
pub fn yuv444_to_bgra_into(
    yuv444: &[u8],
    layout: Yuv444Layout,
    color_space: ColorSpace,
    bgra_stride: u32,
    dst_bgra: &mut Vec<u8>,
) -> Result<(), AppError> {
    if yuv444.len() < layout.total_len {
        return Err(AppError::Media(format!(
            "The YUV444 buffer is too short: actual {}, expected at least {}",
            yuv444.len(),
            layout.total_len
        )));
    }
    let dst_len = validate_bgra_stride(layout.width, layout.height, bgra_stride)?;
    dst_bgra.resize(dst_len, 0);
    let (y_plane, rest) = yuv444.split_at(layout.y_len);
    let (u_plane, v_plane) = rest.split_at(layout.u_len);
    let (matrix, range) = color_space.to_yuvutils();
    let image = YuvPlanarImage {
        y_plane,
        y_stride: layout.y_stride,
        u_plane,
        u_stride: layout.u_stride,
        v_plane: &v_plane[..layout.v_len],
        v_stride: layout.v_stride,
        width: layout.width,
        height: layout.height,
    };
    yuv444_to_bgra(&image, dst_bgra, bgra_stride, range, matrix)
        .map_err(|err| AppError::Media(format!("YUV444 -> BGRA color conversion failed: {err}")))
}

/// Splits contiguously stored NV12 into contiguously stored I420 (with no chroma resampling loss),
/// for feeding NV12 capture sources into OpenH264.
pub fn nv12_to_i420_into(
    nv12: &[u8],
    src_layout: Nv12Layout,
    dst_layout: I420Layout,
    dst_i420: &mut Vec<u8>,
) -> Result<(), AppError> {
    if src_layout.width != dst_layout.width || src_layout.height != dst_layout.height {
        return Err(AppError::Media(
            "NV12 and I420 sizes do not match".to_owned(),
        ));
    }
    if nv12.len() < src_layout.total_len {
        return Err(AppError::Media(
            "The NV12 source buffer is too short".to_owned(),
        ));
    }
    dst_i420.resize(dst_layout.total_len, 0);
    let (src_y, src_uv) = nv12.split_at(src_layout.y_len);
    let (dst_y, dst_rest) = dst_i420.split_at_mut(dst_layout.y_len);
    let (dst_u, dst_v) = dst_rest.split_at_mut(dst_layout.u_len);

    let width = src_layout.width as usize;
    let height = src_layout.height as usize;
    for row in 0..height {
        let s_off = row * src_layout.y_stride as usize;
        let d_off = row * dst_layout.y_stride as usize;
        dst_y[d_off..d_off + width].copy_from_slice(&src_y[s_off..s_off + width]);
    }
    let chroma_w = width / 2;
    let chroma_h = height / 2;
    for row in 0..chroma_h {
        let s_row = &src_uv[row * src_layout.uv_stride as usize..];
        let u_row = &mut dst_u[row * dst_layout.u_stride as usize..];
        let v_row = &mut dst_v[row * dst_layout.v_stride as usize..];
        for col in 0..chroma_w {
            u_row[col] = s_row[col * 2];
            v_row[col] = s_row[col * 2 + 1];
        }
    }
    Ok(())
}

/// Interleaves and packs contiguously stored I420 into NV12, for feeding I420 frames into Windows
/// MF hardware encoders with zero color shift.
pub fn i420_to_nv12_into(
    i420: &[u8],
    src_layout: I420Layout,
    dst_layout: Nv12Layout,
    dst_nv12: &mut Vec<u8>,
) -> Result<(), AppError> {
    if src_layout.width != dst_layout.width || src_layout.height != dst_layout.height {
        return Err(AppError::Media(
            "I420 and NV12 sizes do not match".to_owned(),
        ));
    }
    if i420.len() < src_layout.total_len {
        return Err(AppError::Media(
            "The I420 source buffer is too short".to_owned(),
        ));
    }
    dst_nv12.resize(dst_layout.total_len, 0);
    let (src_y, src_rest) = i420.split_at(src_layout.y_len);
    let (src_u, src_v) = src_rest.split_at(src_layout.u_len);
    let (dst_y, dst_uv) = dst_nv12.split_at_mut(dst_layout.y_len);

    let width = src_layout.width as usize;
    let height = src_layout.height as usize;
    for row in 0..height {
        let s_off = row * src_layout.y_stride as usize;
        let d_off = row * dst_layout.y_stride as usize;
        dst_y[d_off..d_off + width].copy_from_slice(&src_y[s_off..s_off + width]);
    }
    let chroma_w = width / 2;
    let chroma_h = height / 2;
    for row in 0..chroma_h {
        let u_row = &src_u[row * src_layout.u_stride as usize..];
        let v_row = &src_v[row * src_layout.v_stride as usize..];
        let d_row = &mut dst_uv[row * dst_layout.uv_stride as usize..];
        for col in 0..chroma_w {
            d_row[col * 2] = u_row[col];
            d_row[col * 2 + 1] = v_row[col];
        }
    }
    Ok(())
}
