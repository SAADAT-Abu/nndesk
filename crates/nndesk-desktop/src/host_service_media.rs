//! 被控端屏幕采集与硬/软编码运行器后台拉起辅助函数（`host_service` 子模块）。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{
    AppError, CodecCapabilities,
    ports::media::{EncoderConfig, InputInjector},
    resolve_h264_profile_hint,
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    CaptureFactory, EffectiveVideoFormat, EncoderSelectionRequest, FrameBufferPool,
    HostMediaConfig, HostMediaRunner,
};
#[cfg(any(windows, target_os = "macos"))]
use tracing::info;
#[cfg(any(windows, target_os = "macos"))]
use tracing::warn;

use super::HostRuntimeDeps;
use crate::host_net_diag::{capture_backend_short_label, default_platform_capture_backend_label};

/// 被控端媒体运行器启动结果：同时携带权威生效编码格式、归一化配置与屏幕采集后端标签。
pub(crate) struct StartedHostMedia {
    pub runner: HostMediaRunner,
    pub paired_injector: Option<Box<dyn InputInjector>>,
    pub effective: EffectiveVideoFormat,
    pub encoder_config: EncoderConfig,
    pub hw_encode: bool,
    pub capture_backend: &'static str,
}

/// 由零拷贝硬件路径推导生效格式：H.264 固定 4:2:0 8-bit，HEVC 保留配置格式并标记硬件加速。
#[cfg(any(windows, target_os = "macos"))]
fn vram_effective_format(codec: VideoCodecKind, enc_cfg: &EncoderConfig) -> EffectiveVideoFormat {
    let mut effective = EffectiveVideoFormat::baseline_for(codec, enc_cfg);
    effective.hw_accelerated = true;
    effective
}

/// 在后台阻塞线程拉起被控端采集与编码运行器，并返回权威生效格式与采集后端名称。
pub(crate) async fn start_host_media_runner_with_meta(
    deps: &HostRuntimeDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    peer_capabilities: &CodecCapabilities,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    pair_injector: bool,
) -> Result<StartedHostMedia, AppError> {
    let request = EncoderSelectionRequest::new(
        codec,
        enc_cfg,
        deps.prefer_hardware_encoder,
        peer_capabilities.supported_codecs.clone(),
        resolve_h264_profile_hint(peer_capabilities),
    );
    start_host_media_runner_with_request(deps, request, media_config, pool, pair_injector).await
}

/// 按完整候选请求（含运行期 `resume_after` 恢复）启动被控端媒体运行器。
pub(crate) async fn start_host_media_runner_with_request(
    deps: &HostRuntimeDeps,
    request: EncoderSelectionRequest,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    pair_injector: bool,
) -> Result<StartedHostMedia, AppError> {
    let prefer_hw = request.prefer_hardware;
    let prefer_vram = deps.prefer_vram_zero_copy && request.resume_after.is_none();
    let h264_profile_hint = request.h264_profile_hint;
    let codec = request.codec;
    let enc_cfg = request.config.clone();
    let encoder_override = deps.encoder_override.clone();
    let use_paired = pair_injector && deps.use_paired_capture_and_input;
    let use_default_capture_factory = deps.use_paired_capture_and_input;
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (
        &prefer_vram,
        &prefer_hw,
        &codec,
        &enc_cfg,
        &h264_profile_hint,
    );
    let capturer_builder = Arc::clone(&deps.capturer_builder);
    tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        if prefer_vram
            && prefer_hw
            && nndesk_media::is_hardware_codec_allowed()
            && !nndesk_media::is_windows_remote_session()
        {
            let mut skip_mf_vram = false;
            // 原生 NVENC 必须经统一延迟门控先校验护盾与编码标准准入，再惰性探测 DLL 并构造，
            // 被拒时零驱动加载并保持后续 MF 零拷贝独立回退路径可用。
            if let Some(created) = nndesk_media::try_native_nvenc_if_admitted(
                codec,
                nndesk_media::is_native_nvenc_dll_available,
                || {
                    nndesk_media::NvencNativeEncoder::new_with_profile_hint(
                        codec,
                        enc_cfg.clone(),
                        h264_profile_hint,
                    )
                },
            ) {
                match created {
                    Ok(native_encoder) => {
                        match HostMediaRunner::spawn_native_nvenc_zero_copy(
                            native_encoder,
                            media_config.clone(),
                            pool.clone(),
                        ) {
                            Ok(runner) => {
                                info!(
                                    ?codec,
                                    width = enc_cfg.width,
                                    height = enc_cfg.height,
                                    fps = enc_cfg.target_fps,
                                    "The host enabled the native NVIDIA NVENC zero-copy GPU memory capture hardware encoding pipeline"
                                );
                                return Ok(StartedHostMedia {
                                    runner,
                                    paired_injector: None,
                                    effective: vram_effective_format(codec, &enc_cfg),
                                    encoder_config: enc_cfg.clone(),
                                    hw_encode: true,
                                    capture_backend: "DXGI",
                                });
                            }
                            Err(err) => {
                                if nndesk_media::is_dxgi_capture_unsupported_error(&err) {
                                    skip_mf_vram = true;
                                    warn!(
                                        "Native NVENC zero-copy failed because DXGI capture is unsupported; falling back directly to the standard capture encoding path: {err}"
                                    );
                                } else {
                                    warn!(
                                        "The native NVENC zero-copy pipeline failed to start; falling back transparently to the MF hardware MFT zero-copy path: {err}"
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            "The native NVENC encoder failed to initialize; falling back transparently to the MF hardware MFT zero-copy path: {err}"
                        );
                    }
                }
            }

            if !skip_mf_vram {
                match nndesk_media::MfHardwareEncoder::new_with_profile_hint(
                    codec,
                    enc_cfg.clone(),
                    h264_profile_hint,
                ) {
                    Ok(hw_encoder) => {
                        match HostMediaRunner::spawn_vram_zero_copy(
                            hw_encoder,
                            media_config.clone(),
                            pool.clone(),
                        ) {
                            Ok(runner) => {
                                info!(
                                    ?codec,
                                    width = enc_cfg.width,
                                    height = enc_cfg.height,
                                    fps = enc_cfg.target_fps,
                                    "The host enabled the Windows MF hardware MFT zero-copy GPU memory capture hardware encoding pipeline"
                                );
                                return Ok(StartedHostMedia {
                                    runner,
                                    paired_injector: None,
                                    effective: vram_effective_format(codec, &enc_cfg),
                                    encoder_config: enc_cfg.clone(),
                                    hw_encode: true,
                                    capture_backend: "DXGI",
                                });
                            }
                            Err(err) => {
                                warn!(
                                    "The MF hardware MFT zero-copy pipeline failed to start; falling back transparently to the standard capture encoding path: {err}"
                                );
                            }
                        }
                    }
                    Err(err) => {
                        warn!("The Media Foundation hardware encoder failed to initialize; falling back to the standard encoder factory path: {err}");
                    }
                }
            }
        }

        #[cfg(target_os = "macos")]
        if prefer_vram && prefer_hw && nndesk_media::is_hardware_codec_allowed() {
            let bp_probe: Option<nndesk_media::MacEncodeBackpressureProbe> =
                media_config.backpressure_hook.clone().map(|hook| {
                    Arc::new(move || hook.is_backpressured())
                        as nndesk_media::MacEncodeBackpressureProbe
                });
            match HostMediaRunner::spawn_mac_zero_copy_with_backpressure(
                codec,
                enc_cfg.clone(),
                h264_profile_hint,
                media_config.clone(),
                pool.clone(),
                bp_probe,
            ) {
                Ok(runner) => {
                    info!(
                        ?codec,
                        width = enc_cfg.width,
                        height = enc_cfg.height,
                        fps = enc_cfg.target_fps,
                        "The host enabled the macOS ScreenCaptureKit + VideoToolbox IOSurface zero-copy hardware encoding pipeline"
                    );
                    return Ok(StartedHostMedia {
                        runner,
                        paired_injector: None,
                        effective: vram_effective_format(codec, &enc_cfg),
                        encoder_config: enc_cfg.clone(),
                        hw_encode: true,
                        capture_backend: "SCK",
                    });
                }
                Err(err) => {
                    warn!("The macOS IOSurface zero-copy pipeline failed to start; falling back transparently to the standard capture encoding path: {err}");
                }
            }
        }

        let selected = nndesk_media::select_encoder(&request, encoder_override.as_ref(), None)?;
        let effective = selected.effective;
        let encoder_config = selected.config;
        let hw_encode = effective.hw_accelerated;
        let encoder = selected.encoder;
        if use_paired && !cfg!(windows) {
            let paired = CaptureFactory::create_host_capture_and_input_with_cursor_mode(
                Some(media_config.initial_display_id),
                pool.clone(),
                media_config.cursor_capture_mode,
            )?;
            let capture_backend = capture_backend_short_label(paired.backend);
            let runner = HostMediaRunner::spawn_validated(
                paired.capturer,
                encoder,
                media_config,
                Some(pool),
            )?;
            Ok(StartedHostMedia {
                runner,
                paired_injector: Some(paired.injector),
                effective,
                encoder_config,
                hw_encode,
                capture_backend,
            })
        } else {
            let display_id = media_config.initial_display_id;
            let requested_cursor_mode = media_config.cursor_capture_mode;
            let runner = if use_default_capture_factory {
                let (_, capturer) = CaptureFactory::create_with_cursor_mode(
                    Some(display_id),
                    pool.clone(),
                    requested_cursor_mode,
                )?;
                HostMediaRunner::spawn_validated(
                    capturer,
                    encoder,
                    media_config,
                    Some(pool),
                )?
            } else {
                let pool_for_cap = pool.clone();
                HostMediaRunner::spawn_validated_with_capturer_builder(
                    move || {
                        let mut capturer = (capturer_builder)(display_id, pool_for_cap)?;
                        capturer.set_cursor_capture_mode(requested_cursor_mode)?;
                        Ok(capturer)
                    },
                    encoder,
                    media_config,
                    Some(pool),
                )?
            };
            let capture_backend = runner
                .capture_backend_label()
                .unwrap_or_else(default_platform_capture_backend_label);
            Ok(StartedHostMedia {
                runner,
                paired_injector: None,
                effective,
                encoder_config,
                hw_encode,
                capture_backend,
            })
        }
    })
    .await
    .map_err(|err| AppError::Internal(format!("The background task starting the host media pipeline terminated abnormally: {err}")))?
}
