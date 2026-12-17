//! Windows Media Foundation / D3D11VA 硬件编解码 10-bit P010（HDR10）与 4:4:4 AYUV 真实能力探针。
//!
//! 设计原因与约束：
//! - 过去仅读取 MFT 注册表静态属性 `MFT_INPUT_TYPES_Attributes` / `MFT_OUTPUT_TYPES_Attributes`，
//!   然而 Intel QSV、AMD AMF 与 Windows HEVC D3D11VA 解码器常在静态注册属性中只列出 `NV12`，
//!   造成实机明明支持 HEVC Main10 HDR10 却被漏报，或个别驱动在输入端挂了软降采样伪装接受 `AYUV`；
//! - 本模块结合「静态注册属性 + 短暂激活 MFT 实测媒体类型协商 + `ID3D11VideoDevice` 硬件解码 Profile GUID 核验」，
//!   通过 `OnceLock` 进程级缓存，确保 NVENC / QSV / AMF 的 `supports_hdr10` 与 `supports_yuv444` 零漏报、零虚报。
//!
//! @author kongweiguang

use std::{
    mem::size_of,
    sync::{Mutex, OnceLock},
};

use nndesk_application::ports::media::EncoderConfig;
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use windows::{
    Win32::{
        Graphics::{
            Direct3D11::{D3D11_FORMAT_SUPPORT_DECODER_OUTPUT, ID3D11Device, ID3D11VideoDevice},
            Dxgi::Common::{DXGI_FORMAT_AYUV, DXGI_FORMAT_P010},
        },
        Media::MediaFoundation::{
            IMFActivate, IMFMediaType, IMFTransform, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
            MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
            MF_MT_SUBTYPE, MFCreateMediaType, MFMediaType_Video, MFT_INPUT_TYPES_Attributes,
            MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_TYPES_Attributes, MFT_REGISTER_TYPE_INFO,
            MFVideoFormat_AYUV, MFVideoFormat_P010, MFVideoInterlace_Progressive,
            eAVEncH265VProfile_Main_420_10,
        },
    },
    core::{GUID, Interface},
};

use crate::codec::{
    probe::CodecBackendKind,
    win_d3d11va_hevc::{
        PROFILE_HEVC_VLD_MAIN_444, check_decoder_profile_and_config, probe_d3d11va_hevc_support,
    },
    win_mf_common::{
        ActivatedMftGuard, MfRuntimeGuard, build_video_media_type, codec_to_mf_subtype,
        find_hardware_mfts, pack_u64, unlock_and_query_async,
    },
    win_mf_d3d::try_attach_d3d11_manager,
    win_mf_tuning::try_set_hevc_p010,
};

/// D3D11 硬件解码标准 GUID：`D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10` (`107af0e0-ef1a-4d19-aba8-67a163073d13`)。
const D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10_GUID: GUID = GUID::from_values(
    0x107a_f0e0,
    0xef1a,
    0x4d19,
    [0xab, 0xa8, 0x67, 0xa1, 0x63, 0x07, 0x3d, 0x13],
);

/// 硬件编解码器支持的高保真像素格式探测结果（进程内缓存）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HardwareFormatSupport {
    pub supports_p010: bool,
    pub supports_ayuv: bool,
}

type EncoderFormatCacheKey = (VideoCodecKind, Option<CodecBackendKind>);
type EncoderFormatCache = Mutex<Vec<(EncoderFormatCacheKey, HardwareFormatSupport)>>;

/// 汇总探测指定视频标准下本机最高优先级硬件编码器 MFT 真实可协商的 P010（10-bit）与 AYUV（4:4:4）能力。
pub fn probe_hardware_encoder_format_support(codec: VideoCodecKind) -> HardwareFormatSupport {
    probe_hardware_encoder_format_support_for_backend(codec, None)
}

/// 按真实准入的 MF 后端定向探测编码器高保真格式能力并按 `(codec, preferred_backend)` 缓存：
/// 多 GPU 宿主机上避免把 NVIDIA/AMD 不同 GPU 的 HDR10/4:4:4 能力混写进另一个已准入后端。
pub fn probe_hardware_encoder_format_support_for_backend(
    codec: VideoCodecKind,
    preferred_backend: Option<CodecBackendKind>,
) -> HardwareFormatSupport {
    if codec == VideoCodecKind::Av1 {
        return HardwareFormatSupport::default();
    }
    static ENCODER_FORMAT_CACHE: OnceLock<EncoderFormatCache> = OnceLock::new();
    let cache = ENCODER_FORMAT_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, cached)) = guard.iter().find(|((cached_codec, cached_backend), _)| {
        *cached_codec == codec && *cached_backend == preferred_backend
    }) {
        return *cached;
    }
    let support = probe_encoder_mfts_live(codec, preferred_backend);
    guard.push(((codec, preferred_backend), support));
    support
}

/// 汇总探测指定视频标准下本机硬件解码器 MFT 与 D3D11VA 真实可输出的 P010（10-bit）与 AYUV（4:4:4）能力。
pub fn probe_hardware_decoder_format_support(codec: VideoCodecKind) -> HardwareFormatSupport {
    static H264_DEC_CACHE: OnceLock<HardwareFormatSupport> = OnceLock::new();
    static HEVC_DEC_CACHE: OnceLock<HardwareFormatSupport> = OnceLock::new();
    match codec {
        VideoCodecKind::H264 => *H264_DEC_CACHE.get_or_init(|| probe_decoder_mfts_live(codec)),
        VideoCodecKind::Hevc => *HEVC_DEC_CACHE.get_or_init(|| probe_decoder_mfts_live(codec)),
        VideoCodecKind::Av1 => HardwareFormatSupport::default(),
    }
}

/// 在不激活 MFT 实例的前提下读取 `MFT_INPUT_TYPES_Attributes` 静态声明。
pub fn probe_mft_input_format_support(activate: &IMFActivate) -> HardwareFormatSupport {
    probe_mft_format_support_attr(activate, &MFT_INPUT_TYPES_Attributes)
}

/// 对硬件编码 MFT 候选执行短暂媒体类型协商实测，验证真实 Main10/P010 与 4:4:4 AYUV 支持并立即释放会话；
/// 指定 `preferred_backend` 时仅实测已准入后端的 MFT，缺失则返回默认能力而不混用其他 GPU 证据。
fn probe_encoder_mfts_live(
    codec: VideoCodecKind,
    preferred_backend: Option<CodecBackendKind>,
) -> HardwareFormatSupport {
    let Ok(_rt) = MfRuntimeGuard::acquire() else {
        return HardwareFormatSupport::default();
    };
    let Ok(candidates) = find_hardware_mfts(codec, true) else {
        return HardwareFormatSupport::default();
    };
    let candidates: Vec<_> = match preferred_backend {
        Some(preferred) => candidates
            .into_iter()
            .filter(|cand| cand.descriptor.backend == preferred)
            .collect(),
        None => candidates,
    };
    if candidates.is_empty() {
        return HardwareFormatSupport::default();
    }
    let Ok(subtype) = codec_to_mf_subtype(codec) else {
        return HardwareFormatSupport::default();
    };

    let nvenc_native = crate::codec::win_nvenc_native::probe_native_nvenc_capabilities();
    let mut agg = HardwareFormatSupport::default();
    for cand in candidates {
        let backend = cand.descriptor.backend;
        if backend == CodecBackendKind::MfNvenc
            && let Some(nv) = nvenc_native
        {
            agg.supports_p010 |= codec == VideoCodecKind::Hevc && nv.hevc_10bit;
            agg.supports_ayuv |= match codec {
                VideoCodecKind::H264 => nv.h264_yuv444,
                VideoCodecKind::Hevc => nv.hevc_yuv444,
                VideoCodecKind::Av1 => false,
            };
            // 候选已按厂商优先级降序排列；命中最高优先级 NVENC 后直接采纳，绝不继续激活用不到的次级核显 MFT。
            break;
        }

        // SAFETY: 激活 MFT 仅做轻量 SetOutputType/SetInputType 验证；退出前严格按
        // `SET_D3D_MANAGER(0)` -> `drop(transform)` -> `ShutdownObject` -> `drop(d3d)` 逆序安全释放，
        // 避免先销毁 D3D11 设备管理器再关闭 MFT 导致驱动 UAF 或异常。
        let live_sup = unsafe {
            let Ok(transform) = cand.activate.ActivateObject::<IMFTransform>() else {
                // 激活失败即证明该候选不可用，不能把静态注册属性当作高保真能力依据。
                continue;
            };
            let guard = ActivatedMftGuard::new(cand.activate);
            let _ = unlock_and_query_async(&transform);
            let d3d = try_attach_d3d11_manager(&transform, backend);

            let mut p010_ok = false;
            if codec == VideoCodecKind::Hevc {
                let test_cfg = EncoderConfig {
                    width: 1920,
                    height: 1080,
                    target_fps: 60,
                    bitrate_kbps: 8_000,
                    chroma: ChromaSubsampling::Yuv420,
                    color_depth: ColorDepth::Bit10,
                    intra_refresh: false,
                };
                p010_ok = try_set_hevc_p010(&transform, &subtype, &test_cfg, 60, 8_000_000).is_ok();
            }

            // AMD AMF 消费级硬件编码引擎（VCE/VCN）物理上不支持 4:4:4 比特流编码（仅支持 4:2:0），绝不虚报。
            let mut ayuv_ok = false;
            if backend != CodecBackendKind::MfAmf
                && let Ok(out_type) =
                    build_video_media_type(&subtype, 1920, 1080, 60, Some(8_000_000))
                && transform.SetOutputType(0, &out_type, 0).is_ok()
                && let Ok(ayuv_in) =
                    build_video_media_type(&MFVideoFormat_AYUV, 1920, 1080, 60, None)
            {
                ayuv_ok = transform.SetInputType(0, &ayuv_in, 0).is_ok();
            }

            if d3d.is_some() {
                let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
            drop(transform);
            drop(guard);
            drop(d3d);

            HardwareFormatSupport {
                supports_p010: p010_ok,
                supports_ayuv: ayuv_ok,
            }
        };

        agg.supports_p010 |= live_sup.supports_p010;
        agg.supports_ayuv |= live_sup.supports_ayuv;
        // 主选硬件编码 MFT 已成功激活实测，直接采用该主编码器真值，避免混入或误激活次要核显驱动。
        break;
    }
    agg
}

/// 对硬件解码 MFT 结合静态注册属性、Main10 输入媒体类型输出枚举与 D3D11VideoDevice Profile/Config 核验解码能力。
fn probe_decoder_mfts_live(codec: VideoCodecKind) -> HardwareFormatSupport {
    let mut agg = HardwareFormatSupport::default();
    if codec == VideoCodecKind::Hevc {
        // 原生 `WinD3d11vaHevcDecoder` + HLSL `D3d11AyuvToBgraConverter` 无需系统 HEVC MFT 即可硬解 4:4:4 AYUV。
        agg.supports_ayuv |= probe_d3d11va_hevc_support().main_444_ayuv;
    }
    let Ok(_rt) = MfRuntimeGuard::acquire() else {
        return agg;
    };
    let Ok(candidates) = find_hardware_mfts(codec, false) else {
        return agg;
    };
    let Ok(subtype) = codec_to_mf_subtype(codec) else {
        return agg;
    };

    for cand in candidates {
        let static_sup =
            probe_mft_format_support_attr(&cand.activate, &MFT_OUTPUT_TYPES_Attributes);
        agg.supports_p010 |= static_sup.supports_p010 && codec == VideoCodecKind::Hevc;
        agg.supports_ayuv |= static_sup.supports_ayuv;

        if agg.supports_p010 && agg.supports_ayuv {
            break;
        }

        let backend = cand.descriptor.backend;
        // SAFETY: 短暂激活解码 MFT 检查输出媒体类型及底层 D3D11VideoDevice 解码 Profile；
        // 退出前严格按 `SET_D3D_MANAGER(0)` -> `drop(transform)` -> `ShutdownObject` -> `drop(d3d)` 顺序释放。
        unsafe {
            let Ok(transform) = cand.activate.ActivateObject::<IMFTransform>() else {
                continue;
            };
            let guard = ActivatedMftGuard::new(cand.activate);
            let _ = unlock_and_query_async(&transform);
            let d3d = try_attach_d3d11_manager(&transform, backend);

            // 1. 测试标准输入与 Main10 Profile 输入下解码器枚举出的可用输出子类型。
            for profile in [None, Some(eAVEncH265VProfile_Main_420_10.0 as u32)] {
                if profile.is_some() && codec != VideoCodecKind::Hevc {
                    continue;
                }
                if configure_probe_decoder_input(&transform, &subtype, profile).is_ok() {
                    let out_sup = scan_decoder_output_subtypes(&transform);
                    agg.supports_p010 |= out_sup.supports_p010 && codec == VideoCodecKind::Hevc;
                    agg.supports_ayuv |= out_sup.supports_ayuv;
                }
            }

            // 2. D3D11VA 解码 MFT 在未喂入真实 10-bit SPS 触发 STREAM_CHANGE 前常隐藏 P010 输出类型；
            //    直接查询所属 GPU 的 `ID3D11VideoDevice` 硬件解码 Profile 与 `CheckFormatSupport` 获取内核驱动真值。
            if let Some(ref ctx) = d3d {
                let d3d_sup = query_d3d11_video_decoder_support(&ctx.device, codec);
                agg.supports_p010 |= d3d_sup.supports_p010;
                agg.supports_ayuv |= d3d_sup.supports_ayuv;
            }

            if d3d.is_some() {
                let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
            drop(transform);
            drop(guard);
            drop(d3d);
        }
    }
    agg
}

/// 为解码能力探针构建并设置压缩输入 `IMFMediaType`。
unsafe fn configure_probe_decoder_input(
    transform: &IMFTransform,
    subtype: &GUID,
    mpeg2_profile: Option<u32>,
) -> Result<(), ()> {
    // SAFETY: 仅构造内存 `IMFMediaType` 并调用 `SetInputType`。
    unsafe {
        let in_type: IMFMediaType = MFCreateMediaType().map_err(|_| ())?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|_| ())?;
        in_type.SetGUID(&MF_MT_SUBTYPE, subtype).map_err(|_| ())?;
        let _ = in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(1920, 1080));
        let _ = in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(60, 1));
        let _ = in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1));
        let _ = in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        if let Some(prof) = mpeg2_profile {
            let _ = in_type.SetUINT32(&MF_MT_MPEG2_PROFILE, prof);
        }
        transform.SetInputType(0, &in_type, 0).map_err(|_| ())
    }
}

/// 扫描解码 MFT 当前公开的全部可用输出子类型是否包含 `P010` / `AYUV`。
unsafe fn scan_decoder_output_subtypes(transform: &IMFTransform) -> HardwareFormatSupport {
    let mut sup = HardwareFormatSupport::default();
    let mut idx = 0u32;
    // SAFETY: 只读遍历 `GetOutputAvailableType`。
    unsafe {
        while let Ok(candidate) = transform.GetOutputAvailableType(0, idx) {
            idx += 1;
            if let Ok(sub) = candidate.GetGUID(&MF_MT_SUBTYPE) {
                if sub == MFVideoFormat_P010 {
                    sup.supports_p010 = true;
                } else if sub == MFVideoFormat_AYUV {
                    sup.supports_ayuv = true;
                }
            }
        }
    }
    sup
}

/// 通过 `ID3D11VideoDevice` 查询 GPU 硬件解码器是否原生支持 HEVC Main10 (`P010`) 与 4:4:4 (`AYUV`)。
unsafe fn query_d3d11_video_decoder_support(
    device: &ID3D11Device,
    codec: VideoCodecKind,
) -> HardwareFormatSupport {
    let mut sup = HardwareFormatSupport::default();
    // SAFETY: 只读查询 D3D11 格式支持位与 VideoDecoder Profile GUID 列表。
    unsafe {
        let p010_fmt_ok = device
            .CheckFormatSupport(DXGI_FORMAT_P010)
            .is_ok_and(|flags| (flags & (D3D11_FORMAT_SUPPORT_DECODER_OUTPUT.0 as u32)) != 0);
        let ayuv_fmt_ok = device
            .CheckFormatSupport(DXGI_FORMAT_AYUV)
            .is_ok_and(|flags| (flags & (D3D11_FORMAT_SUPPORT_DECODER_OUTPUT.0 as u32)) != 0);

        let Ok(video_dev) = device.cast::<ID3D11VideoDevice>() else {
            return sup;
        };
        if codec == VideoCodecKind::Hevc {
            if p010_fmt_ok
                && check_decoder_profile_and_config(
                    &video_dev,
                    D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10_GUID,
                    DXGI_FORMAT_P010,
                    1920,
                    1080,
                )
                .is_ok()
            {
                sup.supports_p010 = true;
            }
            if ayuv_fmt_ok
                && check_decoder_profile_and_config(
                    &video_dev,
                    PROFILE_HEVC_VLD_MAIN_444,
                    DXGI_FORMAT_AYUV,
                    1920,
                    1080,
                )
                .is_ok()
            {
                sup.supports_ayuv = true;
            }
        }
    }
    sup
}

/// 在不激活 MFT 实例的前提下读取指定注册类型数组属性，检测是否包含 P010 / AYUV 子类型。
fn probe_mft_format_support_attr(activate: &IMFActivate, attr_key: &GUID) -> HardwareFormatSupport {
    // SAFETY: 只读查询 `IMFActivate` 注册属性中的 `MFT_REGISTER_TYPE_INFO` 数组。
    unsafe {
        let Ok(byte_len) = activate.GetBlobSize(attr_key) else {
            return HardwareFormatSupport::default();
        };
        let entry_size = size_of::<MFT_REGISTER_TYPE_INFO>();
        if (byte_len as usize) < entry_size {
            return HardwareFormatSupport::default();
        }
        let mut blob = vec![0u8; byte_len as usize];
        let mut written = 0u32;
        if activate
            .GetBlob(attr_key, &mut blob, Some(&mut written))
            .is_err()
        {
            return HardwareFormatSupport::default();
        }
        let count = (written as usize) / entry_size;
        let mut support = HardwareFormatSupport::default();
        for idx in 0..count {
            let offset = idx * entry_size;
            let info: MFT_REGISTER_TYPE_INFO =
                std::ptr::read_unaligned(blob.as_ptr().add(offset).cast());
            if info.guidSubtype == MFVideoFormat_P010 {
                support.supports_p010 = true;
            } else if info.guidSubtype == MFVideoFormat_AYUV {
                support.supports_ayuv = true;
            }
        }
        support
    }
}
