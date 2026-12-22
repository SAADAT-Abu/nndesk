//! Verification of local hardware and software video codec capability probing and score ranking.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    AdmittedMfEncoderInfo, CodecBackendKind, CodecDescriptor, CodecProbeReport,
    PreprobedFormatSupport, admit_validated_hardware_encoders,
    admit_validated_hardware_encoders_dedup, build_capabilities_from_descriptors,
    probe_local_codecs,
};

/// Verifies the startup probe report is structurally valid, strictly monotonically ranked, and
/// always includes the OpenH264 software fallback.
#[test]
fn codec_probe_discovers_capabilities_and_ranks_hardware_first() {
    let report = probe_local_codecs();
    assert!(
        !report.encoders.is_empty() && !report.decoders.is_empty(),
        "探测报告必须至少包含软编/软解兜底候选"
    );

    // Checks every candidate is sorted strictly by descending priority score.
    for pair in report.encoders.windows(2) {
        assert!(pair[0].score >= pair[1].score);
    }
    for pair in report.decoders.windows(2) {
        assert!(pair[0].score >= pair[1].score);
    }

    assert!(
        report
            .encoders
            .iter()
            .any(|c| c.backend == CodecBackendKind::OpenH264Software),
        "必须保留 OpenH264 软编码兜底"
    );
    assert!(
        report
            .decoders
            .iter()
            .any(|c| c.backend == CodecBackendKind::OpenH264Software),
        "必须保留 OpenH264 软解码兜底"
    );
    assert!(
        report
            .capabilities
            .supported_codecs
            .contains(&VideoCodecKind::H264),
        "能力声明必须始终包含 H.264 通用基线"
    );

    // If a hardware encoder exists locally, it must rank above the software fallback.
    if let Some(best_h264) = report.best_encoder(VideoCodecKind::H264)
        && report.has_hardware_encoder()
    {
        assert!(
            best_h264.is_hardware,
            "具备硬件加速的 Windows 主机应优先选择硬件 H.264 编码器，实际为 {best_h264:?}"
        );
    }

    // Prints the full detected hardware codec list on local Windows hardware for CI/manual
    // verification.
    let host_caps = report.host_capabilities();
    let viewer_caps = report.viewer_capabilities();
    assert_eq!(
        host_caps.supports_opus_audio,
        nndesk_media::audio::has_audio_capture_endpoint(),
        "host_capabilities().supports_opus_audio 必须与本机音频采集端点实测状态一致"
    );
    assert_eq!(
        viewer_caps.supports_opus_audio,
        nndesk_media::audio::has_audio_playback_endpoint(),
        "viewer_capabilities().supports_opus_audio 必须与本机音频播放端点实测状态一致"
    );
    assert_eq!(
        report.capabilities.supports_opus_audio,
        host_caps.supports_opus_audio && viewer_caps.supports_opus_audio,
        "双向 capabilities.supports_opus_audio 必须为 host 与 viewer 音频就绪度的精确交集"
    );
    assert_eq!(
        report.capabilities.supports_hdr10,
        host_caps.supports_hdr10 && viewer_caps.supports_hdr10,
        "双向 capabilities.supports_hdr10 必须为 host 与 viewer 的精确交集"
    );
    assert_eq!(
        report.capabilities.supports_yuv444,
        host_caps.supports_yuv444 && viewer_caps.supports_yuv444,
        "双向 capabilities.supports_yuv444 必须为 host 与 viewer 的精确交集"
    );
    println!("=== CodecProbeReport ===");
    println!("Encoders: {:?}", report.encoders);
    println!("Decoders: {:?}", report.decoders);
    println!("Capabilities: {:?}", report.capabilities);
}

/// Regression test: bidirectional capability only announces HEVC when both the encoder and decoder
/// support it, a one-sided gap does not announce it falsely, and per-role capabilities are told
/// apart exactly.
#[test]
fn capabilities_advertise_hevc_only_when_both_encode_and_decode_exist() {
    let h264_sw_enc = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Enc".to_owned(),
        is_hardware: false,
        score: 200,
    };
    let h264_sw_dec = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Dec".to_owned(),
        is_hardware: false,
        score: 200,
    };
    let hevc_hw_enc = CodecDescriptor {
        codec: VideoCodecKind::Hevc,
        backend: CodecBackendKind::MfNvenc,
        friendly_name: "NVENC HEVC".to_owned(),
        is_hardware: true,
        score: 1000,
    };
    let hevc_hw_dec = CodecDescriptor {
        codec: VideoCodecKind::Hevc,
        backend: CodecBackendKind::MfGenericHardware,
        friendly_name: "HEVC D3D11VA".to_owned(),
        is_hardware: true,
        score: 700,
    };

    // 1. Only the encoder supports HEVC, with no HEVC decoder
    let enc_only_report = CodecProbeReport {
        encoders: vec![hevc_hw_enc.clone(), h264_sw_enc.clone()],
        decoders: vec![h264_sw_dec.clone()],
        capabilities: build_capabilities_from_descriptors(
            &[hevc_hw_enc.clone(), h264_sw_enc.clone()],
            std::slice::from_ref(&h264_sw_dec),
        ),
        preprobed_format_support: None,
    };
    assert!(
        !enc_only_report
            .capabilities
            .supported_codecs
            .contains(&VideoCodecKind::Hevc)
    );
    assert!(
        enc_only_report
            .host_capabilities_for_platform(true)
            .supported_codecs
            .contains(&VideoCodecKind::Hevc)
    );
    assert!(
        !enc_only_report
            .viewer_capabilities_for_platform(true)
            .supported_codecs
            .contains(&VideoCodecKind::Hevc)
    );
    assert!(
        !enc_only_report
            .viewer_capabilities_for_platform(true)
            .supports_hdr10
            && !enc_only_report
                .viewer_capabilities_for_platform(true)
                .supports_yuv444,
        "仅有 OpenH264 软解时 viewer_capabilities 不得虚报 HDR10 或 4:4:4"
    );

    // 2. Only the decoder supports HEVC, with no HEVC encoder
    let dec_only_report = CodecProbeReport {
        encoders: vec![h264_sw_enc.clone()],
        decoders: vec![hevc_hw_dec.clone(), h264_sw_dec.clone()],
        capabilities: build_capabilities_from_descriptors(
            std::slice::from_ref(&h264_sw_enc),
            &[hevc_hw_dec.clone(), h264_sw_dec.clone()],
        ),
        preprobed_format_support: None,
    };
    assert!(
        !dec_only_report
            .capabilities
            .supported_codecs
            .contains(&VideoCodecKind::Hevc)
    );
    assert!(
        !dec_only_report
            .host_capabilities_for_platform(true)
            .supported_codecs
            .contains(&VideoCodecKind::Hevc)
    );
    assert!(
        dec_only_report
            .viewer_capabilities_for_platform(true)
            .supported_codecs
            .contains(&VideoCodecKind::Hevc)
    );

    // 3. Both encode and decode support HEVC
    let both_caps = build_capabilities_from_descriptors(
        &[hevc_hw_enc, h264_sw_enc],
        &[hevc_hw_dec, h264_sw_dec],
    );
    assert!(both_caps.supported_codecs.contains(&VideoCodecKind::Hevc));
    assert!(both_caps.supported_codecs.contains(&VideoCodecKind::H264));
    assert_eq!(both_caps.max_width, 3840);
    assert!(
        both_caps.prefers_constrained_baseline,
        "即使存在硬件 HEVC 解码器，只要最强 H.264 解码器仍是 OpenH264，仍必须置位 prefers_constrained_baseline"
    );
}

/// A hardware encoder is only announced after the real baseline encoder verification passes: an
/// HEVC that is enumerated but cannot be activated/configured must be removed.
#[test]
fn enumerated_or_unconfigurable_hevc_is_not_advertised() {
    let hevc_hw = CodecDescriptor {
        codec: VideoCodecKind::Hevc,
        backend: CodecBackendKind::MfNvenc,
        friendly_name: "Stale NVENC HEVC Encoder".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::MfNvenc.priority_score(),
    };
    let h264_hw = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::MfNvenc,
        friendly_name: "Working NVENC H.264 Encoder".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::MfNvenc.priority_score(),
    };
    let h264_sw = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Software Encoder".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    };
    let decoders = vec![CodecDescriptor {
        codec: VideoCodecKind::Hevc,
        backend: CodecBackendKind::MfGenericHardware,
        friendly_name: "HEVC decoder".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::MfGenericHardware.priority_score(),
    }];
    let admitted = admit_validated_hardware_encoders(
        vec![hevc_hw.clone(), h264_hw.clone(), h264_sw.clone()],
        |codec| codec == VideoCodecKind::H264,
    );
    assert!(admitted.iter().all(|d| d.codec != VideoCodecKind::Hevc));
    assert!(
        admitted
            .iter()
            .any(|d| d.codec == VideoCodecKind::H264 && d.is_hardware)
    );
    assert!(admitted.iter().any(|d| !d.is_hardware));
    let caps = build_capabilities_from_descriptors(&admitted, &decoders);
    assert!(!caps.supported_codecs.contains(&VideoCodecKind::Hevc));

    // Successful activation with a failed configuration likewise cannot write HEVC into the
    // external capability declaration.
    let unconfigurable = admit_validated_hardware_encoders(vec![hevc_hw, h264_sw], |_| false);
    assert!(
        unconfigurable
            .iter()
            .all(|d| d.codec != VideoCodecKind::Hevc)
    );
    assert_eq!(unconfigurable.len(), 1);
    assert!(!unconfigurable[0].is_hardware);
}

/// H.264 4:4:4 or a historical preprobe cache must not raise the capability to HEVC HDR10 / 4:4:4.
#[test]
fn h264_444_capability_does_not_promote_hevc_444() {
    let h264_hw = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::MfNvenc,
        friendly_name: "NVENC H.264".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::MfNvenc.priority_score(),
    };
    let h264_sw = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    };
    let report = CodecProbeReport {
        encoders: vec![h264_hw.clone(), h264_sw.clone()],
        decoders: vec![h264_hw, h264_sw],
        capabilities: build_capabilities_from_descriptors(&[], &[]),
        preprobed_format_support: Some(PreprobedFormatSupport {
            host_hdr10: true,
            host_yuv444: true,
            viewer_hdr10: true,
            viewer_yuv444: true,
        }),
    };
    let host = report.host_capabilities_for_platform(true);
    let viewer = report.viewer_capabilities_for_platform(true);
    assert!(!host.supported_codecs.contains(&VideoCodecKind::Hevc));
    assert!(!viewer.supported_codecs.contains(&VideoCodecKind::Hevc));
    assert!(!host.supports_hdr10 && !host.supports_yuv444);
    assert!(!viewer.supports_hdr10 && !viewer.supports_yuv444);
}

/// A new generation probe report must fully replace the old report's capabilities, without keeping
/// the previous HEVC/HDR declaration.
#[test]
fn reprobe_replaces_stale_capability_generation() {
    let old = CodecProbeReport {
        encoders: vec![
            CodecDescriptor {
                codec: VideoCodecKind::Hevc,
                backend: CodecBackendKind::MfNvenc,
                friendly_name: "old HEVC".to_owned(),
                is_hardware: true,
                score: 1000,
            },
            CodecDescriptor {
                codec: VideoCodecKind::H264,
                backend: CodecBackendKind::MfNvenc,
                friendly_name: "old H264".to_owned(),
                is_hardware: true,
                score: 1000,
            },
        ],
        decoders: vec![CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::OpenH264Software,
            friendly_name: "dec".to_owned(),
            is_hardware: false,
            score: 200,
        }],
        capabilities: build_capabilities_from_descriptors(&[], &[]),
        preprobed_format_support: Some(PreprobedFormatSupport {
            host_hdr10: true,
            host_yuv444: true,
            viewer_hdr10: false,
            viewer_yuv444: false,
        }),
    };
    assert!(
        old.host_capabilities_for_platform(true)
            .supported_codecs
            .contains(&VideoCodecKind::Hevc)
    );
    let fresh = CodecProbeReport {
        encoders: vec![CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::OpenH264Software,
            friendly_name: "fresh H264".to_owned(),
            is_hardware: false,
            score: 200,
        }],
        decoders: vec![CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::OpenH264Software,
            friendly_name: "dec".to_owned(),
            is_hardware: false,
            score: 200,
        }],
        capabilities: build_capabilities_from_descriptors(&[], &[]),
        preprobed_format_support: None,
    };
    let host = fresh.host_capabilities_for_platform(true);
    assert!(!host.supported_codecs.contains(&VideoCodecKind::Hevc));
    assert!(!host.supports_hdr10 && !host.supports_yuv444);
}

/// Multiple MF candidates within the same codec standard may trigger only one real construction,
/// keeping only the single description matching the winning backend.
#[test]
fn mf_baseline_selected_once_per_codec() {
    let descriptors = vec![
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfNvenc,
            friendly_name: "NVIDIA MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfNvenc.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfAmf,
            friendly_name: "AMD MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfAmf.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfQsv,
            friendly_name: "Intel MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfQsv.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::MfNvenc,
            friendly_name: "NVIDIA MF H264".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfNvenc.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::MfQsv,
            friendly_name: "Intel MF H264".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfQsv.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::OpenH264Software,
            friendly_name: "OpenH264".to_owned(),
            is_hardware: false,
            score: CodecBackendKind::OpenH264Software.priority_score(),
        },
    ];
    let mut native_calls = 0usize;
    let mut mf_probe_calls: Vec<VideoCodecKind> = Vec::new();
    let admitted = admit_validated_hardware_encoders_dedup(
        descriptors,
        |_| {
            native_calls += 1;
            true
        },
        |codec| {
            mf_probe_calls.push(codec);
            Some(AdmittedMfEncoderInfo::new(
                CodecBackendKind::MfQsv,
                format!("Intel QSV Actual {codec:?}"),
            ))
        },
    );
    assert_eq!(
        native_calls, 0,
        "无原生 NVENC 描述时不得额外调用 NVENC 验证"
    );
    assert_eq!(
        mf_probe_calls
            .iter()
            .filter(|codec| **codec == VideoCodecKind::Hevc)
            .count(),
        1,
        "HEVC 多个 MF 枚举描述只能构造一次"
    );
    assert_eq!(
        mf_probe_calls
            .iter()
            .filter(|codec| **codec == VideoCodecKind::H264)
            .count(),
        1,
        "H264 多个 MF 枚举描述只能构造一次"
    );
    let hevc_hw: Vec<_> = admitted
        .iter()
        .filter(|d| d.is_hardware && d.codec == VideoCodecKind::Hevc)
        .collect();
    assert_eq!(hevc_hw.len(), 1);
    assert_eq!(hevc_hw[0].backend, CodecBackendKind::MfQsv);
    assert_eq!(hevc_hw[0].friendly_name, "Intel QSV Actual Hevc");
    assert_eq!(hevc_hw[0].score, CodecBackendKind::MfQsv.priority_score());
    let h264_hw: Vec<_> = admitted
        .iter()
        .filter(|d| d.is_hardware && d.codec == VideoCodecKind::H264)
        .collect();
    assert_eq!(h264_hw.len(), 1);
    assert_eq!(h264_hw[0].backend, CodecBackendKind::MfQsv);
    assert_eq!(h264_hw[0].friendly_name, "Intel QSV Actual H264");
    assert!(
        admitted
            .iter()
            .any(|d| !d.is_hardware && d.backend == CodecBackendKind::OpenH264Software),
        "OpenH264 软兜底必须原样保留"
    );
}

/// After MF selection for a codec standard fails within the same probe, the failure must be cached,
/// without constructing again for later descriptions of the same standard.
#[test]
fn failed_mf_selection_is_cached() {
    let descriptors = vec![
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfNvenc,
            friendly_name: "NVIDIA MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfNvenc.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfAmf,
            friendly_name: "AMD MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfAmf.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::MfQsv,
            friendly_name: "Intel MF H264".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfQsv.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::OpenH264Software,
            friendly_name: "OpenH264".to_owned(),
            is_hardware: false,
            score: CodecBackendKind::OpenH264Software.priority_score(),
        },
    ];
    let mut mf_calls = Vec::new();
    let admitted = admit_validated_hardware_encoders_dedup(
        descriptors,
        |_| false,
        |codec| {
            mf_calls.push(codec);
            None
        },
    );
    assert_eq!(
        mf_calls
            .iter()
            .filter(|codec| **codec == VideoCodecKind::Hevc)
            .count(),
        1,
        "MF 失败结果必须按编码标准缓存，绝不因同标准第二条描述重试"
    );
    assert_eq!(
        mf_calls
            .iter()
            .filter(|codec| **codec == VideoCodecKind::H264)
            .count(),
        1
    );
    assert!(admitted.iter().all(|d| !d.is_hardware));
    assert_eq!(admitted.len(), 1);
}

/// The native NVENC verification result and MF hardware admission are independent: either failing
/// must not also remove the other backend that really activated.
#[test]
fn native_and_mf_admission_are_independent() {
    fn descriptor(codec: VideoCodecKind, backend: CodecBackendKind, name: &str) -> CodecDescriptor {
        CodecDescriptor {
            codec,
            backend,
            friendly_name: name.to_owned(),
            is_hardware: true,
            score: backend.priority_score(),
        }
    }

    // Scenario 1: native NVENC verification fails but the real MF construction succeeds -> the MF
    // description is kept
    let descriptors = vec![
        descriptor(
            VideoCodecKind::Hevc,
            CodecBackendKind::NvencNative,
            "NVENC HEVC",
        ),
        descriptor(
            VideoCodecKind::Hevc,
            CodecBackendKind::MfNvenc,
            "MF NVENC HEVC",
        ),
        descriptor(
            VideoCodecKind::H264,
            CodecBackendKind::NvencNative,
            "NVENC H264",
        ),
        descriptor(VideoCodecKind::H264, CodecBackendKind::MfQsv, "MF QSV H264"),
    ];
    let mut native_calls = Vec::new();
    let mut mf_calls = Vec::new();
    let admitted = admit_validated_hardware_encoders_dedup(
        descriptors.clone(),
        |codec| {
            native_calls.push(codec);
            false
        },
        |codec| {
            mf_calls.push(codec);
            (codec == VideoCodecKind::Hevc)
                .then(|| AdmittedMfEncoderInfo::new(CodecBackendKind::MfNvenc, "MF HEVC OK"))
        },
    );
    assert_eq!(native_calls.len(), 2);
    assert_eq!(mf_calls.len(), 2);
    assert!(
        admitted
            .iter()
            .all(|d| d.backend != CodecBackendKind::NvencNative)
    );
    let hevc_mf = admitted
        .iter()
        .find(|d| d.codec == VideoCodecKind::Hevc && d.is_hardware)
        .expect("MF HEVC 必须独立准入");
    assert_eq!(hevc_mf.backend, CodecBackendKind::MfNvenc);
    assert!(
        !admitted
            .iter()
            .any(|d| d.codec == VideoCodecKind::H264 && d.is_hardware)
    );

    // Scenario 2: MF construction fails but the native NVENC baseline verification succeeds -> the
    // native description is kept
    let admitted_native_only = admit_validated_hardware_encoders_dedup(
        descriptors,
        |codec| codec == VideoCodecKind::Hevc,
        |_| None,
    );
    let native = admitted_native_only
        .iter()
        .find(|d| d.is_hardware && d.codec == VideoCodecKind::Hevc)
        .expect("原生 NVENC 必须独立准入");
    assert_eq!(native.backend, CodecBackendKind::NvencNative);
    assert!(
        !admitted_native_only
            .iter()
            .any(|d| d.is_hardware && d.codec == VideoCodecKind::H264)
    );
}

/// Only the MF backend description that really won construction may be announced; other enumerated
/// backends with higher priority that did not win must not be declared.
#[test]
fn nonwinning_mf_backend_is_not_advertised() {
    let descriptors = vec![
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfNvenc,
            friendly_name: "NVIDIA MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfNvenc.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfAmf,
            friendly_name: "AMD MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfAmf.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfQsv,
            friendly_name: "Intel MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfQsv.priority_score(),
        },
    ];
    let admitted = admit_validated_hardware_encoders_dedup(
        descriptors.clone(),
        |_| false,
        |_| {
            Some(AdmittedMfEncoderInfo::new(
                CodecBackendKind::MfQsv,
                "Intel QSV Winner",
            ))
        },
    );
    assert_eq!(admitted.len(), 1);
    assert_eq!(admitted[0].backend, CodecBackendKind::MfQsv);
    assert_eq!(admitted[0].friendly_name, "Intel QSV Winner");
    assert!(
        !admitted
            .iter()
            .any(|d| d.backend == CodecBackendKind::MfNvenc)
    );
    assert!(
        !admitted
            .iter()
            .any(|d| d.backend == CodecBackendKind::MfAmf)
    );

    // When the actually constructed winning backend is not in the enumerated descriptions, the
    // admission description must be built directly from the real winner, never silently dropped.
    let unmatched = admit_validated_hardware_encoders_dedup(
        descriptors,
        |_| false,
        |_| {
            Some(AdmittedMfEncoderInfo::new(
                CodecBackendKind::MfGenericHardware,
                "Unexpected Backend",
            ))
        },
    );
    assert_eq!(unmatched.len(), 1);
    assert_eq!(unmatched[0].codec, VideoCodecKind::Hevc);
    assert_eq!(unmatched[0].backend, CodecBackendKind::MfGenericHardware);
    assert_eq!(unmatched[0].friendly_name, "Unexpected Backend");
    assert_eq!(
        unmatched[0].score,
        CodecBackendKind::MfGenericHardware.priority_score()
    );
    assert!(unmatched[0].is_hardware);
}

/// S1 regression: an actual MF winning backend absent from the earlier enumerated slice must still
/// be admitted directly as the single real hardware description.
#[test]
fn mf_admission_admits_actual_winner_even_when_enumerated_backends_differ() {
    let descriptors = vec![
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfNvenc,
            friendly_name: "Enumerated NVIDIA MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfNvenc.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfAmf,
            friendly_name: "Enumerated AMD MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfAmf.priority_score(),
        },
    ];
    let mut mf_probe_calls = 0usize;
    let admitted = admit_validated_hardware_encoders_dedup(
        descriptors,
        |_| false,
        |codec| {
            mf_probe_calls += 1;
            (codec == VideoCodecKind::Hevc)
                .then(|| AdmittedMfEncoderInfo::new(CodecBackendKind::MfQsv, "Actual QSV Winner"))
        },
    );
    assert_eq!(mf_probe_calls, 1);
    assert_eq!(admitted.len(), 1);
    assert_eq!(admitted[0].codec, VideoCodecKind::Hevc);
    assert_eq!(admitted[0].backend, CodecBackendKind::MfQsv);
    assert_eq!(admitted[0].friendly_name, "Actual QSV Winner");
    assert_eq!(admitted[0].score, CodecBackendKind::MfQsv.priority_score());
    assert!(admitted[0].is_hardware);
}

/// S1 regression: repeated candidates of the same backend within the same codec standard trigger
/// only one MF construction and keep only the single admitted description.
#[test]
fn mf_admission_deduplicates_duplicate_same_backend_candidates() {
    let duplicate = |friendly_name: &str| CodecDescriptor {
        codec: VideoCodecKind::Hevc,
        backend: CodecBackendKind::MfNvenc,
        friendly_name: friendly_name.to_owned(),
        is_hardware: true,
        score: CodecBackendKind::MfNvenc.priority_score(),
    };
    let descriptors = vec![
        duplicate("NVIDIA MF HEVC A"),
        duplicate("NVIDIA MF HEVC B"),
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfNvenc,
            friendly_name: "NVIDIA MF HEVC C".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfNvenc.priority_score(),
        },
    ];
    let mut mf_probe_calls = 0usize;
    let admitted = admit_validated_hardware_encoders_dedup(
        descriptors,
        |_| false,
        |_| {
            mf_probe_calls += 1;
            Some(AdmittedMfEncoderInfo::new(
                CodecBackendKind::MfNvenc,
                "NVIDIA Winner",
            ))
        },
    );
    assert_eq!(mf_probe_calls, 1, "重复同后端候选不得重复构造 MF 编码器");
    assert_eq!(admitted.len(), 1);
    assert_eq!(admitted[0].backend, CodecBackendKind::MfNvenc);
    assert_eq!(admitted[0].friendly_name, "NVIDIA Winner");
    assert_eq!(
        admitted[0].score,
        CodecBackendKind::MfNvenc.priority_score()
    );
    assert!(admitted[0].is_hardware);
}

/// Verifies the monotonic order of cross-platform `CodecBackendKind` priority scores and the
/// root-cause rule for H.264 software decode `prefers_constrained_baseline`.
#[test]
fn backend_priority_scores_and_constrained_baseline_rule_are_exact() {
    assert_eq!(CodecBackendKind::NvencNative.priority_score(), 1100);
    assert_eq!(CodecBackendKind::VideoToolbox.priority_score(), 1050);
    assert_eq!(CodecBackendKind::MfNvenc.priority_score(), 1000);
    assert_eq!(CodecBackendKind::LinuxNvencNative.priority_score(), 1000);
    assert_eq!(CodecBackendKind::LinuxVaapi.priority_score(), 900);
    assert_eq!(CodecBackendKind::MfAmf.priority_score(), 900);
    assert_eq!(CodecBackendKind::MfQsv.priority_score(), 850);
    assert_eq!(CodecBackendKind::MfGenericHardware.priority_score(), 700);
    assert_eq!(CodecBackendKind::OpenH264Software.priority_score(), 200);

    assert!(CodecBackendKind::VideoToolbox.is_hardware());
    assert!(CodecBackendKind::LinuxNvencNative.is_hardware());
    assert!(CodecBackendKind::LinuxVaapi.is_hardware());
    assert!(!CodecBackendKind::OpenH264Software.is_hardware());

    let h264_sw_dec = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Dec".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    };
    let hevc_hw_dec = CodecDescriptor {
        codec: VideoCodecKind::Hevc,
        backend: CodecBackendKind::VideoToolbox,
        friendly_name: "VT HEVC Dec".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::VideoToolbox.priority_score(),
    };
    let h264_hw_dec = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::VideoToolbox,
        friendly_name: "VT H.264 Dec".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::VideoToolbox.priority_score(),
    };

    // When only HEVC hardware decode + H.264 software decode exist, viewer_capabilities must
    // require Constrained Baseline.
    let sw_h264_report = CodecProbeReport {
        encoders: vec![],
        decoders: vec![hevc_hw_dec.clone(), h264_sw_dec.clone()],
        capabilities: build_capabilities_from_descriptors(&[], &[hevc_hw_dec, h264_sw_dec.clone()]),
        preprobed_format_support: None,
    };
    assert!(sw_h264_report.capabilities.prefers_constrained_baseline);
    assert!(
        sw_h264_report
            .viewer_capabilities_for_platform(true)
            .prefers_constrained_baseline
    );

    // When an H.264 hardware decoder exists (even if the input order is not presorted), Constrained
    // Baseline must not be set.
    let hw_h264_report = CodecProbeReport {
        encoders: vec![],
        decoders: vec![h264_sw_dec.clone(), h264_hw_dec.clone()],
        capabilities: build_capabilities_from_descriptors(&[], &[h264_sw_dec, h264_hw_dec]),
        preprobed_format_support: None,
    };
    assert!(!hw_h264_report.capabilities.prefers_constrained_baseline);
    assert!(
        !hw_h264_report
            .viewer_capabilities_for_platform(true)
            .prefers_constrained_baseline
    );
}
