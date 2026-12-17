//! Windows 防窥保护幕原生高 DPI GDI 渲染模块：封面裁剪壁纸、品牌徽章、居中排版与双缓冲零泄漏绘制。
//!
//! 设计原因与约束：
//! - `MonitorPowerOff` 必须保持严格不透明纯黑且零素材解码、零文字/徽标；
//! - 全部 GDI 句柄（`HFONT` / `HBRUSH` / `HPEN` / `HBITMAP` / `HDC`）由 RAII 包装严格恢复并释放一次，
//!   避免 100+ 次 ON/OFF 循环后句柄泄漏；
//! - `CurtainArtworkCache` 驻留 GUI 线程本地存储，按当前运行期最多解码一次，`Off`/线程退出自动释放。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{cell::RefCell, ffi::c_void, mem::size_of, ptr::null_mut};

use nndesk_domain::PrivacyScreenMode;
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, RECT},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, AlphaBlend, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
            BLENDFUNCTION, BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
            CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen,
            CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER,
            DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint,
            FW_NORMAL, FW_SEMIBOLD, FillRect, HALFTONE, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN,
            InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, RGBQUAD, RoundRect, SRCCOPY,
            SelectObject, SetBkMode, SetBrushOrgEx, SetStretchBltMode, SetTextCharacterExtra,
            SetTextColor, StretchDIBits, TRANSPARENT,
        },
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::GetClientRect},
    },
    core::PCWSTR,
};

use super::{
    privacy_curtain_artwork::{
        BRAND_ICON_PNG, CurtainOverlayLayout, DecodedCurtainBitmap, OverlayRect,
        compute_cover_crop_rect, compute_overlay_layout, decode_brand_icon_bgra_from_bytes,
        decode_default_curtain_artwork_bgra, load_curtain_artwork_for_mode,
    },
    win_privacy_curtain_gui::active_mode,
};

const FONT_FACE: &str = "Microsoft YaHei UI";
const TITLE_TEXT: &str = "隐私防窥模式已开启";
const SUBTITLE_TEXT: &str = "此屏幕正在受到远程安全保护";
const BRAND_TEXT: &str = "nnDesk";
const HINT_PREFIX_TEXT: &str = "本机按";
const HINT_ACTION_TEXT: &str = "紧急退出并锁屏";

/// 组装 Win32 GDI `COLORREF` 颜色常量。
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

/// 将 DIP 尺寸按 DPI 缩放为整数像素。
fn dip_px(dpi: u32, dip: f32) -> i32 {
    let scale = dpi.max(96) as f32 / 96.0;
    (scale * dip).round().max(1.0) as i32
}

/// 将 UTF-8 文本编码为以 NUL 结尾的宽字符数组。
fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 拥有所有权的设备上下文：离开作用域自动 `DeleteDC`，绝不泄漏。
struct OwnedHdc(HDC);

impl Drop for OwnedHdc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 仅释放本模块通过 `CreateCompatibleDC` 创建且未转交的 DC。
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
}

/// 拥有所有权的 GDI 位图：离开作用域自动 `DeleteObject`。
struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 仅删除本模块创建且已从 DC 取消选中的位图。
            let _ = unsafe { DeleteObject(self.0.into()) };
        }
    }
}

/// 拥有所有权的纯色画刷。
struct OwnedBrush(HBRUSH);

impl OwnedBrush {
    /// 创建纯色画刷，失败时返回 `None` 由调用方跳过绘制。
    fn new(color: COLORREF) -> Option<Self> {
        // SAFETY: `CreateSolidBrush` 无前置条件，失败返回无效句柄。
        let handle = unsafe { CreateSolidBrush(color) };
        (!handle.is_invalid()).then_some(Self(handle))
    }
}

impl Drop for OwnedBrush {
    fn drop(&mut self) {
        // SAFETY: 仅删除本模块创建的画刷。
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}

/// 拥有所有权的画笔。
struct OwnedPen(HPEN);

impl OwnedPen {
    /// 创建指定宽度与颜色的实线画笔。
    fn new(color: COLORREF, width: i32) -> Option<Self> {
        // SAFETY: `CreatePen` 无前置条件，失败返回无效句柄。
        let handle = unsafe { CreatePen(PS_SOLID, width.max(1), color) };
        (!handle.is_invalid()).then_some(Self(handle))
    }
}

impl Drop for OwnedPen {
    fn drop(&mut self) {
        // SAFETY: 仅删除本模块创建的画笔。
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}

/// 拥有所有权的字体。
struct OwnedFont(HFONT);

impl Drop for OwnedFont {
    fn drop(&mut self) {
        // SAFETY: 仅删除本模块创建的字体。
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}

/// 选入 GDI 对象并在离开作用域时恢复先前对象，确保删除顺序严格安全。
struct SelectGuard {
    hdc: HDC,
    previous: HGDIOBJ,
}

impl SelectGuard {
    /// 将 `object` 选入 `hdc` 并记录旧对象供析构恢复。
    fn new(hdc: HDC, object: HGDIOBJ) -> Self {
        // SAFETY: `hdc` 有效且 `object` 为当前仍存活的 GDI 对象。
        let previous = unsafe { SelectObject(hdc, object) };
        Self { hdc, previous }
    }
}

impl Drop for SelectGuard {
    fn drop(&mut self) {
        if !self.previous.is_invalid() {
            // SAFETY: 恢复原对象，保证随后释放自有对象时其已不再被 DC 选中。
            let _ = unsafe { SelectObject(self.hdc, self.previous) };
        }
    }
}

/// 防窥幕布素材缓存：每个 GUI 线程活跃运行期最多解码一次壁纸与品牌图标。
struct CurtainArtworkCache {
    loaded: bool,
    artwork: Option<DecodedCurtainBitmap>,
    brand: Option<DecodedCurtainBitmap>,
}

impl CurtainArtworkCache {
    /// 构造尚未加载任何素材的空缓存。
    const fn new() -> Self {
        Self {
            loaded: false,
            artwork: None,
            brand: None,
        }
    }

    /// 仅在黑幕模式下加载一次素材；`MonitorPowerOff` 严格绕过解码器。
    fn ensure_loaded(&mut self, mode: PrivacyScreenMode) {
        if mode != PrivacyScreenMode::BlackoutCurtain || self.loaded {
            return;
        }
        self.loaded = true;
        self.artwork = load_curtain_artwork_for_mode(mode, decode_default_curtain_artwork_bgra)
            .ok()
            .flatten();
        self.brand = load_curtain_artwork_for_mode(mode, || {
            decode_brand_icon_bgra_from_bytes(BRAND_ICON_PNG)
        })
        .ok()
        .flatten();
    }

    /// 释放全部已解码位图缓冲。
    fn clear(&mut self) {
        self.loaded = false;
        self.artwork = None;
        self.brand = None;
    }
}

thread_local! {
    static CURTAIN_ARTWORK_CACHE: RefCell<CurtainArtworkCache> =
        const { RefCell::new(CurtainArtworkCache::new()) };
}

/// 释放当前 GUI 线程持有的防窥素材缓存（`Off` 成功与运行期销毁时调用）。
pub(crate) fn clear_curtain_artwork_cache() {
    CURTAIN_ARTWORK_CACHE.with(|cache| cache.borrow_mut().clear());
}

/// 用纯色填充客户区。
fn fill_solid(hdc: HDC, rect: &RECT, color: COLORREF) {
    let Some(brush) = OwnedBrush::new(color) else {
        return;
    };
    // SAFETY: `rect` 与 `hdc` 均有效，画刷在调用期间存活。
    let _ = unsafe { FillRect(hdc, rect, brush.0) };
}

/// 绘制带可选描边的圆角矩形（`RoundRect` 的椭圆参数为完整直径）。
fn draw_rounded_rect(
    hdc: HDC,
    rect: OverlayRect,
    radius: i32,
    fill: COLORREF,
    border: Option<(i32, COLORREF)>,
) {
    if rect.width <= 0 || rect.height <= 0 {
        return;
    }
    let Some(brush) = OwnedBrush::new(fill) else {
        return;
    };
    let _brush_selected = SelectGuard::new(hdc, brush.0.into());
    let pen = border.and_then(|(width, color)| OwnedPen::new(color, width));
    let _pen_selected = pen.as_ref().map(|pen| SelectGuard::new(hdc, pen.0.into()));
    let radius = radius.max(1).min(rect.width.min(rect.height) / 2).max(1);
    // SAFETY: 画刷/画笔已选入且参数合法；`RoundRect` 右/下边界为开区间故 +1。
    let _ = unsafe {
        RoundRect(
            hdc,
            rect.x,
            rect.y,
            rect.right() + 1,
            rect.bottom() + 1,
            radius * 2,
            radius * 2,
        )
    };
}

/// 在指定矩形内绘制居中单行文本（`Microsoft YaHei UI` + ClearType）。
fn draw_text_centered(
    hdc: HDC,
    rect: OverlayRect,
    text: &str,
    font_px: i32,
    weight: i32,
    color: COLORREF,
) {
    if rect.width <= 0 || rect.height <= 0 || font_px <= 0 {
        return;
    }
    let face = to_wide_null(FONT_FACE);
    // SAFETY: `face` 为有效 NUL 结尾宽字符串，字体参数均为合法枚举值。
    let font = unsafe {
        CreateFontW(
            -font_px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            PCWSTR(face.as_ptr()),
        )
    };
    if font.is_invalid() {
        return;
    }
    let font = OwnedFont(font);
    let _font_selected = SelectGuard::new(hdc, font.0.into());
    // SAFETY: 字体已选入，矩形与文本缓冲在调用期间有效。
    unsafe {
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, color);
        let _ = SetTextCharacterExtra(hdc, 0);
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut draw_rect = RECT {
            left: rect.x,
            top: rect.y,
            right: rect.right(),
            bottom: rect.bottom(),
        };
        let _ = DrawTextW(
            hdc,
            &mut wide,
            &mut draw_rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }
}

/// 以 `aspect-fill` 封面裁剪与 `HALFTONE` 高质量缩放绘制全屏壁纸。
fn draw_artwork_background(hdc: HDC, client: &RECT, artwork: &DecodedCurtainBitmap) {
    let width = (client.right - client.left).max(0);
    let height = (client.bottom - client.top).max(0);
    let Some(crop) =
        compute_cover_crop_rect(artwork.width, artwork.height, width as u32, height as u32)
    else {
        fill_solid(hdc, client, rgb(6, 13, 27));
        return;
    };
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: artwork.width as i32,
            biHeight: -(artwork.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD::default()],
    };
    // GDI `StretchDIBits` 的 `ySrc` 始终以位图底部为原点；顶向下 DIB（`biHeight < 0`）
    // 仍需把裁剪矩形的顶部坐标换算为自底向上的行偏移，才能保证奇数裁剪偏移像素精确。
    let src_y = (artwork.height as i32 - crop.y - crop.height).max(0);
    // SAFETY: 位图缓冲与 DIB 头在调用期间存活，负高度表示顶向下行序。
    unsafe {
        let _ = SetStretchBltMode(hdc, HALFTONE);
        let _ = SetBrushOrgEx(hdc, 0, 0, None);
        let _ = StretchDIBits(
            hdc,
            0,
            0,
            width,
            height,
            crop.x,
            src_y,
            crop.width,
            crop.height,
            Some(artwork.bgra.as_ptr().cast::<c_void>()),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}

/// 在预乘 alpha 空间对品牌图标执行双线性缩放，保持半透明边缘无黑边渗色。
fn scale_premultiplied_bgra(source: &DecodedCurtainBitmap, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let src_w = source.width as usize;
    let src_h = source.height as usize;
    let mut out = Vec::with_capacity((dst_w as usize) * (dst_h as usize) * 4);
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return out;
    }
    let sw = source.width as f32;
    let sh = source.height as f32;
    for y in 0..dst_h {
        let fy = (((y as f32 + 0.5) * sh / dst_h as f32) - 0.5).clamp(0.0, sh - 1.0);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let wy = fy - y0 as f32;
        for x in 0..dst_w {
            let fx = (((x as f32 + 0.5) * sw / dst_w as f32) - 0.5).clamp(0.0, sw - 1.0);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            let wx = fx - x0 as f32;
            for channel in 0..4 {
                let p00 = source.bgra[(y0 * src_w + x0) * 4 + channel] as f32;
                let p10 = source.bgra[(y0 * src_w + x1) * 4 + channel] as f32;
                let p01 = source.bgra[(y1 * src_w + x0) * 4 + channel] as f32;
                let p11 = source.bgra[(y1 * src_w + x1) * 4 + channel] as f32;
                let top = p00 * (1.0 - wx) + p10 * wx;
                let bottom = p01 * (1.0 - wx) + p11 * wx;
                let value = top * (1.0 - wy) + bottom * wy;
                out.push(value.round().clamp(0.0, 255.0) as u8);
            }
        }
    }
    out
}

/// 将预乘 BGRA 品牌图标缩放后通过临时 DIB Section + `AlphaBlend` 平滑合成到目标 DC。
fn draw_scaled_brand_icon(hdc: HDC, rect: OverlayRect, icon: &DecodedCurtainBitmap) {
    if rect.width <= 0 || rect.height <= 0 || icon.width == 0 || icon.height == 0 {
        return;
    }
    let dst_w = rect.width as u32;
    let dst_h = rect.height as u32;
    let pixels = scale_premultiplied_bgra(icon, dst_w, dst_h);
    if pixels.len() != (dst_w as usize) * (dst_h as usize) * 4 {
        return;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: dst_w as i32,
            biHeight: dst_h as i32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD::default()],
    };
    let mut bits: *mut c_void = null_mut();
    // SAFETY: `bmi` 合法且输出指针有效；失败返回错误不产生句柄泄漏。
    let Ok(bitmap) =
        (unsafe { CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) })
    else {
        return;
    };
    if bitmap.is_invalid() || bits.is_null() {
        if !bitmap.is_invalid() {
            // SAFETY: 无效/空缓冲路径立即释放已创建的位图。
            let _ = unsafe { DeleteObject(bitmap.into()) };
        }
        return;
    }
    let owned_bitmap = OwnedBitmap(bitmap);
    let row_bytes = (dst_w as usize) * 4;
    // SAFETY: DIB Section 缓冲大小严格为 `row_bytes * dst_h`，按自底向上行序写入。
    unsafe {
        let buffer = std::slice::from_raw_parts_mut(bits.cast::<u8>(), row_bytes * dst_h as usize);
        for y in 0..dst_h as usize {
            let src_start = y * row_bytes;
            let dst_start = (dst_h as usize - 1 - y) * row_bytes;
            buffer[dst_start..dst_start + row_bytes]
                .copy_from_slice(&pixels[src_start..src_start + row_bytes]);
        }
    }
    // SAFETY: 为合成图标创建临时内存 DC。
    let mem_dc = unsafe { CreateCompatibleDC(Some(hdc)) };
    if mem_dc.is_invalid() {
        return;
    }
    let owned_dc = OwnedHdc(mem_dc);
    let _selected = SelectGuard::new(owned_dc.0, owned_bitmap.0.into());
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    // SAFETY: 源/目标 DC 与位图均有效，像素为预乘 BGRA，1:1 合成到目标矩形。
    let _ = unsafe {
        AlphaBlend(
            hdc,
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            owned_dc.0,
            0,
            0,
            dst_w as i32,
            dst_h as i32,
            blend,
        )
    };
}

/// 绘制深色玻璃徽章底托与品牌图标（图标缺失时回退为字母 `N`）。
fn draw_brand_medallion(
    hdc: HDC,
    layout: &CurtainOverlayLayout,
    brand: Option<&DecodedCurtainBitmap>,
    dpi: u32,
) {
    let radius = (layout.medallion.width.min(layout.medallion.height) / 2).max(1);
    let border = dip_px(dpi, 1.5).clamp(1, 3);
    draw_rounded_rect(
        hdc,
        layout.medallion,
        radius,
        rgb(0x0C, 0x1A, 0x2E),
        Some((border, rgb(0x2F, 0x5B, 0x92))),
    );
    if let Some(icon) = brand {
        draw_scaled_brand_icon(hdc, layout.brand_icon, icon);
    } else {
        draw_text_centered(
            hdc,
            layout.brand_icon,
            "N",
            layout.brand_font_px.max(16),
            FW_SEMIBOLD.0 as i32,
            rgb(0x9D, 0xC8, 0xFF),
        );
    }
}

/// 绘制 `BlackoutCurtain` 完整视觉：壁纸或深蓝回退、品牌徽章、标题副标题与紧急退出提示条。
fn paint_blackout_curtain(hdc: HDC, hwnd: HWND, client: &RECT) {
    let width = (client.right - client.left).max(0);
    let height = (client.bottom - client.top).max(0);
    CURTAIN_ARTWORK_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.ensure_loaded(PrivacyScreenMode::BlackoutCurtain);
        let artwork = cache.artwork.as_ref();
        let brand = cache.brand.as_ref();
        if let Some(artwork) = artwork {
            draw_artwork_background(hdc, client, artwork);
        } else {
            fill_solid(hdc, client, rgb(6, 13, 27));
        }
        // SAFETY: `hwnd` 有效，查询失败返回 0 时按 96 DPI 兜底。
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let layout = compute_overlay_layout(width, height, dpi);
        draw_brand_medallion(hdc, &layout, brand, dpi);

        draw_text_centered(
            hdc,
            layout.brand_label,
            BRAND_TEXT,
            layout.brand_font_px,
            FW_SEMIBOLD.0 as i32,
            rgb(0x9D, 0xB8, 0xDF),
        );
        draw_text_centered(
            hdc,
            layout.title,
            TITLE_TEXT,
            layout.title_font_px,
            FW_SEMIBOLD.0 as i32,
            rgb(0xF1, 0xF6, 0xFF),
        );
        draw_text_centered(
            hdc,
            layout.subtitle,
            SUBTITLE_TEXT,
            layout.subtitle_font_px,
            FW_NORMAL.0 as i32,
            rgb(0xB4, 0xC5, 0xDC),
        );

        let hint_radius = (layout.hint_bar.height / 2).max(1);
        let thin_border = dip_px(dpi, 1.0).clamp(1, 2);
        draw_rounded_rect(
            hdc,
            layout.hint_bar,
            hint_radius,
            rgb(0x11, 0x20, 0x38),
            Some((thin_border, rgb(0x2B, 0x46, 0x6B))),
        );
        let keycap_radius = dip_px(dpi, 6.0).max(1);
        for keycap in [layout.keycap_ctrl, layout.keycap_alt, layout.keycap_p] {
            draw_rounded_rect(
                hdc,
                keycap,
                keycap_radius,
                rgb(0x1A, 0x2E, 0x4C),
                Some((thin_border, rgb(0x3D, 0x5E, 0x8C))),
            );
        }

        draw_text_centered(
            hdc,
            layout.hint_prefix,
            HINT_PREFIX_TEXT,
            layout.hint_font_px,
            FW_NORMAL.0 as i32,
            rgb(0x9F, 0xB6, 0xD4),
        );
        draw_text_centered(
            hdc,
            layout.keycap_ctrl,
            "Ctrl",
            layout.keycap_font_px,
            FW_SEMIBOLD.0 as i32,
            rgb(0xE6, 0xF0, 0xFF),
        );
        draw_text_centered(
            hdc,
            layout.plus_ctrl_alt,
            "+",
            layout.hint_font_px,
            FW_NORMAL.0 as i32,
            rgb(0x7E, 0x97, 0xB8),
        );
        draw_text_centered(
            hdc,
            layout.keycap_alt,
            "Alt",
            layout.keycap_font_px,
            FW_SEMIBOLD.0 as i32,
            rgb(0xE6, 0xF0, 0xFF),
        );
        draw_text_centered(
            hdc,
            layout.plus_alt_p,
            "+",
            layout.hint_font_px,
            FW_NORMAL.0 as i32,
            rgb(0x7E, 0x97, 0xB8),
        );
        draw_text_centered(
            hdc,
            layout.keycap_p,
            "P",
            layout.keycap_font_px,
            FW_SEMIBOLD.0 as i32,
            rgb(0xE6, 0xF0, 0xFF),
        );
        draw_text_centered(
            hdc,
            layout.hint_action,
            HINT_ACTION_TEXT,
            layout.hint_font_px,
            FW_NORMAL.0 as i32,
            rgb(0xD6, 0xE4, 0xF7),
        );
    });
}

/// 双缓冲资源集合：字段声明顺序确保析构时先恢复旧对象、再删位图、最后删内存 DC。
struct DoubleBuffer {
    _selected: SelectGuard,
    _bitmap: OwnedBitmap,
    dc: OwnedHdc,
}

/// 防窥幕布窗口 `WM_PAINT` 唯一入口：按当前模式双缓冲绘制并保证所有 GDI 句柄严格回收。
pub(crate) fn paint_curtain_window(hwnd: HWND) {
    let mode = active_mode();
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: `BeginPaint` 与函数末尾 `EndPaint` 严格配对。
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc.is_invalid() {
        return;
    }
    let mut client = RECT::default();
    // SAFETY: `hwnd` 有效，读取客户区矩形。
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
        // SAFETY: 提前返回前仍配对结束绘制。
        let _ = unsafe { EndPaint(hwnd, &ps) };
        return;
    }
    let width = (client.right - client.left).max(0);
    let height = (client.bottom - client.top).max(0);
    if width == 0 || height == 0 {
        let _ = unsafe { EndPaint(hwnd, &ps) };
        return;
    }

    let mut buffer: Option<DoubleBuffer> = None;
    let mut target_hdc = hdc;
    // SAFETY: 尝试创建兼容内存 DC 与位图，失败则回退直接绘制到窗口 DC。
    unsafe {
        let mem_dc = CreateCompatibleDC(Some(hdc));
        if !mem_dc.is_invalid() {
            let bitmap = CreateCompatibleBitmap(hdc, width, height);
            if !bitmap.is_invalid() {
                let selected = SelectGuard::new(mem_dc, bitmap.into());
                buffer = Some(DoubleBuffer {
                    _selected: selected,
                    _bitmap: OwnedBitmap(bitmap),
                    dc: OwnedHdc(mem_dc),
                });
                target_hdc = mem_dc;
            } else {
                let _ = DeleteDC(mem_dc);
            }
        }
    }

    let client_rect = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    match mode {
        PrivacyScreenMode::MonitorPowerOff => {
            // 真熄屏回退：严格不透明纯黑，零素材解码、零徽标/文字/辉光。
            fill_solid(target_hdc, &client_rect, rgb(0, 0, 0));
        }
        PrivacyScreenMode::BlackoutCurtain => {
            paint_blackout_curtain(target_hdc, hwnd, &client_rect);
        }
        PrivacyScreenMode::Off => {
            fill_solid(target_hdc, &client_rect, rgb(0, 0, 0));
        }
    }

    if let Some(buffer) = &buffer {
        // SAFETY: 双缓冲内容已绘制完成，整帧复制回窗口 DC。
        let _ = unsafe { BitBlt(hdc, 0, 0, width, height, Some(buffer.dc.0), 0, 0, SRCCOPY) };
    }
    let _ = unsafe { EndPaint(hwnd, &ps) };
}

/// 供窗口过程在 `WM_DPICHANGED` 时请求按新 DPI 重排并重绘整窗。
pub(crate) fn invalidate_curtain_for_dpi_change(hwnd: HWND) {
    // SAFETY: `hwnd` 为当前有效防窥幕布窗口。
    let _ = unsafe { InvalidateRect(Some(hwnd), None, true) };
}
