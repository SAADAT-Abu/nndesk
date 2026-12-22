//! Tests for SIMD bidirectional color space conversion precision and non-compact stride checks
//! (BGRA <-> NV12 / I420 / YUV444, BT.709 limited/full range).
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_media::{
    AyuvLayout, ColorSpace, I420Layout, Nv12Layout, P010Layout, Yuv444Layout, ayuv_to_bgra_into,
    bgra_to_i420_into, bgra_to_nv12_into, bgra_to_yuv444_into, i420_to_bgra_into,
    i420_to_nv12_into, nv12_to_bgra_into, nv12_to_i420_into, p010_to_bgra_into,
    yuv444_to_bgra_into,
};

/// Builds a BGRA8 test image with six color blocks of red/green/blue/white/black/mid gray
/// (supporting a custom row stride larger than the width to verify stride handling).
fn make_color_bars_bgra(width: u32, height: u32, stride: u32) -> Vec<u8> {
    let palette: [[u8; 4]; 6] = [
        [20, 20, 235, 255],   // 亮红 (B, G, R, A)
        [25, 220, 30, 255],   // 亮绿
        [235, 40, 20, 255],   // 亮蓝
        [240, 240, 240, 255], // 白
        [16, 16, 16, 255],    // 黑
        [128, 128, 128, 255], // 中灰
    ];
    let mut buf = vec![0x5Au8; (stride as usize) * (height as usize)];
    for y in 0..height as usize {
        for x in 0..width as usize {
            let block = (x * palette.len()) / (width as usize);
            let px = palette[block.min(palette.len() - 1)];
            let off = y * (stride as usize) + x * 4;
            buf[off..off + 4].copy_from_slice(&px);
        }
    }
    buf
}

/// Measures the per-channel maximum and mean absolute error between two BGRA images over the valid
/// pixel area (ignoring the 2px chroma subsampling transition at the edges).
fn measure_bgra_error(
    src: &[u8],
    src_stride: u32,
    dst: &[u8],
    dst_stride: u32,
    width: u32,
    height: u32,
    interior_only: bool,
) -> (u8, f64) {
    let mut max_err = 0u8;
    let mut sum_err = 0u64;
    let mut count = 0u64;
    let block_w = (width as usize) / 6;

    for y in 0..height as usize {
        for x in 0..width as usize {
            if interior_only {
                let in_block_x = x % block_w.max(1);
                if in_block_x < 2 || in_block_x + 2 >= block_w {
                    continue;
                }
            }
            let s_off = y * (src_stride as usize) + x * 4;
            let d_off = y * (dst_stride as usize) + x * 4;
            for ch in 0..3 {
                let diff = src[s_off + ch].abs_diff(dst[d_off + ch]);
                max_err = max_err.max(diff);
                sum_err += u64::from(diff);
                count += 1;
            }
        }
    }
    let mean = if count == 0 {
        0.0
    } else {
        (sum_err as f64) / (count as f64)
    };
    (max_err, mean)
}

/// Verifies the color restoration precision of BGRA <-> NV12 in both the BT.709 Limited and Full
/// ranges and with a padded row stride.
#[test]
fn bgra_nv12_roundtrip_preserves_bt709_colors_and_strides() {
    let width = 192u32;
    let height = 96u32;
    let src_stride = width * 4 + 32; // 故意加入 32 字节行尾填充校验 stride 正确性
    let dst_stride = width * 4 + 16;
    let src = make_color_bars_bgra(width, height, src_stride);

    for color_space in [ColorSpace::Bt709Limited, ColorSpace::Bt709Full] {
        let layout = Nv12Layout::with_strides(width, height, width + 16, width + 16)
            .expect("valid padded NV12 layout");
        let mut nv12 = Vec::new();
        bgra_to_nv12_into(&src, src_stride, layout, color_space, &mut nv12)
            .expect("BGRA -> NV12 must succeed");
        assert_eq!(nv12.len(), layout.total_len);

        let mut restored = Vec::new();
        nv12_to_bgra_into(&nv12, layout, color_space, dst_stride, &mut restored)
            .expect("NV12 -> BGRA must succeed");

        let (max_err, mean_err) =
            measure_bgra_error(&src, src_stride, &restored, dst_stride, width, height, true);
        assert!(
            max_err <= 8 && mean_err <= 2.5,
            "{color_space:?} NV12 往返误差过大：max={max_err}, mean={mean_err:.2}"
        );
    }
}

/// Verifies the bidirectional conversion precision of BGRA <-> I420 and the lossless NV12 <-> I420
/// reordering.
#[test]
fn bgra_i420_and_nv12_interop_roundtrip_accuracy() {
    let width = 160u32;
    let height = 80u32;
    let stride = width * 4;
    let src = make_color_bars_bgra(width, height, stride);

    let i420_layout = I420Layout::packed(width, height).expect("valid I420 layout");
    let nv12_layout = Nv12Layout::packed(width, height).expect("valid NV12 layout");

    let mut i420 = Vec::new();
    bgra_to_i420_into(
        &src,
        stride,
        i420_layout,
        ColorSpace::Bt709Limited,
        &mut i420,
    )
    .expect("BGRA -> I420 must succeed");

    let mut nv12 = Vec::new();
    i420_to_nv12_into(&i420, i420_layout, nv12_layout, &mut nv12)
        .expect("I420 -> NV12 must succeed");

    let mut i420_back = Vec::new();
    nv12_to_i420_into(&nv12, nv12_layout, i420_layout, &mut i420_back)
        .expect("NV12 -> I420 must succeed");
    assert_eq!(i420, i420_back, "I420 <-> NV12 平面重排必须按字节无损");

    let mut restored = Vec::new();
    i420_to_bgra_into(
        &i420_back,
        i420_layout,
        ColorSpace::Bt709Limited,
        stride,
        &mut restored,
    )
    .expect("I420 -> BGRA must succeed");

    let (max_err, mean_err) =
        measure_bgra_error(&src, stride, &restored, stride, width, height, true);
    assert!(
        max_err <= 8 && mean_err <= 2.5,
        "I420 往返误差过大：max={max_err}, mean={mean_err:.2}"
    );
}

/// Verifies full chroma BGRA <-> YUV444 conversion keeps very low error even on pixel-sharp
/// red/blue edges (with no 2px skip).
#[test]
fn bgra_yuv444_roundtrip_preserves_sharp_text_edges() {
    let width = 128u32;
    let height = 64u32;
    let stride = width * 4;
    let mut src = vec![0u8; (stride as usize) * (height as usize)];
    // Builds 1px alternating red/blue thin stripes simulating high contrast code text, which 4:4:4
    // must keep sharp without blurring.
    for y in 0..height as usize {
        for x in 0..width as usize {
            let off = y * (stride as usize) + x * 4;
            if x % 2 == 0 {
                src[off..off + 4].copy_from_slice(&[20, 20, 235, 255]);
            } else {
                src[off..off + 4].copy_from_slice(&[235, 30, 20, 255]);
            }
        }
    }

    let layout = Yuv444Layout::packed(width, height).expect("valid YUV444 layout");
    let mut yuv444 = Vec::new();
    bgra_to_yuv444_into(&src, stride, layout, ColorSpace::Bt709Full, &mut yuv444)
        .expect("BGRA -> YUV444 must succeed");

    let mut restored = Vec::new();
    yuv444_to_bgra_into(
        &yuv444,
        layout,
        ColorSpace::Bt709Full,
        stride,
        &mut restored,
    )
    .expect("YUV444 -> BGRA must succeed");

    let (max_err, mean_err) =
        measure_bgra_error(&src, stride, &restored, stride, width, height, false);
    assert!(
        max_err <= 6 && mean_err <= 2.0,
        "YUV444 全色度边缘往返误差过大：max={max_err}, mean={mean_err:.2}"
    );
}

/// Verifies illegal odd 4:2:0 sizes and too-small strides are rejected explicitly, avoiding
/// low-level SIMD out-of-bounds access or silent corruption.
#[test]
fn color_layouts_reject_invalid_dimensions_and_strides() {
    assert!(Nv12Layout::packed(127, 64).is_err());
    assert!(I420Layout::packed(128, 63).is_err());
    assert!(Nv12Layout::with_strides(128, 64, 64, 128).is_err());
    assert!(Yuv444Layout::packed(0, 64).is_err());
    assert!(P010Layout::packed(127, 64).is_err());
    assert!(P010Layout::with_byte_strides(128, 64, 255, 256).is_err());
    assert!(P010Layout::with_byte_strides(128, 64, 128, 256).is_err());
    assert!(AyuvLayout::with_stride(128, 64, 256).is_err());
}

/// Verifies exact restoration of 10-bit `P010 -> BGRA8` (SIMD) in BT.709 Limited/Full with custom
/// byte strides, and rejection of short buffers.
#[test]
fn p010_to_bgra_preserves_bt709_colors_and_rejects_short_buffer() {
    let width = 192u32;
    let height = 96u32;
    let src_stride = width * 4;
    let src = make_color_bars_bgra(width, height, src_stride);

    for color_space in [ColorSpace::Bt709Limited, ColorSpace::Bt709Full] {
        let nv12_layout = Nv12Layout::packed(width, height).expect("valid NV12 layout");
        let mut nv12 = Vec::new();
        bgra_to_nv12_into(&src, src_stride, nv12_layout, color_space, &mut nv12)
            .expect("BGRA -> NV12 must succeed");

        // Promotes compact 8-bit NV12 into P010 with 16 bytes of row end padding (high-bit aligned
        // u16 little-endian: sample << 8)
        let p010_stride = width * 2 + 16;
        let p010_layout = P010Layout::with_byte_strides(width, height, p010_stride, p010_stride)
            .expect("valid padded P010 layout");
        let mut p010 = vec![0xA5u8; p010_layout.total_len];
        let (nv12_y, nv12_uv) = nv12.split_at(nv12_layout.y_len);
        for row in 0..height as usize {
            let dst_row = row * (p010_stride as usize);
            let src_row = row * (width as usize);
            for col in 0..width as usize {
                let le = (u16::from(nv12_y[src_row + col]) << 8).to_le_bytes();
                p010[dst_row + col * 2] = le[0];
                p010[dst_row + col * 2 + 1] = le[1];
            }
        }
        for row in 0..(height as usize / 2) {
            let dst_row = p010_layout.y_len + row * (p010_stride as usize);
            let src_row = row * (width as usize);
            for col in 0..width as usize {
                let le = (u16::from(nv12_uv[src_row + col]) << 8).to_le_bytes();
                p010[dst_row + col * 2] = le[0];
                p010[dst_row + col * 2 + 1] = le[1];
            }
        }

        let mut u16_scratch = Vec::new();
        let mut restored = Vec::new();
        let dst_stride = width * 4 + 16;
        p010_to_bgra_into(
            &p010,
            p010_layout,
            color_space,
            dst_stride,
            &mut u16_scratch,
            &mut restored,
        )
        .expect("P010 -> BGRA must succeed");

        let (max_err, mean_err) =
            measure_bgra_error(&src, src_stride, &restored, dst_stride, width, height, true);
        assert!(
            max_err <= 8 && mean_err <= 2.5,
            "{color_space:?} P010 -> BGRA 误差过大：max={max_err}, mean={mean_err:.2}"
        );

        // Short buffers must fail explicitly
        assert!(
            p010_to_bgra_into(
                &p010[..p010_layout.total_len - 4],
                p010_layout,
                color_space,
                dst_stride,
                &mut u16_scratch,
                &mut restored,
            )
            .is_err()
        );
    }
}

/// Verifies 1px sharp restoration of 4:4:4 `AYUV -> BGRA8` in all four BT.709 / BT.601 color
/// spaces, and rejection of short buffers.
#[test]
fn ayuv_to_bgra_preserves_1px_sharp_bt709_colors_and_rejects_short_buffer() {
    let width = 128u32;
    let height = 64u32;
    let src_stride = width * 4;
    let mut src = vec![0u8; (src_stride as usize) * (height as usize)];
    for y in 0..height as usize {
        for x in 0..width as usize {
            let off = y * (src_stride as usize) + x * 4;
            if x % 2 == 0 {
                src[off..off + 4].copy_from_slice(&[20, 20, 235, 255]);
            } else {
                src[off..off + 4].copy_from_slice(&[235, 30, 20, 255]);
            }
        }
    }

    for color_space in [
        ColorSpace::Bt709Limited,
        ColorSpace::Bt709Full,
        ColorSpace::Bt601Limited,
        ColorSpace::Bt601Full,
    ] {
        let yuv_layout = Yuv444Layout::packed(width, height).expect("valid YUV444 layout");
        let mut yuv444 = Vec::new();
        bgra_to_yuv444_into(&src, src_stride, yuv_layout, color_space, &mut yuv444)
            .expect("BGRA -> YUV444 must succeed");

        let plane_len = (width as usize) * (height as usize);
        let ayuv_stride = width * 4 + 16;
        let ayuv_layout = AyuvLayout::with_stride(width, height, ayuv_stride).expect("valid AYUV");
        let mut ayuv = vec![0x5Au8; ayuv_layout.total_len];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let idx = y * (width as usize) + x;
                let dst = y * (ayuv_stride as usize) + x * 4;
                ayuv[dst] = yuv444[plane_len * 2 + idx]; // V
                ayuv[dst + 1] = yuv444[plane_len + idx]; // U
                ayuv[dst + 2] = yuv444[idx]; // Y
                ayuv[dst + 3] = 255; // A
            }
        }

        let mut restored = Vec::new();
        let dst_stride = width * 4 + 8;
        ayuv_to_bgra_into(&ayuv, ayuv_layout, color_space, dst_stride, &mut restored)
            .expect("AYUV -> BGRA must succeed");

        let (max_err, mean_err) = measure_bgra_error(
            &src, src_stride, &restored, dst_stride, width, height, false,
        );
        assert!(
            max_err <= 8 && mean_err <= 2.5,
            "{color_space:?} AYUV -> BGRA 1px 误差过大：max={max_err}, mean={mean_err:.2}"
        );

        assert!(
            ayuv_to_bgra_into(
                &ayuv[..ayuv_layout.total_len - 20],
                ayuv_layout,
                color_space,
                dst_stride,
                &mut restored,
            )
            .is_err()
        );
    }
}
