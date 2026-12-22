//! Regression tests for the runtime encoder persistent failure recovery policy and recovery request
//! advancement.
#![cfg(feature = "desktop")]
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint, VideoEncoder,
    },
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::{
    CodecBackendKind, ENCODER_RECOVERY_MIN_INTERVAL, ENCODER_RUNTIME_FAILURE_THRESHOLD,
    EffectiveVideoFormat, EncoderBackendChoice, EncoderCandidate, EncoderFailureKind,
    EncoderFailureTracker, EncoderSelectionOverride, EncoderSelectionRequest, select_encoder,
    set_hardware_codec_user_enabled,
};

static GUARD_LOCK: Mutex<()> = Mutex::new(());

struct FakeEncoder {
    codec: VideoCodecKind,
    hardware: bool,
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

    fn request_keyframe(&mut self) {}

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        out.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        Ok(EncodedPacketMeta {
            is_keyframe: true,
            encode_time_us: 5,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

fn config() -> EncoderConfig {
    EncoderConfig {
        width: 1280,
        height: 720,
        target_fps: 60,
        bitrate_kbps: 8_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    }
}

fn h264_hw_encoder(candidate: &EncoderCandidate) -> (CodecBackendKind, Box<dyn VideoEncoder>) {
    (
        CodecBackendKind::MfNvenc,
        Box::new(FakeEncoder {
            codec: candidate.codec,
            hardware: true,
        }),
    )
}

/// Transient single/double frame failures below the threshold must not trigger recovery, and a
/// later success clears the consecutive failure count immediately.
#[test]
fn transient_encode_failure_recovers_without_codec_change() {
    let mut tracker = EncoderFailureTracker::new();
    let now = Instant::now();
    assert!(
        tracker
            .on_encode_failure(VideoCodecKind::Hevc, now)
            .is_none()
    );
    assert!(
        tracker
            .on_encode_failure(VideoCodecKind::Hevc, now)
            .is_none()
    );
    tracker.on_encode_success();
    assert!(
        tracker
            .on_encode_failure(VideoCodecKind::Hevc, now)
            .is_none()
    );
    assert!(
        tracker
            .on_encode_failure(VideoCodecKind::Hevc, now)
            .is_none()
    );
}

/// After consecutive failures reach the threshold one recoverable fault is reported, suppressing
/// repeated broadcasts within the throttle interval.
#[test]
fn persistent_hevc_failure_advances_to_h264() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let mut tracker = EncoderFailureTracker::new();
    let now = Instant::now();
    let mut emitted = None;
    for _ in 0..ENCODER_RUNTIME_FAILURE_THRESHOLD {
        emitted = tracker.on_encode_failure(VideoCodecKind::Hevc, now);
    }
    let failure = emitted.expect("threshold must emit recovery event");
    assert_eq!(failure.codec, VideoCodecKind::Hevc);
    assert_eq!(
        failure.consecutive_failures,
        ENCODER_RUNTIME_FAILURE_THRESHOLD
    );
    assert_eq!(failure.kind, EncoderFailureKind::EncodeFailed);
    for _ in 0..ENCODER_RUNTIME_FAILURE_THRESHOLD {
        assert!(
            tracker
                .on_encode_failure(VideoCodecKind::Hevc, now + Duration::from_millis(200))
                .is_none(),
            "节流窗口内不得重复触发硬件重建"
        );
    }
    let throttled = now + ENCODER_RECOVERY_MIN_INTERVAL + Duration::from_millis(1);
    let retried = tracker
        .on_encode_failure(VideoCodecKind::Hevc, throttled)
        .expect("节流间隔后可再次上报恢复");
    assert!(retried.consecutive_failures >= ENCODER_RUNTIME_FAILURE_THRESHOLD);

    let current = EffectiveVideoFormat {
        codec: VideoCodecKind::Hevc,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        hw_accelerated: true,
        fallback_reason: None,
    };
    let request = EncoderSelectionRequest::for_recovery(
        current,
        config(),
        true,
        vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
        H264ProfileHint::High,
    );
    let attempts = Arc::new(Mutex::new(Vec::<String>::new()));
    let attempts_ctor = Arc::clone(&attempts);
    let ctor: EncoderSelectionOverride = Arc::new(move |candidate| {
        attempts_ctor
            .lock()
            .unwrap()
            .push(format!("{:?}/{:?}", candidate.codec, candidate.backend));
        if candidate.codec == VideoCodecKind::Hevc {
            return Err(AppError::Media("recovered from HEVC".to_owned()));
        }
        assert_eq!(candidate.backend, EncoderBackendChoice::Hardware);
        Ok(h264_hw_encoder(candidate))
    });
    let selected = select_encoder(&request, Some(&ctor), None)
        .expect("recovery must advance from HEVC hardware to H.264 hardware");
    assert_eq!(selected.effective.codec, VideoCodecKind::H264);
    assert!(selected.effective.hw_accelerated);
    assert!(
        attempts
            .lock()
            .unwrap()
            .iter()
            .all(|label| !label.starts_with("Hevc/")),
        "resume_after 必须跳过刚刚失败的 HEVC 候选"
    );
}

/// After the current H.264 hardware fails, the recovery request jumps to the OpenH264 software
/// fallback while keeping the user's hardware preference unchanged.
#[test]
fn failed_hardware_reset_advances_to_software() {
    let _guard = GUARD_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    set_hardware_codec_user_enabled(true);
    let current = EffectiveVideoFormat {
        codec: VideoCodecKind::H264,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        hw_accelerated: true,
        fallback_reason: None,
    };
    let request = EncoderSelectionRequest::for_recovery(
        current,
        config(),
        true,
        vec![VideoCodecKind::H264],
        H264ProfileHint::ConstrainedBaseline,
    );
    let ctor: EncoderSelectionOverride = Arc::new(|candidate| {
        assert_eq!(candidate.backend, EncoderBackendChoice::OpenH264Software);
        assert_eq!(candidate.profile_hint, H264ProfileHint::ConstrainedBaseline);
        Ok((
            CodecBackendKind::OpenH264Software,
            Box::new(FakeEncoder {
                codec: candidate.codec,
                hardware: false,
            }) as Box<dyn VideoEncoder>,
        ))
    });
    let selected = select_encoder(&request, Some(&ctor), None).expect("software recovery");
    assert_eq!(selected.effective.codec, VideoCodecKind::H264);
    assert!(!selected.effective.hw_accelerated);
    assert!(request.prefer_hardware, "运行期降级不得篡改用户硬件偏好");
}

/// A hot reconfiguration failure requests recovery immediately without waiting for 3 consecutive
/// frames, classified as ReconfigureFailed.
#[test]
fn failed_reconfigure_requests_recovery() {
    let mut tracker = EncoderFailureTracker::new();
    let now = Instant::now();
    let event = tracker
        .on_reconfigure_failure(VideoCodecKind::H264, now)
        .expect("reconfigure failure must request recovery immediately");
    assert_eq!(event.kind, EncoderFailureKind::ReconfigureFailed);
    assert_eq!(event.consecutive_failures, 1);
    assert!(
        tracker
            .on_reconfigure_failure(VideoCodecKind::H264, now + Duration::from_millis(10))
            .is_none(),
        "立即连续重配失败仍需遵守节流"
    );
}
