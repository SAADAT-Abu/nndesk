//! macOS 原生视频编解码策略与 Annex-B 参数集引擎跨平台单元测试（可在 Windows/Linux/macOS 三端 100% 运行）：
//! 覆盖 `annex_b` Annex-B ↔ AVCC/HVCC 双向转换与参数集提取/剥离/变更检测/截断流防御、
//! `mac_vt_policy` 全分支编码策略（H.264 `<=2560x1600` 低延迟码控、HEVC 禁用低延迟码控、`0.5s/1.35x` `DataRateLimits`）
//! 以及 `-12903` 休眠恢复与在途序号门控状态机。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::time::{Duration, Instant};

use nndesk_domain::{ColorDepth, VideoCodecKind};
use nndesk_media::codec::{
    annex_b::{
        ANNEX_B_START_CODE, ParameterSetCache, annex_b_to_length_prefixed,
        append_vt_sample_to_annex_b, contains_idr, is_idr_nal, is_parameter_set_nal,
        iter_annex_b_nals, iter_length_prefixed_nals, length_prefixed_to_annex_b, nal_unit_type,
    },
    mac_vt_policy::{
        VT_INVALID_SESSION_ERR, VtColorPrimaries, VtColorimetry, VtDecodeRecoveryState,
        VtEncodeSeqGate, VtTransferFunction, VtYCbCrMatrix, cap_expected_fps,
        compute_data_rate_limit, data_rate_limit_bytes_per_sec, select_vt_colorimetry,
        should_apply_data_rate_limits, should_flush_each_frame, should_try_low_latency,
    },
};

/// 验证 Annex-B（3 字节与 4 字节起始码混合）↔ AVCC/HVCC 双向无损互转，覆盖 1/2/4 字节长度字段。
#[test]
fn annex_b_and_length_prefixed_bidirectional_roundtrip() {
    // 构造混合 3 字节与 4 字节起始码的 H.264 帧：SPS (0x67) + PPS (0x68) + IDR (0x65)
    let sps = [0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9];
    let pps = [0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
    let idr = [0x65, 0x88, 0x84, 0x00, 0x10, 0x20, 0x30];

    let mut annex_b = Vec::new();
    annex_b.extend_from_slice(&[0, 0, 1]);
    annex_b.extend_from_slice(&sps);
    annex_b.extend_from_slice(&ANNEX_B_START_CODE);
    annex_b.extend_from_slice(&pps);
    annex_b.extend_from_slice(&[0, 0, 1]);
    annex_b.extend_from_slice(&idr);

    let mut avcc = Vec::new();
    let count = annex_b_to_length_prefixed(&annex_b, None, &mut avcc).expect("annex_b -> avcc");
    assert_eq!(count, 3);

    let parsed = iter_length_prefixed_nals(&avcc, 4).expect("parse 4-byte avcc");
    assert_eq!(parsed, vec![sps.as_slice(), pps.as_slice(), idr.as_slice()]);

    let mut back_to_annex_b = Vec::new();
    let out_count =
        length_prefixed_to_annex_b(&avcc, 4, &mut back_to_annex_b).expect("avcc -> annex_b");
    assert_eq!(out_count, 3);
    let roundtrip_bodies: Vec<&[u8]> = iter_annex_b_nals(&back_to_annex_b)
        .into_iter()
        .map(|n| n.body)
        .collect();
    assert_eq!(
        roundtrip_bodies,
        vec![sps.as_slice(), pps.as_slice(), idr.as_slice()]
    );

    // 验证 1 字节与 2 字节长度前缀解析及转换
    let avcc_1b = [3u8, 0x65, 0xAA, 0xBB, 2u8, 0x41, 0xCC];
    let nals_1b = iter_length_prefixed_nals(&avcc_1b, 1).expect("1-byte length prefix");
    assert_eq!(nals_1b, vec![&[0x65, 0xAA, 0xBB][..], &[0x41, 0xCC][..]]);

    let avcc_2b = [0u8, 2u8, 0x67, 0x42, 0u8, 3u8, 0x68, 0xCE, 0x3C];
    let mut annex_from_2b = Vec::new();
    assert_eq!(
        length_prefixed_to_annex_b(&avcc_2b, 2, &mut annex_from_2b).expect("2-byte avcc"),
        2
    );
    assert_eq!(
        iter_annex_b_nals(&annex_from_2b)
            .into_iter()
            .map(|n| n.body)
            .collect::<Vec<_>>(),
        vec![&[0x67, 0x42][..], &[0x68, 0xCE, 0x3C][..]]
    );
}

/// 验证 H.264 SPS/PPS 与 HEVC VPS/SPS/PPS 的提取、剥离、字节级变更检测与 IDR 前置补齐。
#[test]
fn parameter_set_extraction_stripping_and_change_detection() {
    let sps_v1 = [0x67, 0x42, 0xE0, 0x1F];
    let sps_v2 = [0x67, 0x64, 0x00, 0x28];
    let pps_v1 = [0x68, 0xCE, 0x3C, 0x80];
    let idr = [0x65, 0x88, 0x80, 0x01];
    let p_slice = [0x41, 0x9A, 0x02];

    assert_eq!(nal_unit_type(VideoCodecKind::H264, &sps_v1), Some(7));
    assert!(is_parameter_set_nal(VideoCodecKind::H264, &sps_v1));
    assert!(is_parameter_set_nal(VideoCodecKind::H264, &pps_v1));
    assert!(is_idr_nal(VideoCodecKind::H264, &idr));
    assert!(!is_idr_nal(VideoCodecKind::H264, &p_slice));

    let mut frame1 = Vec::new();
    for nal in [&sps_v1[..], &pps_v1[..], &idr[..]] {
        frame1.extend_from_slice(&ANNEX_B_START_CODE);
        frame1.extend_from_slice(nal);
    }

    let mut cache = ParameterSetCache::new();
    let mut avcc = Vec::new();
    let u1 = cache
        .extract_and_strip_to_avcc(VideoCodecKind::H264, &frame1, &mut avcc)
        .expect("extract H.264 frame1");
    assert!(u1.summary.has_sps && u1.summary.has_pps && u1.summary.has_idr);
    assert!(u1.changed);
    assert!(u1.complete);
    assert_eq!(u1.vcl_nal_count, 1);
    assert_eq!(cache.raw_sps(), Some(sps_v1.as_slice()));
    assert_eq!(cache.raw_pps(), Some(pps_v1.as_slice()));
    assert_eq!(
        iter_length_prefixed_nals(&avcc, 4).expect("stripped avcc"),
        vec![idr.as_slice()]
    );

    // 相同参数集换用 3 字节起始码时不应误报 changed=true
    let mut frame1_3b = Vec::new();
    frame1_3b.extend_from_slice(&[0, 0, 1]);
    frame1_3b.extend_from_slice(&sps_v1);
    frame1_3b.extend_from_slice(&[0, 0, 1]);
    frame1_3b.extend_from_slice(&pps_v1);
    frame1_3b.extend_from_slice(&[0, 0, 1]);
    frame1_3b.extend_from_slice(&p_slice);
    avcc.clear();
    let u2 = cache
        .extract_and_strip_to_avcc(VideoCodecKind::H264, &frame1_3b, &mut avcc)
        .expect("extract H.264 frame2");
    assert!(!u2.changed, "仅起始码长度变化不应视为参数集变更");
    assert!(u2.complete);
    assert!(!u2.summary.has_idr);

    // SPS 实质变更时必须触发 changed=true
    let mut frame3 = Vec::new();
    frame3.extend_from_slice(&ANNEX_B_START_CODE);
    frame3.extend_from_slice(&sps_v2);
    frame3.extend_from_slice(&ANNEX_B_START_CODE);
    frame3.extend_from_slice(&idr);
    avcc.clear();
    let u3 = cache
        .extract_and_strip_to_avcc(VideoCodecKind::H264, &frame3, &mut avcc)
        .expect("extract H.264 frame3");
    assert!(u3.changed);
    assert_eq!(cache.raw_sps(), Some(sps_v2.as_slice()));

    // --- HEVC 路径：VPS(32) / SPS(33) / PPS(34) / IDR_W_RADL(19) ---
    let vps = [32u8 << 1, 0x01, 0x0C, 0x01];
    let hsps = [33u8 << 1, 0x01, 0x01, 0x60];
    let hpps = [34u8 << 1, 0x01, 0xC1, 0x72];
    let hidr = [19u8 << 1, 0x01, 0xAF, 0x00];

    assert_eq!(nal_unit_type(VideoCodecKind::Hevc, &vps), Some(32));
    assert!(is_parameter_set_nal(VideoCodecKind::Hevc, &vps));
    assert!(is_parameter_set_nal(VideoCodecKind::Hevc, &hsps));
    assert!(is_parameter_set_nal(VideoCodecKind::Hevc, &hpps));
    assert!(is_idr_nal(VideoCodecKind::Hevc, &hidr));

    let mut hvcc_payload = Vec::new();
    hvcc_payload.extend_from_slice(&(hidr.len() as u32).to_be_bytes());
    hvcc_payload.extend_from_slice(&hidr);

    let mut vt_annex_b = Vec::new();
    append_vt_sample_to_annex_b(
        &[&vps, &hsps, &hpps],
        &hvcc_payload,
        4,
        true,
        &mut vt_annex_b,
    )
    .expect("VT HEVC IDR -> Annex-B");
    assert!(contains_idr(VideoCodecKind::Hevc, &vt_annex_b));

    let mut hevc_cache = ParameterSetCache::new();
    let mut hvcc_stripped = Vec::new();
    let hu = hevc_cache
        .extract_and_strip_to_avcc(VideoCodecKind::Hevc, &vt_annex_b, &mut hvcc_stripped)
        .expect("extract HEVC");
    assert!(hu.summary.has_vps && hu.summary.has_sps && hu.summary.has_pps && hu.summary.has_idr);
    assert!(hu.changed && hu.complete);
    assert_eq!(hu.vcl_nal_count, 1);
    assert_eq!(hevc_cache.raw_vps(), Some(vps.as_slice()));
    assert_eq!(hevc_cache.raw_sps(), Some(hsps.as_slice()));
    assert_eq!(hevc_cache.raw_pps(), Some(hpps.as_slice()));
    assert_eq!(hvcc_stripped, hvcc_payload);
}

/// 验证 AVCC/HVCC 截断流、零长 NAL、非法长度宽度防御及失败时 `out` 缓冲原子回滚。
#[test]
fn truncated_and_malformed_avcc_streams_are_rejected_atomically() {
    let prefix = b"PRESERVE";
    let mut out = prefix.to_vec();

    assert!(length_prefixed_to_annex_b(&[0x00, 0x00, 0x01], 4, &mut out).is_err());
    assert_eq!(out, prefix);

    let truncated_payload = [0x00, 0x00, 0x00, 0x10, 0x65, 0x88, 0x84];
    assert!(length_prefixed_to_annex_b(&truncated_payload, 4, &mut out).is_err());
    assert_eq!(out, prefix);

    let partial_second = [
        0x00, 0x00, 0x00, 0x02, 0x65, 0x01, 0x00, 0x00, 0x00, 0x05, 0x41, 0x02,
    ];
    assert!(length_prefixed_to_annex_b(&partial_second, 4, &mut out).is_err());
    assert_eq!(out, prefix);

    let zero_len = [0x00, 0x00, 0x00, 0x00];
    assert!(length_prefixed_to_annex_b(&zero_len, 4, &mut out).is_err());
    assert_eq!(out, prefix);

    for invalid_width in [0usize, 3, 5, 8] {
        assert!(iter_length_prefixed_nals(&[0x01, 0x65], invalid_width).is_err());
    }

    assert!(
        append_vt_sample_to_annex_b(&[&[][..]], &[0, 0, 0, 1, 0x65], 4, true, &mut out).is_err()
    );
    assert_eq!(out, prefix);
    assert!(
        append_vt_sample_to_annex_b(&[&[0x67, 0x42][..]], &truncated_payload, 4, true, &mut out)
            .is_err()
    );
    assert_eq!(out, prefix);

    let orphan_start_code = [0x00, 0x00, 0x00, 0x01];
    assert!(iter_annex_b_nals(&orphan_start_code).is_empty());
}

/// 验证 `mac_vt_policy` 低延迟策略、H.264 Level 5.2 帧率封顶、`0.5s/1.35x` `DataRateLimits` 与 VUI 色彩映射全分支。
#[test]
fn mac_vt_policy_encoder_rules_cover_all_branches() {
    // 低延迟码控仅在 H.264 且像素 <= 2560x1600 开启；HEVC 与 4K H.264 禁用低延迟码控避免 2.4x 降速
    assert!(should_try_low_latency(VideoCodecKind::H264, 1920, 1080));
    assert!(should_try_low_latency(VideoCodecKind::H264, 2560, 1600));
    assert!(!should_try_low_latency(VideoCodecKind::H264, 3840, 2160));
    assert!(!should_try_low_latency(VideoCodecKind::Hevc, 1920, 1080));
    assert!(!should_try_low_latency(VideoCodecKind::Hevc, 3840, 2160));
    assert!(!should_try_low_latency(VideoCodecKind::Av1, 1920, 1080));
    assert!(should_flush_each_frame(VideoCodecKind::H264, false));
    assert!(!should_flush_each_frame(VideoCodecKind::Hevc, false));

    // DataRateLimits：低延迟禁用，标准实时模式启用 0.5s 窗口 1.35x 突发余量
    assert!(!should_apply_data_rate_limits(true));
    assert!(should_apply_data_rate_limits(false));
    let limit = compute_data_rate_limit(20_000);
    assert_eq!(limit.window_bytes, 1_687_500);
    assert!((limit.window_seconds - 0.5).abs() < f64::EPSILON);
    assert_eq!(data_rate_limit_bytes_per_sec(20_000), 3_375_000);
    assert_eq!(data_rate_limit_bytes_per_sec(0), 1);

    // H.264 Level 5.2 (MaxMBPS = 2_073_600) 封顶计算
    assert_eq!(cap_expected_fps(VideoCodecKind::H264, 3840, 2160, 120), 64);
    assert_eq!(cap_expected_fps(VideoCodecKind::H264, 3840, 2160, 60), 60);
    assert_eq!(cap_expected_fps(VideoCodecKind::H264, 5120, 2880, 60), 36);
    assert_eq!(cap_expected_fps(VideoCodecKind::H264, 1920, 1080, 144), 144);
    assert_eq!(cap_expected_fps(VideoCodecKind::Hevc, 3840, 2160, 120), 120);
    assert_eq!(cap_expected_fps(VideoCodecKind::H264, 0, 1080, 60), 60);

    // VUI 色彩空间映射：SDR BT.709 vs HDR10 BT.2020-PQ
    let sdr = select_vt_colorimetry(VideoCodecKind::H264, ColorDepth::Bit8);
    assert_eq!(sdr, VtColorimetry::sdr_bt709());
    assert_eq!(sdr.primaries, VtColorPrimaries::ItuR709);
    assert_eq!(sdr.transfer, VtTransferFunction::ItuR709);
    assert_eq!(sdr.matrix, VtYCbCrMatrix::ItuR709);
    assert!(!sdr.is_hdr10);

    assert_eq!(
        select_vt_colorimetry(VideoCodecKind::H264, ColorDepth::Bit10),
        VtColorimetry::sdr_bt709()
    );
    assert_eq!(
        select_vt_colorimetry(VideoCodecKind::Hevc, ColorDepth::Bit8),
        VtColorimetry::sdr_bt709()
    );

    let hdr = select_vt_colorimetry(VideoCodecKind::Hevc, ColorDepth::Bit10);
    assert_eq!(hdr, VtColorimetry::hdr10_bt2020_pq());
    assert_eq!(hdr.primaries, VtColorPrimaries::ItuR2020);
    assert_eq!(hdr.transfer, VtTransferFunction::SmpteSt2084Pq);
    assert_eq!(hdr.matrix, VtYCbCrMatrix::ItuR2020);
    assert!(hdr.is_hdr10);

    let bt601 = VtColorimetry::sdr_bt601();
    assert_eq!(bt601.primaries, VtColorPrimaries::SmpteC);
    assert_eq!(bt601.transfer, VtTransferFunction::ItuR709);
    assert_eq!(bt601.matrix, VtYCbCrMatrix::ItuR601);
    assert!(!bt601.is_hdr10);

    let bt2020_sdr = VtColorimetry::sdr_bt2020();
    assert_eq!(bt2020_sdr.primaries, VtColorPrimaries::ItuR2020);
    assert_eq!(bt2020_sdr.transfer, VtTransferFunction::ItuR709);
    assert_eq!(bt2020_sdr.matrix, VtYCbCrMatrix::ItuR2020);
    assert!(!bt2020_sdr.is_hdr10);
}

/// 验证 `VtDecodeRecoveryState` 对 `kVTInvalidSessionErr (-12903)` 休眠重建、连续 3 次错误重建及 250ms IDR 节流。
#[test]
fn vt_decode_recovery_handles_invalid_session_and_250ms_idr_throttle() {
    let t0 = Instant::now();
    let mut state = VtDecodeRecoveryState::new();
    assert!(!state.is_awaiting_idr());
    assert_eq!(state.gate_incoming_frame(false, t0), (true, false));

    let a1 = state.on_decode_error(VT_INVALID_SESSION_ERR, t0);
    assert!(a1.should_recreate_session);
    assert!(a1.should_request_idr);
    assert!(state.is_awaiting_idr());
    assert_eq!(state.session_recreate_count(), 1);
    assert_eq!(state.consecutive_errors(), 0);

    assert_eq!(
        state.gate_incoming_frame(false, t0 + Duration::from_millis(100)),
        (false, false)
    );
    assert_eq!(
        state.gate_incoming_frame(false, t0 + Duration::from_millis(250)),
        (false, true)
    );
    assert_eq!(
        state.gate_incoming_frame(true, t0 + Duration::from_millis(300)),
        (true, false)
    );
    assert!(!state.is_awaiting_idr());

    let t1 = t0 + Duration::from_secs(1);
    let e0 = state.on_decode_error(-12909, t1);
    assert!(!e0.should_recreate_session);
    assert_eq!(state.consecutive_errors(), 1);
    state.on_decode_success();
    assert_eq!(state.consecutive_errors(), 0);
    assert_eq!(
        state.gate_incoming_frame(true, t1 + Duration::from_millis(10)),
        (true, false)
    );

    let t2 = t1 + Duration::from_secs(1);
    let e1 = state.on_decode_error(-12909, t2);
    assert!(!e1.should_recreate_session);
    assert!(e1.should_request_idr);
    let e2 = state.on_decode_error(-12909, t2 + Duration::from_millis(50));
    assert!(!e2.should_recreate_session);
    assert!(!e2.should_request_idr, "50ms 内应受 250ms 节流抑制");
    let e3 = state.on_decode_error(-12909, t2 + Duration::from_millis(260));
    assert!(e3.should_recreate_session);
    assert!(e3.should_request_idr);
    assert_eq!(state.session_recreate_count(), 2);

    state.reset();
    assert!(!state.is_awaiting_idr());
    assert_eq!(state.consecutive_errors(), 0);
}

/// 验证 `VtEncodeSeqGate` 在编码回调 1s 超时后作废在途序号、标记会话需重建并彻底丢弃迟到旧帧回调。
#[test]
fn vt_encode_seq_gate_rejects_late_callbacks_after_timeout_and_rebuild() {
    let mut gate = VtEncodeSeqGate::new();
    assert!(!gate.needs_session_rebuild());
    assert!(!gate.accept_callback(0));
    assert!(!gate.accept_callback(1));

    let seq1 = gate.begin_frame();
    assert_eq!(seq1, 1);
    assert!(gate.accept_callback(seq1));
    assert!(!gate.accept_callback(seq1));

    let seq2 = gate.begin_frame();
    assert_eq!(seq2, 2);
    gate.on_timeout();
    assert!(gate.needs_session_rebuild());
    assert!(!gate.accept_callback(seq2));

    gate.mark_session_rebuilt();
    assert!(!gate.needs_session_rebuild());
    let seq3 = gate.begin_frame();
    assert_eq!(seq3, 3);
    assert!(!gate.accept_callback(seq2));
    assert!(gate.accept_callback(seq3));
}
