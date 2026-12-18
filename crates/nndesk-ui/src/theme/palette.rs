//! NNDesk 全仓唯一色板字面量定义源与 WCAG 对比度工具。
//!
//! 所有业务视图与组件严禁硬编码 `#hex`、`rgb(...)`、`rgba(...)` 或 `hsla(...)`，
//! 必须经由 `ThemeTokens` 消费本模块声明的浅/深色语义令牌。
//!
//! @author kongweiguang

use gpui_kit::{Hsla, Rgba, rgb};

/// 浅/深两套主题的实色与半透明语义色板，精确对齐 `design.md` 第 3.1 章。
#[derive(Clone, Copy, Debug)]
pub struct ThemePalette {
    pub background: Hsla,
    pub sidebar: Hsla,
    pub surface: Hsla,
    pub surface_subtle: Hsla,
    pub hover: Hsla,
    pub selected: Hsla,
    pub foreground: Hsla,
    pub muted: Hsla,
    pub subtle: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_soft: Hsla,
    pub primary_foreground: Hsla,
    pub dark_foreground: Hsla,
    pub success: Hsla,
    pub success_text: Hsla,
    pub success_dot: Hsla,
    pub success_pill_bg: Hsla,
    pub success_pill_border: Hsla,
    pub warning: Hsla,
    pub warning_text: Hsla,
    pub danger: Hsla,
    pub danger_hover: Hsla,
    pub popup_surface: Hsla,
    pub popup_border: Hsla,
    pub scrim: Hsla,
    pub window_close_hover: Hsla,
    pub hero_canvas_bg: Hsla,
    pub hero_canvas_offline_bg: Hsla,
    pub hero_orb_outer: Hsla,
    pub hero_orb_fill: Hsla,
    pub hero_orb_inner: Hsla,
    pub hero_orb_border: Hsla,
    pub hero_orb_glow: Hsla,
    pub hero_cta_bg: Hsla,
    pub hero_cta_border: Hsla,
    pub hero_spec_bg: Hsla,
    pub hero_spec_border: Hsla,
    pub hud_surface: Hsla,
    pub hud_border: Hsla,
    pub hud_foreground: Hsla,
    pub hud_accent: Hsla,
    pub hud_warning: Hsla,
    pub hud_danger: Hsla,
    pub os_windows: Hsla,
    pub os_macos: Hsla,
    pub os_linux: Hsla,
    pub os_offline: Hsla,
    pub term_bg: Hsla,
    pub term_fg: Hsla,
    pub term_cursor: Hsla,
    pub term_selection: Hsla,
    pub term_ansi: [Hsla; 16],
}

/// 按明暗模式返回 `design.md` 第 3.1 章定义的精确语义色板。
///
/// 色板字面量集中于此，便于全局核对浅/深模式与 WCAG 对比度测试。
pub fn resolve_palette(dark: bool) -> ThemePalette {
    if dark {
        dark_palette()
    } else {
        light_palette()
    }
}

/// 返回浅色模式语义色板，完全遵循 `design.md` §3.1 与 HTML 交互原型变量表。
fn light_palette() -> ThemePalette {
    let accent: Hsla = rgb(0x2563EB).into();
    let danger: Hsla = rgb(0xDC2626).into();
    let slate_900: Hsla = rgb(0x0F172A).into();
    let white: Hsla = rgb(0xFFFFFF).into();
    let hud_base: Hsla = rgb(0x0A0C10).into();
    let hero_orb: Hsla = rgb(0x38BDF8).into();
    let hero_blue: Hsla = rgb(0x2563EB).into();
    let hero_indigo: Hsla = rgb(0x818CF8).into();

    ThemePalette {
        background: white,
        sidebar: rgb(0xF5F6F8).into(),
        surface: white,
        surface_subtle: rgb(0xF7F8FA).into(),
        hover: rgb(0xECEFF4).into(),
        selected: rgb(0xE6EBF4).into(),
        foreground: rgb(0x14181F).into(),
        muted: rgb(0x5C6675).into(),
        subtle: rgb(0x8A94A6).into(),
        border: rgb(0xE5E8EE).into(),
        border_strong: rgb(0xD5DBE5).into(),
        accent,
        accent_hover: rgb(0x1D4ED8).into(),
        accent_soft: accent.opacity(0.10),
        primary_foreground: white,
        dark_foreground: rgb(0x0B0E14).into(),
        success: rgb(0x16A34A).into(),
        success_text: rgb(0x166534).into(),
        success_dot: rgb(0x22C55E).into(),
        success_pill_bg: rgb(0x111827).into(),
        success_pill_border: slate_900.opacity(0.18),
        warning: rgb(0xD97706).into(),
        warning_text: rgb(0x92400E).into(),
        danger,
        danger_hover: danger.opacity(0.08),
        popup_surface: white,
        popup_border: rgb(0xD5DBE5).into(),
        scrim: slate_900.opacity(0.25),
        window_close_hover: rgb(0xE81123).into(),
        hero_canvas_bg: rgb(0x070D1D).into(),
        hero_canvas_offline_bg: rgb(0x1B212D).into(),
        hero_orb_outer: hero_blue.opacity(0.14),
        hero_orb_fill: hero_orb.opacity(0.16),
        hero_orb_inner: hero_indigo.opacity(0.18),
        hero_orb_border: white.opacity(0.10),
        hero_orb_glow: hero_blue.opacity(0.32),
        hero_cta_bg: slate_900.opacity(0.58),
        hero_cta_border: white.opacity(0.28),
        hero_spec_bg: Hsla::from(rgb(0x000000)).opacity(0.42),
        hero_spec_border: white.opacity(0.12),
        hud_surface: hud_base.opacity(0.72),
        hud_border: white.opacity(0.16),
        hud_foreground: rgb(0xF8FAFC).into(),
        hud_accent: rgb(0x4ADE80).into(),
        hud_warning: rgb(0xFBBF24).into(),
        hud_danger: rgb(0xF87171).into(),
        os_windows: rgb(0x1D74F5).into(),
        os_macos: rgb(0x27272A).into(),
        os_linux: rgb(0xEA580C).into(),
        os_offline: rgb(0x9CA3AF).into(),
        term_bg: rgb(0xFAFBFC).into(),
        term_fg: rgb(0x1E293B).into(),
        term_cursor: rgb(0x2563EB).into(),
        term_selection: accent.opacity(0.18),
        term_ansi: [
            rgb(0x1E293B).into(),
            rgb(0xDC2626).into(),
            rgb(0x15803D).into(),
            rgb(0xB45309).into(),
            rgb(0x1D4ED8).into(),
            rgb(0x7E22CE).into(),
            rgb(0x0E7490).into(),
            rgb(0x475569).into(),
            rgb(0x64748B).into(),
            rgb(0xEF4444).into(),
            rgb(0x16A34A).into(),
            rgb(0xD97706).into(),
            rgb(0x2563EB).into(),
            rgb(0x9333EA).into(),
            rgb(0x0891B2).into(),
            rgb(0x0F172A).into(),
        ],
    }
}

/// 返回深色模式语义色板，完全遵循 `design.md` §3.1 与 HTML 交互原型变量表。
fn dark_palette() -> ThemePalette {
    let accent: Hsla = rgb(0x3B82F6).into();
    let danger: Hsla = rgb(0xF87171).into();
    let popup_base: Hsla = rgb(0x1A1E27).into();
    let white: Hsla = rgb(0xFFFFFF).into();
    let black: Hsla = rgb(0x000000).into();
    let hud_base: Hsla = rgb(0x0A0C10).into();
    let hero_orb: Hsla = rgb(0x38BDF8).into();
    let hero_blue: Hsla = rgb(0x2563EB).into();
    let hero_indigo: Hsla = rgb(0x818CF8).into();
    let slate_900: Hsla = rgb(0x0F172A).into();

    ThemePalette {
        background: rgb(0x161920).into(),
        sidebar: rgb(0x12151B).into(),
        surface: rgb(0x1C2029).into(),
        surface_subtle: rgb(0x181B23).into(),
        hover: rgb(0x252A36).into(),
        selected: rgb(0x232D40).into(),
        foreground: rgb(0xEDF1F7).into(),
        muted: rgb(0x9AA4B5).into(),
        subtle: rgb(0x6C7588).into(),
        border: rgb(0x262B36).into(),
        border_strong: rgb(0x343B4A).into(),
        accent,
        accent_hover: rgb(0x60A5FA).into(),
        accent_soft: accent.opacity(0.16),
        primary_foreground: white,
        dark_foreground: rgb(0x0B0E14).into(),
        success: rgb(0x22C55E).into(),
        success_text: rgb(0x4ADE80).into(),
        success_dot: rgb(0x22C55E).into(),
        success_pill_bg: rgb(0x1E2636).into(),
        success_pill_border: white.opacity(0.14),
        warning: rgb(0xF59E0B).into(),
        warning_text: rgb(0xFBBF24).into(),
        danger,
        danger_hover: danger.opacity(0.12),
        popup_surface: popup_base,
        popup_border: rgb(0x343B4A).into(),
        scrim: black.opacity(0.45),
        window_close_hover: rgb(0xE81123).into(),
        hero_canvas_bg: rgb(0x070C1A).into(),
        hero_canvas_offline_bg: rgb(0x191E28).into(),
        hero_orb_outer: hero_blue.opacity(0.13),
        hero_orb_fill: hero_orb.opacity(0.15),
        hero_orb_inner: hero_indigo.opacity(0.16),
        hero_orb_border: white.opacity(0.10),
        hero_orb_glow: hero_blue.opacity(0.30),
        hero_cta_bg: slate_900.opacity(0.64),
        hero_cta_border: white.opacity(0.28),
        hero_spec_bg: black.opacity(0.46),
        hero_spec_border: white.opacity(0.12),
        hud_surface: hud_base.opacity(0.72),
        hud_border: white.opacity(0.16),
        hud_foreground: rgb(0xF8FAFC).into(),
        hud_accent: rgb(0x4ADE80).into(),
        hud_warning: rgb(0xFBBF24).into(),
        hud_danger: rgb(0xF87171).into(),
        os_windows: rgb(0x1D74F5).into(),
        os_macos: rgb(0x3F3F46).into(),
        os_linux: rgb(0xEA580C).into(),
        os_offline: rgb(0x6B7280).into(),
        term_bg: rgb(0x0F1218).into(),
        term_fg: rgb(0xE2E8F0).into(),
        term_cursor: rgb(0x60A5FA).into(),
        term_selection: accent.opacity(0.28),
        term_ansi: [
            rgb(0x1E2430).into(),
            rgb(0xF87171).into(),
            rgb(0x4ADE80).into(),
            rgb(0xFBBF24).into(),
            rgb(0x60A5FA).into(),
            rgb(0xC084FC).into(),
            rgb(0x22D3EE).into(),
            rgb(0xCBD5E1).into(),
            rgb(0x64748B).into(),
            rgb(0xFCA5A5).into(),
            rgb(0x86EFAC).into(),
            rgb(0xFDE047).into(),
            rgb(0x93C5FD).into(),
            rgb(0xD8B4FE).into(),
            rgb(0x67E8F9).into(),
            rgb(0xF8FAFC).into(),
        ],
    }
}

/// 按 WCAG 2.1 相对亮度计算两种颜色的对比度（1.0..=21.0）；半透明前景色会先在底色上合成。
pub fn contrast_ratio(foreground: Hsla, background: Hsla) -> f32 {
    let bg = Rgba::from(background);
    let fg = bg.blend(Rgba::from(foreground));
    let l1 = relative_luminance(fg);
    let l2 = relative_luminance(bg);
    (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
}

/// 将 sRGB 颜色按 WCAG 标准转换为线性相对亮度。
pub fn relative_luminance(color: Rgba) -> f32 {
    let linear = |channel: f32| {
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
}

/// 在给定承载表面与目标背景上自动选择对比度更高的深色或浅色前景文字。
pub fn contrasting_foreground(
    surface: Hsla,
    background: Hsla,
    dark_foreground: Hsla,
    light_foreground: Hsla,
) -> Hsla {
    let resolved_bg: Hsla = Rgba::from(surface).blend(Rgba::from(background)).into();
    let dark_ratio = contrast_ratio(dark_foreground, resolved_bg);
    let light_ratio = contrast_ratio(light_foreground, resolved_bg);
    if dark_ratio >= light_ratio {
        dark_foreground
    } else {
        light_foreground
    }
}

/// 将终端 24-bit TrueColor 数据字节转换为 GPUI `Hsla`（终端输出本身为数据色，集中于色板模块转换避免视图层出现 `rgb`）。
pub fn resolve_terminal_rgb(r: u8, g: u8, b: u8) -> Hsla {
    let hex = (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
    rgb(hex).into()
}

/// 将 xterm-256 色索引解析为当前浅/深主题下的 `Hsla`：
/// - `0..=15` 取主题语义调校的 ANSI 16 色，兼顾浅色与深色背景可读对比度；
/// - `16..=231` 按标准 6×6×6 立方体计算；
/// - `232..=255` 按 24 级线性灰度阶梯计算。
pub fn resolve_terminal_indexed_color(index: u8, ansi_palette: &[Hsla; 16]) -> Hsla {
    if index < 16 {
        return ansi_palette[usize::from(index)];
    }
    if index < 232 {
        let offset = index - 16;
        let r_idx = offset / 36;
        let g_idx = (offset % 36) / 6;
        let b_idx = offset % 6;
        let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
        return resolve_terminal_rgb(level(r_idx), level(g_idx), level(b_idx));
    }
    let gray = 8u8.saturating_add((index - 232).saturating_mul(10));
    resolve_terminal_rgb(gray, gray, gray)
}
