//! Wave 2 生产健壮性回归测试：
//! 1. 验证 `StatefulResampler` 在 `44.1kHz / 48kHz / 96kHz` × `1ch / 2ch / 6ch (5.1) / 8ch (7.1)`
//!    全矩阵采样率与声道拓扑下零变调、零越界、保留 ITU-R BS.775 中置人声与环绕声且杜绝 LFE 低音炮串音；
//! 2. 验证 USB 耳机中途拔出时的 `try_open_with_default_fallback` 默认端点优雅回退及虚拟麦严格隔离；
//! 3. 验证播放/麦克风设备热切换时 `AudioRenderReferenceTap` 代数推进、AEC3 声学延迟突跳重收敛与真机热切换不断流。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    f32::consts::{FRAC_1_SQRT_2, TAU},
    sync::Arc,
};

use nndesk_application::AppError;
use nndesk_media::audio::{
    AudioRenderReferenceTap, MicrophoneAecProcessor, OPUS_FRAME_SAMPLES_PER_CHANNEL,
    STREAM_AUDIO_SAMPLE_RATE, StatefulResampler, try_open_with_default_fallback,
};

/// 计算浮点音频切片均方根（RMS）。
fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    (sum_sq / (samples.len() as f64)).sqrt() as f32
}

/// 验证 `StatefulResampler` 覆盖 `44100 / 48000 / 96000 Hz` 与 `1ch / 2ch / 6ch (5.1) / 8ch (7.1)`
/// 全组合流式分块转换时帧数精确（零变调）、数值有限且无声道截断。
#[test]
fn stateful_resampler_matrix_covers_44k1_48k_96k_and_mono_stereo_5_1_7_1_without_pitch_shift() {
    let rates = [44_100_u32, 48_000, 96_000];
    let channels_list = [1_usize, 2, 6, 8];
    let irregular_chunks = [3_usize, 19, 128, 441, 480, 960, 37, 257];

    // 1. 采集方向：任意真实 WASAPI 采样率与 1/2/5.1/7.1 声道 -> 48kHz 双声道（环回）及 48kHz 单声道（麦克风）
    for &src_rate in &rates {
        for &src_ch in &channels_list {
            for &dst_ch in &[1_usize, 2] {
                let total_src_frames = src_rate as usize; // 严格 1.0 秒输入信号
                let mut input = Vec::with_capacity(total_src_frames * src_ch);
                for f in 0..total_src_frames {
                    let t = (f as f32) / (src_rate as f32);
                    let wave = (TAU * 440.0 * t).sin() * 0.45;
                    for ch in 0..src_ch {
                        input.push(if ch == 3 && src_ch >= 6 {
                            0.0
                        } else {
                            wave * (1.0 - 0.05 * (ch as f32))
                        });
                    }
                }

                let mut resampler =
                    StatefulResampler::new(src_rate, src_ch, STREAM_AUDIO_SAMPLE_RATE, dst_ch);
                let mut out_total = Vec::with_capacity(48_002 * dst_ch);
                let mut scratch = Vec::new();
                let mut cursor = 0usize;
                let mut step_idx = 0usize;
                while cursor < total_src_frames {
                    let take = irregular_chunks[step_idx % irregular_chunks.len()]
                        .min(total_src_frames - cursor);
                    step_idx += 1;
                    let slice = &input[cursor * src_ch..(cursor + take) * src_ch];
                    resampler.process(slice, &mut scratch);
                    out_total.extend_from_slice(&scratch);
                    cursor += take;
                }

                assert_eq!(out_total.len() % dst_ch, 0);
                let out_frames = out_total.len() / dst_ch;
                // 1.0 秒流式重采样输出帧数必须精确落在 48000 ± 1 帧以内（最后半步待下一块插值），彻底杜绝多声道变调。
                assert!(
                    (47_999..=48_001).contains(&out_frames),
                    "采集重采样 {src_rate}Hz/{src_ch}ch -> 48000Hz/{dst_ch}ch 1 秒输出帧数异常：{out_frames}"
                );
                assert!(
                    out_total.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
                    "重采样输出不得出现 NaN/Inf 或超限削波"
                );
            }
        }
    }

    // 2. 播放方向：48kHz 双声道 -> 44.1kHz / 48kHz / 96kHz × 1ch / 2ch / 6ch (5.1) / 8ch (7.1)
    let play_src_frames = STREAM_AUDIO_SAMPLE_RATE as usize;
    let mut stereo_1s = Vec::with_capacity(play_src_frames * 2);
    for f in 0..play_src_frames {
        let t = (f as f32) / 48_000.0;
        stereo_1s.push((TAU * 500.0 * t).sin() * 0.6);
        stereo_1s.push((TAU * 800.0 * t).cos() * 0.5);
    }

    for &dst_rate in &rates {
        for &dst_ch in &channels_list {
            let mut resampler =
                StatefulResampler::new(STREAM_AUDIO_SAMPLE_RATE, 2, dst_rate, dst_ch);
            let mut out = Vec::new();
            resampler.process(&stereo_1s, &mut out);
            let out_frames = out.len() / dst_ch;
            let expected = dst_rate as usize;
            assert!(
                out_frames.abs_diff(expected) <= 2,
                "播放重采样 48000Hz/2ch -> {dst_rate}Hz/{dst_ch}ch 1 秒输出帧数异常：{out_frames} vs {expected}"
            );
        }
    }
}

/// 验证 5.1（`6ch`）与 7.1（`8ch`）环绕声下混/上混遵循 ITU-R BS.775 矩阵：
/// - 下混 `6ch/8ch -> 2ch` 保留中置 `FC`（人声对白）与后/侧环绕 `BL/BR/SL/SR`，且隔离 `LFE` 低音炮；
/// - 上混 `2ch -> 6ch/8ch` 仅驱动前置 `FL/FR`，将 `FC/LFE/环绕` 严格置零（修复旧版左声道灌入低音炮 Bug）；
/// - `AudioRenderReferenceTap` 对 7.1 环绕播放波形下混单声道时完整保留中置与环绕参考信号。
#[test]
fn surround_5_1_and_7_1_downmix_preserves_center_dialogue_and_upmix_zeros_lfe() {
    // 5.1 WAVEFORMATEXTENSIBLE 通道序: [FL, FR, FC, LFE, BL, BR]
    // 仅在中置 FC 放 0.8 人声，同时在 LFE 放 0.9 低频，验证 FC 等幅(-3dB)混入左右声道且 LFE 被隔离。
    let mut downmix_5_1 = StatefulResampler::new(48_000, 6, 48_000, 2);
    let frame_5_1 = [0.0_f32, 0.0, 0.8, 0.9, 0.0, 0.0];
    let mut stereo_out = Vec::new();
    downmix_5_1.process(&frame_5_1, &mut stereo_out);
    assert_eq!(stereo_out.len(), 2);
    let expected_center = 0.8 * FRAC_1_SQRT_2;
    assert!(
        (stereo_out[0] - expected_center).abs() < 1e-5
            && (stereo_out[1] - expected_center).abs() < 1e-5,
        "5.1 中置人声 FC 必须按 -3dB 混入立体声且隔离 LFE，实得 {stereo_out:?}"
    );

    // 7.1 WAVEFORMATEXTENSIBLE 通道序: [FL, FR, FC, LFE, BL, BR, SL, SR]
    // 验证侧环绕 SL=0.5 仅混入左声道，右后环绕 BR=-0.6 仅混入右声道。
    let mut downmix_7_1 = StatefulResampler::new(96_000, 8, 48_000, 2);
    let two_frames_7_1 = [
        0.0_f32, 0.0, 0.0, 1.0, 0.0, -0.6, 0.5, 0.0, // frame 0
        0.0_f32, 0.0, 0.0, 1.0, 0.0, -0.6, 0.5, 0.0, // frame 1
    ];
    downmix_7_1.process(&two_frames_7_1, &mut stereo_out);
    assert_eq!(stereo_out.len(), 2);
    assert!((stereo_out[0] - 0.5 * FRAC_1_SQRT_2).abs() < 1e-5);
    assert!((stereo_out[1] + 0.6 * FRAC_1_SQRT_2).abs() < 1e-5);

    // 播放端上混 2ch -> 6ch (5.1) 与 2ch -> 8ch (7.1)：严禁把左声道复制到 FC/LFE/环绕声道！
    let stereo_in = [0.75_f32, -0.35];
    for dst_ch in [6_usize, 8] {
        let mut upmix = StatefulResampler::new(48_000, 2, 48_000, dst_ch);
        let mut surround_out = Vec::new();
        upmix.process(&stereo_in, &mut surround_out);
        assert_eq!(surround_out.len(), dst_ch);
        assert!((surround_out[0] - 0.75).abs() < 1e-6);
        assert!((surround_out[1] + 0.35).abs() < 1e-6);
        for (ch, &val) in surround_out.iter().enumerate().skip(2) {
            assert_eq!(
                val, 0.0,
                "2ch -> {dst_ch}ch 上混时声道 ch{ch}（含 FC/LFE/环绕）必须严格为 0.0"
            );
        }
    }

    // 验证 AEC3 播放旁路 `AudioRenderReferenceTap` 接收 7.1 环绕帧（仅中置有声）时不会丢弃中置参考信号。
    let tap = AudioRenderReferenceTap::new();
    tap.set_subscriber_active(true);
    let mut reference_producer = tap.take_producer().expect("测试独占参考生产者");
    let mut reference_consumer = tap.take_consumer().expect("测试独占参考消费者");
    assert!(tap.prepare_render(48_000));
    let center_only_7_1 = [0.0_f32, 0.0, 0.8, 0.0, 0.0, 0.0, 0.0, 0.0];
    reference_producer.push_downmixed_mono(&center_only_7_1, 8);
    let mut mono_ref = Vec::new();
    assert_eq!(reference_consumer.pop_into(&mut mono_ref, 4), 1);
    assert!(
        (mono_ref[0] - expected_center).abs() < 1e-5,
        "7.1 扬声器参考旁路下混单声道必须保留中置能量，实得 {}",
        mono_ref[0]
    );
}

/// 验证选定 USB 耳机中途拔出时的热重绑回退策略：
/// - 常规播放/环回/麦克风（`allow_default_fallback = true`）在选定设备失效时自动回退默认端点（`None`）并返回 `fell_back = true`；
/// - 被控端虚拟麦克风渲染器（`allow_default_fallback = false`）严禁回退默认物理扬声器，杜绝外放泄露。
#[test]
fn usb_headset_unplug_falls_back_to_default_endpoint_while_virtual_mic_refuses_fallback() {
    // 1. 选定设备正常在线：直接打开且不触发回退。
    let mut calls = Vec::new();
    let (handle, fell_back) =
        try_open_with_default_fallback(Some("usb-headset-01"), true, |target| {
            calls.push(target.map(str::to_owned));
            Ok::<&'static str, AppError>("opened-usb")
        })
        .expect("在线 USB 耳机应直接打开成功");
    assert_eq!(handle, "opened-usb");
    assert!(!fell_back);
    assert_eq!(calls, vec![Some("usb-headset-01".to_owned())]);

    // 2. 选定 USB 耳机中途拔出（返回 NotFound）：优雅回退至系统默认设备 `None` 并标记 `fell_back = true`。
    calls.clear();
    let (handle, fell_back) =
        try_open_with_default_fallback(Some("unplugged-usb-headset"), true, |target| {
            calls.push(target.map(str::to_owned));
            match target {
                Some(id) => Err(AppError::NotFound(format!("USB 设备已拔出: {id}"))),
                None => Ok("opened-system-default"),
            }
        })
        .expect("USB 耳机拔出后应优雅回退至系统默认端点");
    assert_eq!(handle, "opened-system-default");
    assert!(fell_back);
    assert_eq!(
        calls,
        vec![Some("unplugged-usb-headset".to_owned()), None],
        "应先尝试原选定设备，失败后精确回退一次默认设备 None"
    );

    // 3. 固定虚拟麦克风端点（`allow_default_fallback = false`）：设备不可用时严禁尝试打开 `None` 物理扬声器。
    calls.clear();
    let err = try_open_with_default_fallback(Some("CABLE Input"), false, |target| {
        calls.push(target.map(str::to_owned));
        Err::<&'static str, AppError>(AppError::NotFound("虚拟声卡离线".to_owned()))
    })
    .expect_err("固定虚拟麦离线时必须返回错误而非回退物理扬声器");
    assert!(matches!(err, AppError::NotFound(_)));
    assert_eq!(calls, vec![Some("CABLE Input".to_owned())]);
}

/// 验证热切换扬声器（如从 30ms 有线音箱切至 70ms 监控器/USB 耳机）时：
/// `AudioRenderReferenceTap::notify_render_device_changed` 自动清空陈旧参考积压、重置 `MicrophoneAecProcessor`
/// 延迟滤波器，并在新声学延迟路径上快速重收敛（稳态回声抑制 `>= 15 dB`）。
#[test]
fn microphone_aec3_resets_and_reconverges_cleanly_after_speaker_device_hotswap() {
    let tap = Arc::new(AudioRenderReferenceTap::new());
    let mut aec = MicrophoneAecProcessor::new(Some(Arc::clone(&tap)));
    let mut reference_producer = tap.take_producer().expect("测试独占 AEC 参考生产者");
    assert!(tap.prepare_render(48_000));

    let frames_per_phase = 260_usize;
    let total_samples = frames_per_phase * OPUS_FRAME_SAMPLES_PER_CHANNEL;
    let mut prng: u64 = 0xD1B5_4A32_D192_ED03;
    let speech_like: Vec<f32> = (0..total_samples)
        .map(|n| {
            prng ^= prng << 13;
            prng ^= prng >> 7;
            prng ^= prng << 17;
            let white = ((prng >> 40) as f32 / ((1_u64 << 24) as f32)) - 0.5;
            let t = (n as f32) / 48_000.0;
            white * 0.78 * (0.65 + 0.35 * (TAU * 3.5 * t).sin())
        })
        .collect();

    let mut out = Vec::new();

    // 阶段 A：旧扬声器声学延迟 30ms（1440 样本 @ 48kHz）收敛运行 1.2 秒。
    let delay_a = 1_440_usize;
    for idx in 0..120 {
        let start = idx * OPUS_FRAME_SAMPLES_PER_CHANNEL;
        let end = start + OPUS_FRAME_SAMPLES_PER_CHANNEL;
        reference_producer.push_downmixed_mono(&speech_like[start..end], 1);
        let mic: Vec<f32> = (start..end)
            .map(|n| {
                if n >= delay_a {
                    speech_like[n - delay_a] * 0.35
                } else {
                    0.0
                }
            })
            .collect();
        aec.process_capture_frame_48k_mono(&mic, &mut out)
            .expect("阶段 A AEC3 处理成功");
    }

    // 模拟旧声卡回调残留 80ms 陈旧参考数据，随后触发播放设备热切换至 44.1kHz -> 48kHz 新耳机（延迟跳变至 70ms = 3360 样本）。
    reference_producer.push_downmixed_mono(&vec![0.9_f32; 3_840], 1);
    let epoch_before = tap.device_epoch();
    tap.notify_render_device_changed(48_000);
    assert_eq!(tap.device_epoch(), epoch_before + 1);

    let delay_b = 3_360_usize;
    let mut tail_in = Vec::new();
    let mut tail_out = Vec::new();
    for idx in 0..frames_per_phase {
        let start = idx * OPUS_FRAME_SAMPLES_PER_CHANNEL;
        let end = start + OPUS_FRAME_SAMPLES_PER_CHANNEL;
        reference_producer.push_downmixed_mono(&speech_like[start..end], 1);
        let mic: Vec<f32> = (start..end)
            .map(|n| {
                if n >= delay_b {
                    speech_like[n - delay_b] * 0.35
                } else {
                    0.0
                }
            })
            .collect();
        aec.process_capture_frame_48k_mono(&mic, &mut out)
            .expect("热切换后阶段 B AEC3 处理成功");
        assert!(out.iter().all(|s| s.is_finite()));
        if idx >= 180 {
            tail_in.extend_from_slice(&mic);
            tail_out.extend_from_slice(&out);
        }
    }

    let in_rms = rms(&tail_in);
    let out_rms = rms(&tail_out);
    let attenuation_db = 20.0 * (in_rms / out_rms.max(1e-6)).log10();
    assert!(
        attenuation_db >= 15.0,
        "扬声器热切换且声学延迟从 30ms 突跳至 70ms 后，AEC3 重收敛衰减必须 >= 15 dB，实测 {attenuation_db:.1} dB"
    );
}

/// Windows 真机热切换冒烟：验证 `CpalAudioPlayer::select_device` 与 `CpalAudioCapturer::select_device`
/// 拒绝非法设备时不破坏原流，且先关旧流再开新流完成真实端点热切换后持续无错运行。
#[cfg(windows)]
#[test]
fn windows_live_audio_hotswap_cleanly_rebinds_player_and_capturer_streams() {
    use nndesk_application::ports::media::{AudioCapturer, AudioPlayer};
    use nndesk_media::{
        CpalAudioCapturer, CpalAudioPlayer,
        audio::{
            enumerate_audio_output_devices, has_audio_capture_endpoint, has_audio_playback_endpoint,
        },
    };

    if !has_audio_playback_endpoint() || !has_audio_capture_endpoint() {
        eprintln!("skip: 当前 Windows 主机无可用音频输出端点，跳过真机热切换冒烟测试");
        return;
    }

    let outputs = enumerate_audio_output_devices();
    let first_id = outputs[0].id.clone();

    let mut player = CpalAudioPlayer::new().expect("初始化默认播放器成功");
    let tap = player.reference_tap().expect("默认播放器应绑定参考流");
    let epoch0 = tap.device_epoch();

    // 选择不存在的拔出设备必须报错，且不得破坏当前流或误推 epoch。
    assert!(
        player
            .select_device(Some("__unplugged_usb_audio_id__"))
            .is_err()
    );
    assert_eq!(tap.device_epoch(), epoch0);

    player
        .select_device(Some(&first_id))
        .expect("按精确端点 ID 热切换播放器成功");
    assert_eq!(player.selected_device(), Some(first_id.as_str()));
    assert_eq!(tap.device_epoch(), epoch0 + 1);

    player
        .select_device(None)
        .expect("热切回跟随系统默认输出设备成功");
    assert_eq!(player.selected_device(), None);
    assert!(player.rebind_count() >= 2);
    player.set_volume(0.8);

    let mut capturer = CpalAudioCapturer::new_system_loopback().expect("初始化环回采集成功");
    assert!(
        capturer
            .select_device(Some("__unplugged_usb_audio_id__"))
            .is_err()
    );
    capturer
        .select_device(Some(&first_id))
        .expect("按精确端点 ID 热切换环回采集成功");
    capturer
        .select_device(None)
        .expect("环回采集热切回系统默认输出设备成功");
    assert!(capturer.rebind_count() >= 2);

    let mut frame_after_swap = None;
    for _ in 0..8 {
        if let Some(frame) = capturer.capture_next(60).expect("热切换后采集不报错") {
            frame_after_swap = Some(frame);
            break;
        }
    }
    let frame = frame_after_swap.expect("热切换后 WASAPI 环回采集必须立即恢复连续产出 Opus 帧");
    player.play(&frame).expect("热切换后播放器推入 Opus 帧成功");
}
