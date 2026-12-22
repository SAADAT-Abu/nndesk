//! Cross-platform policy unit tests for macOS input injection and CoreAudio Process Tap audio
//! (running 100% on Windows/Linux/macOS):
//! covers Retina logical point coordinate conversion, grapheme cluster chunking of <=20 UTF-16
//! units, repeated click `clickState`, authoritative `CGEventFlags`,
//! scroll `Pixel`/`Line` + `Shift+Scroll`, separate left/right modifier tracking, and the CoreAudio
//! Process Tap version gate and lock-free ring buffer.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::time::{Duration, Instant};

use nndesk_application::ports::media::DisplayInfo;
use nndesk_media::{
    audio::mac_coreaudio_tap::{
        LockFreeAudioRingBuffer, parse_macos_product_version, push_planar_audio_to_ring,
        supports_coreaudio_process_tap,
    },
    input::mac_cgevent::{
        CG_EVENT_FLAG_ALPHA_SHIFT, CG_EVENT_FLAG_ALTERNATE, CG_EVENT_FLAG_COMMAND,
        CG_EVENT_FLAG_CONTROL, CG_EVENT_FLAG_NUMERIC_PAD, CG_EVENT_FLAG_SECONDARY_FN,
        CG_EVENT_FLAG_SHIFT, MAC_SCROLL_LINES_PER_NOTCH, MAX_CGEVENT_UTF16_UNITS,
        MacClickStateTracker, MacLogicalDisplayRect, MacModifierTracker, MacScrollAction,
        MacScrollUnit, build_authoritative_cg_flags, chunk_unicode_for_cgevent,
        compute_mac_scroll_action, map_normalized_to_mac_logical_point, split_grapheme_clusters,
    },
};
use nndesk_protocol::{ModifierFlags, MouseButton, hid::usage};

/// Verifies logical point coordinate conversion is exact and never out of bounds under Retina 2x /
/// 1.5x / multi-display negative coordinates.
#[test]
fn mac_retina_logical_point_coordinate_mapping_is_exact() {
    let retina = DisplayInfo {
        id: 0,
        name: "Built-in Retina Display".to_owned(),
        model_name: Some("Built-in Retina Display".to_owned()),
        width: 2560,
        height: 1600,
        refresh_hz: 120,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 200,
        dpi_scale_percent: 200,
    };
    let rect = MacLogicalDisplayRect::from_display_info(&retina);
    assert!((rect.logical_width - 1280.0).abs() < 1e-6);
    assert!((rect.logical_height - 800.0).abs() < 1e-6);

    assert_eq!(map_normalized_to_mac_logical_point(rect, 0, 0), (0.0, 0.0));
    assert_eq!(
        map_normalized_to_mac_logical_point(rect, u16::MAX, u16::MAX),
        (1279.0, 799.0)
    );
    let (mid_x, mid_y) = map_normalized_to_mac_logical_point(rect, 32768, 32768);
    assert!((mid_x - 639.5).abs() < 0.05, "mid_x={mid_x}");
    assert!((mid_y - 399.5).abs() < 0.05, "mid_y={mid_y}");

    let left_4k = DisplayInfo {
        id: 1,
        name: "External 4K".to_owned(),
        model_name: Some("External 4K".to_owned()),
        width: 3840,
        height: 2160,
        refresh_hz: 60,
        x: -1920,
        y: 0,
        is_primary: false,
        is_virtual: false,
        scale_percent: 200,
        dpi_scale_percent: 200,
    };
    let left_rect = MacLogicalDisplayRect::from_display_info(&left_4k);
    assert_eq!(
        map_normalized_to_mac_logical_point(left_rect, 0, 0),
        (-1920.0, 0.0)
    );
    assert_eq!(
        map_normalized_to_mac_logical_point(left_rect, u16::MAX, u16::MAX),
        (-1.0, 1079.0)
    );
}

/// Verifies grapheme cluster splitting and chunking of <=20 UTF-16 code units: covering ASCII,
/// Chinese text, surrogate pair Emoji, ZWJ families and flags.
#[test]
fn mac_unicode_grapheme_chunking_respects_20_utf16_limit_and_clusters() {
    assert!(chunk_unicode_for_cgevent("").is_empty());

    let complex = "e\u{0301}👨‍👩‍👧‍👦🇨🇳👍🏽你好";
    let clusters = split_grapheme_clusters(complex);
    assert_eq!(clusters, vec!["e\u{0301}", "👨‍👩‍👧‍👦", "🇨🇳", "👍🏽", "你", "好"]);

    let chunks = chunk_unicode_for_cgevent(complex);
    assert!(!chunks.is_empty());
    let mut reconstructed = String::new();
    for chunk in &chunks {
        assert!(!chunk.is_empty() && chunk.len() <= MAX_CGEVENT_UTF16_UNITS);
        let part = String::from_utf16(chunk).expect("每块必须为完整合法 UTF-16，绝不拆裂代理对");
        reconstructed.push_str(&part);
    }
    assert_eq!(reconstructed, complex);

    let long_text = "Hello NNDesk 远程桌面测试 🚀🎉🔥👨‍👩‍👧‍👦 1234567890ABCDEFGHIJ 测试收尾";
    let long_chunks = chunk_unicode_for_cgevent(long_text);
    assert!(long_chunks.len() >= 3);
    let mut joined = String::new();
    for chunk in &long_chunks {
        assert!(!chunk.is_empty() && chunk.len() <= MAX_CGEVENT_UTF16_UNITS);
        joined.push_str(&String::from_utf16(chunk).expect("chunk 必须是合法 UTF-16"));
    }
    assert_eq!(joined, long_text);

    assert_eq!(split_grapheme_clusters("a\r\nb"), vec!["a", "\r\n", "b"]);
}

/// Verifies the repeated click `MacClickStateTracker`, authoritative `CGEventFlags`, scroll
/// `Pixel`/`Line` and `Shift+Scroll` rules.
#[test]
fn mac_click_state_flags_and_scroll_rules_are_accurate() {
    let t0 = Instant::now();
    let mut clicks = MacClickStateTracker::default();
    assert_eq!(
        clicks.on_mouse_down(MouseButton::Left, (100.0, 100.0), t0),
        1
    );
    assert_eq!(clicks.current_click_state(MouseButton::Left), 1);
    assert_eq!(
        clicks.on_mouse_down(
            MouseButton::Left,
            (102.0, 101.0),
            t0 + Duration::from_millis(120)
        ),
        2
    );
    assert_eq!(
        clicks.on_mouse_down(
            MouseButton::Left,
            (101.0, 100.0),
            t0 + Duration::from_millis(240)
        ),
        3
    );
    assert_eq!(
        clicks.on_mouse_down(
            MouseButton::Right,
            (101.0, 100.0),
            t0 + Duration::from_millis(260)
        ),
        1
    );
    assert_eq!(
        clicks.on_mouse_down(
            MouseButton::Right,
            (101.0, 100.0),
            t0 + Duration::from_millis(900)
        ),
        1
    );
    clicks.reset();
    assert_eq!(clicks.current_click_state(MouseButton::Right), 1);

    let empty_flags = build_authoritative_cg_flags(ModifierFlags::default(), false, Some(0x00));
    assert_eq!(empty_flags, 0);
    let mods = ModifierFlags::default()
        .with(ModifierFlags::SHIFT)
        .with(ModifierFlags::CTRL)
        .with(ModifierFlags::ALT)
        .with(ModifierFlags::META);
    let full_flags = build_authoritative_cg_flags(mods, true, Some(0x67));
    assert_eq!(
        full_flags,
        CG_EVENT_FLAG_ALPHA_SHIFT
            | CG_EVENT_FLAG_SHIFT
            | CG_EVENT_FLAG_CONTROL
            | CG_EVENT_FLAG_ALTERNATE
            | CG_EVENT_FLAG_COMMAND
            | CG_EVENT_FLAG_SECONDARY_FN
    );
    let arrow_flags = build_authoritative_cg_flags(ModifierFlags::default(), false, Some(0x7B));
    assert_eq!(
        arrow_flags,
        CG_EVENT_FLAG_SECONDARY_FN | CG_EVENT_FLAG_NUMERIC_PAD
    );

    assert_eq!(compute_mac_scroll_action(0, 0, false, false), None);
    assert_eq!(
        compute_mac_scroll_action(0, 1, false, false),
        Some(MacScrollAction {
            unit: MacScrollUnit::Line,
            wheel_y: MAC_SCROLL_LINES_PER_NOTCH,
            wheel_x: 0,
            clear_shift_flag: false,
        })
    );
    assert_eq!(
        compute_mac_scroll_action(0, -1, false, true),
        Some(MacScrollAction {
            unit: MacScrollUnit::Line,
            wheel_y: 0,
            wheel_x: -MAC_SCROLL_LINES_PER_NOTCH,
            clear_shift_flag: true,
        })
    );
    assert_eq!(
        compute_mac_scroll_action(0, 120, true, false),
        Some(MacScrollAction {
            unit: MacScrollUnit::Pixel,
            wheel_y: 12,
            wheel_x: 0,
            clear_shift_flag: false,
        })
    );
    assert_eq!(
        compute_mac_scroll_action(0, -5, true, false),
        Some(MacScrollAction {
            unit: MacScrollUnit::Pixel,
            wheel_y: -1,
            wheel_x: 0,
            clear_shift_flag: false,
        })
    );
}

/// Verifies the CoreAudio Process Tap 14.2+ version gate and the wraparound read/write integrity of
/// the lock-free SPSC ring buffer.
#[test]
fn coreaudio_tap_version_gate_and_lockfree_ring_buffer() {
    assert_eq!(parse_macos_product_version("14.2.1"), Some((14, 2)));
    assert_eq!(parse_macos_product_version("15.0\n"), Some((15, 0)));
    assert_eq!(parse_macos_product_version("13.6.9"), Some((13, 6)));
    assert_eq!(parse_macos_product_version(""), None);

    assert!(!supports_coreaudio_process_tap(13, 6));
    assert!(!supports_coreaudio_process_tap(14, 1));
    assert!(supports_coreaudio_process_tap(14, 2));
    assert!(supports_coreaudio_process_tap(15, 0));

    let ring = LockFreeAudioRingBuffer::with_min_capacity(1024);
    assert_eq!(ring.capacity(), 1024);
    let (mut producer, mut consumer) = ring.split();

    let batch1: Vec<f32> = (0..700).map(|i| i as f32).collect();
    assert_eq!(producer.push_slice(&batch1), 700);
    assert_eq!(consumer.available_read(), 700);

    let mut out = Vec::new();
    assert_eq!(consumer.pop_into(&mut out, 500), 500);
    assert_eq!(out, batch1[..500]);

    let batch2: Vec<f32> = (700..1400).map(|i| i as f32).collect();
    assert_eq!(producer.push_slice(&batch2), 700);
    assert_eq!(consumer.available_read(), 900);

    out.clear();
    assert_eq!(consumer.pop_into(&mut out, 1000), 900);
    let expected: Vec<f32> = (500..1400).map(|i| i as f32).collect();
    assert_eq!(out, expected);
    assert_eq!(consumer.available_read(), 0);
}

/// Verifies the CoreAudio Process Tap non-interleaved (Planar) stereo buffer is interleaved into
/// the ring buffer with zero heap allocation, never losing the right channel.
#[test]
fn coreaudio_tap_planar_audio_interleaves_left_and_right_channels_losslessly() {
    let ring = LockFreeAudioRingBuffer::with_min_capacity(2048);
    let (mut producer, mut consumer) = ring.split();
    let left: Vec<f32> = (0..400).map(|i| (i as f32) + 0.1).collect();
    let right: Vec<f32> = (0..400).map(|i| -((i as f32) + 0.2)).collect();

    let written = push_planar_audio_to_ring(&mut producer, &[&left, &right]);
    assert_eq!(written, 800);

    let mut interleaved = Vec::new();
    let popped = consumer.pop_into(&mut interleaved, 1024);
    assert_eq!(popped, 800);
    for idx in 0..400 {
        assert_eq!(interleaved[idx * 2], left[idx]);
        assert_eq!(interleaved[idx * 2 + 1], right[idx]);
    }
}

/// Verifies separate left/right modifier tracking: with both left and right Shift held, releasing
/// one side keeps SHIFT, and ordinary keys do not erase the physically held state.
#[test]
fn mac_modifier_tracker_preserves_independent_left_right_keys() {
    let mut tracker = MacModifierTracker::default();
    let f1 = tracker.on_key_event(usage::SHIFT_LEFT, true, ModifierFlags::default());
    assert!(f1.contains(ModifierFlags::SHIFT));

    let f2 = tracker.on_key_event(usage::SHIFT_RIGHT, true, f1);
    assert!(f2.contains(ModifierFlags::SHIFT));

    let f3 = tracker.on_key_event(usage::SHIFT_LEFT, false, ModifierFlags::default());
    assert!(f3.contains(ModifierFlags::SHIFT));

    let f4 = tracker.on_key_event(0x04, true, ModifierFlags::default());
    assert!(f4.contains(ModifierFlags::SHIFT));

    let f5 = tracker.on_key_event(usage::SHIFT_RIGHT, false, ModifierFlags::default());
    assert!(!f5.contains(ModifierFlags::SHIFT));

    let _ = tracker.on_key_event(usage::META_LEFT, true, ModifierFlags::default());
    tracker.reset();
    assert_eq!(tracker.effective_flags(), ModifierFlags::default());
}
