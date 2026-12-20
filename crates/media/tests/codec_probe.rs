//! 本机硬件与软件视频编解码能力探测及打分排序验证。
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

/// 验证启动期探测报告结构合法、排序严格单调，并始终包含 OpenH264 软件兜底。
#[test]
fn codec_probe_discovers_capabilities_and_ranks_hardware_first() {
    let report = probe_local_codecs();
    assert!(
        !report.encoders.is_empty() && !report.decoders.is_empty(),
        "探测报告必须至少包含软编/软解兜底候选"
    );

    // 校验所有候选严格按优先级分值降序排列。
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

    // 若本机存在硬件编码器，其排位必须高于软件兜底。
    if let Some(best_h264) = report.best_encoder(VideoCodecKind::H264)
        && report.has_hardware_encoder()
    {
        assert!(
            best_h264.is_hardware,
            "具备硬件加速的 Windows 主机应优先选择硬件 H.264 编码器，实际为 {best_h264:?}"
        );
    }

    // 在本机 Windows 硬件环境下打印探测到的完整硬件编解码清单供 CI/人工核验。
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

/// 回归测试：仅在编解码器同时支持 HEVC 时双向能力才宣告 HEVC，单边缺失不误宣告，同时按角色能力精确区分。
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

    // 1. 仅编码器支持 HEVC，无 HEVC 解码器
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

    // 2. 仅解码器支持 HEVC，无 HEVC 编码器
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

    // 3. 编码与解码同时支持 HEVC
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

/// 仅在真实基线编码器验证通过后宣告硬件编码器：枚举出但无法激活/配置的 HEVC 必须被剔除。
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

    // 激活成功但配置失败同样不能把 HEVC 写入对外能力声明。
    let unconfigurable = admit_validated_hardware_encoders(vec![hevc_hw, h264_sw], |_| false);
    assert!(
        unconfigurable
            .iter()
            .all(|d| d.codec != VideoCodecKind::Hevc)
    );
    assert_eq!(unconfigurable.len(), 1);
    assert!(!unconfigurable[0].is_hardware);
}

/// H.264 4:4:4 或历史预探测缓存不得把能力提升为 HEVC HDR10 / 4:4:4。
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

/// 新一代探测报告必须完全替换旧报告能力，不保留上一次 HEVC/HDR 声明。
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

/// 同一编码标准内多个 MF 候选只允许触发一次真实构造，且只保留与胜出后端匹配的唯一描述。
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

/// 同一探针内某编码标准 MF 选择失败后必须缓存失败结果，不得为后续同标准描述重复构造。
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

/// 原生 NVENC 验证结果与 MF 硬件准入互相独立：任一失败不得连带剔除另一已真实激活的后端。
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

    // 场景 1：原生 NVENC 验证失败，但 MF 真实构造成功 -> MF 描述保留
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

    // 场景 2：MF 构造失败，但原生 NVENC 基线验证成功 -> 原生描述保留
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

/// 只允许宣告真实构造胜出的 MF 后端描述，其他高优先级但未胜出的枚举后端不得对外声明。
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

    // 实际构造出的胜出后端不在枚举描述中时，必须直接以真实胜出后端构造准入描述，绝不静默丢弃。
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

/// S1 回归：实际 MF 胜出后端未出现在前序枚举切片中也必须直接准入为唯一真实硬件描述。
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

/// S1 回归：同编码标准重复的同后端候选只触发一次 MF 构造并仅保留唯一准入描述。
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

/// 验证跨平台 `CodecBackendKind` 优先级分值单调序与 H.264 软解 `prefers_constrained_baseline` 治本规则。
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

    // 仅存在 HEVC 硬解 + H.264 软解时，viewer_capabilities 必须要求 Constrained Baseline。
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

    // 存在 H.264 硬件解码器时（即便输入顺序未预排序），不得置位 Constrained Baseline。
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
