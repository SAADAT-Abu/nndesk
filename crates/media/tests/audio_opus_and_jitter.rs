//! Regression tests for real Opus coding (system `Application::Audio` / voice `Application::Voip`,
//! DTX off, real in-band FEC + native PLC)
//! and the deadline-driven `AdaptiveJitterBuffer` (adaptive 40ms playout start / 5ms linear
//! crossfade against pops).
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::f32::consts::TAU;

use nndesk_application::AppError;
use nndesk_media::audio::{
    AdaptiveJitterBuffer, DECLICK_CROSSFADE_MS, JitterPacketDecoder, OPUS_AUDIO_FRAME_MS,
    OPUS_FRAME_SAMPLES_PER_CHANNEL, OPUS_MONO_DEFAULT_BITRATE_BPS, OPUS_STEREO_DEFAULT_BITRATE_BPS,
    OpusAudioDecoder, OpusAudioEncoder, STREAM_AUDIO_SAMPLE_RATE,
};
use opus1::Application;

/// Computes the root mean square amplitude (RMS) of a float sample slice.
fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum_sq / (samples.len() as f64)).sqrt() as f32
}

/// Verifies real Opus stereo (112kbps, `Application::Audio`) and mono microphone (56kbps,
/// `Application::Voip`)
/// with 10ms frames, DTX off (preventing system audio/speech tails from being gated into pieces),
/// the in-band FEC config and high fidelity sine wave round trip decoding.
#[test]
fn true_opus_lowdelay_roundtrip_and_bitrate_budget() {
    let mut stereo_enc =
        OpusAudioEncoder::new_system_stereo().expect("初始化系统立体声 Opus 编码器成功");
    let mut stereo_dec = OpusAudioDecoder::new(2).expect("初始化立体声 Opus 解码器成功");
    assert_eq!(stereo_enc.application(), Application::Audio);
    assert_eq!(stereo_enc.bitrate_bps(), OPUS_STEREO_DEFAULT_BITRATE_BPS);
    assert!(stereo_enc.is_inband_fec_enabled());
    assert!(
        !stereo_enc.is_dtx_enabled(),
        "系统音频必须关闭 DTX 防止音乐/尾音被切碎"
    );
    assert_eq!(OPUS_AUDIO_FRAME_MS, 10);

    let mut mono_enc =
        OpusAudioEncoder::new_microphone_mono().expect("初始化麦克风单声道 Opus 编码器成功");
    let mut mono_dec = OpusAudioDecoder::new(1).expect("初始化单声道 Opus 解码器成功");
    assert_eq!(mono_enc.application(), Application::Voip);
    assert_eq!(mono_enc.bitrate_bps(), OPUS_MONO_DEFAULT_BITRATE_BPS);
    assert!(mono_enc.is_inband_fec_enabled());
    assert!(
        !mono_enc.is_dtx_enabled(),
        "麦克风语音也必须关闭 DTX 防止尾音断续"
    );

    let mut packet = Vec::new();
    let mut decoded = Vec::new();
    let mut total_stereo_bytes = 0usize;
    let mut last_decoded_rms = 0.0_f32;

    // Encodes 20 consecutive frames (200ms) of 440Hz / 880Hz stereo sine waves, verifying the
    // compressed packets are far smaller than the old 1920B raw PCM16.
    for frame_idx in 0..20usize {
        let mut pcm_stereo = Vec::with_capacity(OPUS_FRAME_SAMPLES_PER_CHANNEL * 2);
        let mut pcm_mono = Vec::with_capacity(OPUS_FRAME_SAMPLES_PER_CHANNEL);
        for s in 0..OPUS_FRAME_SAMPLES_PER_CHANNEL {
            let t = ((frame_idx * OPUS_FRAME_SAMPLES_PER_CHANNEL + s) as f32)
                / (STREAM_AUDIO_SAMPLE_RATE as f32);
            let left = (TAU * 440.0 * t).sin() * 0.6;
            let right = (TAU * 880.0 * t).sin() * 0.6;
            pcm_stereo.push(left);
            pcm_stereo.push(right);
            pcm_mono.push(left);
        }

        stereo_enc
            .encode_10ms_frame(&pcm_stereo, &mut packet)
            .expect("立体声 10ms Opus 编码成功");
        assert!(
            !packet.is_empty() && packet.len() < 320,
            "10ms @ 112kbps 立体声真 Opus 包长应远小于旧裸 PCM（实际 {} 字节）",
            packet.len()
        );
        total_stereo_bytes += packet.len();

        let frames_per_ch = stereo_dec
            .decode(&packet, &mut decoded)
            .expect("立体声 Opus 解码成功");
        assert_eq!(frames_per_ch, OPUS_FRAME_SAMPLES_PER_CHANNEL);
        assert_eq!(decoded.len(), OPUS_FRAME_SAMPLES_PER_CHANNEL * 2);
        if frame_idx >= 5 {
            last_decoded_rms = compute_rms(&decoded);
        }

        mono_enc
            .encode_10ms_frame(&pcm_mono, &mut packet)
            .expect("单声道 10ms Opus 编码成功");
        assert!(
            !packet.is_empty() && packet.len() < 180,
            "10ms @ 56kbps 单声道真 Opus 包长应处于紧凑区间（实际 {} 字节）",
            packet.len()
        );
        let mono_frames = mono_dec
            .decode(&packet, &mut decoded)
            .expect("单声道 Opus 解码成功");
        assert_eq!(mono_frames, OPUS_FRAME_SAMPLES_PER_CHANNEL);
    }

    assert!(
        last_decoded_rms > 0.30 && last_decoded_rms < 0.55,
        "Opus 往返解码正弦波 RMS 能量应忠实还原（理论 0.6/sqrt(2)≈0.424，实际 {last_decoded_rms}）"
    );
    assert!(
        total_stereo_bytes < 4_500,
        "200ms 立体声真 Opus 总字节数（{total_stereo_bytes} B）相比裸 PCM（38,400 B）必须降低 85% 以上"
    );
}

/// Verifies Opus packet loss concealment (PLC) and in-band forward error correction (in-band FEC)
/// generate continuous transitional audio on frame loss instead of popping to zero,
/// and that FEC success is only reported when the following packet really carries LBRR redundancy
/// (a CELT-only fallback never misreports).
#[test]
fn opus_plc_and_inband_fec_conceal_packet_loss_smoothly() {
    let mut enc = OpusAudioEncoder::new_with_application(1, 64_000, Application::Voip, 25)
        .expect("初始化支持 SILK LBRR FEC 的单声道编码器成功");
    let mut dec = OpusAudioDecoder::new(1).expect("初始化解码器成功");

    let mut packets = Vec::with_capacity(12);
    for frame_idx in 0..12usize {
        let pcm: Vec<f32> = (0..OPUS_FRAME_SAMPLES_PER_CHANNEL)
            .map(|i| {
                let t = ((frame_idx * OPUS_FRAME_SAMPLES_PER_CHANNEL + i) as f32) / 48_000.0;
                (TAU * 320.0 * t).sin() * 0.55
            })
            .collect();
        let mut pkt = Vec::new();
        enc.encode_10ms_frame(&pcm, &mut pkt).expect("编码成功");
        packets.push(pkt);
    }

    let mut out = Vec::new();
    for pkt in &packets[..6] {
        dec.decode(pkt, &mut out).expect("前导帧正常解码");
    }
    let last_good_sample = *out.last().expect("存在样本");

    // Simulates the 6th frame being lost, calling native PLC directly to synthesize 480 samples.
    let plc_len = dec
        .decode_plc(OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut out)
        .expect("原生 PLC 合成成功");
    assert_eq!(plc_len, OPUS_FRAME_SAMPLES_PER_CHANNEL);
    let plc_rms = compute_rms(&out);
    assert!(
        plc_rms > 0.15,
        "活跃语音期间单帧丢包 PLC 必须保持连续音高能量而非瞬间静音，实际 RMS={plc_rms}"
    );
    let boundary_jump = (out[0] - last_good_sample).abs();
    assert!(
        boundary_jump < 0.25,
        "Opus 原生 PLC 首样本衔接应平滑无突变，实际跳变={boundary_jump}"
    );

    // Simulates the 8th frame being lost, using the 9th frame arriving right after it to call
    // `decode_fec` to recover the 8th, then decoding the 9th normally.
    dec.decode(&packets[7], &mut out).expect("解码第 7 帧");
    assert!(
        OpusAudioDecoder::packet_has_inband_fec(&packets[9]),
        "Voip 模式 + 25% 预期丢包下第 9 帧应真实携带 LBRR FEC 冗余"
    );
    let fec_len = dec
        .decode_fec(&packets[9], OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut out)
        .expect("调用 decode_fec 恢复第 8 帧成功");
    assert_eq!(fec_len, OPUS_FRAME_SAMPLES_PER_CHANNEL);
    assert!(compute_rms(&out) > 0.10, "FEC/隐藏恢复帧应包含有效语音能量");
    dec.decode(&packets[9], &mut out)
        .expect("随后正常解码第 9 帧成功");

    // Calling decode_fec on a CELT-only packet without LBRR must honestly return 0 (never silently
    // degrading to PLC posing as FEC).
    let mut celt_enc = OpusAudioEncoder::new_system_stereo().expect("初始化系统立体声编码器");
    let pcm = vec![0.2_f32; OPUS_FRAME_SAMPLES_PER_CHANNEL * 2];
    let mut celt_packet = Vec::new();
    celt_enc
        .encode_10ms_frame(&pcm, &mut celt_packet)
        .expect("编码系统音频帧成功");
    if !OpusAudioDecoder::packet_has_inband_fec(&celt_packet) {
        let mut celt_dec = OpusAudioDecoder::new(2).expect("初始化立体声解码器");
        let mut fec_out = Vec::new();
        let recovered = celt_dec
            .decode_fec(&celt_packet, OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut fec_out)
            .expect("无 LBRR 时 decode_fec 诚实返回 0");
        assert_eq!(recovered, 0);
        assert!(fec_out.is_empty());
    }
}

/// Deterministic test passthrough float payload decoder (restoring `f32` little-endian bytes
/// losslessly, for precisely checking JitterBuffer reordering and the 5ms declick waveform slope).
struct ExactFloatTestDecoder {
    channels: usize,
    last_sample: f32,
}

impl JitterPacketDecoder for ExactFloatTestDecoder {
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        out.clear();
        for chunk in payload.as_chunks::<4>().0 {
            let v = f32::from_le_bytes(*chunk);
            self.last_sample = v;
            out.push(v);
        }
        Ok(())
    }

    fn decode_inband_fec(
        &mut self,
        _next_payload: &[u8],
        _frame_samples_per_ch: usize,
        _out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        Ok(false)
    }

    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        out.clear();
        out.resize(frame_samples_per_ch * self.channels, self.last_sample);
        Ok(())
    }
}

fn pack_f32_payload(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for &s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    bytes
}

/// Verifies the deadline-driven `AdaptiveJitterBuffer`:
/// 1. the 40ms adaptive playout prebuffer and reordering of out-of-order `seq` packets;
/// 2. no early PLC and no advancing the expected sequence before the deadline; on real loss a
///    bounded PLC first, then after a persistent outage a smooth 5ms fade out to zero, with no
///    steps throughout;
/// 3. exceeding the adaptive cap `max(target+60ms,120ms)` triggers a smooth crossfade trim with no
///    pop even on polarity reversal.
#[test]
fn adaptive_jitter_buffer_reorders_and_enforces_5ms_declick_on_underrun_and_overrun() {
    // Uses a fixed 40ms cap watermark to isolate adaptive expansion, deterministically verifying
    // the deadline/PLC/fade-out timing.
    let mut jb = AdaptiveJitterBuffer::with_watermarks(48_000, 1, 20, 40, 35);
    assert_eq!(
        jb.declick_fade_frames(),
        240,
        "48kHz 下 5ms Declick 窗口必须严格等于 240 样本"
    );
    assert_eq!(DECLICK_CROSSFADE_MS, 5);
    assert_eq!(jb.target_delay_frames(), 1920, "初始目标延迟应为 40ms");
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };

    // Builds constant high level `0.80` test frames (the easiest way to expose vertical steps at
    // playout start, underrun to zero or hard trimming!).
    let dc_high = pack_f32_payload(&vec![0.80_f32; 480]);

    // 1. Only 1 frame is pushed (10ms < the 40ms target prebuffer watermark), so pop should stay
    //    silent and not start playing early.
    jb.push_packet_at(101, 10, &dc_high, 0, &mut dec)
        .expect("推入乱序包 101");
    let mut out_10ms = vec![0.0_f32; 480];
    let produced = jb
        .pop_available_at(&mut out_10ms, 0, &mut dec)
        .expect("预缓冲读取");
    assert_eq!(produced, 0);
    assert!(out_10ms.iter().all(|&x| x == 0.0));

    // The out-of-order early packet 100 and the following 102 and 103 are filled in: the 40ms
    // prebuffer is full at t=30ms, but anchor_playout=40ms has not arrived yet.
    jb.push_packet_at(100, 10, &dc_high, 10_000, &mut dec)
        .expect("补齐包 100");
    jb.push_packet_at(102, 10, &dc_high, 20_000, &mut dec)
        .expect("推入包 102");
    jb.push_packet_at(103, 10, &dc_high, 30_000, &mut dec)
        .expect("推入包 103");
    assert!(jb.stats().reordered_packets >= 1);
    assert_eq!(jb.buffered_pcm_frames(), 1920);
    let before_deadline = jb
        .pop_available_at(&mut out_10ms, 39_999, &mut dec)
        .expect("截止时间前读取");
    assert_eq!(before_deadline, 0, "到达播放窗口前必须保持等待而非提前消费");

    // 2. Reading on a 10ms beat from t=40ms: after 4 frames of valid audio (40ms) the stream
    //    breaks, then 3 frames of bounded PLC + a persistent underrun fade-out to silence are read.
    let mut stream_out = Vec::new();
    let mut next_produced = Vec::new();
    for step in 0..9u64 {
        let mut buf = vec![0.0_f32; 480];
        let n = jb
            .pop_available_at(&mut buf, 40_000 + step * 10_000, &mut dec)
            .expect("逐帧读取");
        let expected = match step {
            0..=6 => 480, // 4 帧有效音频 + 3 帧有界 PLC
            7 => 240,     // 持续欠载进入后仅产出 5ms 淡出帧，其余由调用方补零
            _ => 0,       // 淡出完成后不再产出数据
        };
        assert_eq!(n, expected, "第 {step} 拍产出帧数不符合截止时间/淡出语义");
        next_produced.push(n);
        stream_out.extend_from_slice(&buf);
    }
    let _ = next_produced;

    // Checks that the first playout frame never jumps instantly to 0.80, but rises linearly in
    // steps of 0.80/240 over 240 samples (5ms).
    assert!(
        stream_out[0] > 0.0 && stream_out[0] < 0.01,
        "起播第 0 样本必须从 0 线性斜坡起步，实际 {}",
        stream_out[0]
    );
    assert!(
        (stream_out[239] - 0.80).abs() < 1e-4,
        "起播满 240 样本（5ms）后精确到达 0.80，实际 {}",
        stream_out[239]
    );
    assert!(
        jb.stats().underrun_events >= 1,
        "断流排空后应记录欠载事件并触发 5ms 线性衰减"
    );
    assert_eq!(
        *stream_out.last().unwrap(),
        0.0,
        "欠载 5ms 衰减结束后应收敛为精确 0.0"
    );

    // Core anti-pop invariant assertion: across playout start 0.0 -> 0.80 -> PLC hold -> 5ms
    // underrun fade-out 0.0, every adjacent sample step is < 0.01.
    let max_underrun_step = stream_out
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_underrun_step < 0.01,
        "起播与欠载边界最大相邻样本阶跃必须 < 0.01（实测 {max_underrun_step}），彻底杜绝爆音"
    );

    // 3. Verifies the 5ms linear crossfade of trimming past the adaptive cap (120ms): first push 4
    //    frames of +0.75 (40ms),
    // then push 9 consecutive frames of -0.75 (130ms cumulative > 120ms triggers trimming).
    let mut jb_trim = AdaptiveJitterBuffer::with_watermarks(48_000, 1, 20, 40, 35);
    let mut dec_trim = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let pos_payload = pack_f32_payload(&vec![0.75_f32; 480]);
    let neg_payload = pack_f32_payload(&vec![-0.75_f32; 480]);
    for seq in 200..204u32 {
        jb_trim
            .push_packet_at(
                seq,
                10,
                &pos_payload,
                u64::from(seq - 200) * 10_000,
                &mut dec_trim,
            )
            .unwrap();
    }
    for seq in 204..213u32 {
        jb_trim
            .push_packet_at(
                seq,
                10,
                &neg_payload,
                u64::from(seq - 200) * 10_000,
                &mut dec_trim,
            )
            .unwrap();
    }
    assert_eq!(
        jb_trim.stats().overrun_trim_events,
        1,
        "积压 130ms 超过自适应 120ms 上限时必须触发平滑裁剪"
    );
    assert_eq!(jb_trim.buffered_pcm_frames(), 1920);

    let mut trimmed_out = vec![0.0_f32; 480];
    let n = jb_trim
        .pop_available_at(&mut trimmed_out, 40_000, &mut dec_trim)
        .expect("读取裁剪后音频");
    assert_eq!(n, 480);
    let max_trim_step = trimmed_out
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_trim_step < 0.02,
        "120ms 水位裁剪边界必须经 5ms (240 samples) 线性交叉融合，严禁出现 1.50 硬切阶跃（实测最大步进 {max_trim_step}）"
    );
}
