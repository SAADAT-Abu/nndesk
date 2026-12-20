//! DXGI 显示器旋转的纯 Rust 坐标、脏区与 BGRA 像素变换。
//!
//! 这里不依赖 Windows 类型，以便所有平台复用同一套顺时针恢复数学；DXGI 原始枚举只在边界处归一化。
//!
//! @author kongweiguang

use nndesk_application::{AppError, ports::media::DirtyRect};

/// DXGI 桌面表面相对 upright 桌面的顺时针旋转量。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum DisplayRotation {
    #[default]
    Identity,
    Rotate90,
    Rotate180,
    Rotate270,
}

/// 以 duplication 描述为权威来源归一化旋转；仅在 UNSPECIFIED 时回退到 output 描述。
///
/// 未知枚举必须显式拒绝，避免把驱动新值静默解释成错误方向；两处已指定且不一致时保留 duplication 值并通知调用方记录诊断。
pub fn resolve_dxgi_rotation(
    dupl_raw: i32,
    output_raw: i32,
) -> Result<(DisplayRotation, bool), i32> {
    /// 将单个原始枚举拆成「未指定」或领域旋转，未知值原样返回供诊断。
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

    // 两个原始值都先验证，避免 authoritative 分支意外吞掉另一个接口返回的未知枚举。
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

/// 返回顺时针恢复后的尺寸；90°/270° 只交换宽高，不做缩放或裁剪。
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

/// 将 upright 目标像素反向映射到未旋转源像素，供 CPU 与 HLSL 保持完全一致的最近邻坐标契约。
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

/// 将源坐标系中的 half-open 脏区裁剪后前向变换到 upright 坐标系。
///
/// 使用 `x1/y1` 而非矩形宽高直接旋转，才能让奇数尺寸和单像素边界与逐像素反向映射严格一致。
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

/// 按任意源/目标步长复制 BGRA 并顺时针恢复方向，不修改任何色彩字节。
///
/// Buffer 长度按“最后一行只需有效像素字节”校验，允许 D3D11 `RowPitch` 尾部填充存在或缺失；失败时不写目标缓冲。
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
        return Err(AppError::Media("旋转 BGRA 尺寸不能为零".to_owned()));
    }
    let (dst_width, dst_height) = rotated_dimensions(src_width, src_height, rotation);
    let src_row_bytes = (src_width as usize)
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("旋转 BGRA 源行字节溢出".to_owned()))?;
    let dst_row_bytes = (dst_width as usize)
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("旋转 BGRA 目标行字节溢出".to_owned()))?;
    if src_stride < src_row_bytes || dst_stride < dst_row_bytes {
        return Err(AppError::Media(format!(
            "旋转 BGRA 步长不足：src={src_stride}/{src_row_bytes}, dst={dst_stride}/{dst_row_bytes}"
        )));
    }
    let src_required = (src_height as usize - 1)
        .checked_mul(src_stride)
        .and_then(|bytes| bytes.checked_add(src_row_bytes))
        .ok_or_else(|| AppError::Media("旋转 BGRA 源缓冲长度溢出".to_owned()))?;
    let dst_required = (dst_height as usize - 1)
        .checked_mul(dst_stride)
        .and_then(|bytes| bytes.checked_add(dst_row_bytes))
        .ok_or_else(|| AppError::Media("旋转 BGRA 目标缓冲长度溢出".to_owned()))?;
    if src.len() < src_required || dst.len() < dst_required {
        return Err(AppError::Media(format!(
            "旋转 BGRA 缓冲不足：src={}/{src_required}, dst={}/{dst_required}",
            src.len(),
            dst.len()
        )));
    }

    // Identity 是常见快速路径，按行复制同时保留两端步长填充，不引入逐像素开销。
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
