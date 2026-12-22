//! Cursor wire contract tests: freeze the new discriminants, capability bit, payload bounds and
//! tolerant decoding.
//!
//! @author kongweiguang

use nndesk_domain::{CursorCaptureMode, CursorFallbackReason, CursorMode, CursorPresentation};
use nndesk_protocol::{
    ControlMessage, CursorBitmap, CursorPresentationUpdate, CursorShapeUpdate, CursorStateUpdate,
    CursorStreamScope, FEAT_CURSOR_PRESENTATION, KNOWN_FEATURE_BITS,
    MAX_CONTROL_MESSAGE_DISCRIMINANT, MAX_CURSOR_DIMENSION, MAX_CURSOR_RGBA_BYTES,
    decode_control_frame, encode_control_frame, try_decode_control_frame_tolerant,
};

/// Builds a complete presentation migration on a display stream, reused by the discriminant and
/// round-trip tests.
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

/// Builds the smallest legal bitmap, so tests are not cluttered with large pixel initialization.
fn bitmap() -> CursorBitmap {
    CursorBitmap {
        width: 2,
        height: 1,
        hotspot_x: 1,
        hotspot_y: 0,
        rgba_pixels: vec![1, 2, 3, 4, 5, 6, 7, 8],
    }
}

/// New variants may only be appended as 74/75; the feature bit stays independent and is not yet in
/// the composition root's capability set.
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

/// New bitmap validation covers zero size, oversized side length, out-of-bounds hotspot and pixel
/// length.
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

/// Legacy shape validation keeps legal empty hide updates and the hidden-state shape cache while
/// tightening bounds.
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

/// The tolerant decoder keeps skipping future tags but never silently swallows a bad payload in the
/// known message 75.
#[test]
fn tolerant_decoder_distinguishes_future_tag_from_corrupt_cursor_state() {
    let unknown = [0, 0, 0, 2, 76, 0];
    let decoded = try_decode_control_frame_tolerant(&unknown).expect("skip future tag");
    assert_eq!(decoded, Some((None, unknown.len())));

    let corrupt_known = [0, 0, 0, 2, 75, 0];
    assert!(try_decode_control_frame_tolerant(&corrupt_known).is_err());
}
