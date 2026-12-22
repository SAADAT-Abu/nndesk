//! Single-stream video encoder candidate strategy and authoritative effective format state machine.
//!
//! Design:
//! - `EncoderFactory::create` used to only fall back between backends of the same codec, so an
//!   HEVC/AV1 initialization failure disconnected the session directly;
//! - the negotiated config is not the same as a successfully set up encode pipeline, so the upper
//!   layer must use the `EffectiveVideoFormat` returned by this module as
//!   the single source of truth for negotiation, telemetry, frame headers and recovery decisions;
//! - the candidate chain distinguishes hardware from OpenH264 software encoding explicitly, so an
//!   implicit second attempt inside the factory cannot break the fallback order or occupy a
//!   hardware session twice.
//!
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, H264ProfileHint, VideoEncoder},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};

use crate::codec::{CodecBackendKind, EncoderFactory};

/// Classification of encoder degradation/recovery reasons; it must be classified where the failure
/// happens, and the upper layer must never parse localized error strings.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum EncoderFallbackReason {
    /// A high-fidelity format within the same codec is unavailable (such as HEVC 4:4:4 / 10-bit
    /// degrading to 4:2:0 8-bit).
    FormatUnavailable,
    /// The requested codec is unavailable locally or on the peer (such as HEVC / AV1 being
    /// unavailable).
    CodecUnavailable,
    /// Hardware encoder initialization failed or the resource cannot currently be allocated.
    HardwareUnavailable,
    /// Persistent runtime encode failures triggered recovery.
    RuntimeFailure,
}

impl EncoderFallbackReason {
    /// Returns a fixed English label for structured logs, so log parsing does not depend on Chinese
    /// text.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FormatUnavailable => "format_unavailable",
            Self::CodecUnavailable => "codec_unavailable",
            Self::HardwareUnavailable => "hardware_unavailable",
            Self::RuntimeFailure => "runtime_failure",
        }
    }
}

/// The encode and color format currently in effect for a single video stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EffectiveVideoFormat {
    pub codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub hw_accelerated: bool,
    pub fallback_reason: Option<EncoderFallbackReason>,
}

impl EffectiveVideoFormat {
    /// Derives a conservative effective format from the codec and config; H.264 is forced to 4:2:0
    /// 8-bit by product policy.
    pub fn baseline_for(codec: VideoCodecKind, config: &EncoderConfig) -> Self {
        if codec == VideoCodecKind::H264 {
            Self {
                codec,
                chroma: ChromaSubsampling::Yuv420,
                color_depth: ColorDepth::Bit8,
                hw_accelerated: false,
                fallback_reason: None,
            }
        } else {
            Self {
                codec,
                chroma: config.chroma,
                color_depth: config.color_depth,
                hw_accelerated: false,
                fallback_reason: None,
            }
        }
    }
}

/// Which kind of backend constructs the candidate, so hardware and software attempts are never
/// confused.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum EncoderBackendChoice {
    Hardware,
    OpenH264Software,
}

/// A single legal encoder candidate: dimensions/pixel format already normalized, carrying an H.264
/// profile hint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderCandidate {
    pub codec: VideoCodecKind,
    pub config: EncoderConfig,
    pub backend: EncoderBackendChoice,
    pub profile_hint: H264ProfileHint,
}

/// Single-stream encoder selection request.
#[derive(Clone, Debug)]
pub struct EncoderSelectionRequest {
    pub codec: VideoCodecKind,
    pub config: EncoderConfig,
    pub prefer_hardware: bool,
    pub peer_supported_codecs: Vec<VideoCodecKind>,
    pub h264_profile_hint: H264ProfileHint,
    /// During runtime recovery the currently effective candidate and those before it are skipped,
    /// so the hardware path that just failed is not chosen again.
    pub resume_after: Option<EffectiveVideoFormat>,
}

impl EncoderSelectionRequest {
    /// Builds an ordinary startup/hot reconfiguration request.
    pub fn new(
        codec: VideoCodecKind,
        config: EncoderConfig,
        prefer_hardware: bool,
        peer_supported_codecs: Vec<VideoCodecKind>,
        h264_profile_hint: H264ProfileHint,
    ) -> Self {
        Self {
            codec,
            config,
            prefer_hardware,
            peer_supported_codecs,
            h264_profile_hint,
            resume_after: None,
        }
    }

    /// Builds the next-candidate recovery request after a persistent runtime failure.
    pub fn for_recovery(
        current: EffectiveVideoFormat,
        config: EncoderConfig,
        prefer_hardware: bool,
        peer_supported_codecs: Vec<VideoCodecKind>,
        h264_profile_hint: H264ProfileHint,
    ) -> Self {
        Self {
            codec: current.codec,
            config,
            prefer_hardware,
            peer_supported_codecs,
            h264_profile_hint,
            resume_after: Some(current),
        }
    }
}

/// The successfully constructed encoder and its authoritative effective config.
pub struct SelectedEncoder {
    pub encoder: Box<dyn VideoEncoder>,
    pub effective: EffectiveVideoFormat,
    pub config: EncoderConfig,
    pub backend: CodecBackendKind,
    pub profile_hint: H264ProfileHint,
}

/// Candidate constructor injectable by tests/the composition root; the production path uses
/// `EncoderFactory` by default.
pub type EncoderSelectionOverride = std::sync::Arc<
    dyn Fn(&EncoderCandidate) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError>
        + Send
        + Sync,
>;

/// Normalizes the config to a safely encodable size and legal color: filters out odd widths/heights
/// and 0 values, and forces H.264 to use 4:2:0 8-bit.
fn normalize_candidate_config(
    codec: VideoCodecKind,
    base: &EncoderConfig,
    force_baseline: bool,
) -> EncoderConfig {
    let mut cfg = base.clone();
    cfg.width = (cfg.width & !1).max(2);
    cfg.height = (cfg.height & !1).max(2);
    if codec == VideoCodecKind::H264 || force_baseline {
        cfg.chroma = ChromaSubsampling::Yuv420;
        cfg.color_depth = ColorDepth::Bit8;
    }
    cfg
}

/// Generates an ordered, deduplicated encoder candidate chain:
/// requested format -> same-codec baseline hardware (HEVC) -> mutually supported H.264 hardware ->
/// OpenH264 software fallback.
pub fn plan_encoder_candidates(request: &EncoderSelectionRequest) -> Vec<EncoderCandidate> {
    let mut out: Vec<EncoderCandidate> = Vec::new();
    let peer_allows = |codec: VideoCodecKind| {
        request.peer_supported_codecs.is_empty() || request.peer_supported_codecs.contains(&codec)
    };
    let hardware_allowed =
        request.prefer_hardware && crate::codec::hw_guard::is_hardware_codec_allowed();

    let mut push_unique = |codec, config: EncoderConfig, backend: EncoderBackendChoice| {
        let candidate = EncoderCandidate {
            codec,
            config,
            backend,
            profile_hint: if codec == VideoCodecKind::H264 {
                request.h264_profile_hint
            } else {
                H264ProfileHint::High
            },
        };
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    };

    if !hardware_allowed {
        if peer_allows(VideoCodecKind::H264) {
            push_unique(
                VideoCodecKind::H264,
                normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                EncoderBackendChoice::OpenH264Software,
            );
        }
        return out;
    }

    match request.codec {
        VideoCodecKind::Hevc => {
            if peer_allows(VideoCodecKind::Hevc) {
                let advanced = request.config.chroma == ChromaSubsampling::Yuv444
                    || request.config.color_depth == ColorDepth::Bit10;
                if advanced {
                    push_unique(
                        VideoCodecKind::Hevc,
                        normalize_candidate_config(VideoCodecKind::Hevc, &request.config, false),
                        EncoderBackendChoice::Hardware,
                    );
                }
                push_unique(
                    VideoCodecKind::Hevc,
                    normalize_candidate_config(VideoCodecKind::Hevc, &request.config, true),
                    EncoderBackendChoice::Hardware,
                );
            }
            if peer_allows(VideoCodecKind::H264) {
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::Hardware,
                );
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::OpenH264Software,
                );
            }
        }
        VideoCodecKind::H264 => {
            if peer_allows(VideoCodecKind::H264) {
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::Hardware,
                );
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::OpenH264Software,
                );
            }
        }
        VideoCodecKind::Av1 => {
            // The current version has no usable AV1 encode backend, so it goes straight to the
            // H.264 fallback chain both ends support, avoiding a hard session failure.
            if peer_allows(VideoCodecKind::H264) {
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::Hardware,
                );
                push_unique(
                    VideoCodecKind::H264,
                    normalize_candidate_config(VideoCodecKind::H264, &request.config, false),
                    EncoderBackendChoice::OpenH264Software,
                );
            }
        }
    }
    out
}

/// Returns whether a candidate matches the currently effective format, for skipping failed
/// candidates during runtime recovery.
fn candidate_matches_effective(
    candidate: &EncoderCandidate,
    current: &EffectiveVideoFormat,
) -> bool {
    candidate.codec == current.codec
        && candidate.config.chroma == current.chroma
        && candidate.config.color_depth == current.color_depth
        && (candidate.backend == EncoderBackendChoice::Hardware) == current.hw_accelerated
}

/// Derives the single user-facing degradation hint from the request and final effective format, for
/// `StreamNegotiation.adjustment_reasons`.
/// Returning `None` means no degradation happened that the user needs to be told about.
pub fn describe_fallback_reason(
    requested_codec: VideoCodecKind,
    requested_chroma: ChromaSubsampling,
    requested_color_depth: ColorDepth,
    effective: &EffectiveVideoFormat,
) -> Option<String> {
    if requested_codec != effective.codec {
        return Some(match (requested_codec, effective.codec) {
            (VideoCodecKind::Hevc, VideoCodecKind::H264) if effective.hw_accelerated => {
                "HEVC is temporarily unavailable; switched to H.264 automatically.".to_owned()
            }
            (VideoCodecKind::Hevc, VideoCodecKind::H264) => {
                "Hardware encoding is temporarily unavailable; switched to H.264 software encoding automatically.".to_owned()
            }
            (_, VideoCodecKind::H264) if effective.hw_accelerated => {
                "The selected encoding is temporarily unavailable; switched to H.264 automatically.".to_owned()
            }
            (_, VideoCodecKind::H264) => {
                "Hardware encoding is temporarily unavailable; switched to H.264 software encoding automatically.".to_owned()
            }
            (_, VideoCodecKind::Hevc) if effective.hw_accelerated => {
                "The selected encoding is temporarily unavailable; switched to HEVC automatically.".to_owned()
            }
            (_, VideoCodecKind::Hevc) => {
                "Hardware encoding is temporarily unavailable; switched to HEVC software encoding automatically.".to_owned()
            }
            _ => "The selected encoding is temporarily unavailable; switched to an available encoding automatically.".to_owned(),
        });
    }
    let normalized_chroma = if requested_codec == VideoCodecKind::H264 {
        ChromaSubsampling::Yuv420
    } else {
        requested_chroma
    };
    let normalized_depth = if requested_codec == VideoCodecKind::H264 {
        ColorDepth::Bit8
    } else {
        requested_color_depth
    };
    if effective.chroma != normalized_chroma || effective.color_depth != normalized_depth {
        return Some("The selected color mode is not supported in this environment; switched to 4:2:0 8-bit.".to_owned());
    }
    if effective.fallback_reason == Some(EncoderFallbackReason::HardwareUnavailable)
        || (!effective.hw_accelerated
            && effective.codec == VideoCodecKind::H264
            && effective.fallback_reason == Some(EncoderFallbackReason::HardwareUnavailable))
    {
        return Some("Hardware encoding is temporarily unavailable; switched to H.264 software encoding automatically.".to_owned());
    }
    if effective.fallback_reason == Some(EncoderFallbackReason::HardwareUnavailable) {
        return Some("Hardware encoding is temporarily unavailable; switched to software encoding automatically.".to_owned());
    }
    None
}

/// Writes the authoritative effective format into the negotiation result and appends deduplicated
/// reasons; keeps the existing audio/resolution/display/hint fields.
pub fn apply_effective_format_to_negotiation(
    negotiation: &nndesk_protocol::StreamNegotiation,
    requested_codec: VideoCodecKind,
    requested_chroma: ChromaSubsampling,
    requested_color_depth: ColorDepth,
    effective: &EffectiveVideoFormat,
    runtime_recovered: bool,
) -> nndesk_protocol::StreamNegotiation {
    let mut next = negotiation.clone();
    next.selected_codec = effective.codec;
    next.chroma = effective.chroma;
    next.color_depth = effective.color_depth;
    // Runtime recovery keeps only one "recovered automatically" hint, without stacking the initial
    // degradation reason, so one event does not pop up two banners.
    let reason = if runtime_recovered {
        Some(format!(
            "Video encoding recovered automatically; now using {}.",
            codec_display_name(effective.codec)
        ))
    } else {
        describe_fallback_reason(
            requested_codec,
            requested_chroma,
            requested_color_depth,
            effective,
        )
    };
    if let Some(reason) = reason
        && !next.adjustment_reasons.contains(&reason)
    {
        next.adjustment_reasons.push(reason);
    }
    next
}

/// Returns the codec's short display name, for user-readable hints and logs.
pub const fn codec_display_name(codec: VideoCodecKind) -> &'static str {
    match codec {
        VideoCodecKind::H264 => "H.264",
        VideoCodecKind::Hevc => "HEVC",
        VideoCodecKind::Av1 => "AV1",
    }
}

/// Runs candidate selection and returns the authoritative effective format and a usable encoder.
///
/// Constraints:
/// - the cancellation signal is checked before constructing each candidate, and after cancellation
///   no hardware/software resources are requested;
/// - when a candidate fails to construct or returns a type/acceleration attribute inconsistent with
///   the candidate, the instance is released before moving to the next candidate;
/// - a hardware candidate must satisfy both the backend declaration and the actual encoder's
///   `is_hardware()`, preventing falsely reported hardware acceleration.
pub fn select_encoder(
    request: &EncoderSelectionRequest,
    override_ctor: Option<&EncoderSelectionOverride>,
    cancelled: Option<&dyn Fn() -> bool>,
) -> Result<SelectedEncoder, AppError> {
    let mut candidates = plan_encoder_candidates(request);
    if let Some(current) = request.resume_after
        && let Some(match_idx) = candidates
            .iter()
            .position(|candidate| candidate_matches_effective(candidate, &current))
    {
        candidates.drain(..=match_idx);
    }

    if candidates.is_empty() {
        return Err(AppError::Media(format!(
            "This environment and the peer have no common usable video encoder (requested {:?}, peer supports {:?})",
            request.codec, request.peer_supported_codecs
        )));
    }

    let mut saw_hardware_failure = false;
    let saw_codec_skip = request.codec == VideoCodecKind::Av1
        || (!request.peer_supported_codecs.is_empty()
            && !request.peer_supported_codecs.contains(&request.codec));
    let mut last_error: Option<AppError> = None;
    let mut attempted = 0usize;

    for candidate in &candidates {
        if cancelled.is_some_and(|is_cancelled| is_cancelled()) {
            return Err(AppError::Cancelled(
                "Video encoder candidate selection was cancelled; no more encoding resources will be requested".to_owned(),
            ));
        }
        attempted = attempted.saturating_add(1);
        let built = match override_ctor {
            Some(ctor) => ctor(candidate),
            None => match candidate.backend {
                EncoderBackendChoice::Hardware => {
                    EncoderFactory::create_hardware_with_profile_hint(
                        candidate.codec,
                        candidate.config.clone(),
                        candidate.profile_hint,
                    )
                }
                EncoderBackendChoice::OpenH264Software => {
                    EncoderFactory::create_software_h264(candidate.config.clone())
                }
            },
        };
        match built {
            Ok((backend, encoder)) => {
                let wants_hw = candidate.backend == EncoderBackendChoice::Hardware;
                let codec_matches = encoder.kind() == candidate.codec;
                let accel_matches = if wants_hw {
                    backend.is_hardware() && encoder.is_hardware()
                } else {
                    !backend.is_hardware() && !encoder.is_hardware()
                };
                if !codec_matches || !accel_matches {
                    if wants_hw && !accel_matches {
                        saw_hardware_failure = true;
                    }
                    tracing::warn!(
                        requested = ?candidate.codec,
                        produced = ?encoder.kind(),
                        backend = ?backend,
                        is_hardware = encoder.is_hardware(),
                        "候选编码器返回的编码标准或硬软属性不符合策略，释放后继续下一候选"
                    );
                    drop(encoder);
                    continue;
                }
                let effective_hw = backend.is_hardware() && encoder.is_hardware();
                let mut effective =
                    EffectiveVideoFormat::baseline_for(candidate.codec, &candidate.config);
                if let Some(negotiated) = encoder.negotiated_config()
                    && candidate.codec != VideoCodecKind::H264
                {
                    effective.chroma = negotiated.chroma;
                    effective.color_depth = negotiated.color_depth;
                }
                effective.hw_accelerated = effective_hw;
                let mut reason = if candidate.codec != request.codec {
                    let _ = saw_codec_skip;
                    Some(EncoderFallbackReason::CodecUnavailable)
                } else if candidate.backend == EncoderBackendChoice::OpenH264Software
                    && request.prefer_hardware
                    && saw_hardware_failure
                {
                    Some(EncoderFallbackReason::HardwareUnavailable)
                } else if let Some(negotiated) = encoder.negotiated_config()
                    && (negotiated.chroma
                        != normalize_candidate_config(candidate.codec, &candidate.config, false)
                            .chroma
                        || negotiated.color_depth
                            != normalize_candidate_config(
                                candidate.codec,
                                &candidate.config,
                                false,
                            )
                            .color_depth)
                {
                    Some(EncoderFallbackReason::FormatUnavailable)
                } else {
                    None
                };
                if reason.is_none()
                    && candidate.codec == request.codec
                    && (effective.chroma
                        != normalize_candidate_config(request.codec, &request.config, false).chroma
                        || effective.color_depth
                            != normalize_candidate_config(request.codec, &request.config, false)
                                .color_depth)
                {
                    reason = Some(EncoderFallbackReason::FormatUnavailable);
                }
                effective.fallback_reason = reason;
                return Ok(SelectedEncoder {
                    encoder,
                    effective,
                    config: candidate.config.clone(),
                    backend,
                    profile_hint: candidate.profile_hint,
                });
            }
            Err(err) => {
                if candidate.backend == EncoderBackendChoice::Hardware {
                    saw_hardware_failure = true;
                }
                tracing::warn!(
                    codec = ?candidate.codec,
                    backend = ?candidate.backend,
                    "编码器候选初始化失败，按策略尝试下一候选：{err}"
                );
                last_error = Some(err);
            }
        }
    }

    let detail = last_error
        .map(|err| err.to_string())
        .unwrap_or_else(|| "No encoder candidate can be built".to_owned());
    Err(AppError::Media(format!(
        "No usable video encoder in this environment (requested {:?}, tried {attempted} candidates): {detail}",
        request.codec
    )))
}
