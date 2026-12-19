//! 光标线缆契约测试：冻结新增判别子、能力位、载荷边界与容错解码。
//!
//! @author kongweiguang

use nndesk_domain::{CursorCaptureMode, CursorFallbackReason, CursorMode, CursorPresentation};
use nndesk_protocol::{
    ControlMessage, CursorBitmap, CursorPresentationUpdate, CursorShapeUpdate, CursorStateUpdate,
    CursorStreamScope, FEAT_CURSOR_PRESENTATION, KNOWN_FEATURE_BITS,
    MAX_CONTROL_MESSAGE_DISCRIMINANT, MAX_CURSOR_DIMENSION, MAX_CURSOR_RGBA_BYTES,
    decode_control_frame, encode_control_frame, try_decode_control_frame_tolerant,
};

/// 构造显示器流上的完整呈现迁移，供判别子与往返测试复用。
fn presentation_update() -> CursorPresentationUpdate {
    CursorPresentationUpdate {
        stream: CursorStreamScope::Display {
            display_id: 3,
            binding_generation: 9,
        },
        epoch: 11,
        requested_mode: CursorMode::RemoteRendered,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::RemoteOverlay,
        effective_from_frame_seq: 1000,
        fallback_reason: Some(CursorFallbackReason::BackendSeparateOnly),
    }
}

/// 构造最小合法位图，避免测试夹杂大块像素初始化逻辑。
fn bitmap() -> CursorBitmap {
    CursorBitmap {
        width: 2,
        height: 1,
        hotspot_x: 1,
        hotspot_y: 0,
        rgba_pixels: vec![1, 2, 3, 4, 5, 6, 7, 8],
    }
}

/// 新变体只能追加为 74/75，特性位保持独立且未提前写入组合根能力集。
#[test]
fn cursor_variants_are_appended_with_independent_feature_bit() {
    assert_eq!(MAX_CONTROL_MESSAGE_DISCRIMINANT, 75);
    assert_eq!(FEAT_CURSOR_PRESENTATION, 1 << 14);
    assert_eq!(KNOWN_FEATURE_BITS & FEAT_CURSOR_PRESENTATION, 0);
    assert_eq!(MAX_CURSOR_DIMENSION, 256);
    assert_eq!(MAX_CURSOR_RGBA_BYTES, 256 * 256 * 4);

    let presentation = ControlMessage::CursorPresentationChanged(presentation_update());
    let presentation_wire = encode_control_frame(&presentation).expect("encode presentation");
    assert_eq!(presentation_wire[4], 74);
    assert_eq!(
        presentation.required_feature_bit(),
        FEAT_CURSOR_PRESENTATION
    );
    assert_eq!(
        decode_control_frame(&presentation_wire).expect("decode presentation"),
        presentation
    );

    let state = ControlMessage::CursorState(CursorStateUpdate {
        stream: CursorStreamScope::AppWindow {
            window_id: 77,
            stream_slot: 2,
            generation: 5,
        },
        epoch: 11,
        sequence: 8,
        visible: true,
        x_norm: 1234,
        y_norm: 65535,
        shape_id: 99,
        shape: Some(bitmap()),
    });
    let state_wire = encode_control_frame(&state).expect("encode state");
    assert_eq!(state_wire[4], 75);
    assert_eq!(state.required_feature_bit(), FEAT_CURSOR_PRESENTATION);
    assert_eq!(
        decode_control_frame(&state_wire).expect("decode state"),
        state
    );
}

/// 新位图校验覆盖零尺寸、超限边长、越界热点和像素长度。
#[test]
fn cursor_bitmap_validation_rejects_malformed_payloads() {
    assert_eq!(bitmap().validate(), Ok(()));
    for invalid in [
        CursorBitmap {
            width: 0,
            ..bitmap()
        },
        CursorBitmap {
            width: MAX_CURSOR_DIMENSION + 1,
            ..bitmap()
        },
        CursorBitmap {
            hotspot_x: 2,
            ..bitmap()
        },
        CursorBitmap {
            rgba_pixels: vec![0; 7],
            ..bitmap()
        },
    ] {
        assert!(invalid.validate().is_err());
        let message = ControlMessage::CursorState(CursorStateUpdate {
            stream: CursorStreamScope::Display {
                display_id: 0,
                binding_generation: 0,
            },
            epoch: 1,
            sequence: 1,
            visible: true,
            x_norm: 0,
            y_norm: 0,
            shape_id: 1,
            shape: Some(invalid),
        });
        assert!(encode_control_frame(&message).is_err());
    }
}

/// 旧版形状校验在收紧边界时保留合法空隐藏更新及隐藏态形状缓存。
#[test]
fn legacy_cursor_validation_tightens_bounds_without_breaking_empty_hide() {
    let empty_hide = CursorShapeUpdate {
        shape_id: 1,
        visible: false,
        width: 0,
        height: 0,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: Vec::new(),
    };
    assert_eq!(empty_hide.validate(), Ok(()));

    let hidden_cached_shape = CursorShapeUpdate {
        visible: false,
        ..CursorShapeUpdate {
            shape_id: 2,
            visible: true,
            width: 2,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_pixels: vec![0; 8],
        }
    };
    assert_eq!(hidden_cached_shape.validate(), Ok(()));

    for invalid in [
        CursorShapeUpdate {
            rgba_pixels: vec![0; 4],
            ..empty_hide.clone()
        },
        CursorShapeUpdate {
            width: MAX_CURSOR_DIMENSION + 1,
            ..empty_hide.clone()
        },
        CursorShapeUpdate {
            hotspot_x: 2,
            ..hidden_cached_shape.clone()
        },
        CursorShapeUpdate {
            rgba_pixels: vec![0; 4],
            ..hidden_cached_shape.clone()
        },
    ] {
        assert!(invalid.validate().is_err());
    }
}

/// 容错解码器继续跳过未来标签，但不会把已知 75 号消息的坏载荷静默吞掉。
#[test]
fn tolerant_decoder_distinguishes_future_tag_from_corrupt_cursor_state() {
    let unknown = [0, 0, 0, 2, 76, 0];
    let decoded = try_decode_control_frame_tolerant(&unknown).expect("skip future tag");
    assert_eq!(decoded, Some((None, unknown.len())));

    let corrupt_known = [0, 0, 0, 2, 75, 0];
    assert!(try_decode_control_frame_tolerant(&corrupt_known).is_err());
}
