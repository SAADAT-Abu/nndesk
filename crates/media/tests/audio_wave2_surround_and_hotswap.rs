//! Wave 2 production robustness regression tests:
//! 1. verifies `StatefulResampler` over the full matrix of `44.1kHz / 48kHz / 96kHz` x
//!    `1ch / 2ch / 6ch (5.1) / 8ch (7.1)`
//!    sample rates and channel topologies gives zero pitch shift and zero out-of-bounds access,
//!    keeps ITU-R BS.775 center vocals and surround, and prevents LFE subwoofer crosstalk;
//! 2. verifies the graceful default endpoint fallback of `try_open_with_default_fallback` when a
//!    USB headset is unplugged mid-session, and strict virtual microphone isolation;
//! 3. verifies `AudioRenderReferenceTap` generation advancement, AEC3 reconvergence after an
//!    acoustic delay jump and uninterrupted real device hot switching when hot switching
//!    playback/microphone devices.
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

/// Computes the root mean square (RMS) of a float audio slice.
fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    (sum_sq / (samples.len() as f64)).sqrt() as f32
}

/// Verifies `StatefulResampler` gives exact frame counts (zero pitch shift), finite values and no
/// channel truncation for streaming chunked conversion over all combinations of
/// `44100 / 48000 / 96000 Hz` and `1ch / 2ch / 6ch (5.1) / 8ch (7.1)`.
#[test]
fn stateful_resampler_matrix_covers_44k1_48k_96k_and_mono_stereo_5_1_7_1_without_pitch_shift() {
    let rates = [44_100_u32, 48_000, 96_000];
    let channels_list = [1_usize, 2, 6, 8];
    let irregular_chunks = [3_usize, 19, 128, 441, 480, 960, 37, 257];

    // 1. Capture direction: any real WASAPI sample rate and 1/2/5.1/7.1 channels -> 48kHz stereo
    //    (loopback) and 48kHz mono (microphone)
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
                // the output frame count of 1.0 second of streaming resampling must land exactly
                // within 48000 +/- 1 frames (the last half step waits for interpolation with the
                // next chunk), fully preventing multichannel pitch shift.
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

    // 2. Playback direction: 48kHz stereo -> 44.1kHz / 48kHz / 96kHz x 1ch / 2ch / 6ch (5.1) / 8ch
    //    (7.1)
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

/// Verifies 5.1 (`6ch`) and 7.1 (`8ch`) surround downmix/upmix follows the ITU-R BS.775 matrix:
/// - downmixing `6ch/8ch -> 2ch` keeps the center `FC` (vocal dialogue) and rear/side surround
///   `BL/BR/SL/SR`, while isolating the `LFE` subwoofer;
/// - upmixing `2ch -> 6ch/8ch` only drives the front `FL/FR`, strictly zeroing `FC/LFE/surround`
///   (fixing the old bug of pouring the left channel into the subwoofer);
/// - `AudioRenderReferenceTap` fully keeps the center and surround reference signals when
///   downmixing 7.1 surround playback waveforms to mono.
#[test]
fn surround_5_1_and_7_1_downmix_preserves_center_dialogue_and_upmix_zeros_lfe() {
    // 5.1 WAVEFORMATEXTENSIBLE channel order: [FL, FR, FC, LFE, BL, BR]
    // Puts a 0.8 vocal only in the center FC and a 0.9 low frequency in LFE, verifying FC is mixed
    // equally (-3dB) into the left and right channels and LFE is isolated.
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

    // 7.1 WAVEFORMATEXTENSIBLE channel order: [FL, FR, FC, LFE, BL, BR, SL, SR]
    // Verifies side surround SL=0.5 is mixed only into the left channel, and right rear surround
    // BR=-0.6 only into the right channel.
    let mut downmix_7_1 = StatefulResampler::new(96_000, 8, 48_000, 2);
    let two_frames_7_1 = [
        0.0_f32, 0.0, 0.0, 1.0, 0.0, -0.6, 0.5, 0.0, // frame 0
        0.0_f32, 0.0, 0.0, 1.0, 0.0, -0.6, 0.5, 0.0, // frame 1
    ];
    downmix_7_1.process(&two_frames_7_1, &mut stereo_out);
    assert_eq!(stereo_out.len(), 2);
    assert!((stereo_out[0] - 0.5 * FRAC_1_SQRT_2).abs() < 1e-5);
    assert!((stereo_out[1] + 0.6 * FRAC_1_SQRT_2).abs() < 1e-5);

    // Playback side upmix 2ch -> 6ch (5.1) and 2ch -> 8ch (7.1): copying the left channel into
    // FC/LFE/surround channels is strictly forbidden!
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

    // Verifies the AEC3 playback tap `AudioRenderReferenceTap` does not drop the center reference
    // signal when receiving 7.1 surround frames (with sound only in the center).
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

/// Verifies the hot rebind fallback policy when the selected USB headset is unplugged mid-session:
/// - regular playback/loopback/microphone (`allow_default_fallback = true`) automatically falls
///   back to the default endpoint (`None`) when the selected device fails, returning
///   `fell_back = true`;
/// - the host virtual microphone renderer (`allow_default_fallback = false`) strictly forbids
///   falling back to the default physical speaker, preventing leaks through the loudspeaker.
#[test]
fn usb_headset_unplug_falls_back_to_default_endpoint_while_virtual_mic_refuses_fallback() {
    // 1. The selected device is online normally: it opens directly without triggering a fallback.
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

    // 2. The selected USB headset is unplugged mid-session (returning NotFound): it falls back
    //    gracefully to the system default device `None` and marks `fell_back = true`.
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

    // 3. A fixed virtual microphone endpoint (`allow_default_fallback = false`): when the device is
    //    unavailable, trying to open the `None` physical speaker is strictly forbidden.
    calls.clear();
    let err = try_open_with_default_fallback(Some("CABLE Input"), false, |target| {
        calls.push(target.map(str::to_owned));
        Err::<&'static str, AppError>(AppError::NotFound("虚拟声卡离线".to_owned()))
    })
    .expect_err("固定虚拟麦离线时必须返回错误而非回退物理扬声器");
    assert!(matches!(err, AppError::NotFound(_)));
    assert_eq!(calls, vec![Some("CABLE Input".to_owned())]);
}

/// Verifies that when hot switching speakers (such as from a 30ms wired speaker to a 70ms
/// monitor/USB headset):
/// `AudioRenderReferenceTap::notify_render_device_changed` automatically clears the stale reference
/// backlog, resets the `MicrophoneAecProcessor`
/// delay filter, and reconverges quickly on the new acoustic delay path (steady state echo
/// suppression `>= 15 dB`).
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

    // Phase A: the old speaker's acoustic delay of 30ms (1440 samples @ 48kHz) converges over 1.2
    // seconds.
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

    // Simulates 80ms of stale reference data left over from the old sound card callback, then
    // triggers a playback device hot switch to a new 44.1kHz -> 48kHz headset (with the delay
    // jumping to 70ms = 3360 samples).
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

/// Windows real device hot switch smoke test: verifies `CpalAudioPlayer::select_device` and
/// `CpalAudioCapturer::select_device`
/// do not break the existing stream when rejecting an invalid device, and keep running without
/// errors after closing the old stream before opening the new one for a real endpoint hot switch.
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

    // Selecting a nonexistent unplugged device must fail without breaking the current stream or
    // wrongly advancing the epoch.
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
