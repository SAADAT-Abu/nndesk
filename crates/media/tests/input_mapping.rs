//! Tests for multi-display virtual desktop absolute coordinate mapping, scancode and HID decoding,
//! cursor state dedup and 48kHz PCM audio frame wrapping.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_media::{
    CursorInfo, CursorStateTracker, DEFAULT_AUDIO_FRAME_MS, DesktopRect, HardwareScancode,
    STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE, VirtualDesktopBounds, build_pcm_audio_frame,
    decode_hardware_scancode, decode_pcm16_le_to_f32, map_normalized_to_virtual_desktop,
    resample_and_remix_f32, samples_per_frame,
};
use nndesk_protocol::{CursorShapeUpdate, DatagramPacket, MAX_DATAGRAM_BYTES};

/// Verifies exact mapping of `0..=65535` normalized absolute coordinates with two displays
/// (including a secondary display with negative coordinates left of the primary), never out of
/// bounds or drifting.
#[test]
fn multi_monitor_negative_virtual_desktop_mapping_is_exact() {
    // The secondary display is left of the primary: [-1920, 0) x [0, 1080), the primary: [0, 1920)
    // x [0, 1080)
    // Total virtual desktop bounds: left=-1920, top=0, width=3840, height=1080
    let vdesk = VirtualDesktopBounds {
        left: -1920,
        top: 0,
        width: 3840,
        height: 1080,
    };
    let left_monitor = DesktopRect {
        left: -1920,
        top: 0,
        width: 1920,
        height: 1080,
    };
    let primary_monitor = DesktopRect {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };

    // The top-left corner of the left secondary display maps to virtual desktop (0, 0)
    assert_eq!(
        map_normalized_to_virtual_desktop(left_monitor, vdesk, 0, 0),
        (0, 0)
    );
    // The bottom-right corner of the primary display maps to virtual desktop (65535, 65535)
    assert_eq!(
        map_normalized_to_virtual_desktop(primary_monitor, vdesk, u16::MAX, u16::MAX),
        (65535, 65535)
    );
    // The top-left corner of the primary display (x=0) is 1 pixel right of the midpoint of the 3840
    // virtual desktop (1920 / 3839 ~ 0.50013)
    let (mid_x, mid_y) = map_normalized_to_virtual_desktop(primary_monitor, vdesk, 0, 32768);
    assert!((mid_x - 32776).abs() <= 2, "mid_x={mid_x}");
    assert!((mid_y - 32768).abs() <= 2, "mid_y={mid_y}");
}

/// Verifies parsing of the hardware scancode `0xE0` extended prefix and the USB HID Usage fallback
/// mapping (including arrow keys and the left/right Win modifiers).
#[test]
fn scancode_and_hid_decoding_preserves_extended_flag() {
    assert_eq!(
        decode_hardware_scancode(0x001E, None),
        Some(HardwareScancode {
            code: 0x1E,
            extended: false,
        })
    );
    assert_eq!(
        decode_hardware_scancode(0xE04D, None),
        Some(HardwareScancode {
            code: 0x4D,
            extended: true,
        })
    );
    // Without a native scancode, the extended scancode 0xE05B is restored exactly from USB HID
    // Usage (0xE3 = Left Meta / Win)
    assert_eq!(
        decode_hardware_scancode(0, Some(0xE3)),
        Some(HardwareScancode {
            code: 0x5B,
            extended: true,
        })
    );
    // Punctuation keys (such as Comma 0x36 -> 0x33, Period 0x37 -> 0x34) and the function keys
    // F1/F12 can likewise be fully restored through HID Usage
    assert_eq!(
        decode_hardware_scancode(0, Some(0x36)),
        Some(HardwareScancode {
            code: 0x33,
            extended: false,
        })
    );
    assert_eq!(
        decode_hardware_scancode(0, Some(0x37)),
        Some(HardwareScancode {
            code: 0x34,
            extended: false,
        })
    );
    assert_eq!(
        decode_hardware_scancode(0, Some(0x3A)),
        Some(HardwareScancode {
            code: 0x3B,
            extended: false,
        })
    );
    assert_eq!(decode_hardware_scancode(0, None), None);
}

/// Invariant regression test: `nndesk_media::input::hid_usage_to_ps2_scancode` must match
/// 100% strictly every key with a non-zero Set-1 scancode in `nndesk_protocol::hid::HID_KEY_TABLE`,
/// preventing at the source the two scancode tables from drifting again when HID keys are added
/// later.
#[test]
fn hid_usage_to_ps2_scancode_matches_protocol_hid_table_completely() {
    for entry in nndesk_protocol::hid::HID_KEY_TABLE {
        let Some(win) = entry.win else {
            continue;
        };
        if win.code == 0 {
            continue;
        }
        assert_eq!(
            nndesk_media::input::hid_usage_to_ps2_scancode(entry.hid),
            Some(HardwareScancode {
                code: win.code,
                extended: win.extended,
            }),
            "HID 0x{:02X} ({}) 的 media PS/2 扫描码必须与 protocol HID_KEY_TABLE 严格一致",
            entry.hid,
            entry.canonical_name
        );
    }
}

/// Verifies the cursor state tracking deduplicator filters repeated coordinates and identical
/// `shape_id`, and allows a full resync again after a reset.
#[test]
fn cursor_state_tracker_deduplicates_unchanged_updates() {
    let mut tracker = CursorStateTracker::new();
    let shape = CursorShapeUpdate {
        shape_id: 99,
        visible: true,
        width: 2,
        height: 2,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![255; 16],
    };
    let first = CursorInfo {
        x: 100,
        y: 200,
        visible: true,
        shape_update: Some(shape.clone()),
    };

    let out1 = tracker
        .filter_delta(first.clone())
        .expect("first cursor event");
    assert!(out1.shape_update.is_some());

    // A fully identical position/visibility/shape should be filtered as a duplicate.
    assert!(tracker.filter_delta(first.clone()).is_none());

    // When only the position changes and shape_id stays the same, the position change should be
    // kept but the repeated bitmap payload stripped.
    let moved = CursorInfo {
        x: 120,
        y: 200,
        visible: true,
        shape_update: Some(shape),
    };
    let out2 = tracker.filter_delta(moved).expect("moved cursor event");
    assert_eq!(out2.x, 120);
    assert!(out2.shape_update.is_none());

    tracker.reset();
    assert!(tracker.filter_delta(first).is_some());
}

/// Verifies a 48kHz stereo 5ms PCM frame wrapping fits losslessly into a single QUIC Datagram (<=
/// 1200B) and completes resampling and volume round trips.
#[test]
fn audio_pcm_framing_fits_single_quic_datagram_and_roundtrips() {
    let count = samples_per_frame(
        STREAM_AUDIO_SAMPLE_RATE,
        STREAM_AUDIO_CHANNELS,
        DEFAULT_AUDIO_FRAME_MS,
    );
    assert_eq!(count, 480);

    let input: Vec<f32> = (0..count)
        .map(|i| ((i as f32) / (count as f32) * std::f32::consts::TAU).sin() * 0.5)
        .collect();
    let frame = build_pcm_audio_frame(
        7,
        123_456,
        STREAM_AUDIO_CHANNELS,
        DEFAULT_AUDIO_FRAME_MS,
        &input,
    );
    assert_eq!(frame.payload.len(), 960);

    let datagram = DatagramPacket::OpusAudio {
        seq: frame.seq,
        timestamp_us: frame.timestamp_us,
        channels: frame.channels,
        frame_ms: frame.frame_ms,
        payload: frame.payload.clone(),
    };
    let encoded = datagram
        .to_bytes()
        .expect("5ms PCM 帧必须可直接装入单条 1200B QUIC Datagram");
    assert!(encoded.len() <= MAX_DATAGRAM_BYTES);

    let mut decoded = Vec::new();
    decode_pcm16_le_to_f32(&frame.payload, 1.0, &mut decoded).expect("PCM16 decode");
    assert_eq!(decoded.len(), input.len());
    let max_diff = input
        .iter()
        .zip(decoded.iter())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f32, f32::max);
    assert!(max_diff < 1e-3, "PCM16 往返量化误差过大：{max_diff}");

    let mut resampled = Vec::new();
    resample_and_remix_f32(&[0.5_f32; 441], 44_100, 1, 48_000, 2, &mut resampled);
    assert_eq!(resampled.len(), 480 * 2);
}

/// Verifies cursor bitmap conversion (COLOR BGRA->RGBA and MASKED_COLOR XOR outline) passes
/// protocol validation and has a stable `shape_id`.
#[test]
fn cursor_bitmap_conversion_validates_against_protocol() {
    use nndesk_media::capture::cursor::{
        convert_color_pointer_to_rgba, convert_masked_color_pointer_to_rgba,
    };

    // 2x2 BGRA COLOR cursor (pixel 0 is red B=10,G=20,R=240,A=255)
    let bgra = [
        10, 20, 240, 255, 0, 255, 0, 255, // row 0
        255, 0, 0, 255, 0, 0, 0, 0, // row 1
    ];
    let shape = convert_color_pointer_to_rgba(&bgra, 2, 2, 8, 1, 1, true)
        .expect("COLOR pointer must convert");
    shape.validate().expect("protocol validation must pass");
    assert_eq!(&shape.rgba_pixels[0..4], &[240, 20, 10, 255]);

    // The center of a 3x3 MASKED_COLOR is an inverted XOR pixel (mask=0xFF, RGB!=0), and the outer
    // ring should get a white outline automatically.
    let mut masked = vec![0u8; 3 * 3 * 4];
    let (pixels, _) = masked.as_chunks_mut::<4>();
    for px in pixels {
        px[3] = 0xFF; // 透明背景
    }
    let center = (3 + 1) * 4;
    masked[center..center + 4].copy_from_slice(&[255, 255, 255, 0xFF]);
    let ibeam = convert_masked_color_pointer_to_rgba(&masked, 3, 3, 12, 1, 1, true)
        .expect("MASKED_COLOR pointer must convert");
    ibeam.validate().expect("protocol validation must pass");
    // Dark center core, with a white outline in the top-left neighborhood.
    assert_eq!(&ibeam.rgba_pixels[center..center + 4], &[20, 20, 20, 255]);
    assert_eq!(&ibeam.rgba_pixels[0..4], &[255, 255, 255, 255]);
}

/// Verifies display enumeration does not crash: it returns a valid positive resolution with a
/// graphics session, and a clear user-facing diagnostic error in a headless Linux environment
/// without one.
#[test]
fn capture_factory_enumerates_displays_cleanly() {
    #[cfg(target_os = "linux")]
    let is_headless_linux =
        std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none();
    #[cfg(not(target_os = "linux"))]
    let is_headless_linux = false;

    match nndesk_media::CaptureFactory::enumerate_displays() {
        Ok(displays) => {
            for d in &displays {
                assert!(d.width > 0 && d.height > 0, "显示器分辨率必须为正：{d:?}");
                assert!(d.refresh_hz > 0, "刷新率必须为正：{d:?}");
            }
            println!("Enumerated displays: {displays:?}");
        }
        Err(err) if is_headless_linux => {
            assert!(
                !err.to_string().trim().is_empty(),
                "Linux 无头环境枚举失败时必须返回可读诊断说明"
            );
        }
        Err(err) => panic!("display enumeration must not error: {err:?}"),
    }
}
