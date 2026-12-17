//! 真 Opus 超低延迟编解码（`RestrictedLowDelay` + In-band FEC + 原生 PLC）与
//! `AdaptiveJitterBuffer`（20ms 预缓冲 / 60ms 裁剪 / 5ms 线性交叉淡化防爆音）回归测试。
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

/// 计算浮点样本切片的均方根幅度（RMS）。
fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum_sq / (samples.len() as f64)).sqrt() as f32
}

/// 验证真 Opus 立体声（112kbps）与单声道麦克风（56kbps）在 `RestrictedLowDelay` 10ms 帧长下的
/// 压缩率、In-band FEC 配置与正弦波高保真往返解码。
#[test]
fn true_opus_lowdelay_roundtrip_and_bitrate_budget() {
    let mut stereo_enc =
        OpusAudioEncoder::new_system_stereo().expect("初始化系统立体声 Opus 编码器成功");
    let mut stereo_dec = OpusAudioDecoder::new(2).expect("初始化立体声 Opus 解码器成功");
    assert_eq!(stereo_enc.application(), Application::RestrictedLowDelay);
    assert_eq!(stereo_enc.bitrate_bps(), OPUS_STEREO_DEFAULT_BITRATE_BPS);
    assert!(stereo_enc.is_inband_fec_enabled());
    assert_eq!(OPUS_AUDIO_FRAME_MS, 10);

    let mut mono_enc =
        OpusAudioEncoder::new_microphone_mono().expect("初始化麦克风单声道 Opus 编码器成功");
    let mut mono_dec = OpusAudioDecoder::new(1).expect("初始化单声道 Opus 解码器成功");
    assert_eq!(mono_enc.application(), Application::RestrictedLowDelay);
    assert_eq!(mono_enc.bitrate_bps(), OPUS_MONO_DEFAULT_BITRATE_BPS);
    assert!(mono_enc.is_inband_fec_enabled());

    let mut packet = Vec::new();
    let mut decoded = Vec::new();
    let mut total_stereo_bytes = 0usize;
    let mut last_decoded_rms = 0.0_f32;

    // 连续编码 20 帧（200ms）440Hz / 880Hz 双声道正弦波，验证压缩包远小于旧版 1920B 裸 PCM16。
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

/// 验证 Opus 丢包隐藏（PLC）与带内前向纠错（In-band FEC）在丢帧时可生成连续过渡音频而非爆音归零。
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

    // 模拟第 6 帧丢失，直接调用原生 PLC 合成 480 样本。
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

    // 模拟第 8 帧丢失，利用紧邻到达的第 9 帧调用 `decode_fec` 恢复第 8 帧，再正常解码第 9 帧。
    dec.decode(&packets[7], &mut out).expect("解码第 7 帧");
    let fec_len = dec
        .decode_fec(&packets[9], OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut out)
        .expect("调用 decode_fec 恢复第 8 帧成功");
    assert_eq!(fec_len, OPUS_FRAME_SAMPLES_PER_CHANNEL);
    assert!(compute_rms(&out) > 0.10, "FEC/隐藏恢复帧应包含有效语音能量");
    dec.decode(&packets[9], &mut out)
        .expect("随后正常解码第 9 帧成功");
}

/// 确定性测试用直通浮点载荷解码器（将 `f32` 小端字节无损还原，用于精确检验 JitterBuffer 重排与 5ms Declick 波形斜率）。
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

/// 验证 `AdaptiveJitterBuffer`：
/// 1. 20ms 起播预缓冲水位与 `seq` 乱序包重排；
/// 2. 缓冲欠载（Underrun）与恢复起播强制执行 5ms（240 samples @ 48kHz）线性交叉淡入淡出，无任何阶跃；
/// 3. 超过 60ms 水位触发平滑裁剪（Overrun Trim）时同样经过 5ms 线性交叉融合，相邻样本零突变。
#[test]
fn adaptive_jitter_buffer_reorders_and_enforces_5ms_declick_on_underrun_and_overrun() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    assert_eq!(
        jb.declick_fade_frames(),
        240,
        "48kHz 下 5ms Declick 窗口必须严格等于 240 样本"
    );
    assert_eq!(DECLICK_CROSSFADE_MS, 5);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };

    // 构造恒定高电平 `0.80` 测试帧（最容易暴露起播、欠载归零或硬裁剪瞬间的垂直阶跃！）。
    let dc_high = pack_f32_payload(&vec![0.80_f32; 480]);

    // 1. 仅推入 1 帧（10ms < 20ms 预缓冲水位），此时 pop 应保持预缓冲静音，不提前抢播。
    jb.push_packet(101, 10, &dc_high, &mut dec)
        .expect("推入乱序包 101");
    let mut out_10ms = vec![0.0_f32; 480];
    jb.pop_samples(&mut out_10ms, &mut dec).expect("预缓冲读取");
    assert!(
        out_10ms.iter().all(|&x| x == 0.0),
        "未满 20ms 预缓冲且缺失首包 100 时不应提前起播"
    );

    // 补齐乱序早包 100（现合计 20ms = 960 样本达到起播水位）及后续 102。
    jb.push_packet(100, 10, &dc_high, &mut dec)
        .expect("补齐包 100");
    jb.push_packet(102, 10, &dc_high, &mut dec)
        .expect("推入包 102");
    assert_eq!(jb.stats().reordered_packets, 1);

    // 2. 起播读取 30ms + 额外断流欠载读取 30ms（覆盖起播淡入 -> 稳态 0.80 -> PLC -> 5ms 欠载线性衰减至 0.0）。
    let mut stream_out = vec![0.0_f32; 480 * 7];
    jb.pop_samples(&mut stream_out, &mut dec)
        .expect("读取起播至欠载全过程");

    // 校验起播首帧绝非瞬间跳到 0.80，而是在 240 样本（5ms）内按 0.80/240 步长线性上升。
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

    // 核心防爆音不变量断言：从起播 0.0 -> 0.80 再断流欠载回到 0.0 的全程 3360 个样本中，
    // 任意相邻样本差值必须严格受限于 5ms 斜率（`0.80 / 240 ≈ 0.00333`），绝不允许出现 > 0.02 的爆音阶跃！
    let max_underrun_step = stream_out
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_underrun_step < 0.01,
        "起播与欠载边界最大相邻样本阶跃必须 < 0.01（实测 {max_underrun_step}），彻底杜绝爆音"
    );

    // 3. 验证 > 60ms 水位裁剪（Overrun Trim）的 5ms 线性交叉淡化：
    // 先推入 4 帧 `+0.75`（40ms），再连续推入 5 帧 `-0.75`（累计 90ms > 60ms 触发裁剪），
    // 若硬 `drain` 会直接产生 `|+0.75 - (-0.75)| = 1.50` 的巨幅极性反转爆音；
    // 启用 5ms Crossfade 后，极性反转被平摊到 240 样本（每步约 `1.50 / 241 ≈ 0.0062`）！
    let pos_payload = pack_f32_payload(&vec![0.75_f32; 480]);
    let neg_payload = pack_f32_payload(&vec![-0.75_f32; 480]);
    for seq in 200..204u32 {
        jb.push_packet(seq, 10, &pos_payload, &mut dec).unwrap();
    }
    for seq in 204..209u32 {
        jb.push_packet(seq, 10, &neg_payload, &mut dec).unwrap();
    }
    assert!(
        jb.stats().overrun_trim_events >= 1,
        "积压 90ms 超过 60ms 水位时必须触发平滑裁剪"
    );

    let mut trimmed_out = vec![0.0_f32; 480 * 4];
    jb.pop_samples(&mut trimmed_out, &mut dec)
        .expect("读取裁剪后音频");
    let max_trim_step = trimmed_out
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_trim_step < 0.02,
        "60ms 水位裁剪边界必须经 5ms (240 samples) 线性交叉融合，严禁出现 1.50 硬切阶跃（实测最大步进 {max_trim_step}）"
    );
}
