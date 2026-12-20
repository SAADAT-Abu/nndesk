//! 被控端鉴权核验器、高刷帧率协商与「真彩 4:4:4 / 10-bit HDR」硬件互斥显式仲裁算法。
//!
//! @author kongweiguang

use chrono::{DateTime, Utc};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, EndpointIdentity, QualityPreset, StreamProfile, TemporaryPin,
    VideoCodecKind,
};
use nndesk_protocol::{
    AuthMethod, AuthProof, CodecCapabilities, DisplayDescriptor, StreamNegotiation,
};
use uuid::Uuid;

use crate::{ports::media::H264ProfileHint, viewer::handshake::compute_auth_proof_digest};

/// 被控端鉴权核验器抽象，允许按需注入 Argon2 无人值守密码核验或系统密钥库核验。
pub trait HostAuthVerifier: Send + Sync {
    /// 核验客户端提交的挑战响应证明，返回是否通过。
    fn verify_proof(
        &self,
        peer: &EndpointIdentity,
        nonce: &[u8; 32],
        proof: &AuthProof,
        active_pin: Option<&TemporaryPin>,
        unattended_secret: Option<&[u8]>,
        now: DateTime<Utc>,
    ) -> bool;
}

/// 默认挑战响应核验器：支持临时 PIN、无人值守共享密钥与受信任节点公钥直通。
#[derive(Clone, Debug, Default)]
pub struct DefaultHostAuthVerifier;

impl HostAuthVerifier for DefaultHostAuthVerifier {
    fn verify_proof(
        &self,
        _peer: &EndpointIdentity,
        nonce: &[u8; 32],
        proof: &AuthProof,
        active_pin: Option<&TemporaryPin>,
        unattended_secret: Option<&[u8]>,
        now: DateTime<Utc>,
    ) -> bool {
        match proof.method {
            AuthMethod::TemporaryPin => {
                let Some(pin) = active_pin else {
                    return false;
                };
                if !pin.is_active(now) {
                    return false;
                }
                let expected =
                    compute_auth_proof_digest(nonce, &proof.client_nonce, pin.code().as_bytes());
                constant_time_eq(&expected, &proof.proof_bytes)
            }
            AuthMethod::UnattendedPassword => {
                let Some(secret) = unattended_secret else {
                    return false;
                };
                let expected = compute_auth_proof_digest(nonce, &proof.client_nonce, secret);
                constant_time_eq(&expected, &proof.proof_bytes)
            }
            AuthMethod::TrustedPeerKey => {
                let expected =
                    compute_auth_proof_digest(nonce, &proof.client_nonce, b"trusted-peer");
                constant_time_eq(&expected, &proof.proof_bytes)
            }
        }
    }
}

/// 色度抽样与色深（HDR10）能力及硬件互斥显式仲裁结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColorFormatArbitration {
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub reasons: Vec<String>,
}

/// 显式处理 H.264 格式上限、双端能力交集以及「真彩 4:4:4」与「10-bit HDR」硬件互斥仲裁，
/// 生成可供 UI 直接弹出 Toast 提示的中文原因列表，彻底消灭静默篡改导致的 240ms UI 开关闪回。
pub fn resolve_color_and_hdr_exclusivity(
    requested: &StreamProfile,
    previous: Option<&StreamProfile>,
    selected_codec: VideoCodecKind,
    client_caps: &CodecCapabilities,
    host_caps: &CodecCapabilities,
) -> ColorFormatArbitration {
    let mut reasons = Vec::new();

    if selected_codec == VideoCodecKind::H264 {
        if requested.chroma == ChromaSubsampling::Yuv444
            || requested.color_depth == ColorDepth::Bit10
        {
            reasons.push(
                "当前使用 H.264 编码，不支持真彩 4:4:4 或 10-bit HDR，已自动回退常规 8-bit 色彩"
                    .to_owned(),
            );
        }
        return ColorFormatArbitration {
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            reasons,
        };
    }

    let mut want_444 = requested.chroma == ChromaSubsampling::Yuv444;
    let mut want_hdr = requested.color_depth == ColorDepth::Bit10;

    if want_444 && (!client_caps.supports_yuv444 || !host_caps.supports_yuv444) {
        want_444 = false;
        reasons.push("主控端或被控端硬件不支持真彩 4:4:4，已自动回退为常规色彩 4:2:0".to_owned());
    }
    if want_hdr && (!client_caps.supports_hdr10 || !host_caps.supports_hdr10) {
        want_hdr = false;
        reasons.push("主控端或被控端硬件不支持 10-bit HDR，已自动关闭 HDR".to_owned());
    }

    let mutually_exclusive =
        client_caps.yuv444_hdr_mutually_exclusive || host_caps.yuv444_hdr_mutually_exclusive;
    if want_444 && want_hdr && mutually_exclusive {
        let newly_toggled_hdr = previous.is_some_and(|prev| prev.color_depth != ColorDepth::Bit10)
            && previous.is_some_and(|prev| prev.chroma == ChromaSubsampling::Yuv444);
        let prefer_hdr = newly_toggled_hdr || requested.quality_preset == QualityPreset::UltraHdr;

        if prefer_hdr {
            want_444 = false;
            reasons.push(
                "当前 GPU 硬件编解码器不支持同时开启 10-bit HDR 与真彩 4:4:4，已自动切换为常规色彩以启用 HDR"
                    .to_owned(),
            );
        } else {
            want_hdr = false;
            reasons.push(
                "当前 GPU 硬件编解码器不支持同时开启真彩 4:4:4 与 10-bit HDR，已自动关闭 HDR 以优先保障真彩文字清晰度"
                    .to_owned(),
            );
        }
    }

    ColorFormatArbitration {
        chroma: if want_444 {
            ChromaSubsampling::Yuv444
        } else {
            ChromaSubsampling::Yuv420
        },
        color_depth: if want_hdr {
            ColorDepth::Bit10
        } else {
            ColorDepth::Bit8
        },
        reasons,
    }
}

/// 将超出编解码能力的尺寸等比缩入上限，并向下对齐为正偶数。
///
/// 未超限、零尺寸或零能力上限时原样返回，避免无谓缩放；缩放使用 `u64` 整数交叉比较选择限制轴，防止浮点误差改变竖屏比例。
pub fn fit_dimensions_within_caps(
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    /// 向下对齐到不超过 cap 的正偶数；cap 小于 2 时只能保留 cap 本身。
    fn positive_even_within_cap(value: u64, cap: u32) -> u32 {
        if cap < 2 {
            return cap;
        }
        let bounded = value.clamp(2, u64::from(cap)) as u32;
        (bounded & !1).max(2).min(cap)
    }

    if width == 0
        || height == 0
        || max_width == 0
        || max_height == 0
        || (width <= max_width && height <= max_height)
    {
        return (width, height);
    }

    let width_is_limiting =
        u64::from(max_width) * u64::from(height) <= u64::from(max_height) * u64::from(width);
    let (scaled_width, scaled_height) = if width_is_limiting {
        (
            u64::from(max_width),
            u64::from(height) * u64::from(max_width) / u64::from(width),
        )
    } else {
        (
            u64::from(width) * u64::from(max_height) / u64::from(height),
            u64::from(max_height),
        )
    };
    (
        positive_even_within_cap(scaled_width, max_width),
        positive_even_within_cap(scaled_height, max_height),
    )
}

/// 双方编解码能力求交集（默认针对主屏进行初始握手协商）。
pub fn negotiate_stream_parameters(
    requested: &StreamProfile,
    client_caps: &CodecCapabilities,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> StreamNegotiation {
    negotiate_stream_for_display(requested, None, client_caps, host_caps, displays, None)
}

/// 针对指定目标显示器（或主显示器）执行流参数协商：
/// - 修复旧版 `.min(disp_hz.max(60))` 导致的 60Hz 死锁钳制：当目标屏为虚拟屏、或主机支持虚拟显示器/超级屏高刷切换、
///   或显示器枚举未固定刷新率时，按双端编解码器真实 `max_fps` 放行 90 / 120 / 144fps；
/// - 超出双端尺寸能力时等比缩放并偶数对齐，避免竖屏宽高被独立钳制成错误比例；
/// - 显式返回色彩互斥与帧率钳制的 `adjustment_reasons`。
pub fn negotiate_stream_for_display(
    requested: &StreamProfile,
    previous: Option<&StreamProfile>,
    client_caps: &CodecCapabilities,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
    target_display_id: Option<u16>,
) -> StreamNegotiation {
    let selected_codec = select_common_codec(
        requested.preferred_codec,
        &client_caps.supported_codecs,
        &host_caps.supported_codecs,
    );
    let mut arbitration = resolve_color_and_hdr_exclusivity(
        requested,
        previous,
        selected_codec,
        client_caps,
        host_caps,
    );

    let chosen_display = target_display_id
        .and_then(|id| displays.iter().find(|item| item.id == id))
        .or_else(|| displays.iter().find(|item| item.is_primary))
        .or_else(|| displays.first());
    let (display_id, disp_w, disp_h, disp_hz, is_virtual) =
        chosen_display.map_or((0, 1920, 1080, 0, false), |item| {
            (
                item.id,
                item.width,
                item.height,
                item.refresh_hz,
                item.is_virtual,
            )
        });

    let (width, height) = fit_dimensions_within_caps(
        disp_w,
        disp_h,
        client_caps.max_width.min(host_caps.max_width),
        client_caps.max_height.min(host_caps.max_height),
    );

    let codec_fps_ceiling = client_caps.max_fps.min(host_caps.max_fps).max(1);
    let can_unlock_high_refresh = is_virtual || host_caps.supports_virtual_display || disp_hz == 0;
    let target_fps = if can_unlock_high_refresh {
        requested.target_fps.min(codec_fps_ceiling).max(1)
    } else {
        let physical_ceiling = disp_hz.max(60).min(codec_fps_ceiling);
        let clamped = requested.target_fps.min(physical_ceiling).max(1);
        if clamped < requested.target_fps {
            arbitration.reasons.push(format!(
                "当前物理显示器最高刷新率为 {}Hz 且未启用虚拟屏，帧率已适配为 {}fps",
                disp_hz.max(60),
                clamped
            ));
        }
        clamped
    };

    let initial_bitrate_kbps = requested
        .min_bitrate_kbps
        .saturating_add(requested.max_bitrate_kbps)
        / 2;
    let true_opus_enabled =
        requested.audio_enabled && client_caps.supports_true_opus && host_caps.supports_true_opus;
    let audio_enabled =
        true_opus_enabled && client_caps.supports_opus_audio && host_caps.supports_opus_audio;

    StreamNegotiation {
        selected_codec,
        chroma: arbitration.chroma,
        color_depth: arbitration.color_depth,
        width,
        height,
        target_fps,
        initial_bitrate_kbps,
        display_id,
        audio_enabled,
        true_opus_enabled,
        adjustment_reasons: arbitration.reasons,
    }
}

/// 当会话显式关闭「使用硬件编解码」（强制软编模式）时，将流协商结果统一钳制为软件编解码器唯一稳定支持的
/// `H.264 + Yuv420 + Bit8`，并在降级发生时追加明确中文说明供 UI 同步提示。
pub fn apply_software_codec_clamp(negotiated: &mut StreamNegotiation, requested: &StreamProfile) {
    let downgraded = negotiated.selected_codec != VideoCodecKind::H264
        || negotiated.chroma != ChromaSubsampling::Yuv420
        || negotiated.color_depth != ColorDepth::Bit8
        || requested.preferred_codec != VideoCodecKind::H264
        || requested.chroma != ChromaSubsampling::Yuv420
        || requested.color_depth != ColorDepth::Bit8;
    negotiated.selected_codec = VideoCodecKind::H264;
    negotiated.chroma = ChromaSubsampling::Yuv420;
    negotiated.color_depth = ColorDepth::Bit8;
    if downgraded {
        let msg =
            "软编解码模式仅支持 H.264 常规 8-bit 色彩，请开启「使用硬件编解码」以启用 HEVC/真彩/HDR"
                .to_owned();
        if !negotiated.adjustment_reasons.contains(&msg) {
            negotiated.adjustment_reasons.push(msg);
        }
    }
}

/// 根据对端解码能力推导 H.264 编码档次提示。
pub const fn resolve_h264_profile_hint(peer_caps: &CodecCapabilities) -> H264ProfileHint {
    if peer_caps.prefers_constrained_baseline {
        H264ProfileHint::ConstrainedBaseline
    } else {
        H264ProfileHint::High
    }
}

/// 生成 32 字节一次性挑战 `nonce`，防止跨连接重放攻击。
pub fn generate_challenge_nonce() -> [u8; 32] {
    let mut nonce = [0u8; 32];
    nonce[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    nonce[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    nonce
}

/// 按首选编解码器优先、其次 HEVC → H.264 → AV1 的稳定顺序选择共同支持的视频编码格式。
fn select_common_codec(
    preferred: VideoCodecKind,
    client: &[VideoCodecKind],
    host: &[VideoCodecKind],
) -> VideoCodecKind {
    let candidates = [
        preferred,
        VideoCodecKind::Hevc,
        VideoCodecKind::H264,
        VideoCodecKind::Av1,
    ];
    for candidate in candidates {
        if client.contains(&candidate) && host.contains(&candidate) {
            return candidate;
        }
    }
    VideoCodecKind::H264
}

/// 恒定时间字节比较，避免认证校验暴露时序侧信道。
fn constant_time_eq(lhs: &[u8], rhs: &[u8]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}
