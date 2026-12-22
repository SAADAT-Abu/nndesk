//! macOS module for the shared VideoToolbox encode session lifetime guard, the Apple Silicon 2.4x
//! speedup property configurator
//! (including `"HEVC_Main444_AutoLevel"` 4:4:4 negotiation fallback, `"ThroughputMode" = 5` and
//! `0.5s / 1.35x` `DataRateLimits`)
//! and `CMSampleBuffer` -> Annex-B extraction helpers (shared by `MacVtEncoder` and
//! `MacVtZeroCopyEncoder`).
//!
//! @author kongweiguang

use std::{ffi::c_void, ptr};

use nndesk_application::{AppError, ports::media::EncoderConfig};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use tracing::{debug, info, warn};

use crate::codec::{
    clamp_encoder_bitrate_bps, clamp_encoder_bitrate_kbps,
    mac_vt_ffi::{
        CM_TIME_INVALID, CfDictBuilder, CfTypeRef, K_CF_ALLOCATOR_DEFAULT, K_CF_BOOLEAN_FALSE,
        K_CF_BOOLEAN_TRUE, K_VT_COMP_PROP_ALLOW_FRAME_REORDERING, K_VT_COMP_PROP_ALLOW_OPEN_GOP,
        K_VT_COMP_PROP_ALLOW_TEMPORAL_COMPRESSION, K_VT_COMP_PROP_AVERAGE_BIT_RATE,
        K_VT_COMP_PROP_COLOR_PRIMARIES, K_VT_COMP_PROP_ENABLE_LTR,
        K_VT_COMP_PROP_EXPECTED_FRAME_RATE, K_VT_COMP_PROP_MAX_KEY_FRAME_INTERVAL,
        K_VT_COMP_PROP_PRIORITIZE_SPEED, K_VT_COMP_PROP_PROFILE_LEVEL, K_VT_COMP_PROP_REAL_TIME,
        K_VT_COMP_PROP_TRANSFER_FUNCTION, K_VT_COMP_PROP_USING_HW_ENCODER,
        K_VT_COMP_PROP_YCBCR_MATRIX, K_VT_ENC_SPEC_ENABLE_HW, K_VT_ENC_SPEC_ENABLE_LOW_LATENCY,
        K_VT_ENC_SPEC_REQUIRE_HW, K_VT_ENCODE_FRAME_OPTION_FORCE_KEY_FRAME,
        K_VT_PROFILE_H264_BASELINE_AUTO, K_VT_PROFILE_H264_HIGH_AUTO, K_VT_PROFILE_HEVC_MAIN_AUTO,
        K_VT_PROFILE_HEVC_MAIN10_AUTO, OsStatus, VtCompressionOutputCallback,
        VtCompressionSessionRef, cf_boolean_get_value, cf_release, create_cf_str, vt_codec_type,
        vt_colorimetry_refs, vt_compression_session_complete_frames, vt_compression_session_create,
        vt_compression_session_invalidate, vt_compression_session_prepare_to_encode_frames,
        vt_session_copy_property, vt_set_data_rate_limit, vt_set_i32_property,
        vt_set_named_i32_property, vt_set_property,
    },
    mac_vt_policy::{
        cap_expected_fps, compute_data_rate_limit, select_vt_colorimetry,
        should_apply_data_rate_limits, should_flush_each_frame, should_try_low_latency,
    },
};

/// Explicit long GOP keyframe interval (60,000 frames), preventing VideoToolbox from automatically
/// inserting large unrequested IDRs at the default ~120 frames (2s).
const VT_EXPLICIT_LONG_GOP_FRAMES: i32 = 60_000;

/// Apple Silicon hardware media engine full-frequency throughput tier (the private best-effort
/// property `"ThroughputMode" = 5`).
const VT_APPLE_SILICON_THROUGHPUT_MODE: i32 = 5;

/// `VTCompressionSessionRef` RAII guard: normal drop destroys strictly in the order
/// `CompleteFrames -> Invalidate -> CFRelease`;
/// when the session is discarded as broken after a timeout or `-12903`, the possibly blocking
/// `CompleteFrames` is skipped and it goes straight to `Invalidate -> CFRelease`.
pub(crate) struct VtCompressionSessionGuard {
    pub(crate) raw: VtCompressionSessionRef,
    pub(crate) skip_complete_on_drop: bool,
}

impl Drop for VtCompressionSessionGuard {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: invalidates the session first to stop every in-flight callback, then releases
            // the CoreFoundation reference.
            unsafe {
                if !self.skip_complete_on_drop {
                    vt_compression_session_complete_frames(self.raw, CM_TIME_INVALID);
                }
                vt_compression_session_invalidate(self.raw);
                cf_release(self.raw as CfTypeRef);
            }
            self.raw = ptr::null_mut();
        }
    }
}

/// Summary returned for a created hardware encode session with all properties configured.
pub(crate) struct ConfiguredVtSession {
    pub(crate) guard: VtCompressionSessionGuard,
    pub(crate) low_latency_active: bool,
    pub(crate) flush_each_frame: bool,
    pub(crate) is_hdr10: bool,
    pub(crate) actual_chroma_444: bool,
    /// Whether the session actually runs on a hardware encoder; a successful lenient `EnableHW`
    /// creation does not mean hardware is really used.
    pub(crate) using_hardware: bool,
}

/// Creates and configures `VTCompressionSession` per the Wave 3 speedup strategy:
/// - only H.264 `<= 2560x1600` tries `EnableLowLatencyRateControl`; HEVC uses the async real-time
///   pipeline;
/// - when HEVC requests `ChromaSubsampling::Yuv444` it prefers configuring
///   `"HEVC_Main444_AutoLevel"`, falling back gracefully to `Main` 4:2:0 when unsupported;
/// - configures `PrioritizeEncodingSpeedOverQuality = true`, `AllowOpenGOP = false`,
///   `"ThroughputMode" = 5` and `0.5s / 1.35x` `DataRateLimits`.
pub(crate) fn build_configured_vt_session(
    codec: VideoCodecKind,
    config: &EncoderConfig,
    constrained_baseline: bool,
    callback: VtCompressionOutputCallback,
    refcon: *mut c_void,
) -> Result<ConfiguredVtSession, AppError> {
    let codec_type = vt_codec_type(codec)
        .ok_or_else(|| AppError::Media(format!("Unsupported VideoToolbox codec: {codec:?}")))?;
    let try_ll = should_try_low_latency(codec, config.width, config.height);

    let (guard, low_latency_active) = if try_ll {
        match create_raw_vt_session(
            codec,
            codec_type,
            config.width,
            config.height,
            true,
            callback,
            refcon,
        ) {
            Ok(g) => (g, true),
            Err(err) => {
                info!(
                    ?codec,
                    "VideoToolbox 低延迟速率控制不可用，自动回退标准实时模式：{err}"
                );
                (
                    create_raw_vt_session(
                        codec,
                        codec_type,
                        config.width,
                        config.height,
                        false,
                        callback,
                        refcon,
                    )?,
                    false,
                )
            }
        }
    } else {
        (
            create_raw_vt_session(
                codec,
                codec_type,
                config.width,
                config.height,
                false,
                callback,
                refcon,
            )?,
            false,
        )
    };

    let flush_each_frame = should_flush_each_frame(codec, low_latency_active);
    let (is_hdr10, actual_chroma_444) = configure_session_properties(
        guard.raw,
        codec,
        config,
        constrained_baseline,
        low_latency_active,
    )?;

    // A lenient EnableHW creation may land on a software encoder: hardware vs. software is judged
    // by the actual session properties, so the upper layer does not falsely report hardware
    // acceleration.
    let using_hardware = unsafe {
        let mut value = std::ptr::null();
        let st = vt_session_copy_property(
            guard.raw,
            K_VT_COMP_PROP_USING_HW_ENCODER,
            std::ptr::null(),
            &mut value,
        );
        if st == 0 && !value.is_null() {
            let hw = cf_boolean_get_value(value) != 0;
            cf_release(value);
            hw
        } else {
            false
        }
    };

    // SAFETY: `guard.raw` is a valid hardware session whose properties were just written.
    let prep_st = unsafe { vt_compression_session_prepare_to_encode_frames(guard.raw) };
    if prep_st != 0 {
        warn!(
            ?codec,
            status = prep_st,
            "VTCompressionSessionPrepareToEncodeFrames 返回非零状态"
        );
    }

    Ok(ConfiguredVtSession {
        guard,
        low_latency_active,
        flush_each_frame,
        is_hdr10,
        actual_chroma_444,
        using_hardware,
    })
}

/// Prefers creating a hardware session with `RequireHardwareAcceleratedVideoEncoder`, falling back
/// to `EnableHW` when needed.
fn create_raw_vt_session(
    codec: VideoCodecKind,
    codec_type: u32,
    width: u32,
    height: u32,
    low_latency: bool,
    callback: VtCompressionOutputCallback,
    refcon: *mut c_void,
) -> Result<VtCompressionSessionGuard, AppError> {
    let mut last_status: OsStatus = 0;
    for require_hw in [true, false] {
        let mut spec = CfDictBuilder::new(3)?;
        // SAFETY: system static key constants are read-only.
        unsafe {
            spec.set_bool(K_VT_ENC_SPEC_ENABLE_HW, true);
            if require_hw {
                spec.set_bool(K_VT_ENC_SPEC_REQUIRE_HW, true);
            }
            if low_latency {
                spec.set_bool(K_VT_ENC_SPEC_ENABLE_LOW_LATENCY, true);
            }
        }
        let mut raw_session: VtCompressionSessionRef = ptr::null_mut();
        // SAFETY: the `refcon` heap address is stable with a lifetime strictly longer than the
        // session.
        let status = unsafe {
            vt_compression_session_create(
                K_CF_ALLOCATOR_DEFAULT,
                width as i32,
                height as i32,
                codec_type,
                spec.as_dict(),
                ptr::null(),
                ptr::null(),
                Some(callback),
                refcon,
                &mut raw_session,
            )
        };
        if status == 0 && !raw_session.is_null() {
            if !require_hw {
                warn!(
                    ?codec,
                    low_latency, "VideoToolbox 强制硬件规格未命中，按 EnableHW 降级创建会话"
                );
            }
            return Ok(VtCompressionSessionGuard {
                raw: raw_session,
                skip_complete_on_drop: false,
            });
        }
        last_status = status;
    }
    Err(AppError::Media(format!(
        "VTCompressionSessionCreate failed (low_latency={low_latency}): OSStatus={last_status}"
    )))
}

/// Writes the real-time, zero reorder, speed priority, no OpenGOP, 4:4:4 / 10-bit ProfileLevel,
/// ThroughputMode, bitrate and color properties.
fn configure_session_properties(
    raw: VtCompressionSessionRef,
    codec: VideoCodecKind,
    config: &EncoderConfig,
    constrained_baseline: bool,
    low_latency: bool,
) -> Result<(bool, bool), AppError> {
    let is_10bit = codec == VideoCodecKind::Hevc && config.color_depth == ColorDepth::Bit10;
    let want_444 =
        codec == VideoCodecKind::Hevc && !is_10bit && config.chroma == ChromaSubsampling::Yuv444;
    let mut actual_444 = false;

    // SAFETY: every system static property key constant is read-only.
    unsafe {
        log_if_rejected(
            "RealTime",
            vt_set_property(raw, K_VT_COMP_PROP_REAL_TIME, K_CF_BOOLEAN_TRUE),
        );
        log_if_rejected(
            "AllowFrameReordering",
            vt_set_property(
                raw,
                K_VT_COMP_PROP_ALLOW_FRAME_REORDERING,
                K_CF_BOOLEAN_FALSE,
            ),
        );
        if !low_latency {
            log_if_rejected(
                "PrioritizeEncodingSpeedOverQuality",
                vt_set_property(raw, K_VT_COMP_PROP_PRIORITIZE_SPEED, K_CF_BOOLEAN_TRUE),
            );
        }
        log_if_rejected(
            "AllowOpenGOP",
            vt_set_property(raw, K_VT_COMP_PROP_ALLOW_OPEN_GOP, K_CF_BOOLEAN_FALSE),
        );
        log_if_rejected(
            "AllowTemporalCompression",
            vt_set_property(
                raw,
                K_VT_COMP_PROP_ALLOW_TEMPORAL_COMPRESSION,
                K_CF_BOOLEAN_TRUE,
            ),
        );
        if codec == VideoCodecKind::H264 {
            log_if_rejected(
                "EnableLTR",
                vt_set_property(raw, K_VT_COMP_PROP_ENABLE_LTR, K_CF_BOOLEAN_FALSE),
            );
        }

        match codec {
            VideoCodecKind::Hevc => {
                if is_10bit {
                    let st = vt_set_property(
                        raw,
                        K_VT_COMP_PROP_PROFILE_LEVEL,
                        K_VT_PROFILE_HEVC_MAIN10_AUTO,
                    );
                    if st != 0 {
                        return Err(AppError::Media(format!(
                            "VideoToolbox rejected the HEVC Main10 profile: OSStatus={st}"
                        )));
                    }
                } else if want_444 {
                    let st_444 = create_cf_str("HEVC_Main444_AutoLevel").map_or(-1, |pf| {
                        vt_set_property(raw, K_VT_COMP_PROP_PROFILE_LEVEL, pf.as_ptr())
                    });
                    if st_444 == 0 {
                        actual_444 = true;
                    } else {
                        warn!(
                            status = st_444,
                            "VideoToolbox 拒绝 HEVC_Main444_AutoLevel，自动优雅回退 HEVC Main 4:2:0"
                        );
                        log_if_rejected(
                            "ProfileLevel(HEVC_Main)",
                            vt_set_property(
                                raw,
                                K_VT_COMP_PROP_PROFILE_LEVEL,
                                K_VT_PROFILE_HEVC_MAIN_AUTO,
                            ),
                        );
                    }
                } else {
                    log_if_rejected(
                        "ProfileLevel(HEVC_Main)",
                        vt_set_property(
                            raw,
                            K_VT_COMP_PROP_PROFILE_LEVEL,
                            K_VT_PROFILE_HEVC_MAIN_AUTO,
                        ),
                    );
                }
                // Best-effort request for the Apple Silicon media engine's highest throughput
                // frequency, silently ignored on unsupported models.
                let _ = vt_set_named_i32_property(
                    raw,
                    "ThroughputMode",
                    VT_APPLE_SILICON_THROUGHPUT_MODE,
                );
            }
            VideoCodecKind::H264 => {
                let profile = if constrained_baseline {
                    K_VT_PROFILE_H264_BASELINE_AUTO
                } else {
                    K_VT_PROFILE_H264_HIGH_AUTO
                };
                log_if_rejected(
                    "ProfileLevel(H264)",
                    vt_set_property(raw, K_VT_COMP_PROP_PROFILE_LEVEL, profile),
                );
            }
            VideoCodecKind::Av1 => {
                return Err(AppError::Media(
                    "VideoToolbox does not support AV1 encoding".to_owned(),
                ));
            }
        }

        apply_vt_rate_and_fps(raw, codec, config, None, low_latency);

        log_if_rejected(
            "MaxKeyFrameInterval",
            vt_set_i32_property(
                raw,
                K_VT_COMP_PROP_MAX_KEY_FRAME_INTERVAL,
                VT_EXPLICIT_LONG_GOP_FRAMES,
            ),
        );

        let colorimetry = select_vt_colorimetry(codec, config.color_depth);
        let (primaries, transfer, matrix) = vt_colorimetry_refs(colorimetry);
        log_if_rejected(
            "ColorPrimaries",
            vt_set_property(raw, K_VT_COMP_PROP_COLOR_PRIMARIES, primaries),
        );
        log_if_rejected(
            "TransferFunction",
            vt_set_property(raw, K_VT_COMP_PROP_TRANSFER_FUNCTION, transfer),
        );
        log_if_rejected(
            "YCbCrMatrix",
            vt_set_property(raw, K_VT_COMP_PROP_YCBCR_MATRIX, matrix),
        );
        Ok((colorimetry.is_hdr10, actual_444))
    }
}

/// Applies or hot updates the bitrate (including `0.5s / 1.35x` `DataRateLimits`
/// ascending/descending order protection) and the Level 5.2 frame rate cap.
/// Constraint: the average kbps and `AverageBitRate` bps are normalized uniformly through the
/// shared encoder bitrate contract, keeping the 51/106 kbps low multi-display shares;
/// `DataRateLimits` keeps the existing `0.5s / 1.35x` burst strategy, but must use the same
/// normalized kbps, so a separate floor cannot raise the budget.
pub(crate) fn apply_vt_rate_and_fps(
    raw: VtCompressionSessionRef,
    codec: VideoCodecKind,
    config: &EncoderConfig,
    prev_bitrate_kbps: Option<u32>,
    low_latency: bool,
) {
    let clamped_kbps = clamp_encoder_bitrate_kbps(config.bitrate_kbps);
    // The cap 500_000 kbps -> 500_000_000 bps is positive and below i32::MAX, and the explicit
    // clamp keeps the conversion absolutely safe.
    let bitrate_bps = clamp_encoder_bitrate_bps(config.bitrate_kbps).min(i32::MAX as u32) as i32;
    let limit = compute_data_rate_limit(clamped_kbps);
    let apply_limits = should_apply_data_rate_limits(low_latency);
    let lowering =
        prev_bitrate_kbps.is_some_and(|prev| clamped_kbps < clamp_encoder_bitrate_kbps(prev));

    let expected_fps =
        cap_expected_fps(codec, config.width, config.height, config.target_fps.max(1));
    if expected_fps != config.target_fps {
        debug!(
            requested = config.target_fps,
            capped = expected_fps,
            "H.264 ExpectedFrameRate 已按 Level 5.2 MaxMBPS 封顶"
        );
    }

    // SAFETY: system static keys are read-only.
    unsafe {
        if lowering && apply_limits {
            log_if_rejected("DataRateLimits", vt_set_data_rate_limit(raw, limit));
            log_if_rejected(
                "AverageBitRate",
                vt_set_i32_property(raw, K_VT_COMP_PROP_AVERAGE_BIT_RATE, bitrate_bps),
            );
        } else {
            log_if_rejected(
                "AverageBitRate",
                vt_set_i32_property(raw, K_VT_COMP_PROP_AVERAGE_BIT_RATE, bitrate_bps),
            );
            if apply_limits {
                log_if_rejected("DataRateLimits", vt_set_data_rate_limit(raw, limit));
            }
        }
        log_if_rejected(
            "ExpectedFrameRate",
            vt_set_i32_property(
                raw,
                K_VT_COMP_PROP_EXPECTED_FRAME_RATE,
                i32::from(expected_fps),
            ),
        );
    }
}

/// Validates the input codec, bit depth and resolution for the VideoToolbox hardware encoder.
pub(crate) fn validate_vt_encoder_config(
    codec: VideoCodecKind,
    config: &EncoderConfig,
) -> Result<(), AppError> {
    if vt_codec_type(codec).is_none() {
        return Err(AppError::Media(format!(
            "The macOS VideoToolbox hardware encoder does not support {codec:?}"
        )));
    }
    if codec == VideoCodecKind::H264 && config.color_depth == ColorDepth::Bit10 {
        return Err(AppError::Media(
            "macOS VideoToolbox does not support 10-bit H.264 encoding".to_owned(),
        ));
    }
    if config.width == 0 || config.height == 0 {
        return Err(AppError::Media(format!(
            "Invalid encoding resolution: {}x{}",
            config.width, config.height
        )));
    }
    Ok(())
}

/// Builds the `kVTEncodeFrameOptionKey_ForceKeyFrame = true` frame-level options dictionary on
/// demand.
pub(crate) fn build_force_keyframe_options(
    force_idr: bool,
) -> Result<Option<CfDictBuilder>, AppError> {
    if !force_idr {
        return Ok(None);
    }
    let mut dict = CfDictBuilder::new(1)?;
    // SAFETY: system static key constants are read-only.
    unsafe { dict.set_bool(K_VT_ENCODE_FRAME_OPTION_FORCE_KEY_FRAME, true) };
    Ok(Some(dict))
}

/// Logs a diagnostic when VideoToolbox refuses a non-fatal optional property.
fn log_if_rejected(name: &str, status: OsStatus) {
    if status != 0 {
        warn!(property = name, status, "VideoToolbox 拒绝编码属性设置");
    }
}
