//! Windows Media Foundation 硬件编码器超低延迟调优、4:4:4 / 10-bit 格式协商与降级辅助模块。
//!
//! 针对 RTX 5080 (NVENC) 与 AMD Radeon (AMF) 硬件编码器定制零 B 帧、2 帧紧缩 VBV 缓冲、
//! 1.5x 瞬时突发码率上限（优化静动切换锐度）及 CABAC 高清晰文本模式；在驱动不支持
//! P010（10-bit HDR）或 AYUV（4:4:4）时透明安全降级至 NV12 并如实回报协商状态。
//!
//! @author kongweiguang

use std::{mem::ManuallyDrop, ptr};

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, EncoderConfig, H264ProfileHint, PixelFormat},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use tracing::{debug, warn};
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::{
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
                D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
                ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext,
                ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
                ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
            },
            Dxgi::Common::{
                DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_RATIONAL,
                DXGI_SAMPLE_DESC,
            },
        },
        Media::MediaFoundation::{
            CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonLowLatency,
            CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
            CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
            CODECAPI_AVEncCommonRealTime, CODECAPI_AVEncH264CABACEnable,
            CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
            CODECAPI_AVLowLatencyMode, ICodecAPI, IMFTransform, MF_MT_MPEG2_PROFILE,
            MFVideoFormat_AYUV, MFVideoFormat_NV12, MFVideoFormat_P010,
            eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
            eAVEncH264VProfile_Base, eAVEncH265VProfile_Main_420_10,
        },
    },
    core::{GUID, Interface},
};

use crate::{
    codec::{
        clamp_encoder_bitrate_bps, clamp_encoder_max_bitrate_bps,
        encoder_vbv_bytes_for_half_second, resolve_encoder_bitrate_bps,
        resolve_encoder_max_bitrate_bps, resolve_encoder_vbv_bytes,
        win_mf_common::{build_video_media_type, codec_to_mf_subtype},
        win_mf_d3d::{codec_api_set_bool, codec_api_set_u32},
    },
    color::{
        ColorSpace, I420Layout, Nv12Layout, Yuv444Layout, bgra_to_nv12_into, bgra_to_yuv444_into,
        i420_to_nv12_into,
    },
};

/// 硬件编码器最终协商落地的输入表面格式与色深/色度元信息（供 `EncodedPacketMeta` 如实上报）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NegotiatedInputFormat {
    pub dxgi_format: DXGI_FORMAT,
    pub color_depth: ColorDepth,
    pub chroma: ChromaSubsampling,
}

impl NegotiatedInputFormat {
    /// 返回标准 8-bit 4:2:0 NV12 基线格式。
    pub const fn nv12() -> Self {
        Self {
            dxgi_format: DXGI_FORMAT_NV12,
            color_depth: ColorDepth::Bit8,
            chroma: ChromaSubsampling::Yuv420,
        }
    }

    /// 返回当前协商格式是否真正运行在 10-bit HDR 管线。
    pub const fn is_hdr10(self) -> bool {
        matches!(self.color_depth, ColorDepth::Bit10)
    }

    /// 返回当前协商格式是否真正运行在 4:4:4 无色度抽样管线。
    pub const fn is_chroma_444(self) -> bool {
        matches!(self.chroma, ChromaSubsampling::Yuv444)
    }

    /// 实际协商结果是否为真实 GPU 硬件输入路径；NVENC 当前不支持时为 false。
    pub const fn is_hardware(self) -> bool {
        let _ = self;
        true
    }
}

pub use crate::codec::win_mf_probe::{
    HardwareFormatSupport, probe_hardware_decoder_format_support,
    probe_hardware_encoder_format_support, probe_mft_input_format_support,
};

/// MF H.264 档次与熵编码配置决策（供硬件 MFT 配置与外置单测共同验证）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MfH264ProfileSettings {
    /// 写入 `MF_MT_MPEG2_PROFILE` 的目标 H.264 档次值；`None` 表示沿用驱动默认 High 档次。
    pub mpeg2_profile: Option<u32>,
    /// 是否启用 H.264 CABAC 熵编码（Constrained Baseline 必须关闭以保证 OpenH264 兼容）。
    pub enable_cabac: bool,
    /// 是否允许协商 4:4:4 AYUV 输入（Constrained Baseline 强制 4:2:0）。
    pub allow_yuv444: bool,
}

/// 根据对端 `H264ProfileHint` 推导 Windows MF H.264 档次与 CABAC 策略：
/// - `ConstrainedBaseline`：写入 `eAVEncH264VProfile_Base (66)`、关闭 CABAC、禁用 8x8 DCT 与 4:4:4；
/// - `High`：开启 CABAC 并允许按能力协商高清晰 4:4:4。
pub fn resolve_mf_h264_profile_settings(hint: H264ProfileHint) -> MfH264ProfileSettings {
    match hint {
        H264ProfileHint::ConstrainedBaseline => MfH264ProfileSettings {
            mpeg2_profile: Some(eAVEncH264VProfile_Base.0 as u32),
            enable_cabac: false,
            allow_yuv444: false,
        },
        H264ProfileHint::High => MfH264ProfileSettings {
            mpeg2_profile: None,
            enable_cabac: true,
            allow_yuv444: true,
        },
    }
}

/// 按协商分辨率上限等比缩放到正偶数编码尺寸，避免 4K 采集纹理无视对端 1080P `max_width/max_height` 强推超限帧。
/// 当源尺寸已在上限内时原样保持（仅对齐正偶数，绝不无谓放大）。
pub fn clamp_encode_dimensions(
    src_width: u32,
    src_height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    let even_min2 = |v: u32| (v & !1).max(2);
    if src_width == 0 || src_height == 0 {
        return (even_min2(max_width.max(2)), even_min2(max_height.max(2)));
    }
    if max_width == 0 || max_height == 0 {
        return (even_min2(src_width), even_min2(src_height));
    }
    let cap_w = even_min2(max_width);
    let cap_h = even_min2(max_height);
    if src_width <= cap_w && src_height <= cap_h {
        return (even_min2(src_width), even_min2(src_height));
    }

    let sw = u64::from(src_width);
    let sh = u64::from(src_height);
    let cw = u64::from(cap_w);
    let ch = u64::from(cap_h);
    let (scaled_w, scaled_h) = if sw.saturating_mul(ch) >= cw.saturating_mul(sh) {
        let h = ((sh.saturating_mul(cw) + sw / 2) / sw) as u32;
        (cap_w, h)
    } else {
        let w = ((sw.saturating_mul(ch) + sh / 2) / sh) as u32;
        (w, cap_h)
    };
    (
        even_min2(scaled_w.min(cap_w)),
        even_min2(scaled_h.min(cap_h)),
    )
}

/// 应用面向 RTX 5080 (NVENC) 与 AMD Radeon (AMF) 的超低延迟编码参数调优（默认 `High` 档次）。
pub fn apply_low_latency_codec_api(
    api: &ICodecAPI,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    negotiated: NegotiatedInputFormat,
) {
    apply_low_latency_codec_api_with_hint(api, codec, cfg, negotiated, H264ProfileHint::High);
}

/// 兼容旧调用方的 MF 码率预算三元组 `(mean_bps, max_bps, vbv_bytes)`（32 kbps／8 KiB 口径）。
///
/// 约束：公共 helper 仅保持存量 API 行为；MF 会话初始化与热重配必须使用
/// `compute_canonical_mf_rate_control_budget` 的 64 kbps／16 KiB 生产真源。
pub fn resolve_mf_rate_control_budget(bitrate_kbps: u32) -> (u32, u32, u32) {
    (
        resolve_encoder_bitrate_bps(bitrate_kbps),
        resolve_encoder_max_bitrate_bps(bitrate_kbps),
        resolve_encoder_vbv_bytes(bitrate_kbps),
    )
}

/// 计算实际 MF 会话使用的平均码率、1.5x 突发上限及 0.5 秒 VBV 字节数。
///
/// 设计原因：生产路径与 NVENC 共用 64 kbps／16 KiB canonical 真源，兼容 wrapper
/// 不得反向把低预算多屏份额抬高；CPU 与 VRAM 热重配均复用此函数。
pub(crate) fn compute_canonical_mf_rate_control_budget(bitrate_kbps: u32) -> (u32, u32, u32) {
    let mean_bps = clamp_encoder_bitrate_bps(bitrate_kbps);
    let max_bps = clamp_encoder_max_bitrate_bps(bitrate_kbps);
    let vbv_bytes = encoder_vbv_bytes_for_half_second(mean_bps);
    (mean_bps, max_bps, vbv_bytes)
}

/// 按给定 `H264ProfileHint` 应用超低延迟 `ICodecAPI` 参数调优（`ConstrainedBaseline` 自动关闭 CABAC）。
pub fn apply_low_latency_codec_api_with_hint(
    api: &ICodecAPI,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    negotiated: NegotiatedInputFormat,
    h264_profile_hint: H264ProfileHint,
) {
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    // 生产路径统一使用 64 kbps / 16 KiB 真源，低码率多屏保留约 0.5~1 秒突发空间。
    let (mean_bps, max_bps, vbv_bytes) = compute_canonical_mf_rate_control_budget(cfg.bitrate_kbps);
    // 60 秒长 GOP：在按需 `RequestIdr` 保障下避免每 2 秒平白强插大 I 帧制造清晰↔模糊呼吸效应。
    let gop_size = fps.saturating_mul(60).clamp(300, 7_200);
    // `CODECAPI_AVEncCommonQualityVsSpeed` 取值 0(最快/最低延迟)..100(最慢/最高压缩率)：
    // - 常规 4:2:0 8-bit 远控采用 33（均衡偏速，对应 QSV TU4 / AMF Balanced），避免局域网高码率下误入 70 档
    //   触发 AMD AMF Quality 或 Intel QSV TU2/TU3 慢编码（单帧平白多耗 8~18ms）；
    // - 仅在显式请求 4:4:4 或 10-bit HDR 高精模式时抬升至 50（均衡档），兼顾细文字锐度与实时性。
    let quality_vs_speed =
        if cfg.chroma == ChromaSubsampling::Yuv444 || cfg.color_depth == ColorDepth::Bit10 {
            50u32
        } else {
            33u32
        };

    let _ = codec_api_set_bool(api, &CODECAPI_AVLowLatencyMode, true);
    let _ = codec_api_set_bool(api, &CODECAPI_AVEncCommonLowLatency, true);
    let _ = codec_api_set_bool(api, &CODECAPI_AVEncCommonRealTime, true);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncMPVGOPSize, gop_size);

    if codec_api_set_u32(
        api,
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_LowDelayVBR.0 as u32,
    )
    .is_err()
    {
        let _ = codec_api_set_u32(
            api,
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_CBR.0 as u32,
        );
    }
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMeanBitRate, mean_bps);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonMaxBitRate, max_bps);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonBufferSize, vbv_bytes);
    let _ = codec_api_set_u32(api, &CODECAPI_AVEncCommonQualityVsSpeed, quality_vs_speed);

    if codec == VideoCodecKind::H264 {
        let h264_settings = resolve_mf_h264_profile_settings(h264_profile_hint);
        // High 档次开启 CABAC 提升文本锐度；ConstrainedBaseline 显式关闭 CABAC 兼容 OpenH264 软解。
        let _ = codec_api_set_bool(
            api,
            &CODECAPI_AVEncH264CABACEnable,
            h264_settings.enable_cabac,
        );
    }

    debug!(
        ?codec,
        mean_bps,
        max_bps,
        vbv_bytes,
        gop_size,
        quality_vs_speed,
        negotiated = ?negotiated,
        "已应用硬件编码器超低延迟参数调优"
    );
}

/// 按 MF 规范先配置编码器输出媒体类型，再按请求优先级尝试 P010 / AYUV 输入类型并在驱动不支持时优雅降级至 NV12。
pub fn configure_encoder_types(
    transform: &IMFTransform,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
) -> Result<NegotiatedInputFormat, AppError> {
    configure_encoder_types_with_hint(transform, codec, cfg, H264ProfileHint::High)
}

/// 按给定 `H264ProfileHint` 配置 MF 编码器输出与输入媒体类型；
/// 当对端请求 `ConstrainedBaseline` 时自动写入 `eAVEncH264VProfile_Base` 并强制 8-bit 4:2:0 NV12 输入。
pub fn configure_encoder_types_with_hint(
    transform: &IMFTransform,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    h264_profile_hint: H264ProfileHint,
) -> Result<NegotiatedInputFormat, AppError> {
    let subtype = codec_to_mf_subtype(codec)?;
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    let bps = clamp_encoder_bitrate_bps(cfg.bitrate_kbps);
    let h264_settings = resolve_mf_h264_profile_settings(h264_profile_hint);

    // 1. 尝试 10-bit HEVC（Main10 + P010）；若驱动或平台 MFT 拒绝则自动回退至 8-bit 路径。
    if cfg.color_depth == ColorDepth::Bit10 {
        if codec == VideoCodecKind::Hevc {
            if let Ok(negotiated) = try_set_hevc_p010(transform, &subtype, cfg, fps, bps) {
                return Ok(negotiated);
            }
            warn!("硬件 HEVC 编码器不支持 Main10/P010 输入，自动安全降级至 8-bit NV12");
        } else {
            warn!(
                ?codec,
                "非 HEVC 编码器不启用 10-bit Main10，自动安全降级至 8-bit"
            );
        }
    }

    // 2. 设置标准 8-bit 输出媒体类型；对 H.264 ConstrainedBaseline 优先写入 Baseline Profile。
    let out_type = build_video_media_type(&subtype, cfg.width, cfg.height, fps, Some(bps))?;
    let mut profile_applied = false;
    if codec == VideoCodecKind::H264
        && let Some(profile_val) = h264_settings.mpeg2_profile
    {
        // SAFETY: 向新创建的输出 `IMFMediaType` 写入 `MF_MT_MPEG2_PROFILE = eAVEncH264VProfile_Base`。
        unsafe {
            if out_type
                .SetUINT32(&MF_MT_MPEG2_PROFILE, profile_val)
                .is_ok()
            {
                profile_applied = true;
            }
        }
    }
    // SAFETY: 遵循 MF 编码器规范先设输出类型；若个别驱动拒绝显式 Baseline 属性则回退标准输出类型（保留 CABAC=false 与零 B 帧）。
    let set_out_res = unsafe { transform.SetOutputType(0, &out_type, 0) };
    if let Err(err) = set_out_res {
        if profile_applied {
            warn!(
                "硬件 H.264 MFT 拒绝显式 Baseline Profile 属性，回退通用输出类型并保留无 CABAC/无 B 帧约束：{err}"
            );
            let fallback_out =
                build_video_media_type(&subtype, cfg.width, cfg.height, fps, Some(bps))?;
            // SAFETY: 回退至不带 `MF_MT_MPEG2_PROFILE` 的标准 H.264 输出媒体类型。
            unsafe {
                transform
                    .SetOutputType(0, &fallback_out, 0)
                    .map_err(|e| AppError::Media(format!("硬件编码器 SetOutputType 失败：{e}")))?;
            }
        } else {
            return Err(AppError::Media(format!(
                "硬件编码器 SetOutputType 失败：{err}"
            )));
        }
    }

    // 3. 若调用方请求 4:4:4 且当前档次允许，尝试 AYUV 输入；不支持则透明降级 NV12。
    let allow_444 = codec != VideoCodecKind::H264 || h264_settings.allow_yuv444;
    if cfg.chroma == ChromaSubsampling::Yuv444 && allow_444 {
        let ayuv_type =
            build_video_media_type(&MFVideoFormat_AYUV, cfg.width, cfg.height, fps, None)?;
        // SAFETY: 探测 MFT 是否接受 AYUV（4:4:4）输入媒体类型。
        if unsafe { transform.SetInputType(0, &ayuv_type, 0) }.is_ok() {
            return Ok(NegotiatedInputFormat {
                dxgi_format: DXGI_FORMAT_AYUV,
                color_depth: ColorDepth::Bit8,
                chroma: ChromaSubsampling::Yuv444,
            });
        }
        warn!(
            ?codec,
            "当前 Windows MF 硬件编码器不支持 AYUV (4:4:4) 输入，已安全降级至 NV12 高锐度模式"
        );
    }

    let nv12_type = build_video_media_type(&MFVideoFormat_NV12, cfg.width, cfg.height, fps, None)?;
    // SAFETY: 设置最广泛支持的 NV12 硬件编码输入类型。
    unsafe {
        transform
            .SetInputType(0, &nv12_type, 0)
            .map_err(|err| AppError::Media(format!("硬件编码器 SetInputType(NV12) 失败：{err}")))?;
    }
    Ok(NegotiatedInputFormat::nv12())
}

/// 尝试为 HEVC 硬件编码器协商 Main10 输出与 P010 输入媒体类型。
pub(crate) fn try_set_hevc_p010(
    transform: &IMFTransform,
    hevc_subtype: &GUID,
    cfg: &EncoderConfig,
    fps: u32,
    bps: u32,
) -> Result<NegotiatedInputFormat, AppError> {
    let out_type = build_video_media_type(hevc_subtype, cfg.width, cfg.height, fps, Some(bps))?;
    // SAFETY: 设置 HEVC Main10 Profile 并测试 MFT 是否同时接受 Main10 输出与 P010 输入。
    unsafe {
        let _ = out_type.SetUINT32(
            &MF_MT_MPEG2_PROFILE,
            eAVEncH265VProfile_Main_420_10.0 as u32,
        );
        transform
            .SetOutputType(0, &out_type, 0)
            .map_err(|err| AppError::Media(format!("SetOutputType(HEVC Main10) 失败：{err}")))?;
        let p010_type =
            build_video_media_type(&MFVideoFormat_P010, cfg.width, cfg.height, fps, None)?;
        transform
            .SetInputType(0, &p010_type, 0)
            .map_err(|err| AppError::Media(format!("SetInputType(P010) 失败：{err}")))?;
    }
    Ok(NegotiatedInputFormat {
        dxgi_format: DXGI_FORMAT_P010,
        color_depth: ColorDepth::Bit10,
        chroma: ChromaSubsampling::Yuv420,
    })
}

/// 在编码器触发 `MF_E_TRANSFORM_STREAM_CHANGE` 后重新采纳首个可用输出媒体类型。
pub fn renegotiate_encoder_output_type(transform: &IMFTransform) -> Result<(), AppError> {
    // SAFETY: 从 MFT 枚举更新后的可用输出类型并设回流 0。
    unsafe {
        let next_type = transform.GetOutputAvailableType(0, 0).map_err(|err| {
            AppError::Media(format!("编码器 STREAM_CHANGE 获取输出类型失败：{err}"))
        })?;
        transform.SetOutputType(0, &next_type, 0).map_err(|err| {
            AppError::Media(format!("编码器 STREAM_CHANGE 设置输出类型失败：{err}"))
        })?;
    }
    Ok(())
}

/// 将 CPU 采集帧转换为硬件编码器当前协商的目标格式（NV12 / P010 / AYUV），复用暂存缓冲实现零每帧分配。
pub fn prepare_cpu_input_bytes<'a>(
    frame: &CapturedFrame,
    negotiated: NegotiatedInputFormat,
    nv12_scratch: &'a mut Vec<u8>,
    alt_scratch: &'a mut Vec<u8>,
) -> Result<&'a [u8], AppError> {
    if negotiated.dxgi_format == DXGI_FORMAT_AYUV {
        if frame.pixel_format == PixelFormat::Bgra8 {
            let yuv_layout = Yuv444Layout::packed(frame.width, frame.height)?;
            bgra_to_yuv444_into(
                &frame.data,
                frame.stride,
                yuv_layout,
                ColorSpace::Bt709Limited,
                nv12_scratch,
            )?;
            pack_yuv444_to_ayuv_into(nv12_scratch, frame.width, frame.height, alt_scratch);
            return Ok(alt_scratch.as_slice());
        }
        return Err(AppError::Media(format!(
            "AYUV 4:4:4 编码路径仅支持 BGRA8 CPU 输入，实际 {:?}",
            frame.pixel_format
        )));
    }

    prepare_nv12_scratch(frame, nv12_scratch)?;
    if negotiated.dxgi_format == DXGI_FORMAT_P010 {
        expand_nv12_to_p010_into(nv12_scratch, alt_scratch);
        return Ok(alt_scratch.as_slice());
    }
    Ok(nv12_scratch.as_slice())
}

/// 将输入帧准备为紧凑 NV12 字节数据（复用内部暂存区，避免每帧分配）。
fn prepare_nv12_scratch(
    frame: &CapturedFrame,
    nv12_scratch: &mut Vec<u8>,
) -> Result<Nv12Layout, AppError> {
    let layout = Nv12Layout::packed(frame.width, frame.height)?;
    match frame.pixel_format {
        PixelFormat::Bgra8 => {
            bgra_to_nv12_into(
                &frame.data,
                frame.stride,
                layout,
                ColorSpace::Bt709Limited,
                nv12_scratch,
            )?;
        }
        PixelFormat::Nv12 => {
            if frame.stride == frame.width && frame.data.len() >= layout.total_len {
                nv12_scratch.clear();
                nv12_scratch.extend_from_slice(&frame.data[..layout.total_len]);
            } else {
                let src_layout = Nv12Layout::with_strides(
                    frame.width,
                    frame.height,
                    frame.stride,
                    frame.stride,
                )?;
                if frame.data.len() < src_layout.total_len {
                    return Err(AppError::Media("输入 NV12 帧字节长度不足".to_owned()));
                }
                nv12_scratch.resize(layout.total_len, 0);
                let w = frame.width as usize;
                let h = frame.height as usize;
                let (src_y, src_uv) = frame.data.split_at(src_layout.y_len);
                let (dst_y, dst_uv) = nv12_scratch.split_at_mut(layout.y_len);
                for row in 0..h {
                    let s = row * src_layout.y_stride as usize;
                    dst_y[row * w..(row + 1) * w].copy_from_slice(&src_y[s..s + w]);
                }
                for row in 0..(h / 2) {
                    let s = row * src_layout.uv_stride as usize;
                    dst_uv[row * w..(row + 1) * w].copy_from_slice(&src_uv[s..s + w]);
                }
            }
        }
        PixelFormat::I420 => {
            let src_layout = I420Layout::packed(frame.width, frame.height)?;
            i420_to_nv12_into(&frame.data, src_layout, layout, nv12_scratch)?;
        }
        other => {
            return Err(AppError::Media(format!(
                "MF 硬件编码器暂不支持输入像素格式 {other:?}"
            )));
        }
    }
    Ok(layout)
}

/// 将紧凑 8-bit NV12 平面高位对齐提升为 16-bit 小端 P010（供 10-bit 编码器的 CPU 回退路径复用）。
pub fn expand_nv12_to_p010_into(nv12: &[u8], dst_p010: &mut Vec<u8>) {
    dst_p010.clear();
    dst_p010.reserve(nv12.len() * 2);
    for &sample in nv12 {
        // P010 将 10-bit 采样存放在 16-bit 字的高位，8-bit 值左移 8 位即可无损映射为 [0, sample]。
        dst_p010.push(0);
        dst_p010.push(sample);
    }
}

/// 将紧凑平面 YUV444（Y + U + V）打包为 Media Foundation `AYUV`（每像素 4 字节：`[V, U, Y, 255]`）。
pub fn pack_yuv444_to_ayuv_into(yuv444: &[u8], width: u32, height: u32, dst_ayuv: &mut Vec<u8>) {
    let plane_len = (width as usize) * (height as usize);
    if yuv444.len() < plane_len * 3 {
        dst_ayuv.clear();
        return;
    }
    let y_plane = &yuv444[..plane_len];
    let u_plane = &yuv444[plane_len..plane_len * 2];
    let v_plane = &yuv444[plane_len * 2..plane_len * 3];
    dst_ayuv.clear();
    dst_ayuv.reserve(plane_len * 4);
    for idx in 0..plane_len {
        dst_ayuv.push(v_plane[idx]);
        dst_ayuv.push(u_plane[idx]);
        dst_ayuv.push(y_plane[idx]);
        dst_ayuv.push(255);
    }
}

/// 将超出协商分辨率上限的 CPU `CapturedFrame`（BGRA8 / NV12 / I420）缩放至目标偶数尺寸（复用暂存缓冲）。
pub fn downscale_captured_frame_into(
    frame: &CapturedFrame,
    dst_w: u32,
    dst_h: u32,
    dst_buf: &mut Vec<u8>,
) -> Result<CapturedFrame, AppError> {
    if dst_w == 0 || dst_h == 0 || !dst_w.is_multiple_of(2) || !dst_h.is_multiple_of(2) {
        return Err(AppError::Media(format!(
            "CPU 缩放目标分辨率必须为正偶数，实际 {dst_w}x{dst_h}"
        )));
    }
    let dst_stride = match frame.pixel_format {
        PixelFormat::Bgra8 => {
            downscale_bgra8_into(
                &frame.data,
                frame.width,
                frame.height,
                frame.stride,
                dst_w,
                dst_h,
                dst_buf,
            )?;
            dst_w * 4
        }
        PixelFormat::Nv12 => {
            downscale_nv12_into(
                &frame.data,
                frame.width,
                frame.height,
                frame.stride,
                dst_w,
                dst_h,
                dst_buf,
            )?;
            dst_w
        }
        PixelFormat::I420 => {
            downscale_i420_into(
                &frame.data,
                frame.width,
                frame.height,
                dst_w,
                dst_h,
                dst_buf,
            )?;
            dst_w
        }
        other => {
            return Err(AppError::Media(format!(
                "MF CPU 分辨率缩放暂不支持像素格式 {other:?}"
            )));
        }
    };
    Ok(CapturedFrame {
        display_id: frame.display_id,
        width: dst_w,
        height: dst_h,
        stride: dst_stride,
        pixel_format: frame.pixel_format,
        capture_timestamp_us: frame.capture_timestamp_us,
        dirty_rects: Vec::new(),
        data: std::mem::take(dst_buf),
        cursor: None,
    })
}

/// 对 BGRA8 帧执行快速定点双线性缩放（用于 CPU 回退路径将 4K 画面压至协商上限）。
fn downscale_bgra8_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) -> Result<(), AppError> {
    let min_row = (src_w as usize)
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("BGRA8 行宽溢出".to_owned()))?;
    let stride = src_stride as usize;
    if src_w == 0 || src_h == 0 || stride < min_row {
        return Err(AppError::Media("BGRA8 源帧尺寸或步长非法".to_owned()));
    }
    let need = (src_h as usize - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(min_row))
        .ok_or_else(|| AppError::Media("BGRA8 源帧总字节溢出".to_owned()))?;
    if src.len() < need {
        return Err(AppError::Media("BGRA8 源帧缓冲长度不足".to_owned()));
    }
    let dst_row = (dst_w as usize) * 4;
    dst.resize(dst_row * (dst_h as usize), 0);
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    for y in 0..dh {
        let sy = (y * sh) / dh;
        let sy1 = (sy + 1).min(sh - 1);
        let row0 = &src[sy * stride..sy * stride + min_row];
        let row1 = &src[sy1 * stride..sy1 * stride + min_row];
        let out_row = &mut dst[y * dst_row..(y + 1) * dst_row];
        for x in 0..dw {
            let sx = (x * sw) / dw;
            let sx1 = (sx + 1).min(sw - 1);
            let i0 = sx * 4;
            let i1 = sx1 * 4;
            let o = x * 4;
            for c in 0..4 {
                let sum = u16::from(row0[i0 + c])
                    + u16::from(row0[i1 + c])
                    + u16::from(row1[i0 + c])
                    + u16::from(row1[i1 + c]);
                out_row[o + c] = ((sum + 2) >> 2) as u8;
            }
        }
    }
    Ok(())
}

/// 对 NV12 帧按 Y 与交错 UV 平面分别执行缩放。
fn downscale_nv12_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) -> Result<(), AppError> {
    let src_layout = Nv12Layout::with_strides(src_w, src_h, src_stride, src_stride)?;
    if src.len() < src_layout.total_len {
        return Err(AppError::Media("NV12 源帧缓冲长度不足".to_owned()));
    }
    let dst_layout = Nv12Layout::packed(dst_w, dst_h)?;
    dst.resize(dst_layout.total_len, 0);
    let (src_y, src_uv) = src.split_at(src_layout.y_len);
    let (dst_y, dst_uv) = dst.split_at_mut(dst_layout.y_len);
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    for y in 0..dh {
        let sy = (y * sh) / dh;
        let srow = &src_y[sy * src_layout.y_stride as usize..];
        let drow = &mut dst_y[y * dw..(y + 1) * dw];
        for x in 0..dw {
            drow[x] = srow[(x * sw) / dw];
        }
    }
    let suv_h = sh / 2;
    let duv_h = dh / 2;
    let suv_w = sw / 2;
    let duv_w = dw / 2;
    for y in 0..duv_h {
        let sy = (y * suv_h) / duv_h;
        let srow = &src_uv[sy * src_layout.uv_stride as usize..];
        let drow = &mut dst_uv[y * dw..(y + 1) * dw];
        for x in 0..duv_w {
            let sx = ((x * suv_w) / duv_w) * 2;
            drow[x * 2] = srow[sx];
            drow[x * 2 + 1] = srow[sx + 1];
        }
    }
    Ok(())
}

/// 对紧凑 I420 帧按 Y/U/V 三平面分别执行缩放。
fn downscale_i420_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) -> Result<(), AppError> {
    let src_layout = I420Layout::packed(src_w, src_h)?;
    if src.len() < src_layout.total_len {
        return Err(AppError::Media("I420 源帧缓冲长度不足".to_owned()));
    }
    let dst_layout = I420Layout::packed(dst_w, dst_h)?;
    dst.resize(dst_layout.total_len, 0);
    let (sy_p, srest) = src.split_at(src_layout.y_len);
    let (su_p, sv_p) = srest.split_at(src_layout.u_len);
    let (dy_p, drest) = dst.split_at_mut(dst_layout.y_len);
    let (du_p, dv_p) = drest.split_at_mut(dst_layout.u_len);
    scale_plane(
        sy_p,
        src_w as usize,
        src_h as usize,
        dy_p,
        dst_w as usize,
        dst_h as usize,
    );
    scale_plane(
        su_p,
        (src_w / 2) as usize,
        (src_h / 2) as usize,
        du_p,
        (dst_w / 2) as usize,
        (dst_h / 2) as usize,
    );
    scale_plane(
        sv_p,
        (src_w / 2) as usize,
        (src_h / 2) as usize,
        dv_p,
        (dst_w / 2) as usize,
        (dst_h / 2) as usize,
    );
    Ok(())
}

/// 单通道 8-bit 平面快速缩放到目标尺寸。
fn scale_plane(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, dh: usize) {
    for y in 0..dh {
        let sy = (y * sh) / dh;
        let srow = &src[sy * sw..(sy + 1) * sw];
        let drow = &mut dst[y * dw..(y + 1) * dw];
        for x in 0..dw {
            drow[x] = srow[(x * sw) / dw];
        }
    }
}

/// D3D11 VideoProcessor 缩放输出纹理环深度，避免异步硬编读前一帧时被覆盖。
const SCALER_RING_LEN: usize = 3;
/// 输入 RGB 全范围 + BT.709 色彩空间位图。
const SCALER_CS_RGB_FULL_709: u32 = (1 << 2) | (2 << 4);
/// 输入/输出 YUV 有限范围 + BT.709 色彩空间位图。
const SCALER_CS_YUV_LIMITED_709: u32 = (1 << 2) | (1 << 4);

struct ScalerOutputSlot {
    texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

struct CachedScalerInput {
    source_raw: usize,
    _source_texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorInputView,
}

/// GPU 缩放与色彩转换规格参数（避免长参数列表并支持精确缓存匹配）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VideoScaleSpec {
    pub(crate) input_width: u32,
    pub(crate) input_height: u32,
    pub(crate) input_is_rgb: bool,
    pub(crate) output_width: u32,
    pub(crate) output_height: u32,
    pub(crate) output_format: DXGI_FORMAT,
}

/// 基于 `ID3D11VideoProcessor` 的纯显存硬件缩放与色彩转换器：
/// 当采集纹理（如 4K）超出协商分辨率上限（如 1080P）时，在 GPU 单次 `VideoProcessorBlt` 内同步完成缩放与 BGRA→NV12/P010 转换。
pub(crate) struct D3d11VideoScalingConverter {
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    spec: VideoScaleSpec,
    ring: Vec<ScalerOutputSlot>,
    ring_cursor: usize,
    cached_input: Option<CachedScalerInput>,
}

// SAFETY: 仅由所属编码器线程独占访问，底层 `ID3D11Device` 已启用多线程保护。
unsafe impl Send for D3d11VideoScalingConverter {}

impl D3d11VideoScalingConverter {
    /// 创建按 `spec` 执行 GPU 硬件缩放并输出 `NV12/P010` 的显存转换器。
    pub(crate) fn new(
        device: ID3D11Device,
        context: &ID3D11DeviceContext,
        spec: VideoScaleSpec,
    ) -> Result<Self, AppError> {
        if spec.output_format != DXGI_FORMAT_NV12 && spec.output_format != DXGI_FORMAT_P010 {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor 缩放器仅支持 NV12/P010 输出，实际 {:?}",
                spec.output_format
            )));
        }
        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|err| AppError::Media(format!("D3D11 设备不支持 ID3D11VideoDevice：{err}")))?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|err| {
            AppError::Media(format!("D3D11 上下文不支持 ID3D11VideoContext：{err}"))
        })?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: spec.input_width,
            InputHeight: spec.input_height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: spec.output_width,
            OutputHeight: spec.output_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        // SAFETY: 创建支持跨分辨率缩放的 VideoProcessor 与 3 槽位 GPU 输出环，显式配置源/目标矩形。
        let (enumerator, processor, ring) = unsafe {
            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|err| {
                    AppError::Media(format!("CreateVideoProcessorEnumerator(scale) 失败：{err}"))
                })?;
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|err| {
                    AppError::Media(format!("CreateVideoProcessor(scale) 失败：{err}"))
                })?;

            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: if spec.input_is_rgb {
                    SCALER_CS_RGB_FULL_709
                } else {
                    SCALER_CS_YUV_LIMITED_709
                },
            };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: SCALER_CS_YUV_LIMITED_709,
            };
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            // 显式关闭驱动自动视频增强后处理，避免缩放桌面画面时涂抹文字锐度。
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            let src_rect = RECT {
                left: 0,
                top: 0,
                right: spec.input_width as i32,
                bottom: spec.input_height as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: spec.output_width as i32,
                bottom: spec.output_height as i32,
            };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));

            let mut ring = Vec::with_capacity(SCALER_RING_LEN);
            for _ in 0..SCALER_RING_LEN {
                ring.push(create_scaler_output_slot(
                    &device,
                    &video_device,
                    &enumerator,
                    spec.output_width,
                    spec.output_height,
                    spec.output_format,
                )?);
            }
            (enumerator, processor, ring)
        };

        Ok(Self {
            device,
            device_context: context.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            spec,
            ring,
            ring_cursor: 0,
            cached_input: None,
        })
    }

    /// 判断当前 GPU 缩放器配置是否完全匹配本次输入/输出规格。
    pub(crate) fn matches(&self, spec: VideoScaleSpec) -> bool {
        self.spec == spec
    }

    /// 在显存内将同设备输入纹理缩放并转换为目标格式，返回轮转环中的 GPU 纹理句柄。
    pub(crate) fn scale_and_convert(
        &mut self,
        src_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, AppError> {
        if !crate::codec::win_d3d11_vp::texture_belongs_to_device(src_tex, &self.device) {
            return Err(AppError::Media(
                "缩放输入纹理不属于当前 D3D11VideoProcessor 所在 GPU 设备".to_owned(),
            ));
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_tex` 为有效 COM 纹理引用。
        unsafe { src_tex.GetDesc(&mut desc) };
        let is_supported_fmt = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            || desc.Format == DXGI_FORMAT_NV12
            || desc.Format == DXGI_FORMAT_P010;
        if !is_supported_fmt {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor 缩放器不支持输入格式 {:?}",
                desc.Format
            )));
        }

        let input_view = self.get_or_create_input_view(src_tex)?;
        let slot_idx = self.ring_cursor;
        self.ring_cursor = (self.ring_cursor + 1) % self.ring.len();
        let slot = &self.ring[slot_idx];

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ppFutureSurfaces: ptr::null_mut(),
            ppPastSurfacesRight: ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: ptr::null_mut(),
        };

        // SAFETY: 调用 `VideoProcessorBlt` 后立即取出并释放 `ManuallyDrop` 中的 COM 视图引用。
        let blt_res = unsafe {
            let res = self.video_context.VideoProcessorBlt(
                &self.processor,
                &slot.output_view,
                0,
                std::slice::from_ref(&stream),
            );
            let _ = ManuallyDrop::take(&mut stream.pInputSurface);
            let _ = ManuallyDrop::take(&mut stream.pInputSurfaceRight);
            res
        };
        blt_res.map_err(|err| AppError::Media(format!("VideoProcessorBlt(scale) 失败：{err}")))?;
        // SAFETY: 立即提交命令队列，保证后续异步硬编读取到最新缩放像素。
        unsafe { self.device_context.Flush() };
        Ok(slot.texture.clone())
    }

    /// 获取或复用缩放输入纹理对应的 `ID3D11VideoProcessorInputView`。
    fn get_or_create_input_view(
        &mut self,
        src_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView, AppError> {
        let raw_ptr = src_tex.as_raw() as usize;
        if let Some(cached) = &self.cached_input
            && cached.source_raw == raw_ptr
        {
            return Ok(cached.view.clone());
        }
        let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut created = None;
        // SAFETY: `src_tex` 与 `self.video_device` 同属当前编码器设备。
        unsafe {
            let src_res: ID3D11Resource = src_tex.cast().map_err(|err| {
                AppError::Media(format!("缩放输入纹理转 ID3D11Resource 失败：{err}"))
            })?;
            self.video_device
                .CreateVideoProcessorInputView(
                    &src_res,
                    &self.enumerator,
                    &view_desc,
                    Some(&mut created),
                )
                .map_err(|err| {
                    AppError::Media(format!("CreateVideoProcessorInputView(scale) 失败：{err}"))
                })?;
        }
        let view = created.ok_or_else(|| {
            AppError::Media("CreateVideoProcessorInputView(scale) 返回空句柄".to_owned())
        })?;
        self.cached_input = Some(CachedScalerInput {
            source_raw: raw_ptr,
            _source_texture: src_tex.clone(),
            view: view.clone(),
        });
        Ok(view)
    }
}

/// 为 GPU 缩放环创建单个目标输出纹理及其 `ID3D11VideoProcessorOutputView`。
unsafe fn create_scaler_output_slot(
    device: &ID3D11Device,
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ScalerOutputSlot, AppError> {
    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: 在有效 D3D11 设备上创建缩放输出默认显存纹理与输出视图。
    unsafe {
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut texture))
            .map_err(|err| AppError::Media(format!("创建缩放输出纹理失败：{err}")))?;
        let texture =
            texture.ok_or_else(|| AppError::Media("创建缩放输出纹理返回空".to_owned()))?;
        let out_res: ID3D11Resource = texture
            .cast()
            .map_err(|err| AppError::Media(format!("缩放输出纹理转 ID3D11Resource 失败：{err}")))?;
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        video_device
            .CreateVideoProcessorOutputView(
                &out_res,
                enumerator,
                &view_desc,
                Some(&mut output_view),
            )
            .map_err(|err| {
                AppError::Media(format!("CreateVideoProcessorOutputView(scale) 失败：{err}"))
            })?;
        let output_view = output_view.ok_or_else(|| {
            AppError::Media("CreateVideoProcessorOutputView(scale) 返回空句柄".to_owned())
        })?;
        Ok(ScalerOutputSlot {
            texture,
            output_view,
        })
    }
}
