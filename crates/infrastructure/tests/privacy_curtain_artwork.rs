//! 防窥保护幕视觉素材解码、封面裁剪、SDF 抗锯齿光栅、原生文本测量与 DPI 自适应布局回归测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::atomic::{AtomicUsize, Ordering},
};

use nndesk_domain::PrivacyScreenMode;
use nndesk_infrastructure::{
    BRAND_ICON_PNG, CURTAIN_ARTWORK_PNG, CURTAIN_FALLBACK_BG_RGB, OverlayRect,
    compute_cover_crop_rect, compute_overlay_layout, compute_overlay_layout_with_measured,
    decode_brand_icon_bgra_from_bytes, decode_curtain_artwork_bgra_from_bytes,
    decode_default_curtain_artwork_bgra, fallback_measured_text, load_curtain_artwork_for_mode,
    rasterize_aa_rounded_rect_bgra, rasterize_radial_glow_bgra,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 内嵌壁纸必须为不透明 16:9 BGRA 位图，品牌图标需成功解码为预乘 BGRA。
#[test]
fn embedded_privacy_artwork_and_brand_icon_decode_cleanly() -> TestResult {
    let artwork = decode_default_curtain_artwork_bgra()?;
    assert!(artwork.width >= 640 && artwork.height >= 360);
    assert_eq!(
        u64::from(artwork.width) * 9,
        u64::from(artwork.height) * 16,
        "内嵌壁纸必须保持 16:9 比例，实际 {}x{}",
        artwork.width,
        artwork.height
    );
    assert_eq!(
        artwork.bgra.len(),
        artwork.width as usize * artwork.height as usize * 4
    );
    assert!(
        artwork
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[3] == 0xFF),
        "壁纸必须是完全不透明位图"
    );
    assert!(
        CURTAIN_ARTWORK_PNG.starts_with(&[0x89, b'P', b'N', b'G']),
        "内嵌壁纸必须是合法 PNG 字节流"
    );

    let brand = decode_brand_icon_bgra_from_bytes(BRAND_ICON_PNG)?;
    assert_eq!((brand.width, brand.height), (256, 256));
    assert_eq!(brand.bgra.len(), 256 * 256 * 4);
    let mut has_translucent = false;
    for px in brand.bgra.as_chunks::<4>().0 {
        let alpha = px[3];
        if alpha < 255 {
            has_translucent = true;
        }
        assert!(
            px[0] <= alpha && px[1] <= alpha && px[2] <= alpha,
            "预乘 BGRA 通道不得大于 alpha"
        );
    }
    assert!(has_translucent, "品牌图标圆角/阴影必须保留透明通道");
    assert_eq!(CURTAIN_FALLBACK_BG_RGB, (0x06, 0x0D, 0x1B));
    Ok(())
}

/// 覆盖 16:9 / 16:10 / 21:9 / 32:9 / 4:3 / 9:16 竖屏的居中 aspect-fill 裁剪与零尺寸保护。
#[test]
fn cover_crop_rect_covers_all_aspect_ratios_without_stretch_or_letterbox() -> TestResult {
    let src_w = 1344u32;
    let src_h = 756u32;

    let same = compute_cover_crop_rect(src_w, src_h, 1920, 1080).ok_or("16:9 应返回裁剪")?;
    assert_eq!((same.x, same.y, same.width, same.height), (0, 0, 1344, 756));

    let wide_16_10 = compute_cover_crop_rect(src_w, src_h, 1920, 1200).ok_or("16:10 应返回裁剪")?;
    assert_eq!(wide_16_10.height, 756);
    assert!(wide_16_10.width < 1344);
    assert_eq!(wide_16_10.x, (1344 - wide_16_10.width) / 2);
    assert_eq!(wide_16_10.y, 0);

    for (dst_w, dst_h) in [(3440, 1440), (3840, 1080)] {
        let ultra =
            compute_cover_crop_rect(src_w, src_h, dst_w, dst_h).ok_or("超宽屏应返回裁剪")?;
        assert_eq!(ultra.width, 1344);
        assert!(ultra.height < 756);
        assert_eq!(ultra.x, 0);
        assert_eq!(ultra.y, (756 - ultra.height) / 2);
    }

    let standard_4_3 = compute_cover_crop_rect(src_w, src_h, 1024, 768).ok_or("4:3 应返回裁剪")?;
    assert_eq!(standard_4_3.height, 756);
    assert_eq!(standard_4_3.width, 1008);
    assert_eq!(standard_4_3.x, 168);
    assert_eq!(standard_4_3.y, 0);

    let portrait =
        compute_cover_crop_rect(src_w, src_h, 1080, 1920).ok_or("9:16 竖屏应返回裁剪")?;
    assert_eq!(portrait.height, 756);
    assert!(portrait.width < 1344);
    assert_eq!(portrait.x, (1344 - portrait.width) / 2);
    assert_eq!(portrait.y, 0);

    for (sw, sh, dw, dh) in [
        (0, 756, 1920, 1080),
        (1344, 0, 1920, 1080),
        (1344, 756, 0, 1080),
        (1344, 756, 1920, 0),
    ] {
        assert_eq!(
            compute_cover_crop_rect(sw, sh, dw, dh),
            None,
            "零尺寸输入必须安全返回 None：{sw}x{sh} -> {dw}x{dh}"
        );
    }
    Ok(())
}

/// 跨 100%–250% DPI 与横屏/竖屏/超宽/极小屏的所有布局矩形都必须严格落在客户区内。
#[test]
fn overlay_layout_stays_inside_bounds_across_dpis_and_displays() -> TestResult {
    let displays = [
        (1920, 1080, false),
        (1280, 720, false),
        (3440, 1440, false),
        (3840, 1080, false),
        (1024, 768, false),
        (1080, 1920, true),
        (720, 1280, true),
        (640, 480, false),
        (320, 240, false),
    ];
    let dpis = [96u32, 120, 144, 192, 240];
    for (client_w, client_h, portrait) in displays {
        for dpi in dpis {
            let layout = compute_overlay_layout(client_w, client_h, dpi);
            assert_eq!(layout.client_width, client_w);
            assert_eq!(layout.client_height, client_h);
            assert_eq!(layout.dpi, dpi);
            assert!(layout.title_font_px > 0);
            assert!(layout.subtitle_font_px > 0);
            assert!(layout.brand_font_px > 0);
            assert!(layout.hint_font_px > 0);
            assert!(layout.keycap_font_px > 0);
            assert!(layout.fit > 0.0 && layout.fit <= 1.0);
            if portrait {
                assert!(
                    layout.stacked_hint,
                    "竖屏 {client_w}x{client_h}@{dpi} DPI 提示条应自动堆叠两行"
                );
            }
            for rect in layout.all_rects() {
                assert!(
                    rect.is_inside(client_w, client_h),
                    "布局矩形越界：{client_w}x{client_h}@{dpi} DPI -> {rect:?}"
                );
                if client_w >= 640 && client_h >= 480 {
                    assert!(
                        rect.width > 0 && rect.height > 0,
                        "常规显示器上元素不得塌缩为 0：{client_w}x{client_h}@{dpi} DPI -> {rect:?}"
                    );
                }
            }
            // 提示条内的键位与文案必须始终包含在外框内。
            let bar = layout.hint_bar;
            for inner in [
                layout.hint_prefix,
                layout.keycap_ctrl,
                layout.plus_ctrl_alt,
                layout.keycap_alt,
                layout.plus_alt_p,
                layout.keycap_p,
                layout.hint_action,
            ] {
                assert!(
                    contains_rect(bar, inner),
                    "提示条子元素越出外框：{client_w}x{client_h}@{dpi} DPI -> {inner:?} in {bar:?}"
                );
            }
        }
    }
    let zero = compute_overlay_layout(0, 1080, 144);
    assert_eq!(zero.client_width, 0);
    assert!(
        zero.all_rects()
            .iter()
            .all(|r| r.width == 0 && r.height == 0)
    );
    Ok(())
}

/// 超宽文本度量必须触发统一等比收缩且所有元素仍严格位于客户区内与提示条内部。
#[test]
fn measured_layout_shrinks_uniformly_for_oversized_text_metrics() -> TestResult {
    let mut measured = fallback_measured_text(96);
    measured.title.0 = 900.0;
    measured.action.0 = 260.0;
    let layout = compute_overlay_layout_with_measured(800, 600, 192, &measured);
    assert!(layout.fit < 1.0, "超宽文本在 192 DPI 小屏上必须触发收缩");
    for rect in layout.all_rects() {
        assert!(
            rect.is_inside(800, 600),
            "收缩后的布局矩形仍不得越界：{rect:?}"
        );
    }
    assert!(layout.stacked_hint, "单行提示条放不下时应自动折叠双行");
    for inner in [
        layout.hint_prefix,
        layout.keycap_ctrl,
        layout.plus_ctrl_alt,
        layout.keycap_alt,
        layout.plus_alt_p,
        layout.keycap_p,
        layout.hint_action,
    ] {
        assert!(contains_rect(layout.hint_bar, inner));
    }
    Ok(())
}

/// 判断内部矩形是否完全包含在外框内。
fn contains_rect(outer: OverlayRect, inner: OverlayRect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
}

/// SDF 圆角矩形光栅必须产生平滑抗锯齿边缘、合法预乘 alpha 与透明圆角外侧。
#[test]
fn sdf_rounded_rect_is_anti_aliased_with_premultiplied_bgra() {
    let bitmap =
        rasterize_aa_rounded_rect_bgra(64, 40, 12.0, [12, 24, 46, 188], [96, 165, 250, 76], 1.0);
    assert_eq!((bitmap.width, bitmap.height), (64, 40));
    assert_eq!(bitmap.bgra.len(), 64 * 40 * 4);
    let mut has_translucent = false;
    let mut max_alpha = 0u8;
    for px in bitmap.bgra.as_chunks::<4>().0 {
        let alpha = px[3];
        max_alpha = max_alpha.max(alpha);
        if alpha > 0 && alpha < 255 {
            has_translucent = true;
        }
        assert!(
            px[0] <= alpha && px[1] <= alpha && px[2] <= alpha,
            "预乘 BGRA 通道不得大于 alpha"
        );
    }
    assert!(
        has_translucent,
        "圆角/描边边缘必须存在中间 alpha 抗锯齿像素"
    );
    assert!(max_alpha > 0, "玻璃表面内部必须有不透明度的预乘像素");
    let corner = &bitmap.bgra[..4];
    assert_eq!(corner[3], 0, "圆角外侧像素必须完全透明以消除矩形硬角");
}

/// 径向辉光必须从中心低 alpha 平滑衰减到半径处 0.0，且保持预乘 BGRA 约束。
#[test]
fn radial_glow_fades_to_zero_with_premultiplied_bgra() {
    let bitmap = rasterize_radial_glow_bgra(96, [59, 130, 246, 56]);
    assert_eq!((bitmap.width, bitmap.height), (96, 96));
    assert_eq!(bitmap.bgra.len(), 96 * 96 * 4);
    let center = &bitmap.bgra[(48 * 96 + 48) * 4..(48 * 96 + 48) * 4 + 4];
    assert!(
        center[3] >= 45 && center[3] <= 56,
        "中心应保留约 0.22 alpha（当前 {}）",
        center[3]
    );
    assert!(center[0] > center[2], "蓝色辉光的 B 通道应高于 R 通道");
    let corner = &bitmap.bgra[..4];
    assert_eq!(corner[3], 0, "半径之外的四角必须完全透明");
    let mut prev_alpha = center[3];
    for x in 48..96 {
        let alpha = bitmap.bgra[(48 * 96 + x) * 4 + 3];
        assert!(
            alpha <= prev_alpha,
            "沿半径向外 alpha 必须单调不增：x={x} alpha={alpha} prev={prev_alpha}"
        );
        if alpha > 0 && alpha < center[3] {
            let px = &bitmap.bgra[(48 * 96 + x) * 4..(48 * 96 + x) * 4 + 4];
            assert!(px[0] <= alpha && px[1] <= alpha && px[2] <= alpha);
        }
        prev_alpha = alpha;
    }
    assert_eq!(prev_alpha, 0, "边缘处辉光必须完全衰减为 0");
}

/// 损坏 PNG 字节必须返回可读错误以触发深海军蓝回退，绝不 panic。
#[test]
fn invalid_png_bytes_return_clean_error_for_fallback() {
    let err = decode_curtain_artwork_bgra_from_bytes(b"not a png").expect_err("损坏壁纸应报错");
    assert!(err.contains("PNG") || err.contains("解码"));
    let err = decode_brand_icon_bgra_from_bytes(&[0x89, b'P', b'N', b'G', 0, 1, 2])
        .expect_err("损坏图标应报错");
    assert!(err.contains("PNG") || err.contains("解码"));
}

/// `MonitorPowerOff` 与 `Off` 必须完全绕过壁纸解码器，仅黑幕模式触发一次解码。
#[test]
fn monitor_power_off_render_mode_bypasses_artwork_decode_completely() -> TestResult {
    let calls = AtomicUsize::new(0);
    let result = load_curtain_artwork_for_mode(PrivacyScreenMode::MonitorPowerOff, || {
        calls.fetch_add(1, Ordering::SeqCst);
        decode_default_curtain_artwork_bgra()
    })?;
    assert!(result.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let result = load_curtain_artwork_for_mode(PrivacyScreenMode::Off, || {
        calls.fetch_add(1, Ordering::SeqCst);
        decode_default_curtain_artwork_bgra()
    })?;
    assert!(result.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let result = load_curtain_artwork_for_mode(PrivacyScreenMode::BlackoutCurtain, || {
        calls.fetch_add(1, Ordering::SeqCst);
        decode_default_curtain_artwork_bgra()
    })?;
    assert!(result.is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    Ok(())
}

/// Windows 原生 GDI 离屏渲染与 `GetTextExtentPoint32W` 零裁剪验证（可选导出 1920×1080 预览 PNG）。
#[cfg(windows)]
#[test]
fn native_gdi_curtain_render_and_measured_text_fit() -> TestResult {
    for dpi in [96u32, 144] {
        let frame = nndesk_infrastructure::render_blackout_curtain_to_bgra(1920, 1080, dpi)
            .map_err(|err| format!("离屏渲染失败（{dpi} DPI）：{err}"))?;
        assert_eq!((frame.width, frame.height), (1920, 1080));
        assert_eq!(frame.bgra.len(), 1920 * 1080 * 4);
        let first = &frame.bgra[..3];
        assert!(
            frame
                .bgra
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| &px[..3] != first),
            "渲染帧不应为纯色（{dpi} DPI）"
        );
        assert!(
            frame.bgra.as_chunks::<4>().0.iter().any(|px| px[3] == 0xFF),
            "渲染输出应包含不透明像素"
        );
        assert_native_text_fits(1920, 1080, dpi)?;
    }

    for (width, height, dpi) in [
        (1280, 720, 144),
        (1080, 1920, 192),
        (640, 480, 96),
        (320, 240, 144),
    ] {
        assert_native_text_fits(width, height, dpi)
            .map_err(|err| format!("小屏/竖屏文本零裁剪校验失败：{err}"))?;
    }

    if let Ok(path) = std::env::var("NNDESK_DUMP_CURTAIN_PREVIEW") {
        let frame = nndesk_infrastructure::render_blackout_curtain_to_bgra(1920, 1080, 96)
            .map_err(|err| format!("导出预览渲染失败：{err}"))?;
        let mut rgba = Vec::with_capacity(frame.bgra.len());
        for px in frame.bgra.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        let image =
            image::RgbaImage::from_raw(1920, 1080, rgba).ok_or("预览 RGBA 缓冲尺寸不匹配")?;
        if let Some(parent) = std::path::Path::new(&path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        image
            .save(&path)
            .map_err(|err| format!("保存防窥幕布预览 PNG 失败（{path}）：{err}"))?;
    }
    Ok(())
}

/// Windows 原生 GDI 测量辅助：用与渲染器同参数字体校验 `GetTextExtentPoint32W` 文本落入各布局矩形。
#[cfg(windows)]
fn assert_native_text_fits(width: u32, height: u32, dpi: u32) -> Result<(), Box<dyn Error>> {
    use windows::Win32::{
        Foundation::SIZE,
        Graphics::Gdi::{
            CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateFontIndirectW,
            DEFAULT_CHARSET, DEFAULT_PITCH, DeleteDC, DeleteObject, FW_NORMAL, FW_SEMIBOLD,
            GetTextExtentPoint32W, HDC, HFONT, LOGFONTW, OUT_DEFAULT_PRECIS, SelectObject,
        },
    };

    struct OwnedDc(HDC);
    impl Drop for OwnedDc {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                let _ = unsafe { DeleteDC(self.0) };
            }
        }
    }
    struct OwnedFont(HFONT);
    impl Drop for OwnedFont {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                let _ = unsafe { DeleteObject(self.0.into()) };
            }
        }
    }
    fn make_font(px: i32, weight: i32) -> Result<OwnedFont, String> {
        let mut lf = LOGFONTW {
            lfHeight: -px.max(1),
            lfWeight: weight,
            lfCharSet: DEFAULT_CHARSET,
            lfOutPrecision: OUT_DEFAULT_PRECIS,
            lfClipPrecision: CLIP_DEFAULT_PRECIS,
            lfQuality: CLEARTYPE_QUALITY,
            lfPitchAndFamily: DEFAULT_PITCH.0,
            ..Default::default()
        };
        for (dst, ch) in lf
            .lfFaceName
            .iter_mut()
            .zip("Microsoft YaHei UI".encode_utf16())
        {
            *dst = ch;
        }
        let font = unsafe { CreateFontIndirectW(&lf) };
        if font.is_invalid() {
            return Err("CreateFontIndirectW 创建测试字体失败".to_owned());
        }
        Ok(OwnedFont(font))
    }

    let layout = nndesk_infrastructure::curtain_layout_for_test(width, height, dpi)?;
    let hdc = OwnedDc(unsafe { CreateCompatibleDC(None) });
    if hdc.0.is_invalid() {
        return Err("CreateCompatibleDC failed to create the test DC".into());
    }
    let brand = make_font(layout.brand_font_px, FW_SEMIBOLD.0 as i32)?;
    let title = make_font(layout.title_font_px, FW_SEMIBOLD.0 as i32)?;
    let subtitle = make_font(layout.subtitle_font_px, FW_NORMAL.0 as i32)?;
    let hint = make_font(layout.hint_font_px, FW_NORMAL.0 as i32)?;
    let keycap = make_font(layout.keycap_font_px, FW_SEMIBOLD.0 as i32)?;
    let measure = |font: &OwnedFont, text: &str| -> Result<(i32, i32), String> {
        let old = unsafe { SelectObject(hdc.0, font.0.into()) };
        if old.is_invalid() {
            return Err(format!("SelectObject 选中测试字体失败（{text}）"));
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE::default();
        let ok = unsafe { GetTextExtentPoint32W(hdc.0, &wide, &mut size) };
        let _ = unsafe { SelectObject(hdc.0, old) };
        if !ok.as_bool() || size.cx <= 0 || size.cy <= 0 {
            return Err(format!("原生测量文本 {text} 失败"));
        }
        Ok((size.cx, size.cy))
    };
    let checks = [
        ("brand", "nnDesk", layout.brand_label, &brand),
        ("title", "Privacy mode is on", layout.title, &title),
        (
            "subtitle",
            "This screen is under remote security protection",
            layout.subtitle,
            &subtitle,
        ),
        ("prefix", "Press", layout.hint_prefix, &hint),
        ("keycap_ctrl", "Ctrl", layout.keycap_ctrl, &keycap),
        ("plus_ctrl_alt", "+", layout.plus_ctrl_alt, &hint),
        ("keycap_alt", "Alt", layout.keycap_alt, &keycap),
        ("plus_alt_p", "+", layout.plus_alt_p, &hint),
        ("keycap_p", "P", layout.keycap_p, &keycap),
        (
            "hint_action",
            "to exit and lock the screen",
            layout.hint_action,
            &hint,
        ),
    ];
    for (label, text, rect, font) in checks {
        let (mw, mh) = measure(font, text)?;
        if mw > rect.width.max(0) || mh > rect.height.max(0) {
            return Err(format!(
                "文本 {label} 超出布局矩形：实测 {mw}x{mh}px，分配 {}x{}px（{width}x{height}@{dpi} DPI）",
                rect.width, rect.height
            )
            .into());
        }
    }
    Ok(())
}
