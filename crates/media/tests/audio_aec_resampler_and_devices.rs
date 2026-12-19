//! 有状态相位连续重采样器（`StatefulResampler`）、主控端麦克风 WebRTC AEC3 回声消除
//! （`MicrophoneAecProcessor` + `AudioRenderReferenceTap`）以及音频设备枚举与隐私防偷采回归测试。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{collections::HashSet, f32::consts::TAU, sync::Arc};

use nndesk_media::audio::{
    AudioDeviceBrief, AudioRenderReferenceTap, MicrophoneAecProcessor,
    OPUS_FRAME_SAMPLES_PER_CHANNEL, STREAM_AUDIO_SAMPLE_RATE, StatefulResampler,
    VirtualAudioFamily,
    devices::{
        classify_virtual_audio_family, deduplicate_audio_devices, enumerate_audio_input_devices,
        enumerate_audio_output_devices, is_virtual_mic_render_endpoint_name,
        is_virtual_speaker_endpoint_name, normalize_device_selector, resolve_input_device,
        resolve_output_device, resolve_paired_virtual_mic_devices,
    },
};

/// 计算信号均方根（RMS）。
fn rms(buf: &[f32]) -> f32 {
    if buf.is_empty() {
        return 0.0;
    }
    let energy: f64 = buf.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    (energy / (buf.len() as f64)).sqrt() as f32
}

/// 验证 `StatefulResampler` 在 `44.1kHz -> 48kHz` 跨数百次不规则细碎回调块时保持严格相位连续，
/// 与整段一次性重采样结果逐样本误差 `< 1e-5`，彻底消除旧版无状态重采样每秒百次的回调边界底噪。
#[test]
fn stateful_resampler_preserves_phase_continuity_across_chunk_boundaries() {
    let src_rate = 44_100u32;
    let dst_rate = STREAM_AUDIO_SAMPLE_RATE;
    let total_src_frames = 44_100usize; // 完整 1 秒双声道测试信号

    let mut full_input = Vec::with_capacity(total_src_frames * 2);
    for i in 0..total_src_frames {
        let t = (i as f32) / (src_rate as f32);
        full_input.push((TAU * 440.0 * t).sin() * 0.8);
        full_input.push((TAU * 1_000.0 * t).cos() * 0.6);
    }

    // 基准参考：整段 1 秒连续送入单次 `StatefulResampler`。
    let mut one_shot_resampler = StatefulResampler::new(src_rate, 2, dst_rate, 2);
    let mut reference_out = Vec::new();
    one_shot_resampler.process(&full_input, &mut reference_out);

    // 流式分块：使用包含极短块（1 帧、7 帧）与非整除 WASAPI 常见块（441、448、137 帧）循环切分输入。
    let chunk_frame_sizes = [1usize, 7, 441, 448, 13, 220, 99, 512, 3];
    let mut chunked_resampler = StatefulResampler::new(src_rate, 2, dst_rate, 2);
    let mut chunked_out = Vec::with_capacity(reference_out.len());
    let mut scratch = Vec::new();

    let mut cursor_frames = 0usize;
    let mut pattern_idx = 0usize;
    while cursor_frames < total_src_frames {
        let take_frames = chunk_frame_sizes[pattern_idx % chunk_frame_sizes.len()]
            .min(total_src_frames - cursor_frames);
        pattern_idx += 1;
        let slice = &full_input[cursor_frames * 2..(cursor_frames + take_frames) * 2];
        chunked_resampler.process(slice, &mut scratch);
        chunked_out.extend_from_slice(&scratch);
        cursor_frames += take_frames;
    }

    assert_eq!(
        chunked_out.len(),
        reference_out.len(),
        "跨百次分块重采样输出样本总数必须与整段连续重采样严格一致"
    );

    let max_diff = chunked_out
        .iter()
        .zip(reference_out.iter())
        .map(|(&a, &b)| (a - b).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_diff < 1e-5,
        "跨回调边界有状态重采样与连续参考波形最大偏差必须 < 1e-5，实测 {max_diff}"
    );

    // 验证相邻帧斜率无跳变尖峰（1000Hz 余弦波 @ 48kHz 理论最大单步差分 = 0.6 * 2π * 1000 / 48000 ≈ 0.0785）。
    let max_right_step = chunked_out
        .as_chunks::<2>()
        .0
        .iter()
        .map(|f| f[1])
        .collect::<Vec<f32>>()
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_right_step < 0.085,
        "1kHz 信号重采样后不得存在回调边界相位突变尖峰，实测最大步进 {max_right_step}"
    );

    // 验证双声道麦克风（左声道静音、仅右声道有声）下混为单声道时等权保留信号而非丢弃右声道。
    let mut stereo_to_mono = StatefulResampler::new(48_000, 2, 48_000, 1);
    let right_only = [0.0_f32, 0.8, 0.0, -0.8, 0.0, 0.4];
    let mut mono_out = Vec::new();
    stereo_to_mono.process(&right_only, &mut mono_out);
    assert_eq!(mono_out.len(), 3);
    assert!((mono_out[0] - 0.4).abs() < 1e-6);
    assert!((mono_out[1] + 0.4).abs() < 1e-6);
}

/// 验证主控端外放扬声器参考流（`AudioRenderReferenceTap`）桥接至 `MicrophoneAecProcessor`（WebRTC AEC3）后，
/// 在模拟声卡 20ms 批量回调抖动与 50ms 空间声学延迟下，能够精准对齐参考流并将扬声器回声抑制 `>= 15 dB`。
#[test]
fn microphone_aec3_cancels_speaker_playback_echo_via_reference_tap() {
    let tap = Arc::new(AudioRenderReferenceTap::new());
    let mut aec = MicrophoneAecProcessor::new(Some(Arc::clone(&tap)));
    let mut reference_producer = tap.take_producer().expect("测试独占 AEC 参考生产者");
    assert!(tap.prepare_render(STREAM_AUDIO_SAMPLE_RATE));

    // 模拟 3 秒宽带调制信号（全频带辅音噪声 + 语音包络，匹配真实外放会议频谱激励）。
    let total_frames = 300usize;
    let total_samples = total_frames * OPUS_FRAME_SAMPLES_PER_CHANNEL;
    let echo_delay_samples = 2_400usize; // 50ms 典型外放扬声器到麦克风环路延迟
    let echo_gain = 0.35_f32;

    let mut prng: u64 = 0x9E37_79B9_7F4A_7C15;
    let far_end_mono: Vec<f32> = (0..total_samples)
        .map(|n| {
            prng ^= prng << 13;
            prng ^= prng >> 7;
            prng ^= prng << 17;
            let white = ((prng >> 40) as f32 / ((1u64 << 24) as f32)) - 0.5;
            let t = (n as f32) / 48_000.0;
            let envelope = 0.65 + 0.35 * (TAU * 4.0 * t).sin();
            white * 0.8 * envelope
        })
        .collect();

    let mut clean_out = Vec::new();
    let mut tail_input_echo = Vec::new();
    let mut tail_residual_out = Vec::new();

    for frame_idx in 0..total_frames {
        // 模拟真实声卡每 20ms（偶数拍推 2 帧 = 960 帧双声道，奇数拍不推）的异步块回调抖动，
        // 同步验证 `MicrophoneAecProcessor` 的 1:1 参考帧解抖动锁相不会插入假零洞。
        if frame_idx % 2 == 0 && frame_idx + 2 <= total_frames {
            let chunk_start = frame_idx * OPUS_FRAME_SAMPLES_PER_CHANNEL;
            let chunk_end = (frame_idx + 2) * OPUS_FRAME_SAMPLES_PER_CHANNEL;
            let mut stereo_20ms = Vec::with_capacity((chunk_end - chunk_start) * 2);
            for &s in &far_end_mono[chunk_start..chunk_end] {
                stereo_20ms.push(s);
                stereo_20ms.push(s);
            }
            reference_producer.push_downmixed_mono(&stereo_20ms, 2);
        }

        let start = frame_idx * OPUS_FRAME_SAMPLES_PER_CHANNEL;
        let mic_echo: Vec<f32> = (start..start + OPUS_FRAME_SAMPLES_PER_CHANNEL)
            .map(|n| {
                if n >= echo_delay_samples {
                    far_end_mono[n - echo_delay_samples] * echo_gain
                } else {
                    0.0
                }
            })
            .collect();

        aec.process_capture_frame_48k_mono(&mic_echo, &mut clean_out)
            .expect("AEC3 处理麦克风帧成功");
        assert_eq!(clean_out.len(), OPUS_FRAME_SAMPLES_PER_CHANNEL);

        // 统计最后 1 秒（匹配滤波器与自适应 FIR 收敛稳态期）的输入回声与输出残余能量。
        if frame_idx >= 200 {
            tail_input_echo.extend_from_slice(&mic_echo);
            tail_residual_out.extend_from_slice(&clean_out);
        }
    }

    let in_rms = rms(&tail_input_echo);
    let out_rms = rms(&tail_residual_out);
    let attenuation_db = 20.0 * (in_rms / out_rms.max(1e-6)).log10();
    assert!(
        attenuation_db >= 15.0,
        "WebRTC AEC3 收敛后对扬声器外放回声的抑制量必须 >= 15 dB，实测 in_rms={in_rms:.4}, out_rms={out_rms:.4}, 衰减={attenuation_db:.1} dB"
    );
}

/// 验证音频输入/输出枚举、选择器归一化，以及输出选择器严格隔离输入流向（杜绝回退偷采物理麦克风）。
#[test]
fn audio_device_selectors_isolate_output_from_microphone_and_enumerate_cleanly() {
    assert_eq!(normalize_device_selector(None), None);
    assert_eq!(normalize_device_selector(Some("   ")), None);
    assert_eq!(normalize_device_selector(Some("Default")), None);
    assert_eq!(
        normalize_device_selector(Some(" Speakers (USB) ")),
        Some("Speakers (USB)".to_owned())
    );

    assert!(is_virtual_speaker_endpoint_name("NNDesk Virtual Speaker"));
    assert!(is_virtual_speaker_endpoint_name(
        "CABLE Input (VB-Audio Virtual Cable)"
    ));
    assert!(is_virtual_speaker_endpoint_name("UU远程虚拟音频设备"));
    assert!(is_virtual_mic_render_endpoint_name("UU远程虚拟音频设备"));
    assert!(is_virtual_mic_render_endpoint_name("虚拟声卡麦克风输入"));
    assert!(!is_virtual_speaker_endpoint_name(
        "Microphone Array (Realtek Audio)"
    ));
    assert!(!is_virtual_mic_render_endpoint_name(
        "扬声器 (Realtek High Definition Audio)"
    ));

    let outputs = enumerate_audio_output_devices();
    let inputs = enumerate_audio_input_devices();
    // 验证真机枚举输出与输入列表无任何重复 ID 或重复归一化名称（根治多路 DP 同名显示器音频重复项）。
    let mut seen_out_names = HashSet::new();
    let mut seen_out_ids = HashSet::new();
    for dev in &outputs {
        assert!(
            seen_out_ids.insert(dev.id.to_lowercase()),
            "输出设备列表不得包含重复 ID：`{}`",
            dev.id
        );
        assert!(
            seen_out_names.insert(dev.name.to_lowercase()),
            "输出设备列表不得包含重复展示名称：`{}`",
            dev.name
        );
    }
    let mut seen_in_names = HashSet::new();
    for dev in &inputs {
        assert!(
            seen_in_names.insert(dev.name.to_lowercase()),
            "输入设备列表不得包含重复展示名称：`{}`",
            dev.name
        );
    }
    if outputs.len() > 1 {
        assert!(
            outputs[0].is_default || outputs.iter().all(|d| !d.is_default),
            "若存在默认输出设备，枚举列表首位应为默认设备"
        );
    }

    let host = cpal::default_host();
    // 传入不存在的输出设备标识符必须报错，严禁静默回退。
    assert!(resolve_output_device(&host, Some("__nonexistent_output_endpoint_id__")).is_err());
    assert!(resolve_input_device(&host, Some("__nonexistent_mic_endpoint_id__")).is_err());

    // 若本机存在物理麦克风输入设备，将其名称/ID 传给 `resolve_output_device` 必须被拒绝（除非同名虚拟线同时存在于输出列表）。
    for mic in &inputs {
        let same_in_outputs = outputs
            .iter()
            .any(|o| o.id.eq_ignore_ascii_case(&mic.id) || o.name.eq_ignore_ascii_case(&mic.name));
        if !same_in_outputs {
            assert!(
                resolve_output_device(&host, Some(&mic.id)).is_err(),
                "纯麦克风输入端点 `{}` 绝不允许通过输出/环回设备选择器打开",
                mic.name
            );
        }
    }
}

/// 验证 `deduplicate_audio_devices` 对 NVIDIA HDA 同名多 Pin 显示器端点（如双 `PHL 279P1`）与重复 ID 执行保序去重，
/// 且在后出同名项为系统默认设备时自动保留活跃默认端点的真实 GUID 并稳定置顶。
#[test]
fn deduplicate_audio_devices_removes_duplicate_nvidia_hda_endpoints_and_keeps_active_default() {
    let raw = vec![
        AudioDeviceBrief {
            id: "{0.0.0.00000000}.{dead-dp-pin-1}".to_owned(),
            name: "PHL 279P1 (NVIDIA High Definition Audio)".to_owned(),
            is_default: false,
            is_virtual: false,
        },
        AudioDeviceBrief {
            id: "{0.0.0.00000000}.{uu-virtual-01}".to_owned(),
            name: "UU远程虚拟音频设备".to_owned(),
            is_default: false,
            is_virtual: is_virtual_speaker_endpoint_name("UU远程虚拟音频设备"),
        },
        AudioDeviceBrief {
            id: "{0.0.0.00000000}.{active-dp-pin-2}".to_owned(),
            name: "  PHL   279P1 (NVIDIA High Definition Audio) ".to_owned(),
            is_default: true,
            is_virtual: false,
        },
        AudioDeviceBrief {
            id: "{0.0.0.00000000}.{realtek-spk}".to_owned(),
            name: "扬声器 (Realtek(R) Audio)".to_owned(),
            is_default: false,
            is_virtual: false,
        },
        // 完全相同 ID 的重复上报条目
        AudioDeviceBrief {
            id: "{0.0.0.00000000}.{realtek-spk}".to_owned(),
            name: "扬声器 (Realtek(R) Audio)".to_owned(),
            is_default: false,
            is_virtual: false,
        },
    ];

    let deduped = deduplicate_audio_devices(raw);
    assert_eq!(
        deduped.len(),
        3,
        "5 条含同名双 Pin 与同 ID 重复的条目去重后应精确剩余 3 条"
    );

    // 默认设备置顶且必须继承第 2 个活跃默认 Pin 的真实 GUID，而非第 1 个非默认死 Pin。
    assert_eq!(deduped[0].name, "PHL 279P1 (NVIDIA High Definition Audio)");
    assert_eq!(deduped[0].id, "{0.0.0.00000000}.{active-dp-pin-2}");
    assert!(deduped[0].is_default);
    assert!(!deduped[0].is_virtual);

    // 其余设备保持原始首次出现顺序，且中文「虚拟音频」被准确标记为 `is_virtual = true`。
    assert_eq!(deduped[1].name, "UU远程虚拟音频设备");
    assert!(deduped[1].is_virtual);
    assert_eq!(deduped[2].name, "扬声器 (Realtek(R) Audio)");
    assert!(!deduped[2].is_virtual);
}

/// 根因回归：验证媒体层多虚拟声卡家族分类、同家族成对路由（VB-Cable + UU远程 + Steam + 多通道 CABLE-A/B）
/// 以及单边虚拟扬声器不误报为可用虚拟麦克风。
#[test]
fn paired_virtual_mic_resolver_prevents_cross_family_mute_and_single_sided_false_positive() {
    assert_eq!(
        classify_virtual_audio_family("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"),
        Some(VirtualAudioFamily::Voicemeeter)
    );
    assert_eq!(
        classify_virtual_audio_family("CABLE Input (VB-Audio Virtual Cable)"),
        Some(VirtualAudioFamily::VbCable)
    );
    assert_eq!(
        classify_virtual_audio_family("UU远程虚拟音频设备"),
        Some(VirtualAudioFamily::UuRemote)
    );
    assert_eq!(
        classify_virtual_audio_family("Speakers (Realtek High Definition Audio)"),
        None
    );

    let renders = vec![
        AudioDeviceBrief {
            id: "phys-out".to_owned(),
            name: "扬声器 (Realtek High Definition Audio)".to_owned(),
            is_default: true,
            is_virtual: false,
        },
        AudioDeviceBrief {
            id: "uu-out".to_owned(),
            name: "UU远程虚拟音频设备".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "vb-a-in".to_owned(),
            name: "CABLE-A Input (VB-Audio Cable A)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "vb-main-in".to_owned(),
            name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "steam-mic-in".to_owned(),
            name: "Steam Streaming Microphone".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let captures = vec![
        AudioDeviceBrief {
            id: "phys-in".to_owned(),
            name: "Microphone (Realtek High Definition Audio)".to_owned(),
            is_default: true,
            is_virtual: false,
        },
        AudioDeviceBrief {
            id: "uu-in".to_owned(),
            name: "麦克风 (UU远程虚拟音频设备)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "vb-a-out".to_owned(),
            name: "CABLE-A Output (VB-Audio Cable A)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "vb-main-out".to_owned(),
            name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "steam-mic-out".to_owned(),
            name: "Microphone (Steam Streaming Microphone)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];

    // 默认按家族优先级选中 VB-Cable，且子通道 CABLE-A 与 CABLE-A 精确配对
    let default_pair = resolve_paired_virtual_mic_devices(&renders, &captures, None)
        .expect("多虚拟声卡环境应自动选出成对 VB-Cable");
    assert_eq!(default_pair.family, VirtualAudioFamily::VbCable);
    assert_eq!(default_pair.render_device_id, "vb-a-in");
    assert_eq!(default_pair.capture_device_id, "vb-a-out");

    // preferred 指向主 VB-Cable Output 时应精确配对主 VB-Cable Input
    let main_vb = resolve_paired_virtual_mic_devices(
        &renders,
        &captures,
        Some("CABLE Output (VB-Audio Virtual Cable)"),
    )
    .expect("应精确命中主 VB-Cable 对");
    assert_eq!(main_vb.family, VirtualAudioFamily::VbCable);
    assert_eq!(main_vb.render_device_id, "vb-main-in");
    assert_eq!(main_vb.capture_device_id, "vb-main-out");

    // preferred 指向 UU 远程名称子串：渲染端与录音端同步落在 UuRemote 家族
    let uu_pair = resolve_paired_virtual_mic_devices(&renders, &captures, Some("UU远程"))
        .expect("preferred 指向 UU 远程时应成对命中 UuRemote");
    assert_eq!(uu_pair.family, VirtualAudioFamily::UuRemote);
    assert_eq!(uu_pair.render_device_id, "uu-out");
    assert_eq!(uu_pair.capture_device_id, "uu-in");

    // preferred 指向 Steam：同步落在 SteamStreaming 家族
    let steam_pair = resolve_paired_virtual_mic_devices(&renders, &captures, Some("Steam"))
        .expect("preferred 指向 Steam 时应成对命中 SteamStreaming");
    assert_eq!(steam_pair.family, VirtualAudioFamily::SteamStreaming);
    assert_eq!(steam_pair.render_device_id, "steam-mic-in");
    assert_eq!(steam_pair.capture_device_id, "steam-mic-out");

    // preferred 指向物理麦克风时绝不返回物理设备，而是回退至高优先级成对虚拟声卡
    let phys_pref =
        resolve_paired_virtual_mic_devices(&renders, &captures, Some("Microphone (Realtek"))
            .expect("物理麦 preferred 应安全回退至成对虚拟声卡");
    assert_eq!(phys_pref.family, VirtualAudioFamily::VbCable);

    // 仅存在物理音箱/物理麦，或仅有虚拟扬声器但无对应录音端 -> 必须返回 None
    assert!(
        resolve_paired_virtual_mic_devices(&renders[..1], &captures[..1], None).is_none(),
        "仅物理设备绝不可误判为虚拟麦克风"
    );
    assert!(
        resolve_paired_virtual_mic_devices(&renders[1..2], &captures[2..3], None).is_none(),
        "仅有 UU 渲染端 + VB-Cable 录音端（跨家族单边残缺）绝不可误判为可用虚拟麦克风"
    );

    // 偏好同时命中单边虚拟设备与另一成对虚拟声卡时，应继续匹配后续成对偏好家族而不回退错家族
    let pref_renders = vec![
        AudioDeviceBrief {
            id: "vb-r".to_owned(),
            name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "todesk-r".to_owned(),
            name: "ToDesk Virtual Audio".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let pref_captures = vec![
        AudioDeviceBrief {
            id: "orphan-cap".to_owned(),
            name: "Virtual Audio Cable (Line 1)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "todesk-c".to_owned(),
            name: "ToDesk Virtual Audio".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "vb-c".to_owned(),
            name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let matched_second_pref =
        resolve_paired_virtual_mic_devices(&pref_renders, &pref_captures, Some("Virtual Audio"))
            .expect("首个命中单边虚拟录音端时必须继续尝试后续成对偏好设备");
    assert_eq!(matched_second_pref.family, VirtualAudioFamily::ToDesk);
    assert_eq!(matched_second_pref.render_device_id, "todesk-r");
    assert_eq!(matched_second_pref.capture_device_id, "todesk-c");

    // 对齐 nndesk-infrastructure：通用虚拟声卡家族同时存在虚拟扬声器与虚拟麦克风渲染端时，
    // 必须优先选中虚拟麦克风渲染端而非排在前面的虚拟扬声器端。
    let generic_renders = vec![
        AudioDeviceBrief {
            id: "{generic-spk}".to_owned(),
            name: "Virtual Speaker (Acme)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{generic-mic-render}".to_owned(),
            name: "Virtual Microphone (Acme)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let generic_captures = vec![AudioDeviceBrief {
        id: "{generic-mic-cap}".to_owned(),
        name: "Virtual Microphone (Acme)".to_owned(),
        is_default: false,
        is_virtual: true,
    }];
    let generic_pair =
        resolve_paired_virtual_mic_devices(&generic_renders, &generic_captures, None)
            .expect("通用虚拟声卡应成对匹配");
    assert_eq!(generic_pair.family, VirtualAudioFamily::GenericVirtual);
    assert_eq!(generic_pair.render_device_id, "{generic-mic-render}");
    assert_eq!(generic_pair.capture_device_id, "{generic-mic-cap}");
}

/// Windows 真机冒烟：验证原生 WASAPI Loopback 在静音环境下依靠静默保活 + 10ms 超时补零可持续产出真 Opus 帧不断流。
#[cfg(windows)]
#[test]
fn windows_wasapi_loopback_emits_continuous_10ms_opus_frames_even_when_silent() {
    use nndesk_application::ports::media::AudioCapturer;
    use nndesk_media::{CpalAudioCapturer, audio::has_audio_capture_endpoint};

    if !has_audio_capture_endpoint() {
        eprintln!(
            "skip: 当前 Windows 环境无可用音频输出端点，跳过 WASAPI Loopback 连续出帧冒烟测试"
        );
        return;
    }

    let mut capturer =
        CpalAudioCapturer::new_system_loopback().expect("打开 Windows 原生 WASAPI Loopback 成功");
    assert!(
        capturer.wasapi_loopback_mode().is_some(),
        "Windows 环回采集器应激活原生 WASAPI Loopback 引擎"
    );

    let mut frames_collected = 0usize;
    for _ in 0..8 {
        if let Some(frame) = capturer
            .capture_next(60)
            .expect("WASAPI 静音保活采集不应报错")
        {
            assert_eq!(frame.sample_rate, 48_000);
            assert_eq!(frame.channels, 2);
            assert_eq!(frame.frame_ms, 10);
            assert!(
                !frame.payload.is_empty() && frame.payload.len() < 400,
                "环回采集必须产出紧凑真 Opus 压缩帧，实际 {} 字节",
                frame.payload.len()
            );
            frames_collected += 1;
            if frames_collected >= 3 {
                break;
            }
        }
    }
    assert!(
        frames_collected >= 3,
        "即使桌面无应用播放声音，WASAPI Loopback 也必须在 10ms 保活驱动下连续产出帧（实得 {frames_collected} 帧）"
    );
}
