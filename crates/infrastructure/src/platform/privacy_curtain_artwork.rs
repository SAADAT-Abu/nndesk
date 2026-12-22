//! 隐私防窥保护幕跨平台视觉素材、封面裁剪、抗锯齿软件光栅与 DPI 自适应布局纯逻辑模块。
//!
//! 约束：`MonitorPowerOff`/`Off` 严格绕过图片解码；布局由原生或回退度量驱动并统一等比收缩；
//! 磨砂玻璃与径向辉光用纯 Rust SDF 预乘 BGRA 光栅生成，跨平台可测且零锯齿 GDI 圆角调用。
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

/// 各排版角色的逻辑字号（DIP），供原生字体创建与跨平台回退度量共享单一真值。
pub const BRAND_FONT_DIP: f32 = 14.0;
pub const TITLE_FONT_DIP: f32 = 30.0;
pub const SUBTITLE_FONT_DIP: f32 = 15.0;
pub const HINT_FONT_DIP: f32 = 13.0;
pub const KEYCAP_FONT_DIP: f32 = 12.5;
/// 品牌图标与背后柔光辉光的逻辑尺寸（DIP）。
pub const BRAND_ICON_DIP: f32 = 68.0;
pub const BRAND_GLOW_DIP: f32 = 104.0;

/// 解码后的顶向下 32 位 BGRA 位图：壁纸 alpha 为 255；图标与软件光栅为预乘 alpha。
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

/// 以 DIP 记录的单段文本宽高 `(width, height)`，DPI/缩放时线性乘以有效像素比例。
pub type TextExtent = (f32, f32);

/// 全部可见文本的原生/回退度量集合。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MeasuredOverlayText {
    pub brand: TextExtent,
    pub title: TextExtent,
    pub subtitle: TextExtent,
    pub prefix: TextExtent,
    pub ctrl: TextExtent,
    pub alt: TextExtent,
    pub p: TextExtent,
    pub plus: TextExtent,
    pub action: TextExtent,
}

/// 防窥幕布居中品牌与紧急退出提示条的 DPI 自适应布局结果。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CurtainOverlayLayout {
    pub client_width: i32,
    pub client_height: i32,
    pub dpi: u32,
    /// 统一等比缩放系数（`1.0` 表示无需缩小，`< 1.0` 表示窄屏/竖屏/极小屏等比收缩）。
    pub fit: f32,
    /// 窄屏/竖屏下提示条是否折叠为两行（键位行 + 退出说明行）。
    pub stacked_hint: bool,
    pub brand_glow: OverlayRect,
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
            self.brand_glow,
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

/// 公共 PNG 解码：不透明模式输出壁纸 BGRA，预乘模式输出适配 `AlphaBlend` 的品牌图标 BGRA。
fn decode_png_bgra(
    png_bytes: &[u8],
    label: &str,
    premultiply: bool,
) -> Result<DecodedCurtainBitmap, String> {
    let image = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
        .map_err(|err| format!("Failed to decode the {label} PNG: {err}"))?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err(format!("{label} size is 0"));
    }
    let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
    for px in rgba.pixels() {
        let a = px[3];
        let pre = |c: u8| {
            if premultiply {
                ((u16::from(c) * u16::from(a) + 127) / 255) as u8
            } else {
                c
            }
        };
        let out_a = if premultiply { a } else { 0xFF };
        bgra.extend_from_slice(&[pre(px[2]), pre(px[1]), pre(px[0]), out_a]);
    }
    Ok(DecodedCurtainBitmap {
        width,
        height,
        bgra,
    })
}

/// 将 PNG 字节解码为不透明顶向下 BGRA 壁纸位图（损坏/空尺寸返回可读错误走纯色回退）。
pub fn decode_curtain_artwork_bgra_from_bytes(
    png_bytes: &[u8],
) -> Result<DecodedCurtainBitmap, String> {
    decode_png_bgra(png_bytes, "privacy wallpaper", false)
}

/// 解码内嵌默认防窥壁纸为不透明 BGRA 位图。
pub fn decode_default_curtain_artwork_bgra() -> Result<DecodedCurtainBitmap, String> {
    decode_curtain_artwork_bgra_from_bytes(CURTAIN_ARTWORK_PNG)
}

/// 将 PNG 字节解码为预乘 alpha 的顶向下 BGRA 品牌图标位图（适配 `AlphaBlend`）。
pub fn decode_brand_icon_bgra_from_bytes(png_bytes: &[u8]) -> Result<DecodedCurtainBitmap, String> {
    decode_png_bgra(png_bytes, "brand icon", true)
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

/// 将 RGBA 颜色按覆盖率与层 alpha 量化为预乘 BGRA 字节，严格保持通道不超过 alpha。
fn premultiplied_u8(rgba: [u8; 4], coverage: f32) -> [u8; 4] {
    let cov = coverage.clamp(0.0, 1.0);
    let a = f32::from(rgba[3]);
    let q = |c: u8| (f32::from(c) * a / 255.0 * cov).round() as u8;
    [q(rgba[2]), q(rgba[1]), q(rgba[0]), (a * cov).round() as u8]
}

/// 以有向距离场（SDF）软件光栅生成抗锯齿圆角矩形/胶囊，输出顶向下预乘 BGRA 位图。
///
/// `coverage = clamp(0.5 - signed_distance, 0..1)` 给出 1px 平滑边缘，填充与描边分层合成。
pub fn rasterize_aa_rounded_rect_bgra(
    width: u32,
    height: u32,
    radius: f32,
    fill_rgba: [u8; 4],
    border_rgba: [u8; 4],
    border_px: f32,
) -> DecodedCurtainBitmap {
    let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
    if width == 0 || height == 0 {
        return DecodedCurtainBitmap {
            width,
            height,
            bgra,
        };
    }
    let (half_w, half_h) = (width as f32 * 0.5, height as f32 * 0.5);
    let corner = radius.clamp(0.0, half_w.min(half_h));
    let border = border_px.max(0.0);
    for y in 0..height {
        let py = y as f32 + 0.5 - half_h;
        for x in 0..width {
            let px = x as f32 + 0.5 - half_w;
            let qx = px.abs() - (half_w - corner);
            let qy = py.abs() - (half_h - corner);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let dist = outside + qx.max(qy).min(0.0) - corner;
            let outer = (0.5 - dist).clamp(0.0, 1.0);
            if outer <= 0.0 {
                bgra.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let inner = if border > 0.0 {
                (0.5 - (dist + border)).clamp(0.0, 1.0)
            } else {
                outer
            };
            let fill = premultiplied_u8(fill_rgba, inner);
            let edge = premultiplied_u8(border_rgba, (outer - inner).max(0.0));
            bgra.extend_from_slice(&[
                fill[0].saturating_add(edge[0]),
                fill[1].saturating_add(edge[1]),
                fill[2].saturating_add(edge[2]),
                fill[3].saturating_add(edge[3]),
            ]);
        }
    }
    DecodedCurtainBitmap {
        width,
        height,
        bgra,
    }
}

/// 以径向平滑衰减软件光栅生成品牌图标背后的柔光蓝色氛围辉光（顶向下预乘 BGRA）。
pub fn rasterize_radial_glow_bgra(size: u32, center_rgba: [u8; 4]) -> DecodedCurtainBitmap {
    let mut bgra = Vec::with_capacity(size as usize * size as usize * 4);
    if size == 0 {
        return DecodedCurtainBitmap {
            width: 0,
            height: 0,
            bgra,
        };
    }
    let center = (size as f32 - 1.0) * 0.5;
    let radius = (size as f32 * 0.5).max(1.0);
    for y in 0..size {
        let dy = y as f32 - center;
        for x in 0..size {
            let dx = x as f32 - center;
            let t = (1.0 - (dx * dx + dy * dy).sqrt() / radius).clamp(0.0, 1.0);
            bgra.extend_from_slice(&premultiplied_u8(center_rgba, t * t * (3.0 - 2.0 * t)));
        }
    }
    DecodedCurtainBitmap {
        width: size,
        height: size,
        bgra,
    }
}

/// 保守估算单行文本 DIP 宽高：CJK 按 1.05 字宽、ASCII 按 0.70、空格 0.40，行高 1.4 倍。
fn estimate_text_extent(text: &str, font_dip: f32) -> TextExtent {
    let units: f32 = text
        .chars()
        .map(|ch| {
            if ch == ' ' {
                0.40
            } else if ch.is_ascii() {
                0.70
            } else {
                1.05
            }
        })
        .sum();
    (units * font_dip, (font_dip * 1.4).ceil())
}

/// 无原生文本度量时的保守 DIP 回退度量；`dpi` 仅对齐原生入口签名与零值兜底。
pub fn fallback_measured_text(dpi: u32) -> MeasuredOverlayText {
    let _ = dpi.max(96);
    MeasuredOverlayText {
        brand: estimate_text_extent("nnDesk", BRAND_FONT_DIP),
        title: estimate_text_extent("Privacy mode is on", TITLE_FONT_DIP),
        subtitle: estimate_text_extent(
            "This screen is under remote security protection",
            SUBTITLE_FONT_DIP,
        ),
        prefix: estimate_text_extent("Press", HINT_FONT_DIP),
        ctrl: estimate_text_extent("Ctrl", KEYCAP_FONT_DIP),
        alt: estimate_text_extent("Alt", KEYCAP_FONT_DIP),
        p: estimate_text_extent("P", KEYCAP_FONT_DIP),
        plus: estimate_text_extent("+", HINT_FONT_DIP),
        action: estimate_text_extent("to exit and lock the screen", HINT_FONT_DIP),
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

/// 将布局内全部矩形统一钳制到客户区，保证任何屏幕尺寸下都无越界绘制。
fn clamp_overlay_layout(mut layout: CurtainOverlayLayout) -> CurtainOverlayLayout {
    let (w, h) = (layout.client_width, layout.client_height);
    for rect in [
        &mut layout.brand_glow,
        &mut layout.brand_icon,
        &mut layout.brand_label,
        &mut layout.title,
        &mut layout.subtitle,
        &mut layout.hint_bar,
        &mut layout.hint_prefix,
        &mut layout.keycap_ctrl,
        &mut layout.plus_ctrl_alt,
        &mut layout.keycap_alt,
        &mut layout.plus_alt_p,
        &mut layout.keycap_p,
        &mut layout.hint_action,
    ] {
        *rect = clamp_rect(*rect, w, h);
    }
    layout
}

const SLOT_PREFIX: usize = 0;
const SLOT_CTRL: usize = 1;
const SLOT_PLUS1: usize = 2;
const SLOT_ALT: usize = 3;
const SLOT_PLUS2: usize = 4;
const SLOT_P: usize = 5;
const SLOT_ACTION: usize = 6;

/// 复用同一套横向排布算法：按前置间距排列，条带内垂直居中，整体以 `center_x` 居中。
fn place_hint_row(
    center_x: i32,
    band_y: i32,
    band_h: i32,
    specs: &[(usize, i32, i32, i32)],
    slots: &mut [OverlayRect; 7],
) {
    let total_w: i32 = specs.iter().map(|&(_, w, _, g)| w.max(0) + g.max(0)).sum();
    let mut x = center_x - total_w / 2;
    for &(slot, width, height, gap_before) in specs {
        x += gap_before.max(0);
        slots[slot] = OverlayRect {
            x,
            y: band_y + (band_h - height).max(0) / 2,
            width: width.max(0),
            height: height.max(0),
        };
        x += width.max(0);
    }
}

/// 在有效缩放系数 `u`（像素每 DIP）下构建未钳制布局，并返回自然内容宽高供等比收敛。
fn build_overlay_layout(
    client_w: i32,
    client_h: i32,
    dpi: u32,
    u: f32,
    stacked: bool,
    m: &MeasuredOverlayText,
    margin_px: i32,
) -> (CurtainOverlayLayout, i32, i32) {
    let scale = dpi.max(96) as f32 / 96.0;
    let px = |d: f32| -> i32 { (d * u).round().max(1.0) as i32 };
    let gap = |d: f32| -> i32 { (d * u).round().max(0.0) as i32 };
    let th = |e: TextExtent| -> i32 { (e.1 * u).ceil() as i32 + (4.0 * u).ceil() as i32 + 2 };
    let tw = |e: TextExtent| -> i32 { (e.0 * u).ceil().max(1.0) as i32 };
    let label = |e: TextExtent| -> i32 { (e.0 * u).ceil() as i32 + (6.0 * u).ceil() as i32 + 2 };
    let key = |e: TextExtent| -> i32 { (e.0 * u).ceil() as i32 + 2 * (10.0 * u).ceil() as i32 + 2 };
    let rect = |x: i32, y: i32, width: i32, height: i32| OverlayRect {
        x,
        y,
        width,
        height,
    };
    let max_of = |v: &[i32]| v.iter().copied().max().unwrap_or(1);
    let (brand_h, title_h, sub_h) = (th(m.brand), th(m.title), th(m.subtitle));
    let keycap_h = max_of(&[px(26.0), th(m.ctrl), th(m.alt), th(m.p)]);
    let line_h = max_of(&[keycap_h, th(m.prefix), th(m.action), th(m.plus)]);
    let glow = px(BRAND_GLOW_DIP);
    let icon = px(BRAND_ICON_DIP).min(glow);
    let (g_glow_brand, g_brand_title, g_title_sub, g_sub_hint) =
        (gap(10.0), gap(14.0), gap(6.0), gap(24.0));
    let (g_pre_ctrl, g_inline, g_action, g_stack, pad_st) =
        (gap(8.0), gap(5.0), gap(10.0), gap(6.0), gap(10.0));
    let pad_x = gap(16.0).max(1);
    let (p_w, a_w, plus_w) = (label(m.prefix), label(m.action), label(m.plus));
    let (ctrl_w, alt_w, key_p_w) = (key(m.ctrl), key(m.alt), key(m.p));
    let key_row_w = [p_w, ctrl_w, plus_w, alt_w, plus_w, key_p_w]
        .into_iter()
        .sum::<i32>()
        + g_pre_ctrl
        + 4 * g_inline;
    let (hint_w, hint_h) = if stacked {
        (
            (max_of(&[key_row_w, a_w]) + 2 * pad_x).max(1),
            (2 * (pad_st + line_h) + g_stack).max(1),
        )
    } else {
        (
            (key_row_w + g_action + a_w + 2 * pad_x).max(1),
            px(46.0).max(line_h + gap(16.0)),
        )
    };
    let total_h = glow
        + g_glow_brand
        + brand_h
        + g_brand_title
        + title_h
        + g_title_sub
        + sub_h
        + g_sub_hint
        + hint_h;
    let content_w = max_of(&[hint_w, glow, tw(m.brand), tw(m.title), tw(m.subtitle)]).max(1);
    let top = ((client_h - total_h) / 2).max(0);
    let cx = |w: i32| ((client_w - w) / 2).max(0);
    let avail_w = (client_w - margin_px * 2).max(1);
    let text_x = ((client_w - avail_w) / 2).max(0);
    let brand_glow = rect(cx(glow), top, glow, glow);
    let off = (glow - icon) / 2;
    let brand_icon = rect(brand_glow.x + off, top + off, icon, icon);
    let mut y = top + glow + g_glow_brand;
    // 品牌名/标题/副标题占满可用内容宽度，居中绘制时 ClearType 横向溢出永不被裁剪。
    let brand_label = rect(text_x, y, avail_w, brand_h);
    y += brand_h + g_brand_title;
    let title = rect(text_x, y, avail_w, title_h);
    y += title_h + g_title_sub;
    let subtitle = rect(text_x, y, avail_w, sub_h);
    y += sub_h + g_sub_hint;
    let hint_bar = rect(cx(hint_w), y, hint_w, hint_h);
    let mut slots = [OverlayRect::default(); 7];
    let bar_cx = hint_bar.x + hint_w / 2;
    let specs = [
        (SLOT_PREFIX, p_w, line_h, 0),
        (SLOT_CTRL, ctrl_w, keycap_h, g_pre_ctrl),
        (SLOT_PLUS1, plus_w, line_h, g_inline),
        (SLOT_ALT, alt_w, keycap_h, g_inline),
        (SLOT_PLUS2, plus_w, line_h, g_inline),
        (SLOT_P, key_p_w, keycap_h, g_inline),
        (SLOT_ACTION, a_w, line_h, g_action),
    ];
    if stacked {
        let l1 = hint_bar.y + pad_st;
        place_hint_row(bar_cx, l1, line_h, &specs[..6], &mut slots);
        let act = [(SLOT_ACTION, a_w, line_h, 0)];
        place_hint_row(bar_cx, l1 + line_h + g_stack, line_h, &act, &mut slots);
    } else {
        place_hint_row(bar_cx, hint_bar.y, hint_h, &specs, &mut slots);
    }
    let layout = CurtainOverlayLayout {
        client_width: client_w,
        client_height: client_h,
        dpi,
        fit: u / scale,
        stacked_hint: stacked,
        brand_glow,
        brand_icon,
        brand_label,
        brand_font_px: px(BRAND_FONT_DIP),
        title,
        title_font_px: px(TITLE_FONT_DIP),
        subtitle,
        subtitle_font_px: px(SUBTITLE_FONT_DIP),
        hint_bar,
        hint_prefix: slots[SLOT_PREFIX],
        keycap_ctrl: slots[SLOT_CTRL],
        plus_ctrl_alt: slots[SLOT_PLUS1],
        keycap_alt: slots[SLOT_ALT],
        plus_alt_p: slots[SLOT_PLUS2],
        keycap_p: slots[SLOT_P],
        hint_action: slots[SLOT_ACTION],
        hint_font_px: px(HINT_FONT_DIP),
        keycap_font_px: px(KEYCAP_FONT_DIP),
    };
    (layout, content_w, total_h)
}

/// 使用给定文本度量计算布局：按 `avail_w × avail_h` 迭代求统一等比 `fit`，零越界绘制。
pub fn compute_overlay_layout_with_measured(
    client_w: i32,
    client_h: i32,
    dpi: u32,
    measured: &MeasuredOverlayText,
) -> CurtainOverlayLayout {
    let (w, h) = (client_w.max(0), client_h.max(0));
    let dpi = dpi.max(96);
    let scale = dpi as f32 / 96.0;
    if w == 0 || h == 0 {
        return CurtainOverlayLayout {
            client_width: w,
            client_height: h,
            dpi,
            ..CurtainOverlayLayout::default()
        };
    }
    let margin = (12.0 * scale)
        .min(w as f32 * 0.04)
        .min(h as f32 * 0.04)
        .max(2.0);
    let margin_px = (margin.floor() as i32)
        .min(((w.min(h) - 1).max(0)) / 2)
        .max(0);
    let avail_w = (w - margin_px * 2).max(1);
    let avail_h = (h - margin_px * 2).max(1);
    let single = build_overlay_layout(w, h, dpi, scale, false, measured, margin_px);
    let stacked = w < h || single.0.hint_bar.width > avail_w;

    let mut u = scale;
    let mut resolved = None;
    for _ in 0..5 {
        let (candidate, content_w, content_h) =
            build_overlay_layout(w, h, dpi, u, stacked, measured, margin_px);
        let ratio = (avail_w as f32 / content_w.max(1) as f32)
            .min(avail_h as f32 / content_h.max(1) as f32);
        if ratio >= 0.9995 {
            resolved = Some(candidate);
            break;
        }
        let next = (u * ratio * 0.998).max(scale * 0.05);
        if (next - u).abs() < 1e-4 {
            resolved = Some(candidate);
            break;
        }
        u = next;
    }
    let raw = resolved
        .unwrap_or_else(|| build_overlay_layout(w, h, dpi, u, stacked, measured, margin_px).0);
    clamp_overlay_layout(raw)
}

/// 使用保守回退度量计算布局的便捷入口（非 Windows 与布局单测使用）。
pub fn compute_overlay_layout(client_w: i32, client_h: i32, dpi: u32) -> CurtainOverlayLayout {
    compute_overlay_layout_with_measured(client_w, client_h, dpi, &fallback_measured_text(dpi))
}
