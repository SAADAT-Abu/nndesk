//! 防窥保护幕视觉素材解码、封面裁剪、DPI 自适应布局与纯黑回退绕过回归测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::atomic::{AtomicUsize, Ordering},
};

use nndesk_domain::PrivacyScreenMode;
use nndesk_infrastructure::{
    BRAND_ICON_PNG, CURTAIN_ARTWORK_PNG, CURTAIN_FALLBACK_BG_RGB, OverlayRect,
    compute_cover_crop_rect, compute_overlay_layout, decode_brand_icon_bgra_from_bytes,
    decode_curtain_artwork_bgra_from_bytes, decode_default_curtain_artwork_bgra,
    load_curtain_artwork_for_mode,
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

/// 判断内部矩形是否完全包含在外框内。
fn contains_rect(outer: OverlayRect, inner: OverlayRect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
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
