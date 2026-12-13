//! 图标输入约束回归。@author kongweiguang

use super::decode_icon;
use image::{ImageEncoder, codecs::png::PngEncoder};

/// 真实 PNG 可解码；非协议尺寸或损坏数据必须触发同槽位回退。
#[test]
fn only_valid_32px_png_is_rendered() {
    assert!(decode_icon(b"invalid png").is_none());
    for side in [16, 32, 64] {
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(
                &vec![255; (side * side * 4) as usize],
                side,
                side,
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        assert_eq!(decode_icon(&png).is_some(), side == 32);
    }
}
