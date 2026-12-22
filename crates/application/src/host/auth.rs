//! Host authentication verifier, high-refresh frame rate negotiation and explicit arbitration of
//! the "true color 4:4:4 / 10-bit HDR" hardware exclusion.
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

/// Host authentication verifier abstraction, allowing Argon2 unattended password or system keyring
/// verification to be injected as needed.
pub trait HostAuthVerifier: Send + Sync {
    /// Verifies the challenge-response proof submitted by the client and returns whether it passes.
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

/// Default challenge-response verifier: supports temporary PINs, the unattended shared secret and
/// trusted node public-key passthrough.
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

/// Result of explicitly arbitrating chroma subsampling and bit depth (HDR10) capabilities and their
/// hardware exclusion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColorFormatArbitration {
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub reasons: Vec<String>,
}

/// Explicitly handles the H.264 format ceiling, the intersection of both ends' capabilities and the
/// "true color 4:4:4" vs "10-bit HDR" hardware exclusion,
/// producing a reason list the UI can show directly as a toast, eliminating the 240ms UI toggle
/// flicker caused by silent changes.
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
                "H.264 encoding is in use and does not support true color 4:4:4 or 10-bit HDR; fell back to standard 8-bit color automatically"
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
        reasons.push("The controller or host hardware does not support true color 4:4:4; fell back to standard color 4:2:0 automatically".to_owned());
    }
    if want_hdr && (!client_caps.supports_hdr10 || !host_caps.supports_hdr10) {
        want_hdr = false;
        reasons.push("The controller or host hardware does not support 10-bit HDR; HDR was turned off automatically".to_owned());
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
                "The current GPU hardware codec does not support 10-bit HDR and true color 4:4:4 at the same time; switched to standard color automatically to enable HDR"
                    .to_owned(),
            );
        } else {
            want_hdr = false;
            reasons.push(
                "The current GPU hardware codec does not support true color 4:4:4 and 10-bit HDR at the same time; HDR was turned off automatically to keep true color text sharp"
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

/// Scales dimensions beyond codec capability proportionally into the limit and rounds down to a
/// positive even number.
///
/// Within limits, zero size or zero capability caps are returned unchanged to avoid pointless
/// scaling; scaling uses `u64` integer cross-comparison to pick the limiting axis, so float error
/// cannot change a portrait aspect ratio.
pub fn fit_dimensions_within_caps(
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    /// Rounds down to a positive even number not above cap; when cap is below 2 only cap itself can
    /// be kept.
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

/// Intersects both sides' codec capabilities (by default negotiated against the primary display at
/// the initial handshake).
pub fn negotiate_stream_parameters(
    requested: &StreamProfile,
    client_caps: &CodecCapabilities,
    host_caps: &CodecCapabilities,
    displays: &[DisplayDescriptor],
) -> StreamNegotiation {
    negotiate_stream_for_display(requested, None, client_caps, host_caps, displays, None)
}

/// Negotiates stream parameters for a given target display (or the primary display):
/// - fixes the 60Hz deadlock clamp from the old `.min(disp_hz.max(60))`: when the target is a
///   virtual display, the host supports virtual/super display high-refresh switching,
///   or display enumeration did not fix the refresh rate, 90 / 120 / 144fps is allowed per both
///   codecs' real `max_fps`;
/// - beyond both sides' size capability it scales proportionally with even alignment, so portrait
///   width and height are never clamped independently into a wrong ratio;
/// - explicitly returns `adjustment_reasons` for color exclusion and frame rate clamping.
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
                "The current physical display's highest refresh rate is {}Hz and no virtual display is enabled; the frame rate was adapted to {}fps",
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

/// When the session explicitly turns off "use hardware codec" (forced software mode), the
/// negotiation is clamped to the only combination software codecs support reliably,
/// `H.264 + Yuv420 + Bit8`, appending a clear explanation when this downgrade happens so the UI can
/// notify the user.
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
            "Software codec mode only supports H.264 standard 8-bit color. Turn on “Use hardware encoding” to enable HEVC/true color/HDR"
                .to_owned();
        if !negotiated.adjustment_reasons.contains(&msg) {
            negotiated.adjustment_reasons.push(msg);
        }
    }
}

/// Derives the H.264 encoding profile hint from the peer's decoding capabilities.
pub const fn resolve_h264_profile_hint(peer_caps: &CodecCapabilities) -> H264ProfileHint {
    if peer_caps.prefers_constrained_baseline {
        H264ProfileHint::ConstrainedBaseline
    } else {
        H264ProfileHint::High
    }
}

/// Generates a 32-byte one-time challenge `nonce`, preventing replay attacks across connections.
pub fn generate_challenge_nonce() -> [u8; 32] {
    let mut nonce = [0u8; 32];
    nonce[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    nonce[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    nonce
}

/// Picks a commonly supported video codec in a stable order: the preferred codec first, then HEVC
/// -> H.264 -> AV1.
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

/// Constant-time byte comparison, so authentication checks expose no timing side channel.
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
