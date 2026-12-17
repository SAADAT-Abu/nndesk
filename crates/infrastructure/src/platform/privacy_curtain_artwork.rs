//! 隐私防窥保护幕跨平台视觉素材、封面裁剪与 DPI 自适应布局纯逻辑模块。
//!
//! 设计原因与约束：
//! - 内嵌编译期 PNG 素材，离线零文件依赖且允许 Windows/macOS 复用同一壁纸与品牌徽标；
//! - `MonitorPowerOff` 回退纯黑幕布严格绕过任何图片解码，确保真熄屏回退不产生额外内存与绘制开销；
//! - 布局计算全部收敛在纯 Rust 函数中，按 DPI 缩放并在窄屏/竖屏自动折叠提示条为两行，
//!   所有矩形最终钳制在客户区内，供外置测试跨平台验证。
//!
//! @author kongweiguang

use nndesk_domain::PrivacyScreenMode;

/// 内嵌防窥壁纸 PNG（1344×756，16:9 不透明 sRGB，源图无损转码以控制二进制体积）。
pub const CURTAIN_ARTWORK_PNG: &[u8] =
    include_bytes!("../../../../resources/privacy/privacy-curtain.png");

/// 内嵌 `nnDesk` 256×256 品牌图标 PNG（含透明通道，解码为预乘 BGRA 用于平滑合成）。
pub const BRAND_ICON_PNG: &[u8] = include_bytes!("../../../../resources/icons/nndesk-256.png");

/// 防窥壁纸解码失败时的深海军蓝纯色回退背景。
pub const CURTAIN_FALLBACK_BG_RGB: (u8, u8, u8) = (0x06, 0x0D, 0x1B);

/// 解码后的顶向下 32 位 BGRA 位图：可直接供 Win32 `StretchDIBits`（负 `biHeight`）绘制。
///
/// 壁纸位图 alpha 固定为 `255`；品牌图标位图按 alpha 预乘 RGB，供 `AlphaBlend` 或软件合成使用。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedCurtainBitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// 源图到目标区域的居中 `aspect-fill` 裁剪矩形（源图像素坐标）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CoverCropRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// 客户区内的整数像素矩形（左上原点）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OverlayRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl OverlayRect {
    /// 右边界（开区间）。
    pub const fn right(&self) -> i32 {
        self.x + self.width
    }

    /// 下边界（开区间）。
    pub const fn bottom(&self) -> i32 {
        self.y + self.height
    }

    /// 判断矩形是否完全落在 `width × height` 客户区内。
    pub const fn is_inside(&self, width: i32, height: i32) -> bool {
        self.x >= 0
            && self.y >= 0
            && self.width >= 0
            && self.height >= 0
            && self.right() <= width
            && self.bottom() <= height
    }
}

/// 防窥幕布居中品牌与紧急退出提示条的 DPI 自适应布局结果。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CurtainOverlayLayout {
    pub client_width: i32,
    pub client_height: i32,
    pub dpi: u32,
    /// 窄屏/竖屏下提示条是否折叠为两行（键位行 + 退出说明行）。
    pub stacked_hint: bool,
    pub medallion: OverlayRect,
    pub brand_icon: OverlayRect,
    pub brand_label: OverlayRect,
    pub brand_font_px: i32,
    pub title: OverlayRect,
    pub title_font_px: i32,
    pub subtitle: OverlayRect,
    pub subtitle_font_px: i32,
    pub hint_bar: OverlayRect,
    pub hint_prefix: OverlayRect,
    pub keycap_ctrl: OverlayRect,
    pub plus_ctrl_alt: OverlayRect,
    pub keycap_alt: OverlayRect,
    pub plus_alt_p: OverlayRect,
    pub keycap_p: OverlayRect,
    pub hint_action: OverlayRect,
    pub hint_font_px: i32,
    pub keycap_font_px: i32,
}

impl CurtainOverlayLayout {
    /// 返回布局中全部可见矩形，供外置测试统一校验边界约束。
    pub fn all_rects(&self) -> [OverlayRect; 13] {
        [
            self.medallion,
            self.brand_icon,
            self.brand_label,
            self.title,
            self.subtitle,
            self.hint_bar,
            self.hint_prefix,
            self.keycap_ctrl,
            self.plus_ctrl_alt,
            self.keycap_alt,
            self.plus_alt_p,
            self.keycap_p,
            self.hint_action,
        ]
    }
}

/// 将 PNG 字节解码为不透明顶向下 BGRA 壁纸位图；损坏或空尺寸输入返回可读错误供上层走纯色回退。
pub fn decode_curtain_artwork_bgra_from_bytes(
    png_bytes: &[u8],
) -> Result<DecodedCurtainBitmap, String> {
    let image = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
        .map_err(|err| format!("解码防窥壁纸 PNG 失败：{err}"))?;
    let rgb = image.to_rgb8();
    let (width, height) = rgb.dimensions();
    if width == 0 || height == 0 {
        return Err("防窥壁纸尺寸为 0".to_owned());
    }
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "防窥壁纸像素数量溢出".to_owned())?;
    let mut bgra = Vec::with_capacity(
        pixel_count
            .checked_mul(4)
            .ok_or_else(|| "防窥壁纸缓冲区尺寸溢出".to_owned())?,
    );
    for px in rgb.pixels() {
        bgra.extend_from_slice(&[px[2], px[1], px[0], 0xFF]);
    }
    Ok(DecodedCurtainBitmap {
        width,
        height,
        bgra,
    })
}

/// 解码内嵌默认防窥壁纸为不透明 BGRA 位图。
pub fn decode_default_curtain_artwork_bgra() -> Result<DecodedCurtainBitmap, String> {
    decode_curtain_artwork_bgra_from_bytes(CURTAIN_ARTWORK_PNG)
}

/// 将 PNG 字节解码为预乘 alpha 的顶向下 BGRA 品牌图标位图（适配 `AlphaBlend`）。
pub fn decode_brand_icon_bgra_from_bytes(png_bytes: &[u8]) -> Result<DecodedCurtainBitmap, String> {
    let image = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
        .map_err(|err| format!("解码品牌图标 PNG 失败：{err}"))?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err("品牌图标尺寸为 0".to_owned());
    }
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "品牌图标像素数量溢出".to_owned())?;
    let mut bgra = Vec::with_capacity(
        pixel_count
            .checked_mul(4)
            .ok_or_else(|| "品牌图标缓冲区尺寸溢出".to_owned())?,
    );
    for px in rgba.pixels() {
        let alpha = px[3];
        let premultiply =
            |channel: u8| -> u8 { ((u16::from(channel) * u16::from(alpha) + 127) / 255) as u8 };
        bgra.extend_from_slice(&[
            premultiply(px[2]),
            premultiply(px[1]),
            premultiply(px[0]),
            alpha,
        ]);
    }
    Ok(DecodedCurtainBitmap {
        width,
        height,
        bgra,
    })
}

/// 按模式决定是否执行壁纸解码：`MonitorPowerOff` 与 `Off` 严格绕过解码器，仅黑幕模式加载素材。
pub fn load_curtain_artwork_for_mode(
    mode: PrivacyScreenMode,
    decoder: impl FnOnce() -> Result<DecodedCurtainBitmap, String>,
) -> Result<Option<DecodedCurtainBitmap>, String> {
    match mode {
        PrivacyScreenMode::MonitorPowerOff | PrivacyScreenMode::Off => Ok(None),
        PrivacyScreenMode::BlackoutCurtain => decoder().map(Some),
    }
}

/// 计算源图到目标尺寸的居中 `aspect-fill` 裁剪矩形，保证不拉伸、不留黑边。
pub fn compute_cover_crop_rect(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Option<CoverCropRect> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    let src_aspect = f64::from(src_w) / f64::from(src_h);
    let dst_aspect = f64::from(dst_w) / f64::from(dst_h);
    let (crop_w, crop_h) = if src_aspect > dst_aspect {
        let width = (f64::from(src_h) * dst_aspect).round() as i64;
        (width.clamp(1, i64::from(src_w)), i64::from(src_h))
    } else {
        let height = (f64::from(src_w) / dst_aspect).round() as i64;
        (i64::from(src_w), height.clamp(1, i64::from(src_h)))
    };
    let x = (i64::from(src_w) - crop_w) / 2;
    let y = (i64::from(src_h) - crop_h) / 2;
    Some(CoverCropRect {
        x: x as i32,
        y: y as i32,
        width: crop_w as i32,
        height: crop_h as i32,
    })
}

/// 估算纯文本在指定 DIP 字号下的宽度：CJK 全角按 1 字宽、ASCII 按约 0.58 字宽、空格按 0.35 字宽。
fn estimate_text_width_dip(text: &str, font_dip: f32) -> f32 {
    let mut units = 0.0f32;
    for ch in text.chars() {
        if ch == ' ' {
            units += 0.35;
        } else if ch.is_ascii() {
            units += 0.58;
        } else {
            units += 1.0;
        }
    }
    units * font_dip
}

/// 将 DIP 尺寸换算为整数像素并保留最小 1px，避免极小缩放产生不可见零尺寸元素。
fn scaled_dim(u: f32, dip: f32) -> i32 {
    (dip * u).round().max(1.0) as i32
}

/// 将间距 DIP 换算为非负整数像素（允许极小屏缩为 0 以完整容纳内容）。
fn scaled_gap(u: f32, dip: f32) -> i32 {
    (dip * u).round().max(0.0) as i32
}

/// 单次布局计算的中间度量集合，避免在定位阶段重复估算文本宽度。
struct LayoutMetrics {
    medallion: i32,
    icon: i32,
    brand_font: i32,
    brand_h: i32,
    brand_w: i32,
    title_font: i32,
    title_h: i32,
    title_w: i32,
    subtitle_font: i32,
    subtitle_h: i32,
    subtitle_w: i32,
    hint_font: i32,
    keycap_font: i32,
    gap_badge_brand: i32,
    gap_brand_title: i32,
    gap_title_subtitle: i32,
    gap_subtitle_hint: i32,
    hint_h: i32,
    hint_w: i32,
    hint_line_h: i32,
    keycap_h: i32,
    keycap_ctrl_w: i32,
    keycap_alt_w: i32,
    keycap_p_w: i32,
    prefix_w: i32,
    action_w: i32,
    plus_w: i32,
    gap_prefix_ctrl: i32,
    gap_keycap_plus: i32,
    gap_plus_keycap: i32,
    gap_key_p_action: i32,
    gap_stack_lines: i32,
    stacked_top_y_offset: i32,
    content_width: i32,
    total_height: i32,
}

impl LayoutMetrics {
    /// 按每 DIP 像素比例与是否堆叠提示条计算完整度量。
    fn compute(u: f32, stacked: bool) -> Self {
        let medallion = scaled_dim(u, 84.0);
        let icon = scaled_dim(u, 62.0);
        let brand_font = scaled_dim(u, 14.0);
        let brand_h = scaled_dim(u, 20.0);
        let brand_w = (estimate_text_width_dip("nnDesk", 14.0) * u)
            .round()
            .max(1.0) as i32;
        let title_font = scaled_dim(u, 30.0);
        let title_h = scaled_dim(u, 40.0);
        let title_w = (estimate_text_width_dip("隐私防窥模式已开启", 30.0) * u)
            .round()
            .max(1.0) as i32;
        let subtitle_font = scaled_dim(u, 15.0);
        let subtitle_h = scaled_dim(u, 22.0);
        let subtitle_w = (estimate_text_width_dip("此屏幕正在受到远程安全保护", 15.0) * u)
            .round()
            .max(1.0) as i32;
        let hint_font = scaled_dim(u, 13.0);
        let keycap_font = scaled_dim(u, 12.5);
        let keycap_h = scaled_dim(u, 26.0);
        let hint_line_h = keycap_h.max(scaled_dim(u, 20.0));
        let hint_pad_x = scaled_gap(u, 16.0).max(1);
        let keycap_pad_x = scaled_gap(u, 8.0).max(1);
        let prefix_w = (estimate_text_width_dip("本机按", 13.0) * u)
            .round()
            .max(1.0) as i32;
        let action_w = (estimate_text_width_dip("紧急退出并锁屏", 13.0) * u)
            .round()
            .max(1.0) as i32;
        let plus_w = (estimate_text_width_dip("+", 12.0) * u).round().max(1.0) as i32;
        let keycap_text_w = |label: &str| -> i32 {
            ((estimate_text_width_dip(label, 12.5) * u).round() as i32)
                .max(1)
                .saturating_add(keycap_pad_x.saturating_mul(2))
        };
        let keycap_ctrl_w = keycap_text_w("Ctrl");
        let keycap_alt_w = keycap_text_w("Alt");
        let keycap_p_w = keycap_text_w("P");
        let gap_badge_brand = scaled_gap(u, 10.0);
        let gap_brand_title = scaled_gap(u, 14.0);
        let gap_title_subtitle = scaled_gap(u, 6.0);
        let gap_subtitle_hint = scaled_gap(u, 24.0);
        let gap_prefix_ctrl = scaled_gap(u, 8.0);
        let gap_keycap_plus = scaled_gap(u, 5.0);
        let gap_plus_keycap = scaled_gap(u, 5.0);
        let gap_key_p_action = scaled_gap(u, 10.0);
        let gap_stack_lines = scaled_gap(u, 6.0);
        let stacked_top_y_offset = scaled_gap(u, 10.0);
        let stacked_bottom_gap = scaled_gap(u, 10.0);

        let key_row_w = prefix_w
            + gap_prefix_ctrl
            + keycap_ctrl_w
            + gap_keycap_plus
            + plus_w
            + gap_plus_keycap
            + keycap_alt_w
            + gap_keycap_plus
            + plus_w
            + gap_plus_keycap
            + keycap_p_w;
        let (hint_w, hint_h) = if stacked {
            let inner_w = key_row_w.max(action_w);
            (
                inner_w.saturating_add(hint_pad_x.saturating_mul(2)),
                stacked_top_y_offset
                    .saturating_add(hint_line_h)
                    .saturating_add(gap_stack_lines)
                    .saturating_add(hint_line_h)
                    .saturating_add(stacked_bottom_gap),
            )
        } else {
            let single_row_w = key_row_w
                .saturating_add(gap_key_p_action)
                .saturating_add(action_w);
            (
                single_row_w.saturating_add(hint_pad_x.saturating_mul(2)),
                scaled_dim(u, 46.0).max(hint_line_h),
            )
        };
        let content_width = medallion
            .max(brand_w)
            .max(title_w)
            .max(subtitle_w)
            .max(hint_w);
        let total_height = medallion
            + gap_badge_brand
            + brand_h
            + gap_brand_title
            + title_h
            + gap_title_subtitle
            + subtitle_h
            + gap_subtitle_hint
            + hint_h;
        Self {
            medallion,
            icon,
            brand_font,
            brand_h,
            brand_w,
            title_font,
            title_h,
            title_w,
            subtitle_font,
            subtitle_h,
            subtitle_w,
            hint_font,
            keycap_font,
            gap_badge_brand,
            gap_brand_title,
            gap_title_subtitle,
            gap_subtitle_hint,
            hint_h,
            hint_w,
            hint_line_h,
            keycap_h,
            keycap_ctrl_w,
            keycap_alt_w,
            keycap_p_w,
            prefix_w,
            action_w,
            plus_w,
            gap_prefix_ctrl,
            gap_keycap_plus,
            gap_plus_keycap,
            gap_key_p_action,
            gap_stack_lines,
            stacked_top_y_offset,
            content_width,
            total_height,
        }
    }
}

/// 将矩形钳制到 `width × height` 客户区内，避免取整或极小屏导致任何绘制越界。
fn clamp_rect(rect: OverlayRect, width: i32, height: i32) -> OverlayRect {
    let x = rect.x.clamp(0, width);
    let y = rect.y.clamp(0, height);
    OverlayRect {
        x,
        y,
        width: rect.width.max(0).min(width - x),
        height: rect.height.max(0).min(height - y),
    }
}

/// 计算防窥幕布品牌与紧急退出提示条的 DPI 自适应布局。
///
/// 设计取舍：先在目标 DPI 下估算单行/双行所需尺寸，再按可用客户区等比缩放并居中，
/// 使 100%–250% DPI 与 9:16 竖屏、超宽屏、极小屏均保持完整可读且零越界。
pub fn compute_overlay_layout(client_w: i32, client_h: i32, dpi: u32) -> CurtainOverlayLayout {
    let width = client_w.max(0);
    let height = client_h.max(0);
    let dpi = if dpi == 0 { 96 } else { dpi };
    if width == 0 || height == 0 {
        return CurtainOverlayLayout {
            client_width: width,
            client_height: height,
            dpi,
            ..CurtainOverlayLayout::default()
        };
    }
    let scale = dpi as f32 / 96.0;
    let margin = (12.0 * scale)
        .min(width as f32 * 0.04)
        .min(height as f32 * 0.04)
        .max(2.0);
    let avail_w = (width as f32 - margin * 2.0).max(1.0);
    let avail_h = (height as f32 - margin * 2.0).max(1.0);

    let base_single = LayoutMetrics::compute(scale, false);
    let portrait = width < height;
    let stacked = portrait || base_single.hint_w as f32 > avail_w;
    let base = LayoutMetrics::compute(scale, stacked);
    let fit = (avail_w / base.content_width.max(1) as f32)
        .min(avail_h / base.total_height.max(1) as f32)
        .clamp(0.05, 1.0);
    let u = scale * fit;
    let m = LayoutMetrics::compute(u, stacked);

    let center_x = |item_w: i32| ((width - item_w) / 2).max(0);
    let top = ((height - m.total_height) / 2).max(0);
    let mut y = top;

    let medallion = OverlayRect {
        x: center_x(m.medallion),
        y,
        width: m.medallion,
        height: m.medallion,
    };
    let icon_offset = (m.medallion - m.icon) / 2;
    let brand_icon = OverlayRect {
        x: medallion.x + icon_offset,
        y: medallion.y + icon_offset,
        width: m.icon,
        height: m.icon,
    };
    y += m.medallion + m.gap_badge_brand;

    let brand_label = OverlayRect {
        x: center_x(m.brand_w),
        y,
        width: m.brand_w,
        height: m.brand_h,
    };
    y += m.brand_h + m.gap_brand_title;

    let title = OverlayRect {
        x: center_x(m.title_w),
        y,
        width: m.title_w,
        height: m.title_h,
    };
    y += m.title_h + m.gap_title_subtitle;

    let subtitle = OverlayRect {
        x: center_x(m.subtitle_w),
        y,
        width: m.subtitle_w,
        height: m.subtitle_h,
    };
    y += m.subtitle_h + m.gap_subtitle_hint;

    let hint_bar = OverlayRect {
        x: center_x(m.hint_w),
        y,
        width: m.hint_w,
        height: m.hint_h,
    };

    let keycap_ctrl_w = m.keycap_ctrl_w;
    let keycap_alt_w = m.keycap_alt_w;
    let keycap_p_w = m.keycap_p_w;
    let plus_w = m.plus_w;
    let key_row_w = m.prefix_w
        + m.gap_prefix_ctrl
        + keycap_ctrl_w
        + m.gap_keycap_plus
        + plus_w
        + m.gap_plus_keycap
        + keycap_alt_w
        + m.gap_keycap_plus
        + plus_w
        + m.gap_plus_keycap
        + keycap_p_w;

    let (hint_prefix, keycap_ctrl, plus_ctrl_alt, keycap_alt, plus_alt_p, keycap_p, hint_action) =
        if stacked {
            let top_line_y = hint_bar.y + m.stacked_top_y_offset;
            let key_y = top_line_y + (m.hint_line_h - m.keycap_h) / 2;
            let mut x = hint_bar.x + ((m.hint_w - key_row_w) / 2).max(0);
            let prefix = OverlayRect {
                x,
                y: top_line_y,
                width: m.prefix_w,
                height: m.hint_line_h,
            };
            x += m.prefix_w + m.gap_prefix_ctrl;
            let ctrl = OverlayRect {
                x,
                y: key_y,
                width: keycap_ctrl_w,
                height: m.keycap_h,
            };
            x += keycap_ctrl_w + m.gap_keycap_plus;
            let plus_1 = OverlayRect {
                x,
                y: top_line_y,
                width: plus_w,
                height: m.hint_line_h,
            };
            x += plus_w + m.gap_plus_keycap;
            let alt = OverlayRect {
                x,
                y: key_y,
                width: keycap_alt_w,
                height: m.keycap_h,
            };
            x += keycap_alt_w + m.gap_keycap_plus;
            let plus_2 = OverlayRect {
                x,
                y: top_line_y,
                width: plus_w,
                height: m.hint_line_h,
            };
            x += plus_w + m.gap_plus_keycap;
            let key_p = OverlayRect {
                x,
                y: key_y,
                width: keycap_p_w,
                height: m.keycap_h,
            };
            let bottom_line_y = top_line_y + m.hint_line_h + m.gap_stack_lines;
            let action = OverlayRect {
                x: hint_bar.x + ((m.hint_w - m.action_w) / 2).max(0),
                y: bottom_line_y,
                width: m.action_w,
                height: m.hint_line_h,
            };
            (prefix, ctrl, plus_1, alt, plus_2, key_p, action)
        } else {
            let row_w = key_row_w + m.gap_key_p_action + m.action_w;
            let text_y = hint_bar.y + (m.hint_h - m.hint_line_h) / 2;
            let key_y = hint_bar.y + (m.hint_h - m.keycap_h) / 2;
            let mut x = hint_bar.x + ((m.hint_w - row_w) / 2).max(0);
            let prefix = OverlayRect {
                x,
                y: text_y,
                width: m.prefix_w,
                height: m.hint_line_h,
            };
            x += m.prefix_w + m.gap_prefix_ctrl;
            let ctrl = OverlayRect {
                x,
                y: key_y,
                width: keycap_ctrl_w,
                height: m.keycap_h,
            };
            x += keycap_ctrl_w + m.gap_keycap_plus;
            let plus_1 = OverlayRect {
                x,
                y: text_y,
                width: plus_w,
                height: m.hint_line_h,
            };
            x += plus_w + m.gap_plus_keycap;
            let alt = OverlayRect {
                x,
                y: key_y,
                width: keycap_alt_w,
                height: m.keycap_h,
            };
            x += keycap_alt_w + m.gap_keycap_plus;
            let plus_2 = OverlayRect {
                x,
                y: text_y,
                width: plus_w,
                height: m.hint_line_h,
            };
            x += plus_w + m.gap_plus_keycap;
            let key_p = OverlayRect {
                x,
                y: key_y,
                width: keycap_p_w,
                height: m.keycap_h,
            };
            x += keycap_p_w + m.gap_key_p_action;
            let action = OverlayRect {
                x,
                y: text_y,
                width: m.action_w,
                height: m.hint_line_h,
            };
            (prefix, ctrl, plus_1, alt, plus_2, key_p, action)
        };

    let clamp = |rect: OverlayRect| clamp_rect(rect, width, height);
    CurtainOverlayLayout {
        client_width: width,
        client_height: height,
        dpi,
        stacked_hint: stacked,
        medallion: clamp(medallion),
        brand_icon: clamp(brand_icon),
        brand_label: clamp(brand_label),
        brand_font_px: m.brand_font.max(1),
        title: clamp(title),
        title_font_px: m.title_font.max(1),
        subtitle: clamp(subtitle),
        subtitle_font_px: m.subtitle_font.max(1),
        hint_bar: clamp(hint_bar),
        hint_prefix: clamp(hint_prefix),
        keycap_ctrl: clamp(keycap_ctrl),
        plus_ctrl_alt: clamp(plus_ctrl_alt),
        keycap_alt: clamp(keycap_alt),
        plus_alt_p: clamp(plus_alt_p),
        keycap_p: clamp(keycap_p),
        hint_action: clamp(hint_action),
        hint_font_px: m.hint_font.max(1),
        keycap_font_px: m.keycap_font.max(1),
    }
}
