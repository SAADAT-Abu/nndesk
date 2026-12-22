//! 无头被控端平台显存零拷贝媒体管线启动器（Windows NVENC/MF 与 macOS SCK+VT，作为 `session_pumps_media` 子模块）。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::sync::Arc;

use nndesk_application::ports::media::{EncoderConfig, H264ProfileHint};
use nndesk_domain::VideoCodecKind;
#[cfg(any(windows, target_os = "macos"))]
use nndesk_media::EffectiveVideoFormat;
#[cfg(any(windows, target_os = "macos"))]
use nndesk_media::HostMediaRunner;
use nndesk_media::{FrameBufferPool, HostMediaConfig};
#[cfg(any(windows, target_os = "macos"))]
use tracing::{info, warn};

use super::StartedHostMedia;

/// 由零拷贝硬件编码器推导权威生效格式：H.264 固定 4:2:0 8-bit，HEVC 保留请求格式但标记硬件加速。
#[cfg(any(windows, target_os = "macos"))]
fn hardware_effective_format(
    codec: VideoCodecKind,
    enc_cfg: &EncoderConfig,
) -> EffectiveVideoFormat {
    let mut effective = EffectiveVideoFormat::baseline_for(codec, enc_cfg);
    effective.hw_accelerated = true;
    effective
}

/// 按当前操作系统尝试启动平台显存零拷贝采集编码管线（失败时记录告警并返回 `None` 由调用方透明回退）。
pub(super) fn try_spawn_zero_copy_host_runner(
    prefer_vram: bool,
    prefer_hw: bool,
    codec: VideoCodecKind,
    enc_cfg: &EncoderConfig,
    h264_hint: H264ProfileHint,
    media_config: &HostMediaConfig,
    pool: &FrameBufferPool,
) -> Option<StartedHostMedia> {
    if !prefer_vram || !prefer_hw || !nndesk_media::is_hardware_codec_allowed() {
        return None;
    }

    #[cfg(windows)]
    if !nndesk_media::is_windows_remote_session() {
        let mut skip_mf_vram = false;
        // 先检验全局护盾与编码标准准入，通过后才惰性加载 NVENC DLL 并构造编码器。
        if let Some(created) = nndesk_media::try_native_nvenc_if_admitted(
            codec,
            nndesk_media::is_native_nvenc_dll_available,
            || {
                nndesk_media::NvencNativeEncoder::new_with_profile_hint(
                    codec,
                    enc_cfg.clone(),
                    h264_hint,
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
                                "The headless host enabled the native NVIDIA NVENC zero-copy video memory encoding pipeline"
                            );
                            return Some(StartedHostMedia {
                                runner,
                                effective: hardware_effective_format(codec, enc_cfg),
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
                                    "The native NVENC zero-copy video memory pipeline failed to start; falling back to MF hardware zero-copy: {err}"
                                );
                            }
                        }
                    }
                }
                Err(err) => warn!(
                    "Native NVENC initialization failed; falling back to MF hardware zero-copy: {err}"
                ),
            }
        }

        if !skip_mf_vram {
            match nndesk_media::MfHardwareEncoder::new_with_profile_hint(
                codec,
                enc_cfg.clone(),
                h264_hint,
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
                                "The headless host enabled the Windows MF hardware MFT zero-copy video memory encoding pipeline"
                            );
                            return Some(StartedHostMedia {
                                runner,
                                effective: hardware_effective_format(codec, enc_cfg),
                                encoder_config: enc_cfg.clone(),
                                hw_encode: true,
                                capture_backend: "DXGI",
                            });
                        }
                        Err(err) => {
                            warn!(
                                "The MF hardware MFT zero-copy pipeline failed to start; falling back to the standard capture encoding path: {err}"
                            );
                        }
                    }
                }
                Err(err) => warn!(
                    "Media Foundation hardware encoder initialization failed; falling back to the standard encoder factory: {err}"
                ),
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let bp_probe: Option<nndesk_media::MacEncodeBackpressureProbe> =
            media_config.backpressure_hook.clone().map(|hook| {
                Arc::new(move || hook.is_backpressured())
                    as nndesk_media::MacEncodeBackpressureProbe
            });
        match HostMediaRunner::spawn_mac_zero_copy_with_backpressure(
            codec,
            enc_cfg.clone(),
            h264_hint,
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
                    "The headless host enabled the macOS ScreenCaptureKit + VideoToolbox IOSurface zero-copy hardware encoding pipeline"
                );
                return Some(StartedHostMedia {
                    runner,
                    effective: hardware_effective_format(codec, enc_cfg),
                    encoder_config: enc_cfg.clone(),
                    hw_encode: true,
                    capture_backend: "SCK",
                });
            }
            Err(err) => {
                warn!(
                    "The macOS IOSurface zero-copy pipeline failed to start; falling back to the standard capture encoding path: {err}"
                );
            }
        }
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (codec, enc_cfg, h264_hint, media_config, pool);

    None
}
