//! 多显示器虚拟桌面绝对坐标映射、扫描码与 HID 解码、光标状态去重及 48kHz PCM 音频帧封装测试。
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

/// 验证双屏（含主屏左侧负坐标副屏）下 `0..=65535` 归一化绝对坐标精确映射，绝不越界或漂移。
#[test]
fn multi_monitor_negative_virtual_desktop_mapping_is_exact() {
    // 副屏在主屏左侧：[-1920, 0) × [0, 1080)，主屏：[0, 1920) × [0, 1080)
    // 虚拟桌面总边界：left=-1920, top=0, width=3840, height=1080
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

    // 左侧副屏左上角映射到虚拟桌面 (0, 0)
    assert_eq!(
        map_normalized_to_virtual_desktop(left_monitor, vdesk, 0, 0),
        (0, 0)
    );
    // 主屏右下角映射到虚拟桌面 (65535, 65535)
    assert_eq!(
        map_normalized_to_virtual_desktop(primary_monitor, vdesk, u16::MAX, u16::MAX),
        (65535, 65535)
    );
    // 主屏左上角 (x=0) 位于 3840 虚拟桌面中点偏右 1 像素（1920 / 3839 ≈ 0.50013）
    let (mid_x, mid_y) = map_normalized_to_virtual_desktop(primary_monitor, vdesk, 0, 32768);
    assert!((mid_x - 32776).abs() <= 2, "mid_x={mid_x}");
    assert!((mid_y - 32768).abs() <= 2, "mid_y={mid_y}");
}

/// 验证硬件扫描码 `0xE0` 扩展前缀解析及 USB HID Usage 回退映射（含方向键与左右 Win 修饰键）。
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
    // 无原生扫描码时从 USB HID Usage (0xE3 = Left Meta / Win) 精确还原扩展扫描码 0xE05B
    assert_eq!(
        decode_hardware_scancode(0, Some(0xE3)),
        Some(HardwareScancode {
            code: 0x5B,
            extended: true,
        })
    );
    // 标点键（如 Comma 0x36 -> 0x33、Period 0x37 -> 0x34）与功能键 F1/F12 同样可经 HID Usage 完整还原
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

/// 不变量回归测试：`nndesk_media::input::hid_usage_to_ps2_scancode` 必须与
/// `nndesk_protocol::hid::HID_KEY_TABLE` 中所有具备非零 Set-1 扫描码的键位 100% 严格一致，
/// 从源头杜绝后续新增 HID 键位时两张扫描码表再次漂移。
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

/// 验证光标状态追踪去重器过滤重复坐标与相同 `shape_id`，并在重置后允许重新全量同步。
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

    // 完全一致的位置/可见性/形状应被去重过滤。
    assert!(tracker.filter_delta(first.clone()).is_none());

    // 仅位置变化且 shape_id 不变时应保留位置变化但剥离重复位图载荷。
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

/// 验证 48kHz 立体声 5ms PCM 帧封装可无损装入单条 QUIC Datagram（<= 1200B）并完成重采样与音量往返。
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

/// 验证光标位图（COLOR BGRA→RGBA 与 MASKED_COLOR XOR 描边）转换满足协议校验且具备稳定 `shape_id`。
#[test]
fn cursor_bitmap_conversion_validates_against_protocol() {
    use nndesk_media::capture::cursor::{
        convert_color_pointer_to_rgba, convert_masked_color_pointer_to_rgba,
    };

    // 2x2 BGRA COLOR 光标（像素 0 为红 B=10,G=20,R=240,A=255）
    let bgra = [
        10, 20, 240, 255, 0, 255, 0, 255, // row 0
        255, 0, 0, 255, 0, 0, 0, 0, // row 1
    ];
    let shape = convert_color_pointer_to_rgba(&bgra, 2, 2, 8, 1, 1, true)
        .expect("COLOR pointer must convert");
    shape.validate().expect("protocol validation must pass");
    assert_eq!(&shape.rgba_pixels[0..4], &[240, 20, 10, 255]);

    // 3x3 MASKED_COLOR 中心为反色 XOR 像素（mask=0xFF, RGB!=0），外圈应自动生成白色描边。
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
    // 中心深色核，左上角邻域为白色描边。
    assert_eq!(&ibeam.rgba_pixels[center..center + 4], &[20, 20, 20, 255]);
    assert_eq!(&ibeam.rgba_pixels[0..4], &[255, 255, 255, 255]);
}

/// 验证显示器枚举无崩溃：在有图形会话时返回有效正分辨率，在无图形会话的 Linux 无头环境下返回清晰中文诊断错误。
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
