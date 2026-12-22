//! Video codec strategy module and factory: instantiates hardware low-latency codecs first,
//! degrading transparently and gracefully to OpenH264 on failure.
//! In non-desktop (`--no-default-features`) mode only the 100% pure Rust `annex_b` bitstream and
//! parameter set cache engine is exported.
//!
//! @author kongweiguang

pub mod annex_b;
#[cfg(feature = "desktop")]
pub mod fallback;
#[cfg(feature = "desktop")]
pub mod hw_guard;
#[cfg(all(feature = "desktop", target_os = "linux"))]
pub mod linux_probe;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod mac_vt_dec;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod mac_vt_enc;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod mac_vt_ffi;
#[cfg(feature = "desktop")]
pub mod mac_vt_policy;
#[cfg(feature = "desktop")]
pub mod probe;
#[cfg(feature = "desktop")]
pub mod probe_admission;
#[cfg(feature = "desktop")]
pub mod probe_deferred;
#[cfg(feature = "desktop")]
pub mod probe_isolated;
#[cfg(feature = "desktop")]
pub mod sw_openh264;
#[cfg(all(feature = "desktop", windows))]
pub mod win_d3d11_ayuv_shader;
#[cfg(all(feature = "desktop", windows))]
pub mod win_d3d11_shader;
#[cfg(all(feature = "desktop", windows))]
pub mod win_d3d11_vp;
#[cfg(all(feature = "desktop", windows))]
pub mod win_d3d11va_hevc;
pub mod win_hevc_dpb;
pub mod win_hevc_dxva;
pub mod win_hevc_syntax;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_common;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_d3d;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_dec;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_dec_format;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_enc;
#[cfg(all(feature = "desktop", windows))]
pub(crate) mod win_mf_enc_vram;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_probe;
#[cfg(all(feature = "desktop", windows))]
pub mod win_mf_tuning;
#[cfg(all(feature = "desktop", windows))]
pub mod win_nvenc_config;
#[cfg(all(feature = "desktop", windows))]
pub mod win_nvenc_ffi;
#[cfg(all(feature = "desktop", windows))]
pub mod win_nvenc_native;
#[cfg(all(feature = "desktop", windows))]
mod win_nvenc_surface;

/// Minimum target bitrate (32 kbps) of the legacy encoder compatibility interface, only for
/// existing public API callers.
/// Design: keeps the 32 kbps / 8 KiB behaviour of the existing `resolve_encoder_*` so external
/// callers are not broken;
/// actual encoders uniformly use the domain 64 kbps production floor of `clamp_encoder_*` below,
/// without raising split shares like 51 kbps back to 256 kbps.
pub const MIN_ENCODER_BITRATE_KBPS: u32 = 32;

/// Cap on the highest target bitrate encoders accept (kbps), sharing a single source of truth with
/// the domain layer's 500 Mbps streaming cap.
pub const MAX_ENCODER_BITRATE_KBPS: u32 = nndesk_domain::stream::MAX_STREAM_BITRATE_KBPS;

/// Encoder 1.5x burst bitrate cap (bps): compatible with a 500 Mbps custom bitrate and capped at
/// 600 Mbps.
const MAX_ENCODER_MAX_BITRATE_BPS: u32 = 600_000_000;
/// Encoder 0.5 second steady state VBV buffer byte floor (8 KiB), so very low shares are not
/// inflated by a 64 KiB floor into more than 1 second of video.
const MIN_ENCODER_VBV_BYTES: u32 = 8_192;
/// Encoder VBV buffer byte cap (16 MiB).
const MAX_ENCODER_VBV_BYTES: u32 = 16_000_000;

/// The legacy compatibility interface normalizes any target bitrate to `[32, 500_000] kbps`.
/// Constraint: only corrects 0 and out-of-range input; new production encode paths must not use
/// this interface, but the 64 kbps floor of `clamp_encoder_bitrate_kbps` instead.
pub fn resolve_encoder_bitrate_kbps(bitrate_kbps: u32) -> u32 {
    bitrate_kbps.clamp(MIN_ENCODER_BITRATE_KBPS, MAX_ENCODER_BITRATE_KBPS)
}

/// The legacy compatibility interface converts the target bitrate from kbps to bps, keeping the
/// original behaviour for existing external callers.
/// Constraint: cap 500000 kbps x 1000 = 500000000 bps; the OpenH264/MF/NVENC/VideoToolbox
/// production entries have switched to `clamp_encoder_bitrate_bps`.
pub fn resolve_encoder_bitrate_bps(bitrate_kbps: u32) -> u32 {
    resolve_encoder_bitrate_kbps(bitrate_kbps).saturating_mul(1_000)
}

/// The legacy compatibility interface computes the 1.5x momentary burst bitrate cap (bps), capped
/// at 600 Mbps.
/// Design: keeps the peak semantics for existing callers; production MF/NVENC compute it from the
/// same source through `clamp_encoder_max_bitrate_bps`.
pub fn resolve_encoder_max_bitrate_bps(bitrate_kbps: u32) -> u32 {
    let mean_bps = resolve_encoder_bitrate_bps(bitrate_kbps);
    mean_bps
        .saturating_add(mean_bps / 2)
        .clamp(mean_bps, MAX_ENCODER_MAX_BITRATE_BPS)
}

/// The legacy compatibility interface computes the 0.5 second VBV byte count, keeping an 8 KiB
/// floor for low shares.
/// Constraint: stays strictly a factor of 8 from `resolve_encoder_vbv_bits`; Windows production
/// paths use the 16 KiB canonical VBV helpers.
pub fn resolve_encoder_vbv_bytes(bitrate_kbps: u32) -> u32 {
    let mean_bps = resolve_encoder_bitrate_bps(bitrate_kbps);
    (mean_bps / 16).clamp(MIN_ENCODER_VBV_BYTES, MAX_ENCODER_VBV_BYTES)
}

/// Derives the 0.5 second VBV buffer size (bits) strictly x8 from the byte semantics, for the
/// legacy NVENC compatibility interface.
/// Constraint: the low share floor is 65536 bits = 8 KiB, always from the same source as
/// `resolve_encoder_vbv_bytes`;
/// new production encode paths must not use these 32 kbps/8 KiB compatibility semantics, but
/// `clamp_encoder_*` below and the canonical VBV helpers instead.
pub fn resolve_encoder_vbv_bits(bitrate_kbps: u32) -> u32 {
    resolve_encoder_vbv_bytes(bitrate_kbps).saturating_mul(8)
}

/// The 0.5 second VBV minimum byte count used uniformly by Windows production encode paths (16 KiB
/// = 131,072 bits).
///
/// Design: the old `resolve_encoder_*` compatibility interface keeps the 32 kbps/8 KiB semantics,
/// while actual encoders must use
/// 64 kbps/16 KiB, so the sum of low-budget multi-display shares is not raised; only Windows
/// NVENC/MF consume this constant, so other platforms produce no dead code.
#[cfg(all(feature = "desktop", windows))]
pub(crate) const MIN_CANONICAL_ENCODER_VBV_BYTES: u32 = 16 * 1024;
/// The 0.5 second VBV maximum byte count used uniformly by Windows production encode paths (16 MB).
#[cfg(all(feature = "desktop", windows))]
const MAX_CANONICAL_ENCODER_VBV_BYTES: u32 = 16_000_000;

/// Clamps production encoder bitrates to the domain's unified safe range `64..=500_000 kbps`.
///
/// Constraint: underlying encoders must not each hard-code 100/256 kbps and raise low multi-display
/// budgets; the single-stream config and UI
/// 256 kbps floor is still validated by the domain `StreamProfile`, and the old 32 kbps interface
/// is only for compatibility callers.
#[cfg(feature = "desktop")]
pub(crate) fn clamp_encoder_bitrate_kbps(bitrate_kbps: u32) -> u32 {
    bitrate_kbps.clamp(
        nndesk_domain::stream::MIN_ENCODER_BITRATE_KBPS,
        nndesk_domain::stream::MAX_STREAM_BITRATE_KBPS,
    )
}

/// Converts the production encoder target bitrate from kbps to uniformly clamped bps
/// (`64_000..=500_000_000`).
#[cfg(feature = "desktop")]
pub(crate) fn clamp_encoder_bitrate_bps(bitrate_kbps: u32) -> u32 {
    clamp_encoder_bitrate_kbps(bitrate_kbps).saturating_mul(1_000)
}

/// Computes the Windows production encoder's 1.5x burst bitrate, reusing the same 64 kbps average
/// bitrate source and capping at 600 Mbps.
#[cfg(all(feature = "desktop", windows))]
pub(crate) fn clamp_encoder_max_bitrate_bps(bitrate_kbps: u32) -> u32 {
    let mean_bps = clamp_encoder_bitrate_bps(bitrate_kbps);
    mean_bps
        .saturating_add(mean_bps / 2)
        .clamp(mean_bps, MAX_ENCODER_MAX_BITRATE_BPS)
}

/// Computes the Windows production encoder's VBV byte count by the `0.5s` ratio, clamped to
/// `16 KiB..=16 MB`.
///
/// Trade-off: the 16 KiB floor covers low-bitrate IDR bursts, while avoiding the old 64 KiB
/// reservoir inflating the 64~350 kbps branches by several seconds.
#[cfg(all(feature = "desktop", windows))]
pub(crate) fn encoder_vbv_bytes_for_half_second(bitrate_bps: u32) -> u32 {
    (bitrate_bps / 16).clamp(
        MIN_CANONICAL_ENCODER_VBV_BYTES,
        MAX_CANONICAL_ENCODER_VBV_BYTES,
    )
}

pub use annex_b::{
    ANNEX_B_START_CODE, AccessUnitSummary, AnnexBNal, ParameterSetCache, ParameterSetUpdate,
    is_complete_random_access_unit,
};
#[cfg(feature = "desktop")]
pub use fallback::{
    EffectiveVideoFormat, EncoderBackendChoice, EncoderCandidate, EncoderFallbackReason,
    EncoderSelectionOverride, EncoderSelectionRequest, SelectedEncoder,
    apply_effective_format_to_negotiation, codec_display_name, describe_fallback_reason,
    plan_encoder_candidates, select_encoder,
};
#[cfg(feature = "desktop")]
pub use hw_guard::{
    DISABLE_HW_CODEC_ENV_VAR, HW_CODEC_GUARD_FILENAME, HardwareCodecFaultRecord,
    HardwareCodecGuardState, clear_driver_fault_record, clear_hardware_codec_probe_unavailable,
    current_gpu_driver_fingerprint, current_guard_state_snapshot, describe_probe_exit_code,
    driver_fault_guard_path, format_exit_code_hex, hardware_codec_block_reason,
    is_genuine_native_crash_exit_code, is_genuine_native_crash_record, is_hardware_codec_allowed,
    is_hardware_codec_disabled_by_cli, is_hardware_codec_disabled_by_env,
    is_hardware_codec_driver_fault_tripped, is_hardware_codec_probe_unavailable,
    is_hardware_codec_user_enabled, load_driver_fault_record, parse_truthy_env_flag,
    platform_supports_hardware_codecs, platform_supports_hardware_codecs_for_os,
    resolve_effective_guard_state, save_driver_fault_record, score_dxgi_hardware_adapter_candidate,
    set_guard_state_snapshot, set_hardware_codec_disabled_by_cli, set_hardware_codec_driver_fault,
    set_hardware_codec_probe_unavailable, set_hardware_codec_user_enabled,
    should_reuse_driver_fault_record,
};
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use mac_vt_enc::{
    MacVtZeroCopyEncoder, ZeroCopyEncodedOutput, ZeroCopyEncoderWakeFn, mac_vt_zero_copy,
};
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub use mac_vt_ffi::mac_vt_ffi_pixel;
#[cfg(feature = "desktop")]
use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, H264ProfileHint, VideoDecoder, VideoEncoder},
};
#[cfg(feature = "desktop")]
use nndesk_domain::VideoCodecKind;
#[cfg(feature = "desktop")]
pub use probe::{
    CodecBackendKind, CodecDescriptor, CodecProbeReport, PreprobedFormatSupport,
    admit_validated_hardware_encoders, build_capabilities_from_descriptors, probe_local_codecs,
    probe_local_codecs_unpublished, software_only_codec_probe_report,
};
#[cfg(feature = "desktop")]
pub use probe_admission::{
    AdmittedMfEncoderInfo, admit_validated_hardware_encoders_dedup,
    clear_admitted_native_nvenc_codecs, is_mf_hardware_backend, is_native_nvenc_admitted_for,
    should_attempt_native_nvenc, should_try_native_nvenc, try_create_native_nvenc_if_admitted,
    try_native_nvenc_if_admitted, update_admitted_native_nvenc_codecs_from_report,
};
#[cfg(feature = "desktop")]
pub use probe_isolated::{
    CODEC_PROBE_CHILD_ENV_VAR, CODEC_PROBE_CLI_FLAG, CODEC_PROBE_STAGE_PREFIX,
    DEFAULT_CODEC_PROBE_TIMEOUT, DeferredCodecProbeOutcome, IsolatedCodecProbeOutcome,
    is_codec_probe_child_args, maybe_run_codec_probe_child_from_args, parse_last_probe_stage,
    probe_local_codecs_isolated, probe_local_codecs_isolated_deferred,
    probe_local_codecs_isolated_with_executable,
    probe_local_codecs_isolated_with_executable_for_platform, publish_deferred_codec_probe_outcome,
    run_codec_probe_child_and_exit_if_matched, try_short_circuit_isolated_probe_for_platform,
};
#[cfg(all(feature = "desktop", any(windows, target_os = "macos")))]
use tracing::info;
#[cfg(all(feature = "desktop", windows))]
use tracing::warn;
#[cfg(all(feature = "desktop", target_os = "macos"))]
use tracing::warn;

/// Video encoder factory: hardware first (NVENC / VideoToolbox / AMF / QSV), with transparent
/// on-demand fallback to OpenH264 software encoding.
#[cfg(feature = "desktop")]
pub struct EncoderFactory;

#[cfg(feature = "desktop")]
impl EncoderFactory {
    /// Only tries to construct a hardware encoder for the given codec, without cross-codec or
    /// software fallback.
    ///
    /// Constraint: lets the candidate strategy control the fallback order and failure attribution
    /// precisely, so the factory does not implicitly try software encoding again, occupying
    /// a hardware session twice or skipping the candidate the user requested.
    pub fn create_hardware(
        codec: VideoCodecKind,
        config: EncoderConfig,
    ) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
        Self::create_hardware_with_profile_hint(codec, config, H264ProfileHint::High)
    }

    /// Only constructs a hardware encoder for the given codec, passing the H.264 profile hint at
    /// construction time.
    /// Design: creating the session as High first and switching to Baseline afterwards forces a
    /// hardware session rebuild,
    /// and a setter failure cannot be passed back to the candidate selector, so it must be part of
    /// candidate construction.
    pub fn create_hardware_with_profile_hint(
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
    ) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
        if !hw_guard::platform_supports_hardware_codecs() {
            return Err(AppError::Media(
                "This platform does not support GPU hardware encoding yet; using OpenH264 software encoding".to_owned(),
            ));
        }
        if !hw_guard::is_hardware_codec_allowed() {
            return Err(AppError::Media(
                "Hardware encoding is disabled by the environment, user preference or the driver shield".to_owned(),
            ));
        }
        #[cfg(windows)]
        if matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match probe_admission::try_create_native_nvenc_if_admitted(codec, || {
                win_nvenc_native::NvencNativeEncoder::new_with_profile_hint(
                    codec,
                    config.clone(),
                    h264_profile_hint,
                )
            }) {
                Some(Ok(native)) => {
                    let backend = native.backend();
                    info!(
                        ?codec,
                        ?backend,
                        name = native.friendly_name(),
                        negotiated = ?native.negotiated_format(),
                        "已启用 Windows 原生 NVENC DirectX 11 超低延迟硬件编码器"
                    );
                    return Ok((backend, Box::new(native)));
                }
                Some(Err(err)) => {
                    warn!(
                        ?codec,
                        "原生 NVENC 初始化未命中，自动回退 Media Foundation 硬件 MFT：{err}"
                    );
                }
                None => {
                    info!(
                        ?codec,
                        "本机硬件探测未准入原生 NVENC，跳过原生路径直接尝试 Media Foundation 硬件 MFT"
                    );
                }
            }
            match win_mf_enc::MfHardwareEncoder::new_with_profile_hint(
                codec,
                config.clone(),
                h264_profile_hint,
            ) {
                Ok(hw) => {
                    let backend = hw.backend();
                    info!(
                        ?codec,
                        ?backend,
                        name = hw.friendly_name(),
                        "已启用 Windows Media Foundation 硬件视频编码器"
                    );
                    return Ok((backend, Box::new(hw)));
                }
                Err(err) => {
                    warn!(?codec, "Media Foundation 硬件编码器初始化失败：{err}");
                }
            }
        }

        #[cfg(target_os = "macos")]
        if matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match mac_vt_enc::MacVtEncoder::new_with_profile_hint(
                codec,
                config.clone(),
                h264_profile_hint,
            ) {
                Ok(vt) => {
                    info!(
                        ?codec,
                        backend = ?CodecBackendKind::VideoToolbox,
                        name = vt.friendly_name(),
                        low_latency = vt.is_low_latency_active(),
                        "已启用 macOS Apple VideoToolbox 硬件视频编码器"
                    );
                    return Ok((CodecBackendKind::VideoToolbox, Box::new(vt)));
                }
                Err(err) => {
                    warn!(?codec, "macOS VideoToolbox 硬件编码器初始化失败：{err}");
                }
            }
        }

        let _ = (config, h264_profile_hint);
        Err(AppError::Media(format!(
            "No usable {codec:?} hardware encoder in this environment"
        )))
    }

    /// Only constructs the OpenH264 software encoder; used for the explicit software fallback step
    /// of the candidate strategy.
    pub fn create_software_h264(
        config: EncoderConfig,
    ) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
        let sw = sw_openh264::OpenH264Encoder::new(config)?;
        Ok((CodecBackendKind::OpenH264Software, Box::new(sw)))
    }

    /// Creates the best available encoder; with `prefer_hardware` `true` it tries the platform
    /// native hardware encoder first, falling back gracefully to software encoding for H.264 on
    /// failure.
    pub fn create(
        codec: VideoCodecKind,
        config: EncoderConfig,
        prefer_hardware: bool,
    ) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
        let prefer_hardware = prefer_hardware
            && hw_guard::platform_supports_hardware_codecs()
            && hw_guard::is_hardware_codec_allowed();
        if prefer_hardware && let Ok(hw) = Self::create_hardware(codec, config.clone()) {
            return Ok(hw);
        }
        match codec {
            VideoCodecKind::H264 => Self::create_software_h264(config),
            other => Err(AppError::Media(format!(
                "No usable {other:?} hardware encoder in this environment, and only H.264 has a software fallback"
            ))),
        }
    }
}

/// Video decoder factory: platform native hardware decoding first, with transparent fallback to
/// OpenH264 software decoding.
#[cfg(feature = "desktop")]
pub struct DecoderFactory;

#[cfg(feature = "desktop")]
impl DecoderFactory {
    /// Creates the best available decoder; with `prefer_hardware` `true` it tries the platform
    /// native hardware decoder first, falling back to software decoding for H.264 on failure.
    pub fn create(
        codec: VideoCodecKind,
        prefer_hardware: bool,
    ) -> Result<(CodecBackendKind, Box<dyn VideoDecoder>), AppError> {
        let prefer_hardware = prefer_hardware
            && hw_guard::platform_supports_hardware_codecs()
            && hw_guard::is_hardware_codec_allowed();
        #[cfg(windows)]
        if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match win_mf_dec::MfHardwareDecoder::new(codec) {
                Ok(hw) => {
                    let backend = hw.backend();
                    info!(
                        ?codec,
                        ?backend,
                        name = hw.friendly_name(),
                        "已启用 Windows Media Foundation 硬件视频解码器"
                    );
                    return Ok((backend, Box::new(hw)));
                }
                Err(err) => {
                    warn!(
                        ?codec,
                        "MF 硬件解码器初始化未命中，尝试原生 D3D11VA / 优雅降级：{err}"
                    );
                }
            }
            if codec == VideoCodecKind::Hevc {
                match win_d3d11va_hevc::WinD3d11vaHevcDecoder::new() {
                    Ok(va) => {
                        info!(
                            ?codec,
                            backend = ?CodecBackendKind::D3d11vaNative,
                            "已启用零扩展依赖原生 D3D11VA HEVC 硬件视频解码器"
                        );
                        return Ok((CodecBackendKind::D3d11vaNative, Box::new(va)));
                    }
                    Err(err) => {
                        warn!(?codec, "原生 D3D11VA HEVC 解码器初始化失败：{err}");
                    }
                }
            }
        }

        #[cfg(target_os = "macos")]
        if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
            match mac_vt_dec::MacVtDecoder::new(codec) {
                Ok(vt) => {
                    let backend = CodecBackendKind::VideoToolbox;
                    info!(
                        ?codec,
                        ?backend,
                        name = vt.friendly_name(),
                        "已启用 macOS Apple VideoToolbox 硬件视频解码器"
                    );
                    return Ok((backend, Box::new(vt)));
                }
                Err(err) => {
                    warn!(
                        ?codec,
                        "macOS VideoToolbox 硬件解码器初始化失败，尝试优雅降级：{err}"
                    );
                }
            }
        }

        let _ = prefer_hardware;
        match codec {
            VideoCodecKind::H264 => {
                let sw = sw_openh264::OpenH264Decoder::new()?;
                Ok((CodecBackendKind::OpenH264Software, Box::new(sw)))
            }
            other => Err(AppError::Media(format!(
                "No usable {other:?} hardware decoder in this environment, and only H.264 has a software fallback"
            ))),
        }
    }
}

#[cfg(all(test, feature = "desktop"))]
#[path = "../../tests/unit/encoder_bitrate_budget.rs"]
mod encoder_bitrate_budget_tests;
