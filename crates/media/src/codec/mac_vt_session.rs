//! macOS VideoToolbox 编码会话公共生命周期守卫、Apple Silicon 2.4x 提速属性配置器
//!（含 `"HEVC_Main444_AutoLevel"` 4:4:4 协商回退、`"ThroughputMode" = 5`、`0.5s / 1.35x` `DataRateLimits`）
//! 及 `CMSampleBuffer` -> Annex-B 提取辅助模块（供 `MacVtEncoder` 与 `MacVtZeroCopyEncoder` 共享）。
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

/// 显式长 GOP 关键帧间隔（60,000 帧），防止 VideoToolbox 使用默认 ~120 帧（2s）自动插入大体积非请求 IDR。
const VT_EXPLICIT_LONG_GOP_FRAMES: i32 = 60_000;

/// Apple Silicon 硬件媒体引擎满频吞吐档位（私有最佳努力属性 `"ThroughputMode" = 5`）。
const VT_APPLE_SILICON_THROUGHPUT_MODE: i32 = 5;

/// `VTCompressionSessionRef` RAII 守卫：常规析构严格按 `CompleteFrames → Invalidate → CFRelease` 销毁；
/// 当会话因超时或 `-12903` 损坏废弃时，跳过可能阻塞的 `CompleteFrames` 直接 `Invalidate → CFRelease`。
pub(crate) struct VtCompressionSessionGuard {
    pub(crate) raw: VtCompressionSessionRef,
    pub(crate) skip_complete_on_drop: bool,
}

impl Drop for VtCompressionSessionGuard {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: 先使会话失效终止一切在途回调，再释放 CoreFoundation 引用。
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

/// 创建并完成全部属性配置的硬件编码会话返回摘要。
pub(crate) struct ConfiguredVtSession {
    pub(crate) guard: VtCompressionSessionGuard,
    pub(crate) low_latency_active: bool,
    pub(crate) flush_each_frame: bool,
    pub(crate) is_hdr10: bool,
    pub(crate) actual_chroma_444: bool,
    /// 会话实际是否运行在硬件编码器；宽松 `EnableHW` 创建成功不等于真正使用硬件。
    pub(crate) using_hardware: bool,
}

/// 按 Wave 3 提速策略创建并配置 `VTCompressionSession`：
/// - 仅 H.264 `<= 2560x1600` 尝试 `EnableLowLatencyRateControl`；HEVC 走异步实时流水；
/// - HEVC 请求 `ChromaSubsampling::Yuv444` 时优先配置 `"HEVC_Main444_AutoLevel"`，不支持时优雅回退 `Main` 4:2:0；
/// - 配置 `PrioritizeEncodingSpeedOverQuality = true`、`AllowOpenGOP = false`、`"ThroughputMode" = 5` 与 `0.5s / 1.35x` `DataRateLimits`。
pub(crate) fn build_configured_vt_session(
    codec: VideoCodecKind,
    config: &EncoderConfig,
    constrained_baseline: bool,
    callback: VtCompressionOutputCallback,
    refcon: *mut c_void,
) -> Result<ConfiguredVtSession, AppError> {
    let codec_type = vt_codec_type(codec)
        .ok_or_else(|| AppError::Media(format!("不支持的 VideoToolbox 编解码器：{codec:?}")))?;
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

    // 宽松 EnableHW 创建可能落到软件编码器：按实际会话属性判定硬软，避免上层虚报硬件加速。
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

    // SAFETY: `guard.raw` 为刚完成属性写入的有效硬件会话。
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

/// 优先以 `RequireHardwareAcceleratedVideoEncoder` 创建硬件会话，必要时回落 `EnableHW`。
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
        // SAFETY: 系统静态键常量只读。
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
        // SAFETY: `refcon` 堆地址稳定且生命周期严格长于会话。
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
        "VTCompressionSessionCreate 失败（low_latency={low_latency}）：OSStatus={last_status}"
    )))
}

/// 写入实时、零重排、速度优先、禁 OpenGOP、4:4:4 / 10-bit ProfileLevel、ThroughputMode、码率与色彩属性。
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

    // SAFETY: 所有系统静态属性键常量只读。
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
                            "VideoToolbox 拒绝 HEVC Main10 Profile：OSStatus={st}"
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
                // 最佳努力请求 Apple Silicon 媒体引擎最高吞吐频点，不支持机型静默忽略。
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
                return Err(AppError::Media("VideoToolbox 不支持 AV1 编码".to_owned()));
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

/// 应用或热更新码率（含 `0.5s / 1.35x` `DataRateLimits` 升降序保护）与 Level 5.2 封顶帧率。
/// 约束：平均码率 kbps 与 `AverageBitRate` bps 统一经共享编码器码率契约归一，保留 51/106 kbps 多屏低份额；
/// `DataRateLimits` 维持既有的 `0.5s / 1.35x` 突发策略，但必须使用同一归一 kbps，避免独立下限抬高预算。
pub(crate) fn apply_vt_rate_and_fps(
    raw: VtCompressionSessionRef,
    codec: VideoCodecKind,
    config: &EncoderConfig,
    prev_bitrate_kbps: Option<u32>,
    low_latency: bool,
) {
    let clamped_kbps = clamp_encoder_bitrate_kbps(config.bitrate_kbps);
    // 上限 500_000 kbps -> 500_000_000 bps，正值且小于 i32::MAX，显式钳制保证转换绝对安全。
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

    // SAFETY: 系统静态键只读。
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

/// 校验 VideoToolbox 硬件编码器输入标准、位深与分辨率合法性。
pub(crate) fn validate_vt_encoder_config(
    codec: VideoCodecKind,
    config: &EncoderConfig,
) -> Result<(), AppError> {
    if vt_codec_type(codec).is_none() {
        return Err(AppError::Media(format!(
            "macOS VideoToolbox 硬件编码器不支持 {codec:?}"
        )));
    }
    if codec == VideoCodecKind::H264 && config.color_depth == ColorDepth::Bit10 {
        return Err(AppError::Media(
            "macOS VideoToolbox 不支持 10-bit H.264 编码".to_owned(),
        ));
    }
    if config.width == 0 || config.height == 0 {
        return Err(AppError::Media(format!(
            "非法编码分辨率：{}x{}",
            config.width, config.height
        )));
    }
    Ok(())
}

/// 按需构造 `kVTEncodeFrameOptionKey_ForceKeyFrame = true` 帧级选项字典。
pub(crate) fn build_force_keyframe_options(
    force_idr: bool,
) -> Result<Option<CfDictBuilder>, AppError> {
    if !force_idr {
        return Ok(None);
    }
    let mut dict = CfDictBuilder::new(1)?;
    // SAFETY: 系统静态键常量只读。
    unsafe { dict.set_bool(K_VT_ENCODE_FRAME_OPTION_FORCE_KEY_FRAME, true) };
    Ok(Some(dict))
}

/// 当 VideoToolbox 拒绝非致命可选属性时记录诊断日志。
fn log_if_rejected(name: &str, status: OsStatus) {
    if status != 0 {
        warn!(property = name, status, "VideoToolbox 拒绝编码属性设置");
    }
}
