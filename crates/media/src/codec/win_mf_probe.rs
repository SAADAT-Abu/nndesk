//! Windows Media Foundation / D3D11VA hardware codec probe for the real 10-bit P010 (HDR10) and
//! 4:4:4 AYUV capabilities.
//!
//! Design and constraints:
//! - it used to only read the static MFT registry attributes `MFT_INPUT_TYPES_Attributes` /
//!   `MFT_OUTPUT_TYPES_Attributes`,
//!   but Intel QSV, AMD AMF and the Windows HEVC D3D11VA decoder often list only `NV12` in their
//!   static registration attributes,
//!   so real support for HEVC Main10 HDR10 went unreported, or individual drivers attached software
//!   downsampling on the input side to pretend to accept `AYUV`;
//! - this module combines "static registration attributes + a measured media type negotiation with
//!   a briefly activated MFT + `ID3D11VideoDevice` hardware decode Profile GUID checks",
//!   with a process-wide `OnceLock` cache, so `supports_hdr10` and `supports_yuv444` for NVENC /
//!   QSV / AMF are neither missed nor falsely reported.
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

/// D3D11 hardware decode standard GUID: `D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10`
/// (`107af0e0-ef1a-4d19-aba8-67a163073d13`).
const D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10_GUID: GUID = GUID::from_values(
    0x107a_f0e0,
    0xef1a,
    0x4d19,
    [0xab, 0xa8, 0x67, 0xa1, 0x63, 0x07, 0x3d, 0x13],
);

/// Probe result of the high-fidelity pixel formats a hardware codec supports (cached in process).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HardwareFormatSupport {
    pub supports_p010: bool,
    pub supports_ayuv: bool,
}

type EncoderFormatCacheKey = (VideoCodecKind, Option<CodecBackendKind>);
type EncoderFormatCache = Mutex<Vec<(EncoderFormatCacheKey, HardwareFormatSupport)>>;

/// Aggregates the P010 (10-bit) and AYUV (4:4:4) capabilities really negotiable by the local
/// highest priority hardware encoder MFT for the given video codec.
pub fn probe_hardware_encoder_format_support(codec: VideoCodecKind) -> HardwareFormatSupport {
    probe_hardware_encoder_format_support_for_backend(codec, None)
}

/// Probes the encoder's high-fidelity format capabilities targeted at the really admitted MF
/// backend and caches them by `(codec, preferred_backend)`:
/// on multi-GPU hosts this avoids writing the HDR10/4:4:4 capabilities of different NVIDIA/AMD GPUs
/// into another admitted backend.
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

/// Aggregates the P010 (10-bit) and AYUV (4:4:4) capabilities the local hardware decoder MFT and
/// D3D11VA can really output for the given video codec.
pub fn probe_hardware_decoder_format_support(codec: VideoCodecKind) -> HardwareFormatSupport {
    static H264_DEC_CACHE: OnceLock<HardwareFormatSupport> = OnceLock::new();
    static HEVC_DEC_CACHE: OnceLock<HardwareFormatSupport> = OnceLock::new();
    match codec {
        VideoCodecKind::H264 => *H264_DEC_CACHE.get_or_init(|| probe_decoder_mfts_live(codec)),
        VideoCodecKind::Hevc => *HEVC_DEC_CACHE.get_or_init(|| probe_decoder_mfts_live(codec)),
        VideoCodecKind::Av1 => HardwareFormatSupport::default(),
    }
}

/// Reads the static `MFT_INPUT_TYPES_Attributes` declaration without activating an MFT instance.
pub fn probe_mft_input_format_support(activate: &IMFActivate) -> HardwareFormatSupport {
    probe_mft_format_support_attr(activate, &MFT_INPUT_TYPES_Attributes)
}

/// Runs a brief measured media type negotiation on hardware encode MFT candidates, verifying real
/// Main10/P010 and 4:4:4 AYUV support and releasing the session immediately;
/// with `preferred_backend` given it only tests the MFT of the admitted backend, returning default
/// capabilities when missing rather than mixing in evidence from another GPU.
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
            // Candidates are already sorted descending by vendor priority; once the highest
            // priority NVENC hits it is adopted directly, never going on to activate an unneeded
            // secondary iGPU MFT.
            break;
        }

        // SAFETY: the activated MFT only does lightweight SetOutputType/SetInputType validation;
        // before exit it releases safely in strict reverse order
        // `SET_D3D_MANAGER(0)` -> `drop(transform)` -> `ShutdownObject` -> `drop(d3d)`,
        // avoiding driver UAF or faults from destroying the D3D11 device manager before shutting
        // down the MFT.
        let live_sup = unsafe {
            let Ok(transform) = cand.activate.ActivateObject::<IMFTransform>() else {
                // An activation failure proves the candidate unusable, and static registration
                // attributes must not be taken as evidence of high-fidelity capability.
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

            // AMD AMF consumer hardware encode engines (VCE/VCN) physically do not support 4:4:4
            // bitstream encoding (only 4:2:0), so it is never falsely reported.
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
        // The primary hardware encode MFT was activated and tested successfully, so its true values
        // are adopted directly, avoiding mixing in or wrongly activating secondary iGPU drivers.
        break;
    }
    agg
}

/// Checks the decode capability of hardware decode MFTs by combining static registration
/// attributes, output enumeration for a Main10 input media type and D3D11VideoDevice Profile/Config
/// checks.
fn probe_decoder_mfts_live(codec: VideoCodecKind) -> HardwareFormatSupport {
    let mut agg = HardwareFormatSupport::default();
    if codec == VideoCodecKind::Hevc {
        // Native `WinD3d11vaHevcDecoder` + HLSL `D3d11AyuvToBgraConverter` can hardware decode
        // 4:4:4 AYUV without a system HEVC MFT.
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
        // SAFETY: briefly activates the decode MFT to check output media types and the underlying
        // D3D11VideoDevice decode Profiles;
        // before exit it releases strictly in the order `SET_D3D_MANAGER(0)` -> `drop(transform)`
        // -> `ShutdownObject` -> `drop(d3d)`.
        unsafe {
            let Ok(transform) = cand.activate.ActivateObject::<IMFTransform>() else {
                continue;
            };
            let guard = ActivatedMftGuard::new(cand.activate);
            let _ = unlock_and_query_async(&transform);
            let d3d = try_attach_d3d11_manager(&transform, backend);

            // 1. tests the available output subtypes the decoder enumerates for standard input and
            //    Main10 Profile input.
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

            // 2. D3D11VA decode MFTs often hide the P010 output type until a real 10-bit SPS is fed
            //    and triggers STREAM_CHANGE;
            //    so the owning GPU's `ID3D11VideoDevice` hardware decode Profiles and
            //    `CheckFormatSupport` are queried directly for the kernel driver's true values.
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

/// Builds and sets the compressed input `IMFMediaType` for the decode capability probe.
unsafe fn configure_probe_decoder_input(
    transform: &IMFTransform,
    subtype: &GUID,
    mpeg2_profile: Option<u32>,
) -> Result<(), ()> {
    // SAFETY: only builds an in-memory `IMFMediaType` and calls `SetInputType`.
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

/// Scans whether all the available output subtypes the decode MFT currently exposes include `P010`
/// / `AYUV`.
unsafe fn scan_decoder_output_subtypes(transform: &IMFTransform) -> HardwareFormatSupport {
    let mut sup = HardwareFormatSupport::default();
    let mut idx = 0u32;
    // SAFETY: walks `GetOutputAvailableType` read-only.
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

/// Queries through `ID3D11VideoDevice` whether the GPU hardware decoder natively supports HEVC
/// Main10 (`P010`) and 4:4:4 (`AYUV`).
unsafe fn query_d3d11_video_decoder_support(
    device: &ID3D11Device,
    codec: VideoCodecKind,
) -> HardwareFormatSupport {
    let mut sup = HardwareFormatSupport::default();
    // SAFETY: read-only queries of D3D11 format support bits and the VideoDecoder Profile GUID
    // list.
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

/// Reads the given registered type array attribute without activating an MFT instance, checking
/// whether it contains P010 / AYUV subtypes.
fn probe_mft_format_support_attr(activate: &IMFActivate, attr_key: &GUID) -> HardwareFormatSupport {
    // SAFETY: a read-only query of the `MFT_REGISTER_TYPE_INFO` array in the `IMFActivate`
    // registration attributes.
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
