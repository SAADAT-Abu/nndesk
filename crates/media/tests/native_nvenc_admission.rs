//! Regression tests for the parent process native NVENC admission snapshot, reprobe replacement and
//! MF fallback.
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

/// Restores the native NVENC admission default state automatically when the test ends, avoiding
/// cross-case pollution.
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

/// A codec standard that is not admitted must skip native NVENC construction entirely, without
/// waking the matching driver.
#[test]
fn unsupported_native_codec_skips_nvenc_creation() {
    let _lock = ADMISSION_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = AdmissionResetOnDrop;
    clear_admitted_native_nvenc_codecs();

    // The report only admits H264 native NVENC, with HEVC explicitly not admitted.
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

/// Every authoritative reprobe report must fully replace the parent process admission set, without
/// keeping codec standards left over from the old report.
#[test]
fn reprobe_replaces_native_admission() {
    let _lock = ADMISSION_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _reset = AdmissionResetOnDrop;
    clear_admitted_native_nvenc_codecs();

    // Before an authoritative probe, everything is allowed by default, compatible with standalone
    // callers and existing behavior.
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::Hevc));

    update_admitted_native_nvenc_codecs_from_report(&report_with_native_codecs(&[
        VideoCodecKind::H264,
    ]));
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(!is_native_nvenc_admitted_for(VideoCodecKind::Hevc));

    // After a reprobe admits only HEVC: the old H264 admission must be invalidated immediately.
    update_admitted_native_nvenc_codecs_from_report(&report_with_native_codecs(&[
        VideoCodecKind::Hevc,
    ]));
    assert!(!is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::Hevc));

    // A software fallback report must clear every native NVENC admission.
    update_admitted_native_nvenc_codecs_from_report(&software_only_codec_probe_report());
    assert!(!is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(!is_native_nvenc_admitted_for(VideoCodecKind::Hevc));

    clear_admitted_native_nvenc_codecs();
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::H264));
    assert!(is_native_nvenc_admitted_for(VideoCodecKind::Hevc));
}

/// M6 regression: when admission is refused it must short circuit before loading the NVENC DLL and
/// constructing the encoder, with zero calls to both.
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

    // An admitted codec standard still has to pass the DLL availability check, and construction is
    // likewise skipped when the DLL is unavailable.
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

/// After native NVENC admission fails or fails at runtime, the MF hardware and OpenH264 software
/// fallback paths stay fully available.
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
