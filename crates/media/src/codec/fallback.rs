//! 单流视频编码器候选策略与权威生效格式状态机。
//!
//! 设计原因：
//! - 过去 `EncoderFactory::create` 只做同编码标准的后端回退，HEVC/AV1 初始化失败会直接让会话断开；
//! - 协商配置不等于已成功建立的编码管线，上层必须使用本模块返回的 `EffectiveVideoFormat` 作为
//!   协商、遥测、帧头与恢复决策的唯一真值；
//! - 候选链显式区分硬件与 OpenH264 软编，避免工厂内部隐式二次尝试破坏回退顺序、导致重复占用硬件会话。
//!
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, H264ProfileHint, VideoEncoder},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};

use crate::codec::{CodecBackendKind, EncoderFactory};

/// 编码器降级/恢复原因分类；必须在产生失败的位置归类，禁止上层解析本地化错误字符串。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum EncoderFallbackReason {
    /// 同一编码标准内高保真格式不可用（如 HEVC 4:4:4 / 10-bit 降级为 4:2:0 8-bit）。
    FormatUnavailable,
    /// 请求的编码标准在本地或对端不可用（如 HEVC / AV1 不可用）。
    CodecUnavailable,
    /// 硬件编码器初始化失败或当前资源不可分配。
    HardwareUnavailable,
    /// 运行期编码持续失败触发恢复。
    RuntimeFailure,
}

impl EncoderFallbackReason {
    /// 返回用于结构化日志的固定英文标签，避免日志解析依赖中文文案。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FormatUnavailable => "format_unavailable",
            Self::CodecUnavailable => "codec_unavailable",
            Self::HardwareUnavailable => "hardware_unavailable",
            Self::RuntimeFailure => "runtime_failure",
        }
    }
}

/// 单条视频流当前实际生效的编码与色彩格式。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EffectiveVideoFormat {
    pub codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub hw_accelerated: bool,
    pub fallback_reason: Option<EncoderFallbackReason>,
}

impl EffectiveVideoFormat {
    /// 由编码标准与配置推导保守的生效格式；H.264 按产品策略强制 4:2:0 8-bit。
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

/// 候选用哪一类后端构造，确保硬件尝试与软编尝试互不混淆。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum EncoderBackendChoice {
    Hardware,
    OpenH264Software,
}

/// 单个合法编码器候选：已归一化维度/像素格式并携带 H.264 档次提示。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderCandidate {
    pub codec: VideoCodecKind,
    pub config: EncoderConfig,
    pub backend: EncoderBackendChoice,
    pub profile_hint: H264ProfileHint,
}

/// 单流编码器选择请求。
#[derive(Clone, Debug)]
pub struct EncoderSelectionRequest {
    pub codec: VideoCodecKind,
    pub config: EncoderConfig,
    pub prefer_hardware: bool,
    pub peer_supported_codecs: Vec<VideoCodecKind>,
    pub h264_profile_hint: H264ProfileHint,
    /// 运行期恢复时跳过当前生效候选及其之前的候选，防止重新选中刚失败的硬件路径。
    pub resume_after: Option<EffectiveVideoFormat>,
}

impl EncoderSelectionRequest {
    /// 构造常规启动/热重配请求。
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

    /// 构造运行期持久失败后的下一候选恢复请求。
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

/// 成功构造出的编码器及其权威生效配置。
pub struct SelectedEncoder {
    pub encoder: Box<dyn VideoEncoder>,
    pub effective: EffectiveVideoFormat,
    pub config: EncoderConfig,
    pub backend: CodecBackendKind,
    pub profile_hint: H264ProfileHint,
}

/// 测试/组合根可注入的候选构造器；生产路径默认使用 `EncoderFactory`。
pub type EncoderSelectionOverride = std::sync::Arc<
    dyn Fn(&EncoderCandidate) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError>
        + Send
        + Sync,
>;

/// 将配置归一化为安全可编码尺寸与合法色彩：过滤奇数宽高与 0 值，并强制 H.264 使用 4:2:0 8-bit。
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

/// 生成有序且去重的编码器候选链：
/// 请求格式 → 同编码标准基线硬件（HEVC） → 互认 H.264 硬件 → OpenH264 软件兜底。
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
            // 当前版本 AV1 无可用编码后端，直接走双端互认的 H.264 回退链，避免会话硬失败。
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

/// 判断候选项是否匹配当前生效格式，用于运行期恢复时跳过已失败候选。
fn candidate_matches_effective(
    candidate: &EncoderCandidate,
    current: &EffectiveVideoFormat,
) -> bool {
    candidate.codec == current.codec
        && candidate.config.chroma == current.chroma
        && candidate.config.color_depth == current.color_depth
        && (candidate.backend == EncoderBackendChoice::Hardware) == current.hw_accelerated
}

/// 根据请求与最终生效格式推导唯一的中文降级提示，供 `StreamNegotiation.adjustment_reasons` 使用。
/// 返回 `None` 表示没有发生需要提示用户的降级。
pub fn describe_fallback_reason(
    requested_codec: VideoCodecKind,
    requested_chroma: ChromaSubsampling,
    requested_color_depth: ColorDepth,
    effective: &EffectiveVideoFormat,
) -> Option<String> {
    if requested_codec != effective.codec {
        return Some(match (requested_codec, effective.codec) {
            (VideoCodecKind::Hevc, VideoCodecKind::H264) if effective.hw_accelerated => {
                "HEVC 暂不可用，已自动切换至 H.264。".to_owned()
            }
            (VideoCodecKind::Hevc, VideoCodecKind::H264) => {
                "硬件编码暂不可用，已自动切换至 H.264 软件编码。".to_owned()
            }
            (_, VideoCodecKind::H264) if effective.hw_accelerated => {
                "所选编码暂不可用，已自动切换至 H.264。".to_owned()
            }
            (_, VideoCodecKind::H264) => {
                "硬件编码暂不可用，已自动切换至 H.264 软件编码。".to_owned()
            }
            (_, VideoCodecKind::Hevc) if effective.hw_accelerated => {
                "所选编码暂不可用，已自动切换至 HEVC。".to_owned()
            }
            (_, VideoCodecKind::Hevc) => {
                "硬件编码暂不可用，已自动切换至 HEVC 软件编码。".to_owned()
            }
            _ => "所选编码暂不可用，已自动切换为可用编码。".to_owned(),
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
        return Some("当前环境暂不支持所选色彩模式，已切换至 4:2:0 8-bit。".to_owned());
    }
    if effective.fallback_reason == Some(EncoderFallbackReason::HardwareUnavailable)
        || (!effective.hw_accelerated
            && effective.codec == VideoCodecKind::H264
            && effective.fallback_reason == Some(EncoderFallbackReason::HardwareUnavailable))
    {
        return Some("硬件编码暂不可用，已自动切换至 H.264 软件编码。".to_owned());
    }
    if effective.fallback_reason == Some(EncoderFallbackReason::HardwareUnavailable) {
        return Some("硬件编码暂不可用，已自动切换至软件编码。".to_owned());
    }
    None
}

/// 将权威生效格式写入协商结果并追加去重原因；保留原有音频/分辨率/显示/既有提示字段。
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
    // 运行期恢复只保留一条「已自动恢复」提示，不再叠加初始降级原因，避免一次事件弹出两条横幅。
    let reason = if runtime_recovered {
        Some(format!(
            "视频编码已自动恢复，当前使用 {}。",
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

/// 返回编码标准的中文简短名称，用于用户可读提示与日志。
pub const fn codec_display_name(codec: VideoCodecKind) -> &'static str {
    match codec {
        VideoCodecKind::H264 => "H.264",
        VideoCodecKind::Hevc => "HEVC",
        VideoCodecKind::Av1 => "AV1",
    }
}

/// 执行候选选择并返回权威生效格式与可用编码器。
///
/// 约束：
/// - 每次构造候选前检查取消信号，取消后不再申请任何硬件/软件资源；
/// - 候选构造失败或返回类型/加速属性与候选不一致时先释放实例再进入下一候选；
/// - 硬件候选必须同时满足后端声明与实际编码器 `is_hardware()`，杜绝虚报硬件加速。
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
            "当前环境与对端没有共同可用的视频编码器（请求 {:?}，对端支持 {:?}）",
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
                "视频编码器候选选择已取消，不再申请剩余编码资源".to_owned(),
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
        .unwrap_or_else(|| "没有可构造的编码器候选".to_owned());
    Err(AppError::Media(format!(
        "当前环境无可用视频编码器（请求 {:?}，共尝试 {attempted} 个候选）：{detail}",
        request.codec
    )))
}
