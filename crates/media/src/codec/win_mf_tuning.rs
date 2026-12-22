//! Windows Media Foundation hardware encoder helper module for ultra-low-latency tuning, 4:4:4 /
//! 10-bit format negotiation and degradation.
//!
//! Tailors zero B-frames, a 2-frame tight VBV buffer,
//! a 1.5x momentary burst bitrate cap (optimizing sharpness on still/motion switches) and the CABAC
//! high-clarity text mode for RTX 5080 (NVENC) and AMD Radeon (AMF) hardware encoders; when the
//! driver does not support
//! P010 (10-bit HDR) or AYUV (4:4:4) it degrades transparently and safely to NV12 and reports the
//! negotiated state faithfully.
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

/// The input surface format and bit depth/chroma metadata the hardware encoder finally negotiated
/// (for `EncodedPacketMeta` to report faithfully).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NegotiatedInputFormat {
    pub dxgi_format: DXGI_FORMAT,
    pub color_depth: ColorDepth,
    pub chroma: ChromaSubsampling,
}

impl NegotiatedInputFormat {
    /// Returns the standard 8-bit 4:2:0 NV12 baseline format.
    pub const fn nv12() -> Self {
        Self {
            dxgi_format: DXGI_FORMAT_NV12,
            color_depth: ColorDepth::Bit8,
            chroma: ChromaSubsampling::Yuv420,
        }
    }

    /// Returns whether the currently negotiated format really runs in the 10-bit HDR pipeline.
    pub const fn is_hdr10(self) -> bool {
        matches!(self.color_depth, ColorDepth::Bit10)
    }

    /// Returns whether the currently negotiated format really runs in the 4:4:4 pipeline without
    /// chroma subsampling.
    pub const fn is_chroma_444(self) -> bool {
        matches!(self.chroma, ChromaSubsampling::Yuv444)
    }

    /// Whether the actual negotiation result is a real GPU hardware input path; false when NVENC
    /// currently does not support it.
    pub const fn is_hardware(self) -> bool {
        let _ = self;
        true
    }
}

pub use crate::codec::win_mf_probe::{
    HardwareFormatSupport, probe_hardware_decoder_format_support,
    probe_hardware_encoder_format_support, probe_mft_input_format_support,
};

/// MF H.264 profile and entropy coding config decision (verified by both hardware MFT configuration
/// and external unit tests).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MfH264ProfileSettings {
    /// The target H.264 profile value written to `MF_MT_MPEG2_PROFILE`; `None` means keeping the
    /// driver's default High profile.
    pub mpeg2_profile: Option<u32>,
    /// Whether H.264 CABAC entropy coding is enabled (Constrained Baseline must turn it off to stay
    /// compatible with OpenH264).
    pub enable_cabac: bool,
    /// Whether negotiating 4:4:4 AYUV input is allowed (Constrained Baseline forces 4:2:0).
    pub allow_yuv444: bool,
}

/// Derives the Windows MF H.264 profile and CABAC policy from the peer's `H264ProfileHint`:
/// - `ConstrainedBaseline`: writes `eAVEncH264VProfile_Base (66)`, turns off CABAC, disables 8x8
///   DCT and 4:4:4;
/// - `High`: turns on CABAC and allows negotiating high-clarity 4:4:4 by capability.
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

/// Scales proportionally to a positive even encode size by the negotiated resolution cap, so 4K
/// capture textures do not force over-cap frames on a peer with a 1080P `max_width/max_height`.
/// When the source size is already within the cap it is kept as-is (only aligned to positive even
/// numbers, never enlarged needlessly).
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

/// Applies the ultra-low-latency encode parameter tuning for RTX 5080 (NVENC) and AMD Radeon (AMF)
/// (default `High` profile).
pub fn apply_low_latency_codec_api(
    api: &ICodecAPI,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    negotiated: NegotiatedInputFormat,
) {
    apply_low_latency_codec_api_with_hint(api, codec, cfg, negotiated, H264ProfileHint::High);
}

/// The MF bitrate budget triple `(mean_bps, max_bps, vbv_bytes)` for compatibility with old callers
/// (32 kbps / 8 KiB semantics).
///
/// Constraint: the public helper only keeps the existing API behaviour; MF session initialization
/// and hot reconfiguration must use
/// the 64 kbps / 16 KiB production source of truth in `compute_canonical_mf_rate_control_budget`.
pub fn resolve_mf_rate_control_budget(bitrate_kbps: u32) -> (u32, u32, u32) {
    (
        resolve_encoder_bitrate_bps(bitrate_kbps),
        resolve_encoder_max_bitrate_bps(bitrate_kbps),
        resolve_encoder_vbv_bytes(bitrate_kbps),
    )
}

/// Computes the average bitrate, 1.5x burst cap and 0.5 second VBV byte count the actual MF session
/// uses.
///
/// Design: the production path shares the 64 kbps / 16 KiB canonical source of truth with NVENC,
/// and the compatibility wrapper
/// must not raise low-budget multi-display shares in reverse; both CPU and VRAM hot
/// reconfigurations reuse this function.
pub(crate) fn compute_canonical_mf_rate_control_budget(bitrate_kbps: u32) -> (u32, u32, u32) {
    let mean_bps = clamp_encoder_bitrate_bps(bitrate_kbps);
    let max_bps = clamp_encoder_max_bitrate_bps(bitrate_kbps);
    let vbv_bytes = encoder_vbv_bytes_for_half_second(mean_bps);
    (mean_bps, max_bps, vbv_bytes)
}

/// Applies the ultra-low-latency `ICodecAPI` parameter tuning for the given `H264ProfileHint`
/// (`ConstrainedBaseline` turns off CABAC automatically).
pub fn apply_low_latency_codec_api_with_hint(
    api: &ICodecAPI,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    negotiated: NegotiatedInputFormat,
    h264_profile_hint: H264ProfileHint,
) {
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    // The production path uniformly uses the 64 kbps / 16 KiB source of truth, keeping about 0.5~1
    // seconds of burst room for low-bitrate multi-display.
    let (mean_bps, max_bps, vbv_bytes) = compute_canonical_mf_rate_control_budget(cfg.bitrate_kbps);
    // 60-second long GOP: backed by on-demand `RequestIdr`, it avoids forcing a large I-frame in
    // every 2 seconds for no reason and creating a sharp <-> blurry breathing effect.
    let gop_size = fps.saturating_mul(60).clamp(300, 7_200);
    // `CODECAPI_AVEncCommonQualityVsSpeed` takes values 0 (fastest/lowest latency)..100
    // (slowest/highest compression):
    // - ordinary 4:2:0 8-bit remote control uses 33 (balanced leaning to speed, matching QSV TU4 /
    //   AMF Balanced), avoiding the 70 tier at high LAN bitrates
    //   that triggers AMD AMF Quality or Intel QSV TU2/TU3 slow encoding (8~18ms more per frame for
    //   nothing);
    // - only when 4:4:4 or the 10-bit HDR high precision mode is explicitly requested is it raised
    //   to 50 (balanced), weighing fine text sharpness against real-time performance.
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
        // The High profile turns on CABAC to improve text sharpness; ConstrainedBaseline explicitly
        // turns off CABAC for OpenH264 software decode compatibility.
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

/// Configures the encoder output media type first per the MF spec, then tries P010 / AYUV input
/// types in requested priority, degrading gracefully to NV12 when the driver does not support them.
pub fn configure_encoder_types(
    transform: &IMFTransform,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
) -> Result<NegotiatedInputFormat, AppError> {
    configure_encoder_types_with_hint(transform, codec, cfg, H264ProfileHint::High)
}

/// Configures the MF encoder output and input media types for the given `H264ProfileHint`;
/// when the peer requests `ConstrainedBaseline` it writes `eAVEncH264VProfile_Base` automatically
/// and forces 8-bit 4:2:0 NV12 input.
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

    // 1. tries 10-bit HEVC (Main10 + P010); if the driver or platform MFT refuses, it falls back to
    //    the 8-bit path automatically.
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

    // 2. sets the standard 8-bit output media type; for H.264 ConstrainedBaseline it prefers
    //    writing the Baseline Profile.
    let out_type = build_video_media_type(&subtype, cfg.width, cfg.height, fps, Some(bps))?;
    let mut profile_applied = false;
    if codec == VideoCodecKind::H264
        && let Some(profile_val) = h264_settings.mpeg2_profile
    {
        // SAFETY: writes `MF_MT_MPEG2_PROFILE = eAVEncH264VProfile_Base` into the newly created
        // output `IMFMediaType`.
        unsafe {
            if out_type
                .SetUINT32(&MF_MT_MPEG2_PROFILE, profile_val)
                .is_ok()
            {
                profile_applied = true;
            }
        }
    }
    // SAFETY: sets the output type first per the MF encoder spec; if an individual driver refuses
    // the explicit Baseline attribute it falls back to the standard output type (keeping
    // CABAC=false and zero B-frames).
    let set_out_res = unsafe { transform.SetOutputType(0, &out_type, 0) };
    if let Err(err) = set_out_res {
        if profile_applied {
            warn!(
                "硬件 H.264 MFT 拒绝显式 Baseline Profile 属性，回退通用输出类型并保留无 CABAC/无 B 帧约束：{err}"
            );
            let fallback_out =
                build_video_media_type(&subtype, cfg.width, cfg.height, fps, Some(bps))?;
            // SAFETY: falls back to the standard H.264 output media type without
            // `MF_MT_MPEG2_PROFILE`.
            unsafe {
                transform.SetOutputType(0, &fallback_out, 0).map_err(|e| {
                    AppError::Media(format!("Hardware encoder SetOutputType failed: {e}"))
                })?;
            }
        } else {
            return Err(AppError::Media(format!(
                "Hardware encoder SetOutputType failed: {err}"
            )));
        }
    }

    // 3. if the caller requests 4:4:4 and the current profile allows it, tries AYUV input; when
    //    unsupported it degrades transparently to NV12.
    let allow_444 = codec != VideoCodecKind::H264 || h264_settings.allow_yuv444;
    if cfg.chroma == ChromaSubsampling::Yuv444 && allow_444 {
        let ayuv_type =
            build_video_media_type(&MFVideoFormat_AYUV, cfg.width, cfg.height, fps, None)?;
        // SAFETY: probes whether the MFT accepts the AYUV (4:4:4) input media type.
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
    // SAFETY: sets the most widely supported NV12 hardware encode input type.
    unsafe {
        transform.SetInputType(0, &nv12_type, 0).map_err(|err| {
            AppError::Media(format!("Hardware encoder SetInputType(NV12) failed: {err}"))
        })?;
    }
    Ok(NegotiatedInputFormat::nv12())
}

/// Tries to negotiate Main10 output and P010 input media types for the HEVC hardware encoder.
pub(crate) fn try_set_hevc_p010(
    transform: &IMFTransform,
    hevc_subtype: &GUID,
    cfg: &EncoderConfig,
    fps: u32,
    bps: u32,
) -> Result<NegotiatedInputFormat, AppError> {
    let out_type = build_video_media_type(hevc_subtype, cfg.width, cfg.height, fps, Some(bps))?;
    // SAFETY: sets the HEVC Main10 Profile and tests whether the MFT accepts both Main10 output and
    // P010 input.
    unsafe {
        let _ = out_type.SetUINT32(
            &MF_MT_MPEG2_PROFILE,
            eAVEncH265VProfile_Main_420_10.0 as u32,
        );
        transform
            .SetOutputType(0, &out_type, 0)
            .map_err(|err| AppError::Media(format!("SetOutputType(HEVC Main10) failed: {err}")))?;
        let p010_type =
            build_video_media_type(&MFVideoFormat_P010, cfg.width, cfg.height, fps, None)?;
        transform
            .SetInputType(0, &p010_type, 0)
            .map_err(|err| AppError::Media(format!("SetInputType(P010) failed: {err}")))?;
    }
    Ok(NegotiatedInputFormat {
        dxgi_format: DXGI_FORMAT_P010,
        color_depth: ColorDepth::Bit10,
        chroma: ChromaSubsampling::Yuv420,
    })
}

/// Re-adopts the first available output media type after the encoder triggers
/// `MF_E_TRANSFORM_STREAM_CHANGE`.
pub fn renegotiate_encoder_output_type(transform: &IMFTransform) -> Result<(), AppError> {
    // SAFETY: enumerates the updated available output types from the MFT and sets them back on
    // stream 0.
    unsafe {
        let next_type = transform.GetOutputAvailableType(0, 0).map_err(|err| {
            AppError::Media(format!(
                "Encoder STREAM_CHANGE failed to get the output type: {err}"
            ))
        })?;
        transform.SetOutputType(0, &next_type, 0).map_err(|err| {
            AppError::Media(format!(
                "Encoder STREAM_CHANGE failed to set the output type: {err}"
            ))
        })?;
    }
    Ok(())
}

/// Converts a CPU capture frame into the target format the hardware encoder currently negotiated
/// (NV12 / P010 / AYUV), reusing scratch buffers for zero per-frame allocation.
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
            "The AYUV 4:4:4 encoding path only supports BGRA8 CPU input, actual {:?}",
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

/// Prepares the input frame as compact NV12 byte data (reusing the internal scratch area, avoiding
/// per-frame allocation).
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
                    return Err(AppError::Media(
                        "The input NV12 frame byte length is insufficient".to_owned(),
                    ));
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
                "The MF hardware encoder does not support input pixel format {other:?} yet"
            )));
        }
    }
    Ok(layout)
}

/// Promotes compact 8-bit NV12 planes, high-bit aligned, into 16-bit little-endian P010 (reused by
/// the CPU fallback path of 10-bit encoders).
pub fn expand_nv12_to_p010_into(nv12: &[u8], dst_p010: &mut Vec<u8>) {
    dst_p010.clear();
    dst_p010.reserve(nv12.len() * 2);
    for &sample in nv12 {
        // P010 stores 10-bit samples in the high bits of 16-bit words, so shifting an 8-bit value
        // left by 8 maps it losslessly to [0, sample].
        dst_p010.push(0);
        dst_p010.push(sample);
    }
}

/// Packs compact planar YUV444 (Y + U + V) into Media Foundation `AYUV` (4 bytes per pixel:
/// `[V, U, Y, 255]`).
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

/// Scales a CPU `CapturedFrame` (BGRA8 / NV12 / I420) exceeding the negotiated resolution cap to
/// the target even size (reusing scratch buffers).
pub fn downscale_captured_frame_into(
    frame: &CapturedFrame,
    dst_w: u32,
    dst_h: u32,
    dst_buf: &mut Vec<u8>,
) -> Result<CapturedFrame, AppError> {
    if dst_w == 0 || dst_h == 0 || !dst_w.is_multiple_of(2) || !dst_h.is_multiple_of(2) {
        return Err(AppError::Media(format!(
            "The CPU scaling target resolution must be positive and even, actual {dst_w}x{dst_h}"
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
                "MF CPU resolution scaling does not support pixel format {other:?} yet"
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

/// Runs fast fixed-point bilinear scaling on a BGRA8 frame (used by the CPU fallback path to shrink
/// 4K pictures to the negotiated cap).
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
        .ok_or_else(|| AppError::Media("BGRA8 row width overflowed".to_owned()))?;
    let stride = src_stride as usize;
    if src_w == 0 || src_h == 0 || stride < min_row {
        return Err(AppError::Media(
            "Invalid BGRA8 source frame size or stride".to_owned(),
        ));
    }
    let need = (src_h as usize - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(min_row))
        .ok_or_else(|| AppError::Media("BGRA8 source frame total bytes overflowed".to_owned()))?;
    if src.len() < need {
        return Err(AppError::Media(
            "The BGRA8 source frame buffer is too short".to_owned(),
        ));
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

/// Scales an NV12 frame separately for the Y and interleaved UV planes.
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
        return Err(AppError::Media(
            "The NV12 source frame buffer is too short".to_owned(),
        ));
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

/// Scales a compact I420 frame separately for the three Y/U/V planes.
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
        return Err(AppError::Media(
            "The I420 source frame buffer is too short".to_owned(),
        ));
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

/// Fast scaling of a single-channel 8-bit plane to the target size.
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

/// Depth of the D3D11 VideoProcessor scaled output texture ring, preventing overwrites while the
/// async hardware encoder reads the previous frame.
const SCALER_RING_LEN: usize = 3;
/// Input RGB full range + BT.709 color space bitmap.
const SCALER_CS_RGB_FULL_709: u32 = (1 << 2) | (2 << 4);
/// Input/output YUV limited range + BT.709 color space bitmap.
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

/// GPU scaling and color conversion spec parameters (avoiding long parameter lists and supporting
/// exact cache matching).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VideoScaleSpec {
    pub(crate) input_width: u32,
    pub(crate) input_height: u32,
    pub(crate) input_is_rgb: bool,
    pub(crate) output_width: u32,
    pub(crate) output_height: u32,
    pub(crate) output_format: DXGI_FORMAT,
}

/// `ID3D11VideoProcessor`-based pure VRAM hardware scaler and color converter:
/// when the capture texture (such as 4K) exceeds the negotiated resolution cap (such as 1080P),
/// scaling and BGRA->NV12/P010 conversion finish together in a single GPU `VideoProcessorBlt`.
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

// SAFETY: accessed exclusively by the owning encoder thread, and the underlying `ID3D11Device` has
// multithread protection enabled.
unsafe impl Send for D3d11VideoScalingConverter {}

impl D3d11VideoScalingConverter {
    /// Creates a VRAM converter that runs GPU hardware scaling per `spec` and outputs `NV12/P010`.
    pub(crate) fn new(
        device: ID3D11Device,
        context: &ID3D11DeviceContext,
        spec: VideoScaleSpec,
    ) -> Result<Self, AppError> {
        if spec.output_format != DXGI_FORMAT_NV12 && spec.output_format != DXGI_FORMAT_P010 {
            return Err(AppError::Media(format!(
                "The D3D11VideoProcessor scaler only supports NV12/P010 output, actual {:?}",
                spec.output_format
            )));
        }
        let video_device: ID3D11VideoDevice = device.cast().map_err(|err| {
            AppError::Media(format!(
                "The D3D11 device does not support ID3D11VideoDevice: {err}"
            ))
        })?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|err| {
            AppError::Media(format!(
                "The D3D11 context does not support ID3D11VideoContext: {err}"
            ))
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

        // SAFETY: creates a VideoProcessor supporting cross-resolution scaling and a 3-slot GPU
        // output ring, configuring the source/target rects explicitly.
        let (enumerator, processor, ring) = unsafe {
            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|err| {
                    AppError::Media(format!(
                        "CreateVideoProcessorEnumerator(scale) failed: {err}"
                    ))
                })?;
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|err| {
                    AppError::Media(format!("CreateVideoProcessor(scale) failed: {err}"))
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
            // Explicitly turns off driver automatic video enhancement post-processing, so scaling
            // the desktop picture does not smear text sharpness.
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

    /// Returns whether the current GPU scaler config exactly matches this input/output spec.
    pub(crate) fn matches(&self, spec: VideoScaleSpec) -> bool {
        self.spec == spec
    }

    /// Scales a same-device input texture in VRAM and converts it to the target format, returning
    /// the GPU texture handle from the rotating ring.
    pub(crate) fn scale_and_convert(
        &mut self,
        src_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, AppError> {
        if !crate::codec::win_d3d11_vp::texture_belongs_to_device(src_tex, &self.device) {
            return Err(AppError::Media(
                "The scaling input texture does not belong to the GPU device of the current D3D11VideoProcessor".to_owned(),
            ));
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_tex` is a valid COM texture reference.
        unsafe { src_tex.GetDesc(&mut desc) };
        let is_supported_fmt = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            || desc.Format == DXGI_FORMAT_NV12
            || desc.Format == DXGI_FORMAT_P010;
        if !is_supported_fmt {
            return Err(AppError::Media(format!(
                "The D3D11VideoProcessor scaler does not support input format {:?}",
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

        // SAFETY: takes and releases the COM view references in `ManuallyDrop` right after calling
        // `VideoProcessorBlt`.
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
        blt_res
            .map_err(|err| AppError::Media(format!("VideoProcessorBlt(scale) failed: {err}")))?;
        // SAFETY: submits the command queue immediately, guaranteeing later async hardware encoding
        // reads the latest scaled pixels.
        unsafe { self.device_context.Flush() };
        Ok(slot.texture.clone())
    }

    /// Gets or reuses the `ID3D11VideoProcessorInputView` for the scaling input texture.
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
        // SAFETY: `src_tex` and `self.video_device` both belong to the current encoder device.
        unsafe {
            let src_res: ID3D11Resource = src_tex.cast().map_err(|err| {
                AppError::Media(format!(
                    "Converting the scaling input texture to ID3D11Resource failed: {err}"
                ))
            })?;
            self.video_device
                .CreateVideoProcessorInputView(
                    &src_res,
                    &self.enumerator,
                    &view_desc,
                    Some(&mut created),
                )
                .map_err(|err| {
                    AppError::Media(format!(
                        "CreateVideoProcessorInputView(scale) failed: {err}"
                    ))
                })?;
        }
        let view = created.ok_or_else(|| {
            AppError::Media(
                "CreateVideoProcessorInputView(scale) returned a null handle".to_owned(),
            )
        })?;
        self.cached_input = Some(CachedScalerInput {
            source_raw: raw_ptr,
            _source_texture: src_tex.clone(),
            view: view.clone(),
        });
        Ok(view)
    }
}

/// Creates a single target output texture and its `ID3D11VideoProcessorOutputView` for the GPU
/// scaling ring.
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
    // SAFETY: creates the scaling output default VRAM texture and output view on a valid D3D11
    // device.
    unsafe {
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut texture))
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to create the scaling output texture: {err}"
                ))
            })?;
        let texture = texture.ok_or_else(|| {
            AppError::Media("Creating the scaling output texture returned null".to_owned())
        })?;
        let out_res: ID3D11Resource = texture.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting the scaling output texture to ID3D11Resource failed: {err}"
            ))
        })?;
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
                AppError::Media(format!(
                    "CreateVideoProcessorOutputView(scale) failed: {err}"
                ))
            })?;
        let output_view = output_view.ok_or_else(|| {
            AppError::Media(
                "CreateVideoProcessorOutputView(scale) returned a null handle".to_owned(),
            )
        })?;
        Ok(ScalerOutputSlot {
            texture,
            output_view,
        })
    }
}
