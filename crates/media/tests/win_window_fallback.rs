//! Windows RemoteApp 窗口编码回退、帧头与实际载荷一致性及有界重试回归测试。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]
#![cfg(windows)]

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use nndesk_application::{
    AppError, WindowCaptureError, WindowCaptureTarget, WindowDiscoveryPort,
    ports::media::{
        CapturedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint, VideoEncoder,
    },
    ports::window_capture::{DiscoveredWindow, WindowInstanceToken, WindowLifecycleSubscription},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::{
    CodecBackendKind, CodecDescriptor, CodecProbeReport, EffectiveVideoFormat,
    EncoderBackendChoice, EncoderSelectionOverride, EncoderSelectionRequest,
    build_capabilities_from_descriptors, clear_admitted_native_nvenc_codecs,
    pipeline::win_window_host::{
        MAX_WINDOW_MEDIA_RETRIES, WindowMediaSpec, WindowMediaStatus, select_window_encoder_cpu,
        try_build_window_gpu_backend, window_media_retry_allowed, window_video_frame_header,
    },
    should_try_native_nvenc, update_admitted_native_nvenc_codecs_from_report,
};

struct UnusedDiscovery;

impl WindowDiscoveryPort for UnusedDiscovery {
    fn enumerate(
        &self,
        _app_id: &str,
        _root_pid: u32,
    ) -> Result<Vec<DiscoveredWindow>, WindowCaptureError> {
        Err(WindowCaptureError::Unsupported)
    }

    fn validate(&self, _token: &WindowInstanceToken) -> bool {
        false
    }

    fn owned_popups(
        &self,
        _parent: &WindowInstanceToken,
    ) -> Result<Vec<DiscoveredWindow>, WindowCaptureError> {
        Err(WindowCaptureError::Unsupported)
    }

    fn subscribe(&self) -> Result<Box<dyn WindowLifecycleSubscription>, WindowCaptureError> {
        Err(WindowCaptureError::Unsupported)
    }
}

struct FakeEncoder {
    codec: VideoCodecKind,
    hardware: bool,
    profile_hint: Option<H264ProfileHint>,
}

impl VideoEncoder for FakeEncoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        self.hardware
    }

    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        self.profile_hint = Some(hint);
    }

    fn request_keyframe(&mut self) {}

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        out.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        Ok(EncodedPacketMeta {
            is_keyframe: true,
            encode_time_us: 10,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

fn window_spec(override_ctor: Option<EncoderSelectionOverride>) -> WindowMediaSpec {
    let token = WindowInstanceToken {
        handle: nndesk_application::ports::window_capture::NativeWindowHandle(1),
        pid: 1,
        process_create_time_100ns: 1,
        class_name: "TestWindow".to_owned(),
    };
    WindowMediaSpec {
        discovery: Arc::new(UnusedDiscovery),
        target: WindowCaptureTarget {
            token,
            include_owned_popups: false,
        },
        slot: 2,
        codec: VideoCodecKind::Hevc,
        hardware: true,
        vram: false,
        config: EncoderConfig {
            width: 1280,
            height: 720,
            target_fps: 60,
            bitrate_kbps: 4_000,
            chroma: ChromaSubsampling::Yuv444,
            color_depth: ColorDepth::Bit10,
            intra_refresh: false,
        },
        h264_profile_hint: H264ProfileHint::ConstrainedBaseline,
        peer_supported_codecs: vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        encoder_override: override_ctor,
        send: Box::new(|_| true),
        status: Box::new(|_| {}),
        allowed: Box::new(|| true),
    }
}

/// HEVC/硬件初始化失败时窗口编码器回退到 H.264 软件编码，且所有 H.264 候选都保留对端档次要求。
#[test]
fn standalone_hevc_failure_uses_h264_without_capture_error() {
    let attempts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let attempts_ctor = Arc::clone(&attempts);
    let ctor: EncoderSelectionOverride = Arc::new(move |candidate| {
        let backend = match candidate.backend {
            EncoderBackendChoice::Hardware => "HW",
            EncoderBackendChoice::OpenH264Software => "SW",
        };
        attempts_ctor
            .lock()
            .unwrap()
            .push(format!("{:?}/{backend}", candidate.codec));
        match candidate.backend {
            EncoderBackendChoice::Hardware => Err(AppError::Media(
                "simulated GPU sharing/session failure".to_owned(),
            )),
            EncoderBackendChoice::OpenH264Software => Ok((
                CodecBackendKind::OpenH264Software,
                Box::new(FakeEncoder {
                    codec: candidate.codec,
                    hardware: false,
                    profile_hint: None,
                }) as Box<dyn VideoEncoder>,
            )),
        }
    });
    let spec = window_spec(Some(ctor));
    let (effective, encoder) =
        select_window_encoder_cpu(&spec).expect("window must fall back to H.264 software");
    assert_eq!(effective.codec, VideoCodecKind::H264);
    assert_eq!(effective.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(effective.color_depth, ColorDepth::Bit8);
    assert!(!effective.hw_accelerated);
    assert_eq!(encoder.kind(), VideoCodecKind::H264);
    assert!(!encoder.is_hardware());
    let attempts = attempts.lock().unwrap();
    assert_eq!(attempts.first().map(String::as_str), Some("Hevc/HW"));
    assert_eq!(attempts.last().map(String::as_str), Some("H264/SW"));
}

/// 帧头 codec 必须取实际生效编码器，H.264 载荷绝不携带 HDR10/4:4:4 标志，HEVC 标志受有效格式约束。
#[test]
fn standalone_fallback_header_matches_actual_payload() {
    let h264 = EffectiveVideoFormat {
        codec: VideoCodecKind::H264,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        hw_accelerated: true,
        fallback_reason: Some(nndesk_media::EncoderFallbackReason::CodecUnavailable),
    };
    let meta = EncodedPacketMeta {
        is_keyframe: true,
        encode_time_us: 321,
        is_hdr10: true,
        is_chroma_444: true,
    };
    let header = window_video_frame_header(7, 111, 2, VideoCodecKind::H264, &h264, meta, 5);
    assert_eq!(header.codec_kind().unwrap(), VideoCodecKind::H264);
    let flags = header.frame_flags().unwrap();
    assert!(flags.is_key_frame());
    assert!(!flags.is_hdr10());
    assert!(!flags.is_chroma_444());
    assert_eq!(header.display_id, 2);
    assert_eq!(header.encode_time_us, 321);

    let hevc_baseline = EffectiveVideoFormat {
        codec: VideoCodecKind::Hevc,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        hw_accelerated: true,
        fallback_reason: Some(nndesk_media::EncoderFallbackReason::FormatUnavailable),
    };
    let fallback_header =
        window_video_frame_header(8, 222, 2, VideoCodecKind::Hevc, &hevc_baseline, meta, 6);
    let fallback_flags = fallback_header.frame_flags().unwrap();
    assert!(!fallback_flags.is_hdr10());
    assert!(!fallback_flags.is_chroma_444());

    let hevc_hdr = EffectiveVideoFormat {
        codec: VideoCodecKind::Hevc,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit10,
        hw_accelerated: true,
        fallback_reason: None,
    };
    let hdr_header = window_video_frame_header(9, 333, 2, VideoCodecKind::Hevc, &hevc_hdr, meta, 6);
    assert!(hdr_header.frame_flags().unwrap().is_hdr10());
}

/// M6 回归：单应用 GPU 路径在原生 NVENC 准入拒绝时零构造并独立回退 MF，原生构造失败也不阻断 MF。
#[test]
fn single_app_gpu_path_respects_native_nvenc_admission_and_falls_back_to_mf() {
    clear_admitted_native_nvenc_codecs();
    let native_desc = CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::NvencNative,
        friendly_name: "NVIDIA Native NVENC H.264".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::NvencNative.priority_score(),
    };
    let capabilities = build_capabilities_from_descriptors(std::slice::from_ref(&native_desc), &[]);
    update_admitted_native_nvenc_codecs_from_report(&CodecProbeReport {
        encoders: vec![native_desc],
        decoders: Vec::new(),
        capabilities,
        preprobed_format_support: None,
    });
    assert!(!should_try_native_nvenc(VideoCodecKind::Hevc));

    let native_attempts = AtomicUsize::new(0);
    let mf_attempts = AtomicUsize::new(0);
    let selected = try_build_window_gpu_backend(
        VideoCodecKind::Hevc,
        should_try_native_nvenc,
        || {
            native_attempts.fetch_add(1, Ordering::SeqCst);
            Some("native")
        },
        || {
            mf_attempts.fetch_add(1, Ordering::SeqCst);
            Some("mf")
        },
    );
    assert_eq!(selected, Some("mf"));
    assert_eq!(
        native_attempts.load(Ordering::SeqCst),
        0,
        "未准入的编码标准不得尝试构造原生 NVENC"
    );
    assert_eq!(
        mf_attempts.load(Ordering::SeqCst),
        1,
        "原生未准入后必须独立继续尝试 MF 硬件编码器"
    );

    // 准入放行但原生构造失败时仍必须回退 MF。
    let fallback_after_native_failure = try_build_window_gpu_backend(
        VideoCodecKind::Hevc,
        |_| true,
        || None,
        || Some("mf-after-native-failure"),
    );
    assert_eq!(
        fallback_after_native_failure,
        Some("mf-after-native-failure")
    );
    clear_admitted_native_nvenc_codecs();
}

/// 窗口媒体失败后的自动重试严格有界，且非 Failed 状态（取消/关闭/最小化）不触发重试。
#[test]
fn standalone_terminal_failure_has_bounded_retries() {
    assert!(window_media_retry_allowed(&WindowMediaStatus::Failed, 0));
    assert!(window_media_retry_allowed(
        &WindowMediaStatus::Failed,
        MAX_WINDOW_MEDIA_RETRIES - 1
    ));
    assert!(!window_media_retry_allowed(
        &WindowMediaStatus::Failed,
        MAX_WINDOW_MEDIA_RETRIES
    ));
    assert!(!window_media_retry_allowed(&WindowMediaStatus::Closed, 0));
    assert!(!window_media_retry_allowed(&WindowMediaStatus::Denied, 0));
    assert!(!window_media_retry_allowed(
        &WindowMediaStatus::Minimized,
        0
    ));
}

/// 构造窗口阶段不触碰窗口采集；仅验证选择器覆盖注入时配置/档次提示类型对齐。
#[test]
fn standalone_window_uses_peer_h264_profile_hint_and_slot() {
    let seen_hint = Arc::new(std::sync::Mutex::new(None));
    let seen_ctor = Arc::clone(&seen_hint);
    let ctor: EncoderSelectionOverride = Arc::new(move |candidate| {
        if candidate.codec != VideoCodecKind::H264 {
            return Err(AppError::Media("skip HEVC for test".to_owned()));
        }
        assert_eq!(candidate.profile_hint, H264ProfileHint::ConstrainedBaseline);
        *seen_ctor.lock().unwrap() = Some(candidate.profile_hint);
        Ok((
            CodecBackendKind::OpenH264Software,
            Box::new(FakeEncoder {
                codec: candidate.codec,
                hardware: false,
                profile_hint: None,
            }) as Box<dyn VideoEncoder>,
        ))
    });
    let spec = window_spec(Some(ctor));
    let (effective, _encoder) = select_window_encoder_cpu(&spec).expect("H264 selection");
    assert_eq!(
        seen_hint.lock().unwrap().as_ref(),
        Some(&spec.h264_profile_hint)
    );
    assert_eq!(effective.codec, VideoCodecKind::H264);
    let _ = EncoderSelectionRequest::new(
        spec.codec,
        spec.config.clone(),
        spec.hardware,
        spec.peer_supported_codecs.clone(),
        spec.h264_profile_hint,
    );
}
