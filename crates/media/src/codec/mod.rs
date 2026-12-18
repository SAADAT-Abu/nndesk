//! 视频编解码器策略模块与工厂：优先实例化硬件低延迟编解码器，失败时透明优雅降级至 OpenH264。
//! 非桌面（`--no-default-features`）模式下仅导出 100% 纯 Rust 的 `annex_b` 比特流与参数集缓存引擎。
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
    save_driver_fault_record, score_dxgi_hardware_adapter_candidate, set_guard_state_snapshot,
    set_hardware_codec_disabled_by_cli, set_hardware_codec_driver_fault,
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
    probe_local_codecs_isolated_with_executable, publish_deferred_codec_probe_outcome,
    run_codec_probe_child_and_exit_if_matched,
};
#[cfg(all(feature = "desktop", any(windows, target_os = "macos")))]
use tracing::info;
#[cfg(all(feature = "desktop", windows))]
use tracing::warn;
#[cfg(all(feature = "desktop", target_os = "macos"))]
use tracing::warn;

/// 视频编码器工厂：硬件优先（NVENC / VideoToolbox / AMF / QSV）并支持按需透明回退到 OpenH264 软编。
#[cfg(feature = "desktop")]
pub struct EncoderFactory;

#[cfg(feature = "desktop")]
impl EncoderFactory {
    /// 仅尝试构造指定编码标准的硬件编码器，不做跨编码标准或软编回退。
    ///
    /// 约束：供候选策略精确控制回退顺序与失败归因，避免工厂内部再次隐式尝试软编导致重复占用
    /// 硬件会话或跳过用户请求的候选。
    pub fn create_hardware(
        codec: VideoCodecKind,
        config: EncoderConfig,
    ) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
        Self::create_hardware_with_profile_hint(codec, config, H264ProfileHint::High)
    }

    /// 仅构造指定编码标准的硬件编码器，并在构造阶段传入 H.264 档次提示。
    /// 设计原因：先按 High 建会话再事后切换 Baseline 会强制重建硬件会话，
    /// 且 setter 失败无法回传给候选选择器，故必须作为候选构造的一部分。
    pub fn create_hardware_with_profile_hint(
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
    ) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
        if !hw_guard::is_hardware_codec_allowed() {
            return Err(AppError::Media(
                "当前硬件编解码受环境、用户偏好或驱动护盾禁用".to_owned(),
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
            "当前环境无可用 {codec:?} 硬件编码器"
        )))
    }

    /// 仅构造 OpenH264 软件编码器；用于候选策略中的显式软编兜底步骤。
    pub fn create_software_h264(
        config: EncoderConfig,
    ) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
        let sw = sw_openh264::OpenH264Encoder::new(config)?;
        Ok((CodecBackendKind::OpenH264Software, Box::new(sw)))
    }

    /// 创建最佳可用编码器；`prefer_hardware` 为 `true` 时优先尝试平台原生硬件编码器，失败则对 H.264 优雅回退软编。
    pub fn create(
        codec: VideoCodecKind,
        config: EncoderConfig,
        prefer_hardware: bool,
    ) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
        let prefer_hardware = prefer_hardware && hw_guard::is_hardware_codec_allowed();
        if prefer_hardware && let Ok(hw) = Self::create_hardware(codec, config.clone()) {
            return Ok(hw);
        }
        match codec {
            VideoCodecKind::H264 => Self::create_software_h264(config),
            other => Err(AppError::Media(format!(
                "当前环境无可用的 {other:?} 硬件编码器，且仅 H.264 提供软件兜底"
            ))),
        }
    }
}

/// 视频解码器工厂：平台原生硬件解码优先并支持透明回退到 OpenH264 软解。
#[cfg(feature = "desktop")]
pub struct DecoderFactory;

#[cfg(feature = "desktop")]
impl DecoderFactory {
    /// 创建最佳可用解码器；`prefer_hardware` 为 `true` 时优先尝试平台原生硬件解码器，失败则对 H.264 回退软解。
    pub fn create(
        codec: VideoCodecKind,
        prefer_hardware: bool,
    ) -> Result<(CodecBackendKind, Box<dyn VideoDecoder>), AppError> {
        let prefer_hardware = prefer_hardware && hw_guard::is_hardware_codec_allowed();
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
                "当前环境无可用的 {other:?} 硬件解码器，且仅 H.264 提供软件兜底"
            ))),
        }
    }
}
