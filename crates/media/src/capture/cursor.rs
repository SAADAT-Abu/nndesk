//! 跨平台光标形状像素转换（COLOR / MONOCHROME / MASKED_COLOR → RGBA32）、
//! Win11 反色 XOR 光标高对比白边 Halo 合成、系统 `GetCursorInfo` 可见性交叉校验与内容指纹去重器。
//!
//! @author kongweiguang

use nndesk_protocol::CursorShapeUpdate;

/// FNV-1a 64 位偏移基值，用于无外部依赖计算光标形状内容哈希。
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64 位素数。
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 反色 XOR 光标核心填充像素（不透明深炭色核心，与外圈 1px 白色高对比描边配对，深浅背景通吃）。
pub const XOR_CORE_RGBA: [u8; 4] = [20, 20, 20, 255];
/// 反色 XOR 光标 1px 外发光描边像素（不透明纯白高对比 Halo）。
pub const XOR_HALO_RGBA: [u8; 4] = [255, 255, 255, 255];

/// 计算光标形状（尺寸、热点、RGBA32 像素）的稳定 64 位指纹，供主控端按 `shape_id` 缓存。
pub fn compute_cursor_shape_id(
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    rgba_pixels: &[u8],
) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for byte in width
        .to_le_bytes()
        .into_iter()
        .chain(height.to_le_bytes())
        .chain(hotspot_x.to_le_bytes())
        .chain(hotspot_y.to_le_bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    for &byte in rgba_pixels {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// 将 DXGI `COLOR`（BGRA32）光标原始缓冲区转换为协议要求的紧凑 RGBA32 `CursorShapeUpdate`。
///
/// 兼容兜底：当部分 Windows 11 / 虚拟屏驱动把反色文本光标以 `COLOR` 类型上报但整幅图像 `Alpha` 全为 `0`
/// 且存在非零 RGB 像素时，自动按反色 XOR 掩码转换为「不透明深色核心 + 1px 白色描边 Halo」，防止暗色编辑器下光标全透明消失。
pub fn convert_color_pointer_to_rgba(
    raw: &[u8],
    width: u32,
    height: u32,
    pitch: u32,
    hotspot_x: u16,
    hotspot_y: u16,
    visible: bool,
) -> Option<CursorShapeUpdate> {
    let w = u16::try_from(width).ok()?;
    let h = u16::try_from(height).ok()?;
    let row_bytes = (width as usize).checked_mul(4)?;
    let pitch_usize = pitch as usize;
    if w == 0
        || h == 0
        || pitch_usize < row_bytes
        || raw.len() < pitch_usize.checked_mul(height as usize)?
    {
        return None;
    }
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    let mut rgba = vec![0u8; row_bytes.checked_mul(height as usize)?];
    let mut any_nonzero_alpha = false;
    let mut any_nonzero_rgb = false;

    for y in 0..height as usize {
        let src_row = &raw[y * pitch_usize..y * pitch_usize + row_bytes];
        let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..width as usize {
            let s = x * 4;
            let b = src_row[s];
            let g = src_row[s + 1];
            let r = src_row[s + 2];
            let a = src_row[s + 3];
            dst_row[s] = r;
            dst_row[s + 1] = g;
            dst_row[s + 2] = b;
            dst_row[s + 3] = a;
            if a != 0 {
                any_nonzero_alpha = true;
            }
            if (r | g | b) != 0 {
                any_nonzero_rgb = true;
            }
        }
    }

    if !any_nonzero_alpha && any_nonzero_rgb {
        let mut xor_mask = vec![0u8; pixel_count];
        for idx in 0..pixel_count {
            let px = &mut rgba[idx * 4..idx * 4 + 4];
            if (px[0] | px[1] | px[2]) != 0 {
                px.copy_from_slice(&XOR_CORE_RGBA);
                xor_mask[idx] = 1;
            }
        }
        return Some(finalize_xor_cursor_with_halo(
            rgba, &xor_mask, w, h, hotspot_x, hotspot_y, visible,
        ));
    }

    let shape_id = compute_cursor_shape_id(w, h, hotspot_x, hotspot_y, &rgba);
    Some(CursorShapeUpdate {
        shape_id,
        visible,
        width: w,
        height: h,
        hotspot_x,
        hotspot_y,
        rgba_pixels: rgba,
    })
}

/// 将 DXGI `MONOCHROME`（上半 AND 掩码 + 下半 XOR 掩码）转换为「不透明深色核心 + 1px 白色高对比描边 Halo」RGBA32 光标。
///
/// 设计原因：Windows 11 I-Beam 竖线选字光标通常采用单色反色 XOR（`AND=1, XOR=1`），若直接按暗色或透明渲染，
/// 在暗色代码编辑器（如 `#1E1E1E`）背景下会完全融于背景看不见；通过深色实心核 + 完整 8 邻域 1px 白边 Halo（触边自动外扩 1px 透明画布并同步修正热点），
/// 无论深色 IDE 还是纯白文档均清晰锐利且热点 0 像素偏移。
pub fn convert_monochrome_pointer_to_rgba(
    raw: &[u8],
    width: u32,
    total_height: u32,
    pitch: u32,
    hotspot_x: u16,
    hotspot_y: u16,
    visible: bool,
) -> Option<CursorShapeUpdate> {
    if width == 0 || total_height < 2 || !total_height.is_multiple_of(2) {
        return None;
    }
    let height = total_height / 2;
    let w = u16::try_from(width).ok()?;
    let h = u16::try_from(height).ok()?;
    let pitch_usize = pitch as usize;
    if raw.len() < pitch_usize.checked_mul(total_height as usize)? {
        return None;
    }
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    let mut rgba = vec![0u8; pixel_count.checked_mul(4)?];
    let mut xor_mask = vec![0u8; pixel_count];
    let mut has_xor = false;

    for y in 0..height as usize {
        for x in 0..width as usize {
            let byte_idx = x >> 3;
            if byte_idx >= pitch_usize {
                continue;
            }
            let mask_bit = 0x80u8 >> (x & 7);
            let and_set = (raw[y * pitch_usize + byte_idx] & mask_bit) != 0;
            let xor_set = (raw[(y + height as usize) * pitch_usize + byte_idx] & mask_bit) != 0;
            let idx = y * width as usize + x;
            let px = &mut rgba[idx * 4..idx * 4 + 4];
            match (and_set, xor_set) {
                (false, false) => px.copy_from_slice(&[0, 0, 0, 255]),
                (false, true) => px.copy_from_slice(&[255, 255, 255, 255]),
                (true, true) => {
                    px.copy_from_slice(&XOR_CORE_RGBA);
                    xor_mask[idx] = 1;
                    has_xor = true;
                }
                (true, false) => px.copy_from_slice(&[0, 0, 0, 0]),
            }
        }
    }
    if has_xor {
        return Some(finalize_xor_cursor_with_halo(
            rgba, &xor_mask, w, h, hotspot_x, hotspot_y, visible,
        ));
    }
    let shape_id = compute_cursor_shape_id(w, h, hotspot_x, hotspot_y, &rgba);
    Some(CursorShapeUpdate {
        shape_id,
        visible,
        width: w,
        height: h,
        hotspot_x,
        hotspot_y,
        rgba_pixels: rgba,
    })
}

/// 将 DXGI `MASKED_COLOR` 光标（Windows 11 彩色带反色掩码 I-Beam 文本光标等）转换为 RGBA32，
/// 将所有反色 XOR 像素转换为「不透明深色核心 + 1px 白色高对比描边 Halo」。
pub fn convert_masked_color_pointer_to_rgba(
    raw: &[u8],
    width: u32,
    height: u32,
    pitch: u32,
    hotspot_x: u16,
    hotspot_y: u16,
    visible: bool,
) -> Option<CursorShapeUpdate> {
    let w = u16::try_from(width).ok()?;
    let h = u16::try_from(height).ok()?;
    let row_bytes = (width as usize).checked_mul(4)?;
    let pitch_usize = pitch as usize;
    if w == 0
        || h == 0
        || pitch_usize < row_bytes
        || raw.len() < pitch_usize.checked_mul(height as usize)?
    {
        return None;
    }
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    let mut rgba = vec![0u8; pixel_count.checked_mul(4)?];
    let mut xor_mask = vec![0u8; pixel_count];
    let mut has_xor = false;

    for y in 0..height as usize {
        let src_row = &raw[y * pitch_usize..y * pitch_usize + row_bytes];
        for x in 0..width as usize {
            let b = src_row[x * 4];
            let g = src_row[x * 4 + 1];
            let r = src_row[x * 4 + 2];
            let mask = src_row[x * 4 + 3];
            let idx = y * width as usize + x;
            let dst = &mut rgba[idx * 4..idx * 4 + 4];
            if mask == 0 {
                dst.copy_from_slice(&[r, g, b, 255]);
            } else if (r | g | b) != 0 {
                dst.copy_from_slice(&XOR_CORE_RGBA);
                xor_mask[idx] = 1;
                has_xor = true;
            } else {
                dst.copy_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    if has_xor {
        return Some(finalize_xor_cursor_with_halo(
            rgba, &xor_mask, w, h, hotspot_x, hotspot_y, visible,
        ));
    }
    let shape_id = compute_cursor_shape_id(w, h, hotspot_x, hotspot_y, &rgba);
    Some(CursorShapeUpdate {
        shape_id,
        visible,
        width: w,
        height: h,
        hotspot_x,
        hotspot_y,
        rgba_pixels: rgba,
    })
}

/// 合并同一采集周期的旧版光标增量；新事件没有形状时保留尚未派发的位图，并同步最新可见标志。
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn merge_cursor_info_updates(
    previous: Option<nndesk_application::ports::media::CursorInfo>,
    mut latest: nndesk_application::ports::media::CursorInfo,
) -> nndesk_application::ports::media::CursorInfo {
    if latest.shape_update.is_none()
        && let Some(previous) = previous
    {
        latest.shape_update = previous.shape_update.map(|mut shape| {
            shape.visible = latest.visible;
            shape
        });
    }
    latest
}

/// 将 DXGI 的光标位图左上角原点转换为与 Win32 `GetCursorInfo` 一致的热点坐标。
/// 两个坐标都已处于显示器局部像素系；加法使用饱和运算避免畸形驱动数据溢出。
pub fn pointer_origin_to_hotspot(pointer_origin: (i32, i32), hotspot: (i32, i32)) -> (i32, i32) {
    (
        pointer_origin.0.saturating_add(hotspot.0),
        pointer_origin.1.saturating_add(hotspot.1),
    )
}

/// 综合 DXGI `PointerPosition` 与 Win32 `GetCursorInfo(CURSOR_SHOWING)` 进行光标可见性与坐标二次交叉校验。
///
/// 根因修复（NVIDIA 驱动拖拽窗口鼠标消失 / 瞬移左上角 Bug）：
/// 1. 拖拽窗口进入 Win32 模态移动循环时，NVIDIA 驱动常误报 `PointerPosition.Visible = false` 且将 `Position` 清零为 `(0, 0)`，
///    甚至在后续桌面帧不再置位 `LastMouseUpdateTime`；
/// 2. 移除旧版 `last_cursor_visible` 短路锁死条件，只要 `os_showing == true` 且系统全局坐标落在本显示器矩形内，
///    即判定光标仍在本屏显示，并使用系统相对坐标更新位置（彻底避免被假 `(0, 0)` 污染）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorVisibilityCheckInput {
    pub mouse_updated: bool,
    pub dxgi_visible: bool,
    pub dxgi_pos: (i32, i32),
    pub os_cursor: Option<(bool, i32, i32)>,
    pub display_origin: (i32, i32),
    pub display_size: (u32, u32),
    pub prev_visible: bool,
    pub prev_pos: (i32, i32),
}

/// 执行 DXGI 与操作系统 `GetCursorInfo` 光标状态交叉校验；当可见性或坐标发生变化时返回 `Some((visible, rel_pos))`。
pub fn resolve_cursor_visibility_with_os_check(
    input: CursorVisibilityCheckInput,
) -> Option<(bool, (i32, i32))> {
    let disp_w = (input.display_size.0 as i32).max(1);
    let disp_h = (input.display_size.1 as i32).max(1);
    let os_local = input.os_cursor.map(|(showing, sx, sy)| {
        let rx = sx.saturating_sub(input.display_origin.0);
        let ry = sy.saturating_sub(input.display_origin.1);
        let inside = showing && rx >= 0 && rx < disp_w && ry >= 0 && ry < disp_h;
        (showing, inside, (rx, ry))
    });

    if input.mouse_updated {
        if input.dxgi_visible {
            // Win32 位点本身就是热点；优先采用它可消除 DXGI 左上角原点与热点之间的偏移。
            if let Some((true, true, rel_pos)) = os_local {
                return Some((true, rel_pos));
            }
            return Some((true, input.dxgi_pos));
        }
        // DXGI 报告隐藏时二次核验 GetCursorInfo(CURSOR_SHOWING)：若系统光标正显示在本屏内，
        // 说明属于驱动拖拽误报隐藏，保留显示并采用系统屏幕相对坐标而非 DXGI 未定义的 (0, 0)。
        if let Some((true, true, rel_pos)) = os_local {
            return Some((true, rel_pos));
        }
        return Some((false, input.prev_pos));
    }

    // 当 DXGI 未上报鼠标更新时利用系统光标兜底；移出当前显示器同样属于隐藏迁移。
    // 此处不能直接信任 PointerPosition.Visible，因为它仅在 LastMouseUpdateTime 非零时有效。
    if let Some((_showing, inside, rel_pos)) = os_local {
        if inside {
            if !input.prev_visible || rel_pos != input.prev_pos {
                return Some((true, rel_pos));
            }
        } else if input.prev_visible {
            return Some((false, input.prev_pos));
        }
    }
    None
}

/// 为包含反色 XOR 像素的光标生成完整 8 邻域 1px 白色描边 Halo；
/// 若任何 XOR 像素位于图像外边缘，则自动外扩 1px 透明边框并将 `hotspot_x/y` 同步 +1，杜绝边缘白边被裁剪。
fn finalize_xor_cursor_with_halo(
    mut rgba: Vec<u8>,
    xor_mask: &[u8],
    w: u16,
    h: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    visible: bool,
) -> CursorShapeUpdate {
    let w_usize = usize::from(w);
    let h_usize = usize::from(h);
    let touches_border = xor_touches_canvas_border(xor_mask, w_usize, h_usize);

    let (mut final_rgba, final_mask, final_w, final_h, final_hx, final_hy) =
        if touches_border && let (Some(pw), Some(ph)) = (w.checked_add(2), h.checked_add(2)) {
            let pw_usize = usize::from(pw);
            let ph_usize = usize::from(ph);
            let mut padded_rgba = vec![0u8; pw_usize * ph_usize * 4];
            let mut padded_mask = vec![0u8; pw_usize * ph_usize];
            for y in 0..h_usize {
                for x in 0..w_usize {
                    let src_idx = y * w_usize + x;
                    let dst_idx = (y + 1) * pw_usize + (x + 1);
                    padded_rgba[dst_idx * 4..dst_idx * 4 + 4]
                        .copy_from_slice(&rgba[src_idx * 4..src_idx * 4 + 4]);
                    padded_mask[dst_idx] = xor_mask[src_idx];
                }
            }
            (
                padded_rgba,
                padded_mask,
                pw,
                ph,
                hotspot_x.saturating_add(1),
                hotspot_y.saturating_add(1),
            )
        } else {
            apply_white_outline_to_xor_rgba(&mut rgba, xor_mask, w_usize, h_usize);
            let shape_id = compute_cursor_shape_id(w, h, hotspot_x, hotspot_y, &rgba);
            return CursorShapeUpdate {
                shape_id,
                visible,
                width: w,
                height: h,
                hotspot_x,
                hotspot_y,
                rgba_pixels: rgba,
            };
        };

    apply_white_outline_to_xor_rgba(
        &mut final_rgba,
        &final_mask,
        usize::from(final_w),
        usize::from(final_h),
    );
    let shape_id = compute_cursor_shape_id(final_w, final_h, final_hx, final_hy, &final_rgba);
    CursorShapeUpdate {
        shape_id,
        visible,
        width: final_w,
        height: final_h,
        hotspot_x: final_hx,
        hotspot_y: final_hy,
        rgba_pixels: final_rgba,
    }
}

/// 检测是否存在紧贴位图上下左右外边缘的反色 XOR 像素。
fn xor_touches_canvas_border(xor_mask: &[u8], w: usize, h: usize) -> bool {
    if w == 0 || h == 0 || xor_mask.len() != w * h {
        return false;
    }
    for y in 0..h {
        for x in 0..w {
            if xor_mask[y * w + x] != 0 && (x == 0 || y == 0 || x + 1 == w || y + 1 == h) {
                return true;
            }
        }
    }
    false
}

/// 为反色 XOR 像素的 8 邻域透明像素补充 1px 白色描边，保证深色 IDE 与浅色文档下光标均清晰可见。
fn apply_white_outline_to_xor_rgba(rgba: &mut [u8], xor_mask: &[u8], w: usize, h: usize) {
    if w == 0 || h == 0 || xor_mask.len() != w * h {
        return;
    }
    for y in 0..h {
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(h - 1);
        for x in 0..w {
            let idx = y * w + x;
            if rgba[idx * 4 + 3] != 0 {
                continue;
            }
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(w - 1);
            let mut touches_xor = false;
            'neighbor: for ny in y0..=y1 {
                for nx in x0..=x1 {
                    if xor_mask[ny * w + nx] != 0 {
                        touches_xor = true;
                        break 'neighbor;
                    }
                }
            }
            if touches_xor {
                rgba[idx * 4..idx * 4 + 4].copy_from_slice(&XOR_HALO_RGBA);
            }
        }
    }
}
