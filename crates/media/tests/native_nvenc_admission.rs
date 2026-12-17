//! 父进程原生 NVENC 准入快照、重测替换与 MF 回退回归测试。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    AdmittedMfEncoderInfo, CodecBackendKind, CodecDescriptor, CodecProbeReport,
    admit_validated_hardware_encoders_dedup, build_capabilities_from_descriptors,
    clear_admitted_native_nvenc_codecs, is_native_nvenc_admitted_for, should_attempt_native_nvenc,
    should_try_native_nvenc, software_only_codec_probe_report, try_create_native_nvenc_if_admitted,
    try_native_nvenc_if_admitted, update_admitted_native_nvenc_codecs_from_report,
};

static ADMISSION_TEST_LOCK: Mutex<()> = Mutex::new(());

/// 测试结束自动恢复原生 NVENC 准入默认态，避免跨用例污染。
struct AdmissionResetOnDrop;

impl Drop for AdmissionResetOnDrop {
    fn drop(&mut self) {
        clear_admitted_native_nvenc_codecs();
    }
}

fn native_descriptor(codec: VideoCodecKind) -> CodecDescriptor {
    CodecDescriptor {
        codec,
        backend: CodecBackendKind::NvencNative,
        friendly_name: format!("NVIDIA Native NVENC {codec:?}"),
        is_hardware: true,
        score: CodecBackendKind::NvencNative.priority_score(),
    }
}

fn report_with_native_codecs(codecs: &[VideoCodecKind]) -> CodecProbeReport {
    let mut encoders: Vec<CodecDescriptor> =
        codecs.iter().copied().map(native_descriptor).collect();
    encoders.push(CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::OpenH264Software,
        friendly_name: "OpenH264 Software Encoder".to_owned(),
        is_hardware: false,
        score: CodecBackendKind::OpenH264Software.priority_score(),
    });
    let capabilities = build_capabilities_from_descriptors(&encoders, &[]);
    CodecProbeReport {
        encoders,
        decoders: Vec::new(),
        capabilities,
        preprobed_format_support: None,
    }
}

/// 未准入的编码标准必须完全跳过原生 NVENC 构造，不得唤醒对应驱动。
#[test]
fn unsupported_native_codec_skips_nvenc_creation() {
    let _lock = ADMISSION_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = AdmissionResetOnDrop;
    clear_admitted_native_nvenc_codecs();

    // 报告只准入 H264 原生 NVENC，HEVC 明确未准入。
    update_admitted_native_nvenc_codecs_from_report(&report_with_native_codecs(&[
        VideoCodecKind::H264,
    ]));
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(!is_native_nvenc_admitted_for(VideoCodecKind::Hevc));
    assert!(!should_attempt_native_nvenc(VideoCodecKind::Hevc, true));
    assert!(should_attempt_native_nvenc(VideoCodecKind::H264, true));
    assert!(!should_attempt_native_nvenc(VideoCodecKind::H264, false));

    let attempts = AtomicUsize::new(0);
    let skipped = try_create_native_nvenc_if_admitted(VideoCodecKind::Hevc, || {
        attempts.fetch_add(1, Ordering::SeqCst);
        "native"
    });
    assert_eq!(skipped, None);
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        0,
        "未准入编码标准必须零次调用原生 NVENC 构造闭包"
    );
    let admitted = try_create_native_nvenc_if_admitted(VideoCodecKind::H264, || {
        attempts.fetch_add(1, Ordering::SeqCst);
        "native"
    });
    assert_eq!(admitted, Some("native"));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

/// 每次权威重测报告必须完整替换父进程准入集合，不保留旧报告遗留编码标准。
#[test]
fn reprobe_replaces_native_admission() {
    let _lock = ADMISSION_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = AdmissionResetOnDrop;
    clear_admitted_native_nvenc_codecs();

    // 尚未权威探测前默认全放行，兼容独立调用方与既有行为。
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::Hevc));

    update_admitted_native_nvenc_codecs_from_report(&report_with_native_codecs(&[
        VideoCodecKind::H264,
    ]));
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(!is_native_nvenc_admitted_for(VideoCodecKind::Hevc));

    // 重测后仅准入 HEVC：旧 H264 准入必须立即失效。
    update_admitted_native_nvenc_codecs_from_report(&report_with_native_codecs(&[
        VideoCodecKind::Hevc,
    ]));
    assert!(!is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::Hevc));

    // 软件兜底报告必须清空全部原生 NVENC 准入。
    update_admitted_native_nvenc_codecs_from_report(&software_only_codec_probe_report());
    assert!(!is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(!is_native_nvenc_admitted_for(VideoCodecKind::Hevc));

    clear_admitted_native_nvenc_codecs();
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::Hevc));
}

/// M6 回归：准入拒绝时必须在加载 NVENC DLL 与构造编码器之前短路，两者均零次调用。
#[test]
fn rejected_admission_skips_both_dll_loader_and_constructor() {
    let _lock = ADMISSION_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = AdmissionResetOnDrop;
    clear_admitted_native_nvenc_codecs();
    update_admitted_native_nvenc_codecs_from_report(&report_with_native_codecs(&[
        VideoCodecKind::H264,
    ]));
    assert!(!is_native_nvenc_admitted_for(VideoCodecKind::Hevc));
    assert!(!should_try_native_nvenc(VideoCodecKind::Hevc));

    let mut dll_probe_calls = 0usize;
    let mut constructor_calls = 0usize;
    let rejected = try_native_nvenc_if_admitted(
        VideoCodecKind::Hevc,
        || {
            dll_probe_calls += 1;
            true
        },
        || {
            constructor_calls += 1;
            "native"
        },
    );
    assert_eq!(rejected, None);
    assert_eq!(dll_probe_calls, 0, "准入拒绝时不得调用 NVENC DLL 加载器");
    assert_eq!(constructor_calls, 0, "准入拒绝时不得调用原生 NVENC 构造器");

    // 已准入编码标准仍需经过 DLL 可用性检查，DLL 不可用时同样跳过构造器。
    let dll_missing = try_native_nvenc_if_admitted(
        VideoCodecKind::H264,
        || {
            dll_probe_calls += 1;
            false
        },
        || {
            constructor_calls += 1;
            "native"
        },
    );
    assert_eq!(dll_missing, None);
    assert_eq!(dll_probe_calls, 1);
    assert_eq!(constructor_calls, 0);

    let admitted = try_native_nvenc_if_admitted(
        VideoCodecKind::H264,
        || {
            dll_probe_calls += 1;
            true
        },
        || {
            constructor_calls += 1;
            "native"
        },
    );
    assert_eq!(admitted, Some("native"));
    assert_eq!(dll_probe_calls, 2);
    assert_eq!(constructor_calls, 1);
}

/// 原生 NVENC 准入失败或运行期失败后，MF 硬件与 OpenH264 软件回退路径保持完整可用。
#[test]
fn mf_fallback_survives_native_failure() {
    let _lock = ADMISSION_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = AdmissionResetOnDrop;
    clear_admitted_native_nvenc_codecs();

    let descriptors = vec![
        native_descriptor(VideoCodecKind::Hevc),
        CodecDescriptor {
            codec: VideoCodecKind::Hevc,
            backend: CodecBackendKind::MfQsv,
            friendly_name: "Intel MF HEVC".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::MfQsv.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::OpenH264Software,
            friendly_name: "OpenH264 Software Encoder".to_owned(),
            is_hardware: false,
            score: CodecBackendKind::OpenH264Software.priority_score(),
        },
    ];
    let mut native_probe_calls = 0usize;
    let admitted = admit_validated_hardware_encoders_dedup(
        descriptors,
        |codec| {
            native_probe_calls += 1;
            assert_eq!(codec, VideoCodecKind::Hevc);
            false
        },
        |codec| {
            (codec == VideoCodecKind::Hevc)
                .then(|| AdmittedMfEncoderInfo::new(CodecBackendKind::MfQsv, "Intel QSV Fallback"))
        },
    );
    assert_eq!(native_probe_calls, 1);
    let mf = admitted
        .iter()
        .find(|entry| entry.is_hardware && entry.codec == VideoCodecKind::Hevc)
        .expect("原生 NVENC 失败时 MF 硬件候选必须存活");
    assert_eq!(mf.backend, CodecBackendKind::MfQsv);
    assert_eq!(mf.friendly_name, "Intel QSV Fallback");
    assert!(
        admitted
            .iter()
            .any(|entry| !entry.is_hardware && entry.backend == CodecBackendKind::OpenH264Software),
        "OpenH264 软件兜底必须始终保留"
    );
}
