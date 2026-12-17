//! 共享编码器候选策略回归测试：验证 Issue #27 的候选顺序、资源释放、取消与协商原因。
#![cfg(feature = "desktop")]
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint, PixelFormat, VideoEncoder,
    },
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::{
    CodecBackendKind, EncoderBackendChoice, EncoderCandidate, EncoderSelectionOverride,
    EncoderSelectionRequest, describe_fallback_reason, plan_encoder_candidates, select_encoder,
    set_hardware_codec_user_enabled,
};

static GUARD_LOCK: Mutex<()> = Mutex::new(());

/// 测试用编码器：记录被选配置与档次提示，并按需模拟可输出的 H.264/HEVC 帧。
struct FakeEncoder {
    codec: VideoCodecKind,
    hardware: bool,
    profile_hint: H264ProfileHint,
    config: EncoderConfig,
}

impl FakeEncoder {
    fn new(candidate: &EncoderCandidate, hardware: bool) -> Self {
        Self {
            codec: candidate.codec,
            hardware,
            profile_hint: candidate.profile_hint,
            config: candidate.config.clone(),
        }
    }
}

impl VideoEncoder for FakeEncoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        self.hardware
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.config = cfg.clone();
        Ok(())
    }

    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        self.profile_hint = hint;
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
            encode_time_us: 12,
            is_hdr10: self.codec != VideoCodecKind::H264
                && self.config.color_depth == ColorDepth::Bit10,
            is_chroma_444: self.codec != VideoCodecKind::H264
                && self.config.chroma == ChromaSubsampling::Yuv444,
        })
    }
}

fn base_config(chroma: ChromaSubsampling, depth: ColorDepth) -> EncoderConfig {
    EncoderConfig {
        width: 1920,
        height: 1080,
        target_fps: 60,
        bitrate_kbps: 8_000,
        chroma,
        color_depth: depth,
        intra_refresh: false,
    }
}

fn request(
    codec: VideoCodecKind,
    config: EncoderConfig,
    peer_supported: Vec<VideoCodecKind>,
    hint: H264ProfileHint,
) -> EncoderSelectionRequest {
    EncoderSelectionRequest::new(codec, config, true, peer_supported, hint)
}

fn candidate_label(candidate: &EncoderCandidate) -> String {
    let backend = match candidate.backend {
        EncoderBackendChoice::Hardware => "HW",
        EncoderBackendChoice::OpenH264Software => "SW",
    };
    format!("{:?}/{backend}", candidate.codec)
}

fn recording_override(
    handler: impl Fn(&EncoderCandidate) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError>
    + Send
    + Sync
    + 'static,
) -> (EncoderSelectionOverride, Arc<Mutex<Vec<String>>>) {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let attempts_for_ctor = Arc::clone(&attempts);
    let ctor = Arc::new(move |candidate: &EncoderCandidate| {
        attempts_for_ctor
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(candidate_label(candidate));
        handler(candidate)
    });
    (ctor, attempts)
}

fn dummy_frame() -> CapturedFrame {
    CapturedFrame {
        display_id: 0,
        width: 64,
        height: 64,
        stride: 256,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 0,
        dirty_rects: Vec::new(),
        data: vec![0; 64 * 64 * 4],
        cursor: None,
    }
}

/// HEVC 硬件不可用时按顺序尝试 H.264 硬件，成功后不得再触碰 OpenH264。
#[test]
fn hevc_init_failure_falls_back_to_h264_hardware() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let (ctor, attempts) = recording_override(|candidate| {
        if candidate.codec == VideoCodecKind::Hevc {
            return Err(AppError::Media("fake HEVC init failure".to_owned()));
        }
        assert_eq!(candidate.backend, EncoderBackendChoice::Hardware);
        Ok((
            CodecBackendKind::MfNvenc,
            Box::new(FakeEncoder::new(candidate, true)) as Box<dyn VideoEncoder>,
        ))
    });
    let selected = select_encoder(
        &request(
            VideoCodecKind::Hevc,
            base_config(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
            vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
            H264ProfileHint::High,
        ),
        Some(&ctor),
        None,
    )
    .expect("HEVC failure must fall back to H.264 hardware");
    assert_eq!(selected.effective.codec, VideoCodecKind::H264);
    assert!(selected.effective.hw_accelerated);
    assert_eq!(attempts.lock().unwrap().as_slice(), ["Hevc/HW", "H264/HW"]);
}

/// 两路硬件编码均失败时落到 OpenH264 软件兜底并产出可用包，且有效格式强制 4:2:0 8-bit。
#[test]
fn hevc_and_h264_hardware_failure_falls_back_to_openh264() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let (ctor, attempts) = recording_override(|candidate| match candidate.backend {
        EncoderBackendChoice::Hardware => {
            Err(AppError::Media("fake hardware exhaustion".to_owned()))
        }
        EncoderBackendChoice::OpenH264Software => Ok((
            CodecBackendKind::OpenH264Software,
            Box::new(FakeEncoder::new(candidate, false)) as Box<dyn VideoEncoder>,
        )),
    });
    let mut selected = select_encoder(
        &request(
            VideoCodecKind::Hevc,
            base_config(ChromaSubsampling::Yuv444, ColorDepth::Bit10),
            vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
            H264ProfileHint::ConstrainedBaseline,
        ),
        Some(&ctor),
        None,
    )
    .expect("software H.264 fallback must succeed");
    assert_eq!(selected.effective.codec, VideoCodecKind::H264);
    assert!(!selected.effective.hw_accelerated);
    assert_eq!(selected.effective.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(selected.effective.color_depth, ColorDepth::Bit8);
    assert_eq!(selected.profile_hint, H264ProfileHint::ConstrainedBaseline);
    let labels = attempts.lock().unwrap().clone();
    assert_eq!(
        labels,
        ["Hevc/HW", "Hevc/HW", "H264/HW", "H264/SW"],
        "候选应按 HEVC 高级/基线 → H.264 硬件 → OpenH264 顺序尝试"
    );
    let mut out = Vec::new();
    let meta = selected
        .encoder
        .encode(&dummy_frame(), &mut out)
        .expect("fake software encoder must produce output");
    assert!(meta.is_keyframe);
    assert!(!meta.is_hdr10 && !meta.is_chroma_444);
    assert_eq!(out, vec![0, 0, 0, 1, 0x65]);
}

/// HEVC 4:4:4/HDR 高级配置失败后先重试同标准基线，再做跨编码回退，并修正有效色彩。
#[test]
fn hevc_444_failure_retries_hevc_420_before_h264() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let (ctor, attempts) = recording_override(|candidate| {
        if candidate.codec == VideoCodecKind::Hevc
            && candidate.config.chroma == ChromaSubsampling::Yuv444
        {
            return Err(AppError::Media("advanced HEVC unsupported".to_owned()));
        }
        Ok((
            CodecBackendKind::MfNvenc,
            Box::new(FakeEncoder::new(candidate, true)) as Box<dyn VideoEncoder>,
        ))
    });
    let selected = select_encoder(
        &request(
            VideoCodecKind::Hevc,
            base_config(ChromaSubsampling::Yuv444, ColorDepth::Bit10),
            vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
            H264ProfileHint::High,
        ),
        Some(&ctor),
        None,
    )
    .expect("baseline HEVC should win over H.264 fallback");
    assert_eq!(selected.effective.codec, VideoCodecKind::Hevc);
    assert_eq!(selected.effective.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(selected.effective.color_depth, ColorDepth::Bit8);
    assert_eq!(
        selected.effective.fallback_reason,
        Some(nndesk_media::EncoderFallbackReason::FormatUnavailable)
    );
    assert_eq!(attempts.lock().unwrap().as_slice(), ["Hevc/HW", "Hevc/HW"]);
    let reason = describe_fallback_reason(
        VideoCodecKind::Hevc,
        ChromaSubsampling::Yuv444,
        ColorDepth::Bit10,
        &selected.effective,
    )
    .expect("format downgrade must produce a user-readable reason");
    assert!(reason.contains("4:2:0 8-bit"));
}

/// HEVC Main10 失败后切换到 HEVC 8-bit 基线，有效位深为 Bit8 且 HDR 标志清除。
#[test]
fn hevc_main10_failure_clears_hdr_and_depth() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let (ctor, _attempts) = recording_override(|candidate| {
        if candidate.codec == VideoCodecKind::Hevc
            && candidate.config.color_depth == ColorDepth::Bit10
        {
            return Err(AppError::Media("P010 unsupported".to_owned()));
        }
        Ok((
            CodecBackendKind::MfNvenc,
            Box::new(FakeEncoder::new(candidate, true)) as Box<dyn VideoEncoder>,
        ))
    });
    let mut selected = select_encoder(
        &request(
            VideoCodecKind::Hevc,
            base_config(ChromaSubsampling::Yuv420, ColorDepth::Bit10),
            vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
            H264ProfileHint::High,
        ),
        Some(&ctor),
        None,
    )
    .expect("HEVC baseline should be selected");
    assert_eq!(selected.effective.codec, VideoCodecKind::Hevc);
    assert_eq!(selected.effective.color_depth, ColorDepth::Bit8);
    assert_eq!(selected.config.color_depth, ColorDepth::Bit8);
    let mut out = Vec::new();
    let meta = selected.encoder.encode(&dummy_frame(), &mut out).unwrap();
    assert!(!meta.is_hdr10);
}

/// AV1 尚无可用后端时直接回退到双方互认的 H.264，不产生终端失败。
#[test]
fn unsupported_av1_falls_back_to_mutually_supported_h264() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let (ctor, attempts) = recording_override(|candidate| {
        assert_eq!(candidate.codec, VideoCodecKind::H264);
        Ok((
            CodecBackendKind::MfNvenc,
            Box::new(FakeEncoder::new(candidate, true)) as Box<dyn VideoEncoder>,
        ))
    });
    let selected = select_encoder(
        &request(
            VideoCodecKind::Av1,
            base_config(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
            vec![
                VideoCodecKind::Av1,
                VideoCodecKind::Hevc,
                VideoCodecKind::H264,
            ],
            H264ProfileHint::High,
        ),
        Some(&ctor),
        None,
    )
    .expect("AV1 must fall back to H.264");
    assert_eq!(selected.effective.codec, VideoCodecKind::H264);
    assert_eq!(attempts.lock().unwrap().as_slice(), ["H264/HW"]);
}

/// 硬件守护关闭时候选规划与选择都绝不能调用任何硬件构造路径。
#[test]
fn hardware_guard_skips_every_hardware_constructor() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(false);
    let request = request(
        VideoCodecKind::Hevc,
        base_config(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
        vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        H264ProfileHint::High,
    );
    let planned = plan_encoder_candidates(&request);
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0].codec, VideoCodecKind::H264);
    assert_eq!(planned[0].backend, EncoderBackendChoice::OpenH264Software);
    let (ctor, attempts) = recording_override(|candidate| {
        assert_eq!(candidate.backend, EncoderBackendChoice::OpenH264Software);
        Ok((
            CodecBackendKind::OpenH264Software,
            Box::new(FakeEncoder::new(candidate, false)) as Box<dyn VideoEncoder>,
        ))
    });
    let selected = select_encoder(&request, Some(&ctor), None).expect("software fallback");
    assert_eq!(attempts.lock().unwrap().as_slice(), ["H264/SW"]);
    assert_eq!(selected.effective.codec, VideoCodecKind::H264);
    set_hardware_codec_user_enabled(true);
}

/// 对端仅支持受限基线时，每个 H.264 候选都携带 ConstrainedBaseline 档次提示。
#[test]
fn fallback_respects_peer_constrained_baseline() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let request = request(
        VideoCodecKind::Hevc,
        base_config(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
        vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        H264ProfileHint::ConstrainedBaseline,
    );
    for candidate in plan_encoder_candidates(&request)
        .into_iter()
        .filter(|candidate| candidate.codec == VideoCodecKind::H264)
    {
        assert_eq!(candidate.profile_hint, H264ProfileHint::ConstrainedBaseline);
    }
}

/// 对端完全不含 H.264 时不能悄悄违背能力交集，必须返回有限次尝试后的受控错误。
#[test]
fn fallback_requires_peer_codec_support() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let (ctor, attempts) = recording_override(|_| {
        panic!("peer has no supported codec; no constructor should be attempted")
    });
    let result = select_encoder(
        &request(
            VideoCodecKind::Hevc,
            base_config(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
            vec![VideoCodecKind::Av1],
            H264ProfileHint::High,
        ),
        Some(&ctor),
        None,
    );
    assert!(matches!(result, Err(AppError::Media(_))));
    assert!(attempts.lock().unwrap().is_empty());
}

/// 候选返回的编码器与策略不符时必须先析构释放，再尝试下一候选以遵守单硬件会话上限。
#[test]
fn failed_encoder_released_before_next_candidate() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    struct CountingEncoder {
        inner: FakeEncoder,
        active: Arc<AtomicUsize>,
    }
    impl Drop for CountingEncoder {
        fn drop(&mut self) {
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }
    impl VideoEncoder for CountingEncoder {
        fn kind(&self) -> VideoCodecKind {
            self.inner.kind()
        }
        fn is_hardware(&self) -> bool {
            self.inner.is_hardware()
        }
        fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
            self.inner.reconfigure(cfg)
        }
        fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
            self.inner.set_h264_profile_hint(hint);
        }
        fn request_keyframe(&mut self) {}
        fn encode(
            &mut self,
            frame: &CapturedFrame,
            out: &mut Vec<u8>,
        ) -> Result<EncodedPacketMeta, AppError> {
            self.inner.encode(frame, out)
        }
    }
    let active_ctor = Arc::clone(&active);
    let max_ctor = Arc::clone(&max_active);
    let (ctor, _attempts) = recording_override(move |candidate| {
        let current = active_ctor.fetch_add(1, Ordering::SeqCst) + 1;
        max_ctor.fetch_max(current, Ordering::SeqCst);
        if current > 1 {
            return Err(AppError::Media(
                "hardware session limit exceeded".to_owned(),
            ));
        }
        let inner = FakeEncoder::new(candidate, candidate.codec == VideoCodecKind::H264);
        Ok((
            CodecBackendKind::MfNvenc,
            Box::new(CountingEncoder {
                inner,
                active: Arc::clone(&active_ctor),
            }) as Box<dyn VideoEncoder>,
        ))
    });
    let selected = select_encoder(
        &request(
            VideoCodecKind::Hevc,
            base_config(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
            vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
            H264ProfileHint::High,
        ),
        Some(&ctor),
        None,
    )
    .expect("mismatched first encoder must be dropped before H.264 candidate");
    assert_eq!(selected.effective.codec, VideoCodecKind::H264);
    assert_eq!(max_active.load(Ordering::SeqCst), 1);
    assert_eq!(active.load(Ordering::SeqCst), 1);
}

/// 候选全部耗尽时只尝试有限次并返回一条包含请求信息的可操作错误。
#[test]
fn all_candidates_exhausted_returns_terminal_error() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let (ctor, attempts) =
        recording_override(|_| Err(AppError::Media("constructor failure".to_owned())));
    let result = select_encoder(
        &request(
            VideoCodecKind::Hevc,
            base_config(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
            vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
            H264ProfileHint::High,
        ),
        Some(&ctor),
        None,
    );
    let err = result.err().expect("all candidates must fail");
    assert!(err.to_string().contains("共尝试 3 个候选"));
    assert_eq!(attempts.lock().unwrap().len(), 3);
}

/// 启动已取消后不得再为任何剩余候选申请资源。
#[test]
fn cancelled_start_does_not_attempt_remaining_candidates() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_flag = Arc::clone(&cancelled);
    let (ctor, attempts) = recording_override(move |_| {
        cancel_flag.store(true, Ordering::SeqCst);
        Err(AppError::Media("first candidate failed".to_owned()))
    });
    let result = select_encoder(
        &request(
            VideoCodecKind::Hevc,
            base_config(ChromaSubsampling::Yuv420, ColorDepth::Bit8),
            vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
            H264ProfileHint::High,
        ),
        Some(&ctor),
        Some(&|| cancelled.load(Ordering::SeqCst)),
    );
    assert!(matches!(result, Err(AppError::Cancelled(_))));
    assert_eq!(attempts.lock().unwrap().len(), 1);
}

/// 权威生效格式写入协商时，启动降级与运行期恢复各自只追加一条推荐中文提示并去重。
#[test]
fn effective_format_negotiation_has_one_concise_reason() {
    let base = nndesk_protocol::StreamNegotiation {
        selected_codec: VideoCodecKind::Hevc,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        width: 1920,
        height: 1080,
        target_fps: 60,
        initial_bitrate_kbps: 8_000,
        display_id: 0,
        audio_enabled: false,
        true_opus_enabled: false,
        adjustment_reasons: vec![],
    };
    let effective = nndesk_media::EffectiveVideoFormat {
        codec: VideoCodecKind::H264,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        hw_accelerated: false,
        fallback_reason: Some(nndesk_media::EncoderFallbackReason::RuntimeFailure),
    };
    let startup = nndesk_media::apply_effective_format_to_negotiation(
        &base,
        VideoCodecKind::Hevc,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
        &effective,
        false,
    );
    assert_eq!(startup.selected_codec, VideoCodecKind::H264);
    assert_eq!(
        startup.adjustment_reasons,
        vec!["硬件编码暂不可用，已自动切换至 H.264 软件编码。".to_owned()]
    );
    let recovered = nndesk_media::apply_effective_format_to_negotiation(
        &base,
        VideoCodecKind::Hevc,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
        &effective,
        true,
    );
    assert_eq!(
        recovered.adjustment_reasons,
        vec!["视频编码已自动恢复，当前使用 H.264。".to_owned()]
    );
    let repeated = nndesk_media::apply_effective_format_to_negotiation(
        &recovered,
        VideoCodecKind::Hevc,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
        &effective,
        true,
    );
    assert_eq!(repeated.adjustment_reasons, recovered.adjustment_reasons);
}

/// 规划视图必须保持请求格式 → 同标准基线 → H.264 硬件 → OpenH264 的严格顺序。
#[test]
fn planned_candidates_keep_documented_fallback_order() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let planned = plan_encoder_candidates(&request(
        VideoCodecKind::Hevc,
        base_config(ChromaSubsampling::Yuv444, ColorDepth::Bit10),
        vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        H264ProfileHint::High,
    ));
    assert_eq!(planned.len(), 4);
    assert_eq!(planned[0].codec, VideoCodecKind::Hevc);
    assert_eq!(planned[0].config.chroma, ChromaSubsampling::Yuv444);
    assert_eq!(planned[0].config.color_depth, ColorDepth::Bit10);
    assert_eq!(planned[1].codec, VideoCodecKind::Hevc);
    assert_eq!(planned[1].config.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(planned[1].config.color_depth, ColorDepth::Bit8);
    assert_eq!(planned[2].codec, VideoCodecKind::H264);
    assert_eq!(planned[2].backend, EncoderBackendChoice::Hardware);
    assert_eq!(planned[3].codec, VideoCodecKind::H264);
    assert_eq!(planned[3].backend, EncoderBackendChoice::OpenH264Software);
}
