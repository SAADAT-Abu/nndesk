//! 显示器虚拟屏识别、DPI 缩放归一化、虚拟麦克风路由匹配与麦克风 PCM 分帧不变量回归测试。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_media::{
    CpalAudioPlayer, DEFAULT_AUDIO_FRAME_MS, STREAM_AUDIO_CHANNELS, STREAM_AUDIO_SAMPLE_RATE,
    build_pcm_audio_frame, compute_display_scale_percent, is_virtual_display_device_string,
    is_virtual_mic_render_endpoint_name, normalize_display_scale_percent, resample_and_remix_f32,
    samples_per_frame,
};
use nndesk_protocol::{DatagramPacket, MAX_DATAGRAM_BYTES};

/// 验证常见虚拟显示器驱动名称（含大小写变体）可被准确识别，物理 GPU 与物理显示器不会被误报。
#[test]
fn virtual_display_device_string_classifies_virtual_and_physical_adapters() {
    let virtual_cases = [
        "NNDesk Virtual Display",
        "NNDesk IDD Adapter",
        "Virtual Display Driver",
        "Parsec Virtual Display Adapter",
        "Parsec VDD",
        "GameViewer Virtual Display",
        "USB Mobile Monitor Virtual Display",
        "OrayIddDriver Device",
        "ToDesk Virtual Display",
        "Microsoft Indirect Display",
        "IddSampleDriver Device HDR",
        "MttVDD Virtual Display",
        "SudoMaker SDD Adapter",
    ];
    for name in virtual_cases {
        assert!(
            is_virtual_display_device_string(name),
            "虚拟显示器描述 `{name}` 必须被识别为 virtual"
        );
    }

    let physical_cases = [
        "NVIDIA GeForce RTX 5080",
        "NVIDIA GeForce RTX 4090",
        "Intel(R) UHD Graphics 770",
        "Intel(R) Arc(TM) A770 Graphics",
        "AMD Radeon RX 7900 XTX",
        "AMD Radeon(TM) Graphics",
        "Generic PnP Monitor",
        "Dell U2723QE",
        "",
    ];
    for name in physical_cases {
        assert!(
            !is_virtual_display_device_string(name),
            "物理显卡/显示器描述 `{name}` 不应被误判为 virtual"
        );
    }
}

/// 验证显示器缩放百分比钳位（`100..=300`）、标准档位 ±3% 吸附及物理/逻辑宽度比值计算。
#[test]
fn display_scale_percent_clamps_and_snaps_to_standard_windows_steps() {
    // 边界钳位
    assert_eq!(normalize_display_scale_percent(0), 100);
    assert_eq!(normalize_display_scale_percent(75), 100);
    assert_eq!(normalize_display_scale_percent(450), 300);

    // 标准档位精确命中与 ±3% 误差吸附
    for &(raw, expected) in &[
        (100, 100),
        (103, 100),
        (122, 125),
        (124, 125),
        (125, 125),
        (128, 125),
        (147, 150),
        (150, 150),
        (153, 150),
        (173, 175),
        (175, 175),
        (198, 200),
        (202, 200),
        (223, 225),
        (249, 250),
        (297, 300),
    ] {
        assert_eq!(
            normalize_display_scale_percent(raw),
            expected,
            "raw={raw} 应吸附至 {expected}%"
        );
    }

    // 超出 ±3% 容差的自定义缩放值保持原样
    assert_eq!(normalize_display_scale_percent(110), 110);
    assert_eq!(normalize_display_scale_percent(135), 135);

    // 物理像素宽 / 逻辑宽推算常见 HiDPI 缩放档位
    assert_eq!(compute_display_scale_percent(3840, 1920), 200);
    assert_eq!(compute_display_scale_percent(3840, 2560), 150);
    assert_eq!(compute_display_scale_percent(2560, 2048), 125);
    assert_eq!(compute_display_scale_percent(1920, 1920), 100);
    assert_eq!(compute_display_scale_percent(0, 1920), 100);
    assert_eq!(compute_display_scale_percent(1920, 0), 100);
}

/// 验证虚拟麦克风/虚拟声卡渲染端点名称白名单匹配逻辑，严格排除宿主机物理扬声器与耳机。
#[test]
fn virtual_mic_render_endpoint_name_matches_virtual_cables_only() {
    let virtual_endpoints = [
        "CABLE Input (VB-Audio Virtual Cable)",
        "CABLE Input",
        "VB-Audio Hi-Fi Cable Input",
        "Virtual Audio Cable (Line 1)",
        "BlackHole 2ch",
        "VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)",
        "NNDesk Virtual Audio Device",
        "NNDesk Mic Render",
        "Virtual Mic Input",
    ];
    for name in virtual_endpoints {
        assert!(
            is_virtual_mic_render_endpoint_name(name),
            "虚拟麦克风渲染端点 `{name}` 必须命中匹配规则"
        );
    }

    let physical_endpoints = [
        "Speakers (Realtek(R) Audio)",
        "扬声器 (Realtek High Definition Audio)",
        "Headphones (Sony WH-1000XM5)",
        "DELL U2723QE (NVIDIA High Definition Audio)",
        "MacBook Pro Speakers",
        "AirPods Pro",
        "",
    ];
    for name in physical_endpoints {
        assert!(
            !is_virtual_mic_render_endpoint_name(name),
            "物理扬声器/耳机端点 `{name}` 严禁命中虚拟麦克风匹配规则"
        );
    }
}

/// 验证 5ms @ 48kHz 立体声 PCM16 麦克风音频帧在封装 `DatagramPacket::MicAudio`（17 字节帧头）后
/// 严格满足单条 QUIC Datagram MTU 预算（960 + 17 = 977 <= 1200），且单声道 44.1kHz 重采样后编解码无损往返。
#[test]
fn microphone_pcm_chunk_fits_single_mic_audio_datagram_with_header() {
    let expected_samples = samples_per_frame(
        STREAM_AUDIO_SAMPLE_RATE,
        STREAM_AUDIO_CHANNELS,
        DEFAULT_AUDIO_FRAME_MS,
    );
    assert_eq!(expected_samples, 240 * 2);

    // 模拟单声道 44.1kHz 麦克风输入（约 10ms = 441 采样点）经线性重采样转换为 48kHz 双声道。
    let mono_44k: Vec<f32> = (0..441).map(|i| ((i as f32) * 0.05).sin() * 0.5).collect();
    let mut resampled = Vec::new();
    resample_and_remix_f32(
        &mono_44k,
        44_100,
        1,
        STREAM_AUDIO_SAMPLE_RATE,
        usize::from(STREAM_AUDIO_CHANNELS),
        &mut resampled,
    );
    assert!(
        resampled.len() >= expected_samples,
        "重采样后的 48kHz 立体声样本数应足够切出至少一帧 5ms 音频"
    );

    let frame = build_pcm_audio_frame(
        7,
        1_234_567,
        STREAM_AUDIO_CHANNELS,
        DEFAULT_AUDIO_FRAME_MS,
        &resampled[..expected_samples],
    );
    assert_eq!(frame.sample_rate, 48_000);
    assert_eq!(frame.channels, 2);
    assert_eq!(frame.frame_ms, 5);
    assert_eq!(frame.payload.len(), 960);

    const MIC_AUDIO_HEADER_BYTES: usize = 17;
    let packet = DatagramPacket::MicAudio {
        seq: frame.seq,
        timestamp_us: frame.timestamp_us,
        channels: frame.channels,
        frame_ms: frame.frame_ms,
        payload: frame.payload.clone(),
    };
    let encoded = packet
        .to_bytes()
        .expect("5ms 48kHz 双声道麦克风 PCM 帧必须能封装为单条 MicAudio Datagram");
    assert_eq!(encoded.len(), frame.payload.len() + MIC_AUDIO_HEADER_BYTES);
    assert_eq!(encoded.len(), 977);
    assert!(
        encoded.len() <= MAX_DATAGRAM_BYTES,
        "MicAudio Datagram 总长 {} 不得超过 MAX_DATAGRAM_BYTES={}",
        encoded.len(),
        MAX_DATAGRAM_BYTES
    );

    let decoded = DatagramPacket::decode(&encoded).expect("MicAudio Datagram 解码应成功");
    assert_eq!(decoded, packet);
}

/// 验证按设备名打开播放器在名称为空或不存在时显式报错，绝不静默回退至默认物理扬声器。
#[test]
fn named_audio_player_rejects_empty_and_nonexistent_device_without_speaker_fallback() {
    assert!(
        CpalAudioPlayer::new_for_device_name("   ").is_err(),
        "空白设备名必须被拒绝"
    );
    assert!(
        CpalAudioPlayer::new_for_device_name("__nndesk_nonexistent_virtual_mic_device_9999__")
            .is_err(),
        "不存在的设备名必须报错，严禁回退系统默认扬声器"
    );
}

/// Windows 真机冒烟检查：DXGI 显示枚举返回的每个活跃显示器均携带合法缩放百分比与非空设备名。
#[cfg(windows)]
#[test]
fn windows_dxgi_display_enumeration_reports_valid_scale_percent() {
    let displays = nndesk_media::capture::win_dxgi_enum::enumerate_dxgi_displays()
        .expect("Windows DXGI 显示枚举不应报错");
    for display in displays {
        assert!(!display.name.is_empty(), "显示器设备名不应为空");
        assert!(
            (100..=300).contains(&display.scale_percent),
            "显示器 {} 的 scale_percent={} 必须处于 100..=300",
            display.name,
            display.scale_percent
        );
    }
}
