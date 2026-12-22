//! Shared encoder candidate policy regression tests: verifies the Issue #27 candidate order,
//! resource release, cancellation and negotiation reasons.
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

/// Test encoder: records the selected config and profile hint, and simulates outputting H.264/HEVC
/// frames on demand.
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

/// When HEVC hardware is unavailable, H.264 hardware is tried in order, and after success OpenH264
/// must not be touched.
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

/// When both hardware encode paths fail it lands on the OpenH264 software fallback and produces
/// usable packets, with the effective format forced to 4:2:0 8-bit.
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

/// After an HEVC 4:4:4/HDR advanced config fails it first retries the same standard's baseline,
/// then falls back across codecs, correcting the effective color.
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

/// After HEVC Main10 fails it switches to the HEVC 8-bit baseline, with an effective bit depth of
/// Bit8 and the HDR flag cleared.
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

/// When AV1 has no usable backend yet it falls back directly to H.264 mutually supported by both
/// sides, without a terminal failure.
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

/// With the hardware guard off, neither candidate planning nor selection may call any hardware
/// construction path.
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

/// When the peer only supports constrained baseline, every H.264 candidate carries the
/// ConstrainedBaseline profile hint.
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

/// When the peer has no H.264 at all, the capability intersection must not be quietly violated, and
/// a controlled error must be returned after a limited number of attempts.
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

/// When a candidate returns an encoder not matching the policy it must be dropped and released
/// first, before trying the next candidate, to respect the single hardware session limit.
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

/// When every candidate is exhausted it tries only a limited number of times and returns one
/// actionable error containing the request information.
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
    assert!(err.to_string().contains("tried 3 candidates"));
    assert_eq!(attempts.lock().unwrap().len(), 3);
}

/// After startup is cancelled, no resources may be requested for any remaining candidate.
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

/// When the authoritative effective format is written into the negotiation, startup degradation and
/// runtime recovery each append only one recommended user-facing hint, deduplicated.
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
        vec!["Hardware encoding is temporarily unavailable; switched to H.264 software encoding automatically.".to_owned()]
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
        vec!["Video encoding recovered automatically; now using H.264.".to_owned()]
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

/// The planning view must keep the strict order of requested format -> same-standard baseline ->
/// H.264 hardware -> OpenH264.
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
