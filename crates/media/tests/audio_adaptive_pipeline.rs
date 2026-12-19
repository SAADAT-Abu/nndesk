//! Issue #35 音频管线根因回归测试（可在任意桌面平台确定性运行）：
//! 1. 30ms 突发到达 + 512/1024 帧声卡回调：预缓冲后 0 提前 PLC / 0 有效包被丢弃；
//! 2. 超限裁剪精确净裁目标帧数，无额外 5ms fade 过裁；
//! 3. ±100/±500 ppm 时钟漂移在数分钟模拟内保持环形缓冲有界、零欠载、零裁剪；
//! 4. 极迟到旧包不重置健康流；真流重启干净重置重排表/解码器历史/PCM 队列；
//! 5. 无锁渲染器与解码工作线程在真实欠载时平滑淡出、恢复时平滑淡入且不阻塞回调；
//! 6. macOS ASBD / AudioBufferList 校验与单调采样时钟时间戳（跨平台运行）。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{f32::consts::TAU, sync::Arc};

use nndesk_application::{AppError, ports::media::AudioFrame};
use nndesk_media::audio::{
    AdaptiveJitterBuffer, JitterPacketDecoder, LockFreeAudioRingBuffer, MAX_CATCHUP_DRIFT_PPM,
    OpusAudioDecoder, OpusAudioEncoder, StatefulResampler, is_stream_device_invalidated,
    mac_coreaudio_tap::{
        MAC_FORMAT_FLAG_IS_FLOAT, MAC_LINEAR_PCM_FORMAT_ID, MacAudioBufferDescriptor,
        MacAudioBufferLayout, MacCoreAudioStreamFormat, SampleClockTimestamp,
        validate_audio_buffer_list, validate_coreaudio_stream_format,
    },
    player::{
        PlaybackDriftController, PlaybackPipeline, PlaybackSharedState, RealtimeAudioRenderer,
    },
};

/// 确定性测试解码器：每包载荷为单个 f32 值，解码为固定 10ms（480 samples/ch）常量帧；PLC 使用独立常量。
struct ConstantDecoder {
    channels: usize,
    plc_value: f32,
    reset_count: usize,
}

impl ConstantDecoder {
    fn new(channels: usize, plc_value: f32) -> Self {
        Self {
            channels,
            plc_value,
            reset_count: 0,
        }
    }
}

impl JitterPacketDecoder for ConstantDecoder {
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        if payload.len() < 4 {
            return Err(AppError::Media("测试载荷不足 4 字节".to_owned()));
        }
        let value = f32::from_le_bytes(payload[..4].try_into().expect("4 bytes"));
        out.clear();
        out.resize(480 * self.channels, value);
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
        out.resize(frame_samples_per_ch * self.channels, self.plc_value);
        Ok(())
    }

    fn reset(&mut self) {
        self.reset_count += 1;
    }
}

fn constant_payload(value: f32) -> [u8; 4] {
    value.to_le_bytes()
}

/// 验证 30ms 突发到达（每 30ms 到达 3 个 10ms 包）在 512 帧与 1024 帧回调下：
/// 预缓冲后 0 提前 PLC、0 有效包被丢弃、每次回调都能产出完整回调帧。
#[test]
fn adaptive_jitter_buffer_bursty_30ms_zero_premature_plc_for_512_and_1024_callbacks() {
    for &callback_frames in &[512usize, 1024usize] {
        let channels = 2usize;
        let mut jb = AdaptiveJitterBuffer::new(48_000, channels);
        jb.set_callback_quantum_frames(callback_frames);
        let mut decoder = ConstantDecoder::new(channels, 0.25);
        let payload = constant_payload(0.5);
        let total_packets = 300u32; // 3 秒音频
        let mut delivered_bursts = 0u32;
        let mut callback_sample_num = 0u128;
        let mut produced_frames_total = 0usize;
        let mut full_callbacks = 0usize;

        loop {
            let callback_time_us = (callback_sample_num * 1_000_000 / 48_000u128) as u64;
            if callback_time_us > 2_990_000 {
                break;
            }
            while delivered_bursts * 3 < total_packets
                && u64::from(delivered_bursts) * 30_000 <= callback_time_us
            {
                let burst_time_us = u64::from(delivered_bursts) * 30_000;
                for offset in 0..3u32 {
                    let seq = delivered_bursts * 3 + offset;
                    jb.push_packet_at(seq, 10, &payload, burst_time_us, &mut decoder)
                        .expect("推入突发包成功");
                }
                delivered_bursts += 1;
            }
            let mut dst = vec![0.0_f32; callback_frames * channels];
            let produced = jb
                .pop_available_at(&mut dst, callback_time_us, &mut decoder)
                .expect("弹出可播放样本成功");
            if produced > 0 {
                assert_eq!(
                    produced, callback_frames,
                    "回调 {callback_frames} 帧在起播后必须每次产出完整帧（实际 {produced} @ t={callback_time_us}us）"
                );
                full_callbacks += 1;
            }
            produced_frames_total += produced;
            callback_sample_num += callback_frames as u128;
        }

        let stats = jb.stats();
        assert_eq!(
            stats.plc_concealed_frames, 0,
            "30ms 突发 + {callback_frames} 帧回调预缓冲后不得出现提前 PLC"
        );
        assert_eq!(stats.fec_recovered_frames, 0);
        assert_eq!(
            stats.late_dropped_packets, 0,
            "30ms 突发 + {callback_frames} 帧回调不得把有效包误判迟到丢弃"
        );
        assert_eq!(stats.underrun_events, 0);
        assert_eq!(stats.overrun_trim_events, 0);
        assert_eq!(stats.received_packets, u64::from(total_packets));
        assert!(
            full_callbacks > 100 && produced_frames_total > 130_000,
            "应持续稳定产出完整回调音频（full_callbacks={full_callbacks}, produced={produced_frames_total}）"
        );
        eprintln!(
            "BURST_METRICS callback_frames={callback_frames} received={} plc={} fec={} late={} underruns={} trims={} full_callbacks={full_callbacks} produced_frames={produced_frames_total}",
            stats.received_packets,
            stats.plc_concealed_frames,
            stats.fec_recovered_frames,
            stats.late_dropped_packets,
            stats.underrun_events,
            stats.overrun_trim_events,
        );
    }
}

/// 验证旧版 `pop_samples` 的虚拟播放时钟在空回调期间也按整个回调时长推进：
/// 否则移动端在起播前/欠载时会永远停在同一个 `now_us`，无法到达截止时间并恢复。
#[test]
fn legacy_pop_samples_clock_advances_through_empty_callbacks() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut decoder = ConstantDecoder::new(1, 0.25);
    let mut dst = vec![0.0_f32; 480];

    // 无流时连续 6 个 10ms 空回调，虚拟时钟应从 0 推进到 60ms。
    for _ in 0..6 {
        jb.pop_samples(&mut dst, &mut decoder)
            .expect("空回调推进虚拟时钟");
    }
    let payload = constant_payload(0.5);
    for seq in 0..4u32 {
        jb.push_packet_at(
            seq,
            10,
            &payload,
            50_000 + u64::from(seq) * 10_000,
            &mut decoder,
        )
        .expect("推入起播包");
    }

    // 锚点起播时间为 90ms；前三次仍等待，第四次必须真正产出非零音频。
    let mut recovered = false;
    for _ in 0..4 {
        dst.fill(0.0);
        jb.pop_samples(&mut dst, &mut decoder)
            .expect("起播回调推进虚拟时钟");
        if dst.iter().any(|&sample| sample.abs() > 0.0) {
            recovered = true;
            break;
        }
    }
    assert!(
        recovered,
        "空回调后虚拟时钟必须继续推进，否则起播/欠载恢复会永久卡死"
    );
}

/// 畸形 `frame_ms` 只计入解码错误并丢弃，不能建立流锚点或撑大 PLC 缓冲。
#[test]
fn malformed_frame_duration_is_counted_without_poisoning_stream() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut decoder = ConstantDecoder::new(1, 0.25);
    let payload = constant_payload(0.5);
    for frame_ms in [0u8, 21u8, 255u8] {
        jb.push_packet_at(7, frame_ms, &payload, 0, &mut decoder)
            .expect("畸形帧长只丢弃不中断调用");
    }
    let stats = jb.stats();
    assert_eq!(stats.received_packets, 3);
    assert_eq!(stats.decode_errors, 3);
    assert_eq!(jb.buffered_pcm_frames(), 0);

    for seq in 7..=10u32 {
        jb.push_packet_at(seq, 10, &payload, u64::from(seq - 7) * 10_000, &mut decoder)
            .expect("后续合法包仍可建立新流");
    }
    assert_eq!(jb.stats().received_packets, 7);
    assert!(jb.buffered_pcm_frames() > 0);
}

/// 验证超限积压仅在超过自适应上限 max(target + 60ms, 120ms) 时裁剪，且精确净裁到目标帧数，
/// 不再额外多裁 5ms fade 窗口。
#[test]
fn overflow_trim_removes_exact_target_frames_without_fade_overtrim() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut decoder = ConstantDecoder::new(1, 0.25);
    let payload = constant_payload(0.75);

    // 12 包 = 120ms = 5760 帧，恰好等于初始上限 max(40+60, 120)=120ms：不得裁剪。
    for seq in 0..12u32 {
        jb.push_packet_at(seq, 10, &payload, u64::from(seq) * 10_000, &mut decoder)
            .expect("推入 120ms 音频");
    }
    assert_eq!(jb.stats().overrun_trim_events, 0);
    assert_eq!(jb.buffered_pcm_frames(), 5760);
    assert_eq!(jb.target_delay_frames(), 1920);

    // 第 13 包达到 130ms > 120ms：触发裁剪，应精确净裁掉 130ms - 40ms = 90ms（4320 帧），
    // 最终队列严格等于目标 40ms（1920 帧），而不是旧实现额外多裁 5ms。
    jb.push_packet_at(12, 10, &payload, 120_000, &mut decoder)
        .expect("推入超限包");
    assert_eq!(jb.stats().overrun_trim_events, 1);
    assert_eq!(
        jb.buffered_pcm_frames(),
        1920,
        "超限裁剪必须精确回落到自适应目标 40ms（1920 帧），不得额外多裁 fade 窗口"
    );
    assert_eq!(jb.buffered_pcm_frames(), jb.target_delay_frames());
}

/// 验证 `StatefulResampler` 在 48kHz -> 48kHz 标称同采样率下支持 ±100/±500 ppm 动态比率：
/// 连续 60 秒输出总帧数精确反映漂移差异，且钳位上限为 ±500/±1000 ppm。
#[test]
fn stateful_resampler_drift_ppm_tracks_up_to_500ppm_over_minutes() {
    for &drift_ppm in &[500.0_f64, -500.0_f64, 100.0_f64, -100.0_f64] {
        let mut resampler = StatefulResampler::new(48_000, 2, 48_000, 2);
        resampler.set_drift_ppm(drift_ppm);
        assert_eq!(resampler.drift_ppm(), drift_ppm);
        let input = vec![0.25_f32; 480 * 2]; // 10ms 立体声
        let mut out = Vec::new();
        let mut total_out_frames = 0usize;
        for _ in 0..6_000 {
            resampler.process(&input, &mut out);
            total_out_frames += out.len() / 2;
        }
        let expected = 48_000.0 * 60.0 / (1.0 + drift_ppm * 1e-6);
        let diff = (total_out_frames as f64 - expected).abs();
        assert!(
            diff <= 4.0,
            "±100/±500ppm 漂移 60 秒输出帧数应贴合理论值 {expected:.1}，实际 {total_out_frames}（差 {diff:.2}）"
        );
    }

    let mut resampler = StatefulResampler::new(48_000, 2, 48_000, 2);
    resampler.set_drift_ppm(5_000.0);
    assert_eq!(resampler.drift_ppm(), 500.0);
    resampler.set_drift_ppm_capped(5_000.0, 5_000.0);
    assert_eq!(resampler.drift_ppm(), 1_000.0);
}

/// 验证 ±100/±500 ppm 时钟漂移下，过滤型漂移控制器 + 有状态重采样器在 5 分钟模拟中保持
/// 环形缓冲占用有界、零欠载、零超限裁剪，并收敛到真实晶振漂移 ppm。
#[test]
fn clock_drift_up_to_500ppm_stays_bounded_without_underrun_or_trim_over_minutes() {
    for &sender_drift_ppm in &[500.0_f64, -500.0_f64, 100.0_f64, -100.0_f64] {
        let sample_rate = 48_000.0_f64;
        let target_ring_frames = 1_440.0_f64; // 30ms
        let mut controller = PlaybackDriftController::new(target_ring_frames);
        let mut occupancy_frames = target_ring_frames;
        let mut fractional_output_frames = 0.0_f64;
        let dt_us = 2_000u64; // 2ms 工作线程节拍
        let total_us = 300_000_000u64; // 5 分钟
        let mut now_us = 0u64;
        let mut min_occupancy = f64::MAX;
        let mut max_occupancy = 0.0_f64;
        let mut underruns = 0usize;
        let mut trims = 0usize;
        while now_us < total_us {
            let dt_sec = dt_us as f64 / 1_000_000.0;
            let ppm = controller.update(now_us, occupancy_frames);
            let input_frames = sample_rate * dt_sec * (1.0 + sender_drift_ppm * 1e-6);
            fractional_output_frames += input_frames / (1.0 + ppm * 1e-6);
            let output_frames = fractional_output_frames.floor();
            fractional_output_frames -= output_frames;
            occupancy_frames += output_frames - sample_rate * dt_sec;
            if occupancy_frames < 1.0 {
                underruns += 1;
            }
            if occupancy_frames > 5_760.0 {
                trims += 1;
            }
            min_occupancy = min_occupancy.min(occupancy_frames);
            max_occupancy = max_occupancy.max(occupancy_frames);
            now_us += dt_us;
        }
        assert_eq!(underruns, 0, "±100/±500ppm 模拟中不得发生环形缓冲欠载");
        assert_eq!(trims, 0, "±100/±500ppm 模拟中不得触发超限裁剪");
        assert!(
            min_occupancy > 480.0 && max_occupancy < 4_800.0,
            "环形缓冲占用必须保持有界（min={min_occupancy:.1}, max={max_occupancy:.1}）"
        );
        let final_ppm = controller.current_ppm();
        assert!(
            (final_ppm - sender_drift_ppm).abs() < 25.0,
            "漂移控制器应收敛到 {sender_drift_ppm} ppm，实际 {final_ppm:.2} ppm"
        );
        assert!(final_ppm.abs() <= MAX_CATCHUP_DRIFT_PPM);
    }
}

/// 验证极迟到旧包不重置健康流；真流重启经确认后干净重置重排表、解码器历史与 PCM 队列，不混入旧音频。
#[test]
fn late_packet_does_not_reset_healthy_stream_and_true_restart_resets_cleanly() {
    // 1. 健康流收到极迟到旧包：仅计数迟到，不重置。
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut decoder = ConstantDecoder::new(1, 0.25);
    let old_payload = constant_payload(0.5);
    for idx in 0..12u32 {
        jb.push_packet_at(
            1000 + idx,
            10,
            &old_payload,
            u64::from(idx) * 10_000,
            &mut decoder,
        )
        .expect("推入健康流包");
    }
    let mut out = vec![0.0_f32; 480];
    let produced = jb
        .pop_available_at(&mut out, 40_000, &mut decoder)
        .expect("起播读取");
    assert_eq!(produced, 480);

    // 极迟到旧包 seq=1（距当前锚点超过 SEQ_RESET_THRESHOLD）。
    jb.push_packet_at(1, 10, &old_payload, 115_000, &mut decoder)
        .expect("推入极迟到旧包");
    assert_eq!(jb.stats().sequence_resets, 0);
    assert_eq!(decoder.reset_count, 0);

    // 随后的正常包到来：旧的迟到候选被明确计入迟到丢弃，健康流继续。
    let new_payload = constant_payload(0.9);
    jb.push_packet_at(1012, 10, &new_payload, 120_000, &mut decoder)
        .expect("推入正常后续包");
    assert_eq!(jb.stats().sequence_resets, 0);
    assert_eq!(jb.stats().late_dropped_packets, 1);
    assert_eq!(decoder.reset_count, 0);
    assert_eq!(jb.stats().plc_concealed_frames, 0);

    // 2. 真流重启（发送端序号回到 1,2,3...）：首包作为候选不立即重置，第二连续序号确认后重置。
    let mut jb_restart = AdaptiveJitterBuffer::new(48_000, 1);
    let mut decoder_restart = ConstantDecoder::new(1, 0.25);
    for idx in 0..12u32 {
        jb_restart
            .push_packet_at(
                500 + idx,
                10,
                &old_payload,
                u64::from(idx) * 10_000,
                &mut decoder_restart,
            )
            .expect("推入旧流包");
    }
    let mut old_out = vec![0.0_f32; 480];
    assert_eq!(
        jb_restart
            .pop_available_at(&mut old_out, 40_000, &mut decoder_restart)
            .expect("旧流起播"),
        480
    );

    let new_restart_payload = constant_payload(-0.5);
    jb_restart
        .push_packet_at(1, 10, &new_restart_payload, 120_000, &mut decoder_restart)
        .expect("推入重启首包");
    assert_eq!(jb_restart.stats().sequence_resets, 0);
    assert_eq!(decoder_restart.reset_count, 0);
    jb_restart
        .push_packet_at(2, 10, &new_restart_payload, 130_000, &mut decoder_restart)
        .expect("推入重启第二包");
    assert_eq!(jb_restart.stats().sequence_resets, 1);
    assert_eq!(decoder_restart.reset_count, 1);
    for seq in 3..=6u32 {
        jb_restart
            .push_packet_at(
                seq,
                10,
                &new_restart_payload,
                120_000 + u64::from(seq - 1) * 10_000,
                &mut decoder_restart,
            )
            .expect("推入重启后续包");
    }
    let mut restart_out = vec![0.0_f32; 480];
    assert_eq!(
        jb_restart
            .pop_available_at(&mut restart_out, 120_000 + 40_000, &mut decoder_restart)
            .expect("重启流起播"),
        480
    );
    assert!(
        restart_out.iter().all(|&s| s <= 0.001),
        "流重启后输出绝不得混入旧流的 +0.5 音频（实际 max={}）",
        restart_out.iter().copied().fold(f32::MIN, f32::max)
    );
}

/// 验证无锁实时渲染器在真实环形缓冲欠载时 5ms 平滑淡出归零、恢复时 5ms 平滑淡入，
/// 以及独立解码工作线程泵入环形缓冲后在停流欠载与恢复场景下全程无爆音阶跃。
#[test]
fn lockfree_renderer_and_decode_worker_fade_on_underrun_and_recover_smoothly() {
    // 1. 直接验证无锁渲染器：欠载淡出到 0 与恢复淡入均平滑无阶跃。
    let shared = Arc::new(PlaybackSharedState::new(48_000, 2, false, 1.0, None));
    let mut renderer = RealtimeAudioRenderer::new(Arc::clone(&shared));
    let mut producer = shared.take_ring_producer().expect("测试独占播放生产者");
    let first_samples = vec![0.6_f32; 480 * 2];
    assert_eq!(
        producer.push_slice_frames(&first_samples, 2),
        first_samples.len()
    );
    let mut callback = vec![0.0_f32; 512 * 2];
    renderer.render_into_f32(&mut callback);
    let first_max_step = callback
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        first_max_step < 0.01,
        "欠载边界必须平滑淡出，最大相邻样本阶跃 {first_max_step}"
    );

    let mut all_output = callback.clone();
    for _ in 0..8 {
        let mut empty = vec![0.0_f32; 512 * 2];
        renderer.render_into_f32(&mut empty);
        all_output.extend_from_slice(&empty);
    }
    assert!(
        all_output.iter().rev().take(512 * 2).all(|&s| s == 0.0),
        "持续欠载后输出必须稳定归零"
    );
    let max_underrun_step = all_output
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(max_underrun_step < 0.01);
    assert!(shared.underrun_events() >= 1);

    let recovered_samples = vec![-0.5_f32; 480 * 2];
    assert_eq!(
        producer.push_slice_frames(&recovered_samples, 2),
        recovered_samples.len()
    );
    let mut recovered = vec![0.0_f32; 512 * 2];
    renderer.render_into_f32(&mut recovered);
    assert!(
        recovered[0].abs() < 0.01,
        "恢复起播首样本应从 0 平滑淡入，实际 {}",
        recovered[0]
    );
    assert!(
        (recovered[(240 - 1) * 2] + 0.5).abs() < 0.01,
        "满 5ms 淡入后应精确到达目标幅度，实际 {}",
        recovered[(240 - 1) * 2]
    );
    let (max_recovery_idx, max_recovery_step) = recovered
        .windows(2)
        .enumerate()
        .map(|(i, w)| (i, (w[1] - w[0]).abs()))
        .fold(
            (0usize, 0.0_f32),
            |best, cur| if cur.1 > best.1 { cur } else { best },
        );
    assert!(
        max_recovery_step < 0.01,
        "recovery max step {max_recovery_step} at sample {max_recovery_idx}: {:?}",
        &recovered[max_recovery_idx.saturating_sub(2)..(max_recovery_idx + 3).min(recovered.len())]
    );

    // 2. 端到端：解码工作线程泵入无锁环形缓冲，停流 250ms 后恢复，全程无爆音阶跃。
    let shared2 = Arc::new(PlaybackSharedState::new(48_000, 2, false, 1.0, None));
    let mut renderer2 = RealtimeAudioRenderer::new(Arc::clone(&shared2));
    let mut producer2 = shared2.take_ring_producer().expect("测试独占解码生产者");
    let mut pipeline = PlaybackPipeline::new(48_000, 2).expect("初始化播放流水线");
    let mut encoder = OpusAudioEncoder::new_system_stereo().expect("初始化系统 Opus 编码器");
    let mut drift = PlaybackDriftController::new(1_440.0);
    let mut packet = Vec::new();
    let mut all_pipeline_output = Vec::new();
    let mut silent_callback_peak = 0.0_f32;
    let mut final_callback_peak = 0.0_f32;

    for step in 0..150u32 {
        let step_time_us = u64::from(step) * 10_000;
        let sending = !(100..125).contains(&step);
        if sending {
            let mut pcm = Vec::with_capacity(480 * 2);
            for sample in 0..480u32 {
                let t = (f64::from(step) * 480.0 + f64::from(sample)) / 48_000.0;
                let value = (TAU * 440.0 * t as f32).sin() * 0.5;
                pcm.push(value);
                pcm.push(value);
            }
            encoder
                .encode_10ms_frame(&pcm, &mut packet)
                .expect("编码 10ms Opus 帧");
            let frame = AudioFrame {
                seq: step + 1,
                timestamp_us: step_time_us,
                sample_rate: 48_000,
                channels: 2,
                frame_ms: 10,
                payload: packet.clone(),
            };
            pipeline
                .push_frame_at(&frame, step_time_us)
                .expect("推入播放流水线");
        }
        for sub in 0..5u64 {
            pipeline
                .pump_into_ring(
                    &mut producer2,
                    step_time_us + sub * 2_000,
                    1_440,
                    &mut drift,
                )
                .expect("泵入无锁环形缓冲");
        }
        let mut callback = vec![0.0_f32; 480 * 2];
        renderer2.render_into_f32(&mut callback);
        let peak = callback.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        if step == 124 {
            silent_callback_peak = peak;
        }
        if step == 149 {
            final_callback_peak = peak;
        }
        all_pipeline_output.extend_from_slice(&callback);
    }

    assert!(
        silent_callback_peak < 0.02,
        "持续断流后回调必须平滑收敛到静音，实际峰值 {silent_callback_peak}"
    );
    assert!(
        final_callback_peak > 0.05,
        "恢复供包后回调应重新输出有效音频，实际峰值 {final_callback_peak}"
    );
    assert!(
        all_pipeline_output.iter().all(|s| s.is_finite()),
        "输出不得出现 NaN/Inf"
    );
    let max_pipeline_step = all_pipeline_output
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_pipeline_step < 0.15,
        "解码流水线 + 无锁渲染器在起播/PLC/欠载淡出/恢复淡入全程不得出现爆音阶跃（实测 {max_pipeline_step}）"
    );
    assert!(shared2.consumed_frames() > 0);
}

/// 显式 generation 区分健康流迟到包与短序号重启；同一 generation 的 `100 -> 1` 不得误重置。
#[test]
fn explicit_generation_handles_short_restart_without_accepting_late_old_audio() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut decoder = ConstantDecoder::new(1, 0.25);
    let old_payload = constant_payload(0.5);
    for seq in 90..=100u32 {
        jb.push_packet_with_generation_at(
            seq,
            10,
            &old_payload,
            u64::from(seq - 90) * 10_000,
            7,
            &mut decoder,
        )
        .expect("旧 generation 连续包");
    }
    let mut out = vec![0.0_f32; 480];
    assert_eq!(
        jb.pop_available_at(&mut out, 40_000, &mut decoder)
            .expect("旧流起播"),
        480
    );

    // 同 generation 的短回跳仍只是不可确认的迟到候选，连续旧包也不得重置健康流。
    for (seq, arrived_us) in [(1u32, 110_000u64), (2u32, 120_000u64)] {
        jb.push_packet_with_generation_at(seq, 10, &old_payload, arrived_us, 7, &mut decoder)
            .expect("迟到旧包只计数");
    }
    assert_eq!(jb.stats().sequence_resets, 0);
    assert_eq!(decoder.reset_count, 0);
    jb.push_packet_with_generation_at(101, 10, &old_payload, 130_000, 7, &mut decoder)
        .expect("健康流后续包");
    assert_eq!(jb.stats().sequence_resets, 0);
    assert!(jb.stats().late_dropped_packets >= 2);

    // 新 generation 是权威边界：首包即可确认 100 -> 1，且旧 PCM/解码历史一起清除。
    let new_payload = constant_payload(-0.5);
    for (seq, arrived_us) in [(1u32, 140_000u64), (2, 150_000), (3, 160_000), (4, 170_000)] {
        jb.push_packet_with_generation_at(seq, 10, &new_payload, arrived_us, 8, &mut decoder)
            .expect("新 generation 短重启包");
    }
    assert_eq!(jb.stats().sequence_resets, 1);
    assert_eq!(decoder.reset_count, 1);
    let mut restarted = vec![0.0_f32; 480];
    assert_eq!(
        jb.pop_available_at(&mut restarted, 180_000, &mut decoder)
            .expect("新流起播"),
        480
    );
    assert!(
        restarted.iter().all(|&sample| sample <= 0.001),
        "短重启后不得混入旧流正幅度音频"
    );
}

/// `u32` 序号正常回绕是连续前跳，不是流重启或迟到包。
#[test]
fn sequence_wraparound_preserves_healthy_new_audio() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut decoder = ConstantDecoder::new(1, 0.25);
    let payload = constant_payload(0.5);
    let sequences = [u32::MAX - 1, u32::MAX, 0, 1, 2, 3];
    for (index, seq) in sequences.into_iter().enumerate() {
        jb.push_packet_with_generation_at(
            seq,
            10,
            &payload,
            index as u64 * 10_000,
            9,
            &mut decoder,
        )
        .expect("回绕连续包");
    }
    let mut out = vec![0.0_f32; 480];
    assert_eq!(
        jb.pop_available_at(&mut out, 40_000, &mut decoder)
            .expect("回绕流起播"),
        480
    );
    let stats = jb.stats();
    assert_eq!(stats.received_packets, 6);
    assert_eq!(stats.sequence_resets, 0);
    assert_eq!(stats.late_dropped_packets, 0);
    assert_eq!(stats.plc_concealed_frames, 0);
}

/// 真 Opus TOC 与线缆 `frame_ms` 不一致时，在修改序号/时间轴前拒绝并计数。
#[test]
fn opus_toc_metadata_mismatch_is_rejected_before_timing_state_changes() {
    let mut encoder = OpusAudioEncoder::new_microphone_mono().expect("mono Opus encoder");
    let mut packet = Vec::new();
    encoder
        .encode_10ms_frame(&vec![0.1_f32; 480], &mut packet)
        .expect("10ms Opus packet");
    let mut decoder = OpusAudioDecoder::new(1).expect("mono Opus decoder");
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);

    jb.push_packet_at(1, 5, &packet, 0, &mut decoder)
        .expect("TOC mismatch 只丢弃当前包");
    assert_eq!(jb.stats().received_packets, 1);
    assert_eq!(jb.stats().decode_errors, 1);
    assert_eq!(jb.buffered_pcm_frames(), 0);

    for seq in 1..=4u32 {
        jb.push_packet_at(seq, 10, &packet, u64::from(seq - 1) * 10_000, &mut decoder)
            .expect("后续合法 Opus 包");
    }
    assert_eq!(jb.stats().received_packets, 5);
    assert_eq!(jb.stats().decode_errors, 1);
    assert_eq!(jb.stats().sequence_resets, 0);
    assert_eq!(jb.stats().plc_concealed_frames, 0);
    assert_eq!(jb.buffered_pcm_frames(), 1_920);
}

/// 六声道 4608 样本（768 帧）推送/弹出必须保持完整帧，尾部不足一帧的输出空间不得被改写。
#[test]
fn six_channel_4608_sample_ring_io_is_frame_aligned() {
    let (mut producer, mut consumer) =
        LockFreeAudioRingBuffer::with_min_capacity(4_608 + 3).split();
    let input: Vec<f32> = (0..4_608 + 3).map(|index| index as f32).collect();
    assert_eq!(producer.push_slice_frames(&input, 6), 4_608);
    assert_eq!(producer.dropped_samples(), 3);

    let mut output = vec![-99.0_f32; 4_608 + 6];
    assert_eq!(consumer.pop_into_slice_frames(&mut output, 6), 4_608);
    assert_eq!(&output[..4_608], &input[..4_608]);
    assert!(output[4_608..].iter().all(|&sample| sample == -99.0));
}

/// 真实 Opus decode/pump + jitter + SPSC ring 路径：30ms relay burst 保留每包 ingress，
/// 且以 consumed-frame + ring lag 时钟驱动截止时间，512/1024 回调均不得提前 PLC 或丢有效包。
#[test]
fn real_decode_pump_relay_bursts_have_zero_premature_plc_and_discards() {
    for callback_frames in [512usize, 1024usize] {
        let shared = Arc::new(PlaybackSharedState::new(48_000, 2, false, 1.0, None));
        let mut renderer = RealtimeAudioRenderer::new(Arc::clone(&shared));
        let mut producer = shared
            .take_ring_producer()
            .expect("测试独占 decode producer");
        let mut pipeline = PlaybackPipeline::new(48_000, 2).expect("真实播放管线");
        let mut encoder = OpusAudioEncoder::new_system_stereo().expect("真实 Opus 编码器");
        let mut packet = Vec::new();
        let mut frames = Vec::with_capacity(300);
        for seq in 0..300u32 {
            let mut pcm = Vec::with_capacity(480 * 2);
            for sample in 0..480u32 {
                let t = (f64::from(seq) * 480.0 + f64::from(sample)) / 48_000.0;
                let value = (TAU * 440.0 * t as f32).sin() * 0.35;
                pcm.push(value);
                pcm.push(value);
            }
            encoder
                .encode_10ms_frame(&pcm, &mut packet)
                .expect("编码 relay Opus 包");
            frames.push(AudioFrame {
                seq: seq + 1,
                timestamp_us: u64::from(seq) * 10_000,
                sample_rate: 48_000,
                channels: 2,
                frame_ms: 10,
                payload: packet.clone(),
            });
        }

        let mut drift = PlaybackDriftController::new(1_440.0);
        let mut next_burst = 0u32;
        let mut callback_sample_num = 0u128;
        let mut rendered_frames = 0usize;
        for step in 0..=1_500u64 {
            let now_us = step * 2_000;
            // worker 只在 relay 边界排空/泵送；硬件 callback 仍由下面的独立循环持续消费。
            // 这样不会在“已 ingress 但尚未被 worker 排空”的人工窗口内重复泵送并制造假 PLC。
            if now_us % 30_000 == 0 {
                while next_burst * 3 < 300 && u64::from((next_burst + 1) * 30_000) <= now_us {
                    let burst_start_us = u64::from(next_burst) * 30_000;
                    for offset in 0..3u32 {
                        let index = (next_burst * 3 + offset) as usize;
                        let arrived_us = burst_start_us + u64::from(offset) * 10_000;
                        pipeline
                            .push_frame_at(&frames[index], arrived_us)
                            .expect("relay 包进入真实 jitter 队列");
                    }
                    next_burst += 1;
                }

                let target_ring_frames = callback_frames.saturating_mul(2).max(1_440);
                let ring_lag_frames = (producer.available_read() / 2)
                    .saturating_add(shared.callback_inflight_frames());
                let playout_now_us = shared.hardware_playout_now_us(now_us, ring_lag_frames);
                pipeline
                    .pump_into_ring_at_playout(
                        &mut producer,
                        now_us,
                        playout_now_us,
                        target_ring_frames,
                        &mut drift,
                        shared.callback_inflight_frames(),
                    )
                    .expect("真实 decode pump 不应失败");

                let current_stats = pipeline.jitter_stats();
                assert_eq!(
                    current_stats.plc_concealed_frames, 0,
                    "first PLC at now={now_us} playout={playout_now_us} ring_lag={ring_lag_frames} next_burst={next_burst}: {current_stats:?}"
                );
                assert_eq!(
                    current_stats.late_dropped_packets, 0,
                    "first late drop at now={now_us} playout={playout_now_us} ring_lag={ring_lag_frames} next_burst={next_burst}: {current_stats:?}"
                );
            }

            loop {
                let callback_time_us = (callback_sample_num * 1_000_000 / 48_000u128) as u64;
                if callback_time_us > now_us {
                    break;
                }
                let mut callback = vec![0.0_f32; callback_frames * 2];
                renderer.render_into_f32(&mut callback);
                rendered_frames += callback_frames;
                callback_sample_num += callback_frames as u128;
            }
        }

        let stats = pipeline.jitter_stats();
        assert_eq!(stats.received_packets, 300);
        assert_eq!(
            stats.plc_concealed_frames, 0,
            "真实 relay path + {callback_frames} 回调不得提前 PLC：{stats:?}"
        );
        assert_eq!(stats.fec_recovered_frames, 0);
        assert_eq!(
            stats.late_dropped_packets, 0,
            "真实 relay path + {callback_frames} 回调不得丢有效包：{stats:?}"
        );
        assert_eq!(stats.underrun_events, 0, "{stats:?}");
        assert_eq!(stats.overrun_trim_events, 0, "{stats:?}");
        assert_eq!(producer.dropped_samples(), 0, "SPSC ring 不得溢出丢样本");
        assert!(rendered_frames > 100_000);
        assert!(shared.consumed_frames() > 100_000);
        eprintln!(
            "RELAY_METRICS callback_frames={callback_frames} received={} plc={} fec={} late={} underruns={} trims={} ring_dropped={} rendered_frames={rendered_frames} consumed_frames={}",
            stats.received_packets,
            stats.plc_concealed_frames,
            stats.fec_recovered_frames,
            stats.late_dropped_packets,
            stats.underrun_events,
            stats.overrun_trim_events,
            producer.dropped_samples(),
            shared.consumed_frames(),
        );
    }
}

/// CPAL 错误分类只读取 kind/借用 message，DeviceNotAvailable 与 StreamInvalidated 均可触发重绑。
#[test]
fn cpal_error_classification_accepts_borrowed_messages_without_string_conversion() {
    assert!(is_stream_device_invalidated(&cpal::Error::new(
        cpal::ErrorKind::DeviceNotAvailable,
    )));
    assert!(is_stream_device_invalidated(&cpal::Error::new(
        cpal::ErrorKind::StreamInvalidated,
    )));
    assert!(is_stream_device_invalidated(&cpal::Error::with_message(
        cpal::ErrorKind::BackendError,
        "AUDCLNT_E_DEVICE_INVALIDATED",
    )));
    assert!(!is_stream_device_invalidated(&cpal::Error::with_message(
        cpal::ErrorKind::BackendError,
        "buffer underrun",
    )));
    assert!(!is_stream_device_invalidated(&cpal::Error::new(
        cpal::ErrorKind::BackendError,
    )));
}

/// 验证 macOS CoreAudio ASBD 与多缓冲 AudioBufferList 校验在任意 OS 上可确定性运行：
/// 拒绝非 Float32、错误 bytes_per_frame、缺声道/多声道不匹配、半帧字节与平面帧数不一致。
#[test]
fn mac_coreaudio_asbd_buffer_validation_and_monotonic_sample_clock() {
    let valid_format = MacCoreAudioStreamFormat {
        sample_rate: 48_000.0,
        format_id: MAC_LINEAR_PCM_FORMAT_ID,
        format_flags: MAC_FORMAT_FLAG_IS_FLOAT,
        bytes_per_packet: 8,
        frames_per_packet: 1,
        bytes_per_frame: 8,
        channels_per_frame: 2,
        bits_per_channel: 32,
    };
    assert_eq!(
        validate_coreaudio_stream_format(&valid_format),
        Ok((48_000, 2))
    );

    let mut non_float = valid_format;
    non_float.format_flags = 0;
    assert!(validate_coreaudio_stream_format(&non_float).is_err());

    let mut bad_frame_bytes = valid_format;
    bad_frame_bytes.bytes_per_frame = 4;
    assert!(validate_coreaudio_stream_format(&bad_frame_bytes).is_err());

    let mut bad_sample_rate = valid_format;
    bad_sample_rate.sample_rate = 0.0;
    assert!(validate_coreaudio_stream_format(&bad_sample_rate).is_err());

    let mut bad_channels = valid_format;
    bad_channels.channels_per_frame = 0;
    assert!(validate_coreaudio_stream_format(&bad_channels).is_err());

    let interleaved = [MacAudioBufferDescriptor {
        number_channels: 2,
        data_byte_size: 480 * 2 * 4,
        is_null: false,
    }];
    assert_eq!(
        validate_audio_buffer_list(&interleaved, 2),
        Ok(MacAudioBufferLayout::Interleaved { frames: 480 })
    );

    let planar = [
        MacAudioBufferDescriptor {
            number_channels: 1,
            data_byte_size: 480 * 4,
            is_null: false,
        },
        MacAudioBufferDescriptor {
            number_channels: 1,
            data_byte_size: 480 * 4,
            is_null: false,
        },
    ];
    assert_eq!(
        validate_audio_buffer_list(&planar, 2),
        Ok(MacAudioBufferLayout::Planar { frames: 480 })
    );

    // 平面缓冲缺少一个声道：必须拒绝，绝不压缩拼接。
    assert!(validate_audio_buffer_list(&planar[..1], 2).is_err());
    // 平面缓冲声道数错误。
    let wrong_planar_channels = [
        MacAudioBufferDescriptor {
            number_channels: 2,
            data_byte_size: 480 * 4,
            is_null: false,
        },
        MacAudioBufferDescriptor {
            number_channels: 1,
            data_byte_size: 480 * 4,
            is_null: false,
        },
    ];
    assert!(validate_audio_buffer_list(&wrong_planar_channels, 2).is_err());
    // 平面缓冲各声道帧数不一致。
    let mismatched_planar = [
        MacAudioBufferDescriptor {
            number_channels: 1,
            data_byte_size: 480 * 4,
            is_null: false,
        },
        MacAudioBufferDescriptor {
            number_channels: 1,
            data_byte_size: 481 * 4,
            is_null: false,
        },
    ];
    assert!(validate_audio_buffer_list(&mismatched_planar, 2).is_err());
    // 交错缓冲声道数不匹配 / 字节数非完整帧整数倍 / 空指针。
    let wrong_interleaved_channels = [MacAudioBufferDescriptor {
        number_channels: 1,
        data_byte_size: 480 * 2 * 4,
        is_null: false,
    }];
    assert!(validate_audio_buffer_list(&wrong_interleaved_channels, 2).is_err());
    let partial_frame = [MacAudioBufferDescriptor {
        number_channels: 2,
        data_byte_size: 480 * 2 * 4 - 4,
        is_null: false,
    }];
    assert!(validate_audio_buffer_list(&partial_frame, 2).is_err());
    let null_pointer = [MacAudioBufferDescriptor {
        number_channels: 2,
        data_byte_size: 480 * 2 * 4,
        is_null: true,
    }];
    assert!(validate_audio_buffer_list(&null_pointer, 2).is_err());

    // 单调采样时钟：480 帧 @ 48kHz 严格每 10ms 推进，resync 后仍保持严格单调递增。
    let mut clock = SampleClockTimestamp::new(1_000_000, 48_000);
    assert_eq!(clock.next_timestamp(480), 1_000_000);
    assert_eq!(clock.next_timestamp(480), 1_010_000);
    assert_eq!(clock.next_timestamp(480), 1_020_000);
    assert_eq!(clock.emitted_frames(), 1_440);
    clock.resync(500_000);
    let after_resync = clock.next_timestamp(480);
    assert_eq!(after_resync, 1_020_001);
    assert!(clock.next_timestamp(480) > after_resync);
}
