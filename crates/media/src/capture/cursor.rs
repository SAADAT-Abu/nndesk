//! Cross-platform cursor shape pixel conversion (COLOR / MONOCHROME / MASKED_COLOR -> RGBA32),
//! Win11 inverted XOR cursor high-contrast white halo composition, system `GetCursorInfo`
//! visibility cross-check and content fingerprint deduplication.
//!
//! @author kongweiguang

use nndesk_protocol::CursorShapeUpdate;

/// FNV-1a 64-bit offset basis, for computing the cursor shape content hash without external
/// dependencies.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Core fill pixel of inverted XOR cursors (an opaque dark charcoal core, paired with a 1px white
/// high-contrast outer outline, working on both dark and light backgrounds).
pub const XOR_CORE_RGBA: [u8; 4] = [20, 20, 20, 255];
/// 1px outer glow outline pixel of inverted XOR cursors (an opaque pure white high-contrast halo).
pub const XOR_HALO_RGBA: [u8; 4] = [255, 255, 255, 255];

/// Computes a stable 64-bit fingerprint of the cursor shape (size, hotspot, RGBA32 pixels), for the
/// viewer to cache by `shape_id`.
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

/// Converts a DXGI `COLOR` (BGRA32) cursor raw buffer into the compact RGBA32 `CursorShapeUpdate`
/// the protocol requires.
///
/// Compatibility fallback: when some Windows 11 / virtual display drivers report an inverted text
/// cursor as type `COLOR` with `Alpha` all `0` across the image
/// and non-zero RGB pixels present, it is automatically converted by the inverted XOR mask into "an
/// opaque dark core + a 1px white outline halo", so the cursor does not vanish fully transparent in
/// dark editors.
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

/// Converts DXGI `MONOCHROME` (top half AND mask + bottom half XOR mask) into an RGBA32 cursor of
/// "an opaque dark core + a 1px white high-contrast outline halo".
///
/// Design: the Windows 11 I-Beam text selection cursor usually uses monochrome inverted XOR
/// (`AND=1, XOR=1`); rendered directly as dark or transparent,
/// it blends completely into dark code editor backgrounds (such as `#1E1E1E`) and becomes
/// invisible; with a solid dark core + a full 8-neighbour 1px white halo (expanding the transparent
/// canvas by 1px at the edges and correcting the hotspot to match),
/// it stays crisp on both dark IDEs and pure white documents with 0 pixels of hotspot offset.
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

/// Converts DXGI `MASKED_COLOR` cursors (such as Windows 11 colour I-Beam text cursors with
/// inverted masks) into RGBA32,
/// turning every inverted XOR pixel into "an opaque dark core + a 1px white high-contrast outline
/// halo".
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

/// Merges legacy cursor deltas from the same capture cycle; when the new event has no shape, the
/// not-yet-dispatched bitmap is kept and the latest visibility flag synced.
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

/// Converts the top-left origin of DXGI's cursor bitmap into hotspot coordinates consistent with
/// Win32 `GetCursorInfo`.
/// Both coordinates are already in the display's local pixel space; the addition uses saturating
/// arithmetic so malformed driver data cannot overflow.
pub fn pointer_origin_to_hotspot(pointer_origin: (i32, i32), hotspot: (i32, i32)) -> (i32, i32) {
    (
        pointer_origin.0.saturating_add(hotspot.0),
        pointer_origin.1.saturating_add(hotspot.1),
    )
}

/// Combines DXGI `PointerPosition` with Win32 `GetCursorInfo(CURSOR_SHOWING)` to cross-check cursor
/// visibility and coordinates a second time.
///
/// Root-cause fix (the NVIDIA driver bug where the mouse disappears / teleports to the top-left
/// while dragging windows):
/// 1. when dragging a window enters the Win32 modal move loop, the NVIDIA driver often wrongly
///    reports `PointerPosition.Visible = false` and zeroes `Position` to `(0, 0)`,
///    and may even stop setting `LastMouseUpdateTime` in later desktop frames;
/// 2. the old `last_cursor_visible` short-circuit lock condition is removed: as long as
///    `os_showing == true` and the system global coordinates fall within this display's rectangle,
///    the cursor is judged to still be on this display, and the position is updated with system
///    relative coordinates (fully avoiding pollution by a fake `(0, 0)`).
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

/// Cross-checks the cursor state between DXGI and the OS `GetCursorInfo`; returns
/// `Some((visible, rel_pos))` when visibility or coordinates change.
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
            // The Win32 position is itself the hotspot; preferring it removes the offset between
            // DXGI's top-left origin and the hotspot.
            if let Some((true, true, rel_pos)) = os_local {
                return Some((true, rel_pos));
            }
            return Some((true, input.dxgi_pos));
        }
        // When DXGI reports hidden, GetCursorInfo(CURSOR_SHOWING) is verified a second time: if the
        // system cursor is showing on this display,
        // it is a driver misreport during dragging, so it stays shown and uses system screen
        // relative coordinates instead of DXGI's undefined (0, 0).
        if let Some((true, true, rel_pos)) = os_local {
            return Some((true, rel_pos));
        }
        return Some((false, input.prev_pos));
    }

    // When DXGI reports no mouse update the system cursor serves as a fallback; moving off the
    // current display also counts as a hidden migration.
    // PointerPosition.Visible cannot be trusted directly here, because it is only valid when
    // LastMouseUpdateTime is non-zero.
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

/// Generates a full 8-neighbour 1px white outline halo for cursors containing inverted XOR pixels;
/// if any XOR pixel sits on the image's outer edge, a 1px transparent border is added automatically
/// and `hotspot_x/y` shifted +1 to match, so the edge outline is never clipped.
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

/// Detects whether any inverted XOR pixel touches the top, bottom, left or right outer edge of the
/// bitmap.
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

/// Adds a 1px white outline to the transparent 8-neighbour pixels of inverted XOR pixels, so the
/// cursor stays clearly visible on both dark IDEs and light documents.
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
