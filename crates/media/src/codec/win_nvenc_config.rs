//! Windows helper module for native NVIDIA NVENC DirectX 11 session RAII guards, capability
//! probing, NVIDIA adapter initialization
//! and `ULTRA_LOW_LATENCY` / 4:4:4 / 10-bit config construction.
//!
//! @author kongweiguang

use std::{
    ffi::{c_int, c_void},
    ptr,
    sync::OnceLock,
};

use nndesk_application::{
    AppError,
    ports::media::{EncoderConfig, H264ProfileHint},
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use windows::{
    Win32::Graphics::{
        Direct3D::{
            D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        },
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
            ID3D11Multithread, ID3D11RenderTargetView, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC},
            CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1,
            IDXGIFactory1,
        },
    },
    core::{GUID, Interface},
};

use crate::codec::{
    clamp_encoder_bitrate_bps, clamp_encoder_max_bitrate_bps, encoder_vbv_bytes_for_half_second,
    resolve_encoder_bitrate_bps, resolve_encoder_max_bitrate_bps, resolve_encoder_vbv_bits,
    win_d3d11_shader::{create_ayuv_render_target_texture, create_ayuv_rtv},
    win_mf_tuning::NegotiatedInputFormat,
    win_nvenc_ffi::{
        NV_ENC_BUFFER_FORMAT_AYUV, NV_ENC_BUFFER_FORMAT_NV12, NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
        NV_ENC_CAPS_PARAM_VER, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE,
        NV_ENC_CODEC_H264_GUID, NV_ENC_CODEC_HEVC_GUID, NV_ENC_CONFIG_VER,
        NV_ENC_DEVICE_TYPE_DIRECTX, NV_ENC_H264_ENTROPY_CODING_MODE_CABAC,
        NV_ENC_H264_PROFILE_HIGH_444_GUID, NV_ENC_H264_PROFILE_HIGH_GUID,
        NV_ENC_HEVC_PROFILE_FREXT_GUID, NV_ENC_HEVC_PROFILE_MAIN_GUID,
        NV_ENC_HEVC_PROFILE_MAIN10_GUID, NV_ENC_INITIALIZE_PARAMS_VER, NV_ENC_MULTI_PASS_DISABLED,
        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER, NV_ENC_PARAMS_RC_CBR, NV_ENC_PARAMS_RC_VBR,
        NV_ENC_PRESET_CONFIG_VER, NV_ENC_PRESET_P1_GUID, NV_ENC_PRESET_P3_GUID, NV_ENC_SUCCESS,
        NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY, NV_ENC_VUI_COLOR_PRIMARIES_BT709,
        NV_ENC_VUI_MATRIX_COEFFS_BT709, NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709, NVENCAPI_VERSION,
        NvEncBuf, NvEncodeApi, load_nvenc_api, nvenc_err,
    },
};

/// NVIDIA PCI VendorId (native NVENC is only activated on real NVIDIA GPUs; non-NVIDIA GPUs fall
/// back transparently and automatically).
const PCI_VENDOR_NVIDIA: u32 = 0x10DE;

/// NVIDIA NVENC H.264 Baseline Profile GUID (`0727bcaa-78c4-4c83-8c2f-ef3dff267c6a`, no B-frames,
/// no 8x8 DCT, no CABAC).
pub const NV_ENC_H264_PROFILE_BASELINE_GUID: GUID = GUID::from_values(
    0x0727_bcaa,
    0x78c4,
    0x4c83,
    [0x8c, 0x2f, 0xef, 0x3d, 0xff, 0x26, 0x7c, 0x6a],
);

/// NVIDIA NVENC H.264 CAVLC entropy coding mode enum value (matching `nvEncodeAPI.h`
/// `NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC`).
pub const NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC: u32 = 2;

/// NVENC H.264 profile and entropy coding policy resolution result (shared by encode session
/// configuration and external regression tests for checking).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NvencH264ProfilePolicy {
    pub profile_guid: GUID,
    pub entropy_coding_mode: u32,
    pub allow_yuv444: bool,
}

/// Derives the NVENC H.264 Profile GUID and entropy coding mode from the peer's `H264ProfileHint`
/// and the hardware capability:
/// - `ConstrainedBaseline` forces the Baseline Profile + CAVLC (disabling 8x8 DCT, CABAC and 4:4:4
///   automatically),
///   ensuring macOS/Linux OpenH264 software decoders decode stably;
/// - `High` keeps the `HIGH` / `HIGH_444` + `CABAC` high sharpness mode.
pub fn resolve_nvenc_h264_profile_policy(
    hint: H264ProfileHint,
    is_chroma_444: bool,
    caps_cabac: bool,
) -> NvencH264ProfilePolicy {
    match hint {
        H264ProfileHint::ConstrainedBaseline => NvencH264ProfilePolicy {
            profile_guid: NV_ENC_H264_PROFILE_BASELINE_GUID,
            entropy_coding_mode: NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC,
            allow_yuv444: false,
        },
        H264ProfileHint::High => NvencH264ProfilePolicy {
            profile_guid: if is_chroma_444 {
                NV_ENC_H264_PROFILE_HIGH_444_GUID
            } else {
                NV_ENC_H264_PROFILE_HIGH_GUID
            },
            entropy_coding_mode: if caps_cabac {
                NV_ENC_H264_ENTROPY_CODING_MODE_CABAC
            } else {
                NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC
            },
            allow_yuv444: true,
        },
    }
}

/// Native NVENC hardware capability query result (real probing of 4:4:4 and 10-bit support for
/// H.264 / HEVC).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NativeNvencCapabilities {
    pub supports_h264: bool,
    pub supports_hevc: bool,
    pub h264_yuv444: bool,
    pub hevc_yuv444: bool,
    pub hevc_10bit: bool,
    pub driver_max_version: u32,
}

/// RAII handle of an open NVENC hardware session and all its registered resources (guaranteeing GPU
/// slots are returned in order on any initialization error or exit).
pub(crate) struct NvencSessionHandle {
    pub(crate) api: &'static NvEncodeApi,
    pub(crate) session: *mut c_void,
    pub(crate) bitstream: *mut c_void,
    pub(crate) registered_resource: *mut c_void,
}

impl NvencSessionHandle {
    /// Creates an RAII guard holding only the just opened `session`, with later resources bound one
    /// by one.
    pub(crate) fn new(api: &'static NvEncodeApi, session: *mut c_void) -> Self {
        Self {
            api,
            session,
            bitstream: ptr::null_mut(),
            registered_resource: ptr::null_mut(),
        }
    }
}

impl Drop for NvencSessionHandle {
    fn drop(&mut self) {
        if self.session.is_null() {
            return;
        }
        // SAFETY: releases strictly in reverse NVENC resource dependency order: destroys bitstream
        // buffers and unregisters textures first, destroying the encoder session last.
        unsafe {
            if !self.bitstream.is_null() {
                let _ = (self.api.destroy_bitstream_buffer)(self.session, self.bitstream);
                self.bitstream = ptr::null_mut();
            }
            if !self.registered_resource.is_null() {
                let _ = (self.api.unregister_resource)(self.session, self.registered_resource);
                self.registered_resource = ptr::null_mut();
            }
            let _ = (self.api.destroy_encoder)(self.session);
            self.session = ptr::null_mut();
        }
    }
}

/// Native NVENC preset tuning tier: prefers P3 + ULTRA_LOW_LATENCY single-pass rate control +
/// Spatial AQ (balancing extreme interactive low latency with fine text sharpness),
/// and if older GPUs (Maxwell/Pascal/MX or Baseline driver combinations) refuse to initialize,
/// falls back automatically to the generic P1 single-pass ultra-low-latency tier without AQ.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NvencTuningProfile {
    /// Preferred tier: P3 + ULTRA_LOW_LATENCY + Single-Pass + Spatial AQ (removing the extra
    /// quarter-resolution two-pass time, lowering per-frame encode latency).
    PrimarySharpLowLatency,
    /// Generic compatibility fallback tier: P1 + ULTRA_LOW_LATENCY + Single-Pass (compatible with
    /// old NVENC hardware and restricted drivers).
    UniversalCompatUltraLowLatency,
}

/// Resolves the `(preset_guid, tuning_info, multi_pass_mode)` combination for the given
/// `NvencTuningProfile`.
pub const fn resolve_nvenc_tuning_params(profile: NvencTuningProfile) -> (GUID, u32, u32) {
    match profile {
        NvencTuningProfile::PrimarySharpLowLatency => (
            NV_ENC_PRESET_P3_GUID,
            NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            NV_ENC_MULTI_PASS_DISABLED,
        ),
        NvencTuningProfile::UniversalCompatUltraLowLatency => (
            NV_ENC_PRESET_P1_GUID,
            NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            NV_ENC_MULTI_PASS_DISABLED,
        ),
    }
}

/// Builds the parameter bundle needed for the NVENC initialization config.
pub(crate) struct NvencBuildSpec<'a> {
    pub(crate) codec: VideoCodecKind,
    pub(crate) encode_guid: GUID,
    pub(crate) cfg: &'a EncoderConfig,
    pub(crate) negotiated: NegotiatedInputFormat,
    pub(crate) h264_profile_hint: H264ProfileHint,
    pub(crate) caps_cabac: bool,
    pub(crate) caps_custom_vbv: bool,
    pub(crate) tuning_profile: NvencTuningProfile,
}

static CACHED_NVENC_CAPS: OnceLock<Option<NativeNvencCapabilities>> = OnceLock::new();

/// Probes the real hardware capability of the local NVIDIA GPU's native NVENC for H.264 / HEVC,
/// real 4:4:4 and 10-bit (cached per process, releasing the session immediately).
pub fn probe_native_nvenc_capabilities() -> Option<NativeNvencCapabilities> {
    *CACHED_NVENC_CAPS.get_or_init(probe_native_nvenc_capabilities_uncached)
}

/// Runs a single real hardware session query to get the native NVENC capabilities, with the RAII
/// guard releasing the GPU slot right after.
fn probe_native_nvenc_capabilities_uncached() -> Option<NativeNvencCapabilities> {
    let api = load_nvenc_api().ok()?;
    let (device, _context) = create_nvidia_d3d11_device().ok()?;
    let session = open_nvenc_session(api, &device).ok()?;
    let _guard = NvencSessionHandle::new(api, session);

    let supports_h264 =
        session_supports_codec_guid(api, session, NV_ENC_CODEC_H264_GUID).unwrap_or(false);
    let supports_hevc =
        session_supports_codec_guid(api, session, NV_ENC_CODEC_HEVC_GUID).unwrap_or(false);
    let h264_yuv444 = supports_h264
        && query_encode_cap(
            api,
            session,
            NV_ENC_CODEC_H264_GUID,
            NV_ENC_CAPS_SUPPORT_YUV444_ENCODE,
        ) != 0;
    let hevc_yuv444 = supports_hevc
        && query_encode_cap(
            api,
            session,
            NV_ENC_CODEC_HEVC_GUID,
            NV_ENC_CAPS_SUPPORT_YUV444_ENCODE,
        ) != 0;
    let hevc_10bit = supports_hevc
        && query_encode_cap(
            api,
            session,
            NV_ENC_CODEC_HEVC_GUID,
            NV_ENC_CAPS_SUPPORT_10BIT_ENCODE,
        ) != 0;

    Some(NativeNvencCapabilities {
        supports_h264,
        supports_hevc,
        h264_yuv444,
        hevc_yuv444,
        hevc_10bit,
        driver_max_version: api.driver_max_version,
    })
}

/// Creates a D3D11 device with video and multithread protection on an NVIDIA hardware adapter (PCI
/// VendorId `0x10DE`).
pub(crate) fn create_nvidia_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext), AppError>
{
    // SAFETY: only enumerates DXGI hardware adapters and matches the NVIDIA VendorId precisely.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 failed: {err}")))?;
        let mut idx = 0u32;
        let mut nvidia_adapter: Option<IDXGIAdapter1> = None;
        loop {
            let adapter = match factory.EnumAdapters1(idx) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            if let Ok(desc) = adapter.GetDesc1()
                && (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) == 0
                && desc.VendorId == PCI_VENDOR_NVIDIA
            {
                nvidia_adapter = Some(adapter);
                break;
            }
            idx += 1;
        }
        let adapter = nvidia_adapter.ok_or_else(|| {
            AppError::Media("No NVIDIA hardware DXGI adapter detected".to_owned())
        })?;
        let levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to create the NVIDIA D3D11 device for native NVENC: {err}"
            ))
        })?;
        let device = device
            .ok_or_else(|| AppError::Media("D3D11CreateDevice returned no device".to_owned()))?;
        let context = context
            .ok_or_else(|| AppError::Media("D3D11CreateDevice returned no context".to_owned()))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok((device, context))
    }
}

/// Opens a native NVENC encode session bound to an NVIDIA `ID3D11Device`.
pub(crate) fn open_nvenc_session(
    api: &NvEncodeApi,
    device: &ID3D11Device,
) -> Result<*mut c_void, AppError> {
    let mut open = NvEncBuf::<1552>::with_version(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
    open.write_u32(4, NV_ENC_DEVICE_TYPE_DIRECTX);
    open.write_ptr(8, device.as_raw());
    open.write_u32(24, NVENCAPI_VERSION);
    let mut session = ptr::null_mut();
    // SAFETY: passes a valid NVIDIA `ID3D11Device` and exact ABI size/version; if an NVIDIA MFT in
    // the same process overwrote the DLL version state, it refreshes v12.0 automatically and
    // retries.
    let mut status = unsafe { (api.open_encode_session_ex)(open.as_mut_ptr(), &mut session) };
    if status == 15 {
        api.refresh_v12_instance();
        session = ptr::null_mut();
        status = unsafe { (api.open_encode_session_ex)(open.as_mut_ptr(), &mut session) };
    }
    if status != NV_ENC_SUCCESS || session.is_null() {
        return Err(nvenc_err(
            api,
            ptr::null_mut(),
            "nvEncOpenEncodeSessionEx",
            status,
        ));
    }
    Ok(session)
}

/// Checks whether the current NVENC session supports the given codec GUID.
pub(crate) fn session_supports_codec_guid(
    api: &NvEncodeApi,
    session: *mut c_void,
    target: GUID,
) -> Result<bool, AppError> {
    let mut count = 0u32;
    // SAFETY: queries the codec GUID count and reads the list.
    let s1 = unsafe { (api.get_encode_guid_count)(session, &mut count) };
    if s1 != NV_ENC_SUCCESS || count == 0 {
        return Ok(false);
    }
    let mut guids = vec![GUID::zeroed(); count as usize];
    let mut returned = 0u32;
    let s2 = unsafe { (api.get_encode_guids)(session, guids.as_mut_ptr(), count, &mut returned) };
    if s2 != NV_ENC_SUCCESS {
        return Err(nvenc_err(api, session, "nvEncGetEncodeGUIDs", s2));
    }
    Ok(guids[..returned as usize].contains(&target))
}

/// Queries the integer return value for the given codec and capability key.
pub(crate) fn query_encode_cap(
    api: &NvEncodeApi,
    session: *mut c_void,
    codec_guid: GUID,
    cap: u32,
) -> i32 {
    let mut param = NvEncBuf::<256>::with_version(NV_ENC_CAPS_PARAM_VER);
    param.write_u32(4, cap);
    let mut val: c_int = 0;
    // SAFETY: a read-only query of encoder capabilities.
    let status =
        unsafe { (api.get_encode_caps)(session, codec_guid, param.as_mut_ptr(), &mut val) };
    if status == NV_ENC_SUCCESS { val } else { 0 }
}

/// Negotiates the final NVENC D3D11 surface format by the requested chroma/bit depth, H.264 profile
/// constraint and real hardware capability (no false reports, no crashes).
pub(crate) fn negotiate_nvenc_format(
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    h264_profile_hint: H264ProfileHint,
    caps_444: bool,
    caps_10bit: bool,
) -> (NegotiatedInputFormat, u32) {
    // H.264 Constrained Baseline only supports 8-bit 4:2:0, so it is forced back to NV12 to prevent
    // the peer's OpenH264 software decoder from going black.
    if codec == VideoCodecKind::H264 && h264_profile_hint == H264ProfileHint::ConstrainedBaseline {
        return (NegotiatedInputFormat::nv12(), NV_ENC_BUFFER_FORMAT_NV12);
    }
    if cfg.chroma == ChromaSubsampling::Yuv444 && caps_444 {
        return (
            NegotiatedInputFormat {
                dxgi_format: DXGI_FORMAT_AYUV,
                color_depth: ColorDepth::Bit8,
                chroma: ChromaSubsampling::Yuv444,
            },
            NV_ENC_BUFFER_FORMAT_AYUV,
        );
    }
    if cfg.color_depth == ColorDepth::Bit10 && codec == VideoCodecKind::Hevc && caps_10bit {
        return (
            NegotiatedInputFormat {
                dxgi_format: DXGI_FORMAT_P010,
                color_depth: ColorDepth::Bit10,
                chroma: ChromaSubsampling::Yuv420,
            },
            NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
        );
    }
    (NegotiatedInputFormat::nv12(), NV_ENC_BUFFER_FORMAT_NV12)
}

/// NVENC SDK official infinite GOP constant: backed by on-demand `RequestIdr`, remote control does
/// not insert periodic large I-frames, fully removing the 2-second breathing blur.
const NVENC_INFINITE_GOPLENGTH: u32 = 0xFFFF_FFFF;

/// The NVENC bitrate budget triple `(mean_bps, max_bps, vbv_bits)` for compatibility with old
/// callers (32 kbps / 8 KiB semantics).
///
/// Constraint: this public helper only keeps the existing API behaviour; actual NVENC session
/// construction must call
/// `compute_canonical_rate_control_budget`, and the compatibility semantics must not leak into the
/// production config.
pub fn resolve_nvenc_rate_control_budget(bitrate_kbps: u32) -> (u32, u32, u32) {
    (
        resolve_encoder_bitrate_bps(bitrate_kbps),
        resolve_encoder_max_bitrate_bps(bitrate_kbps),
        resolve_encoder_vbv_bits(bitrate_kbps),
    )
}

/// NVENC budget entry for compatibility with old tests and existing callers, explicitly keeping the
/// 32 kbps / 8 KiB behaviour.
pub fn compute_rate_control_budget(cfg: &EncoderConfig) -> (u32, u32, u32) {
    resolve_nvenc_rate_control_budget(cfg.bitrate_kbps)
}

/// Computes the average bitrate, 1.5x burst cap and 0.5 second VBV (bits) the actual NVENC session
/// uses.
///
/// Design: the production path uniformly uses the 64 kbps / 16 KiB canonical source of truth, so
/// the public compatibility wrapper cannot
/// raise low-budget multi-display shares or change the VBV floor back to 8 KiB; initialization and
/// hot reconfiguration consume only this function.
pub(crate) fn compute_canonical_rate_control_budget(cfg: &EncoderConfig) -> (u32, u32, u32) {
    let mean_bps = clamp_encoder_bitrate_bps(cfg.bitrate_kbps);
    let max_bps = clamp_encoder_max_bitrate_bps(cfg.bitrate_kbps);
    let vbv_bits = encoder_vbv_bytes_for_half_second(mean_bps).saturating_mul(8);
    (mean_bps, max_bps, vbv_bits)
}

/// Pulls the official preset baseline and builds the ultra-low-latency zero B-frame
/// `NV_ENC_CONFIG` + `NV_ENC_INITIALIZE_PARAMS`.
pub(crate) fn build_nvenc_configs(
    api: &NvEncodeApi,
    session: *mut c_void,
    spec: &NvencBuildSpec<'_>,
) -> Result<(NvEncBuf<3584>, NvEncBuf<1808>), AppError> {
    let NvencBuildSpec {
        codec,
        encode_guid,
        cfg,
        negotiated,
        h264_profile_hint,
        caps_cabac,
        caps_custom_vbv,
        tuning_profile,
    } = *spec;
    let (preset_guid, tuning, multi_pass_mode) = resolve_nvenc_tuning_params(tuning_profile);

    let mut preset_cfg = NvEncBuf::<5128>::with_version(NV_ENC_PRESET_CONFIG_VER);
    preset_cfg.write_u32(8, NV_ENC_CONFIG_VER);
    // SAFETY: pulls the recommended baseline config for this codec + preset + `ULTRA_LOW_LATENCY`
    // from the driver.
    let p_status = unsafe {
        (api.get_encode_preset_config_ex)(
            session,
            encode_guid,
            preset_guid,
            tuning,
            preset_cfg.as_mut_ptr(),
        )
    };
    if p_status != NV_ENC_SUCCESS {
        return Err(nvenc_err(
            api,
            session,
            "nvEncGetEncodePresetConfigEx",
            p_status,
        ));
    }

    let mut enc_cfg = NvEncBuf::<3584>::with_version(NV_ENC_CONFIG_VER);
    enc_cfg
        .as_bytes_mut()
        .copy_from_slice(&preset_cfg.as_bytes()[8..8 + 3584]);
    enc_cfg.write_u32(0, NV_ENC_CONFIG_VER);

    let h264_policy = resolve_nvenc_h264_profile_policy(
        h264_profile_hint,
        negotiated.is_chroma_444(),
        caps_cabac,
    );
    let profile_guid = match (codec, negotiated.is_chroma_444(), negotiated.is_hdr10()) {
        (VideoCodecKind::H264, _, _) => h264_policy.profile_guid,
        (VideoCodecKind::Hevc, true, _) => NV_ENC_HEVC_PROFILE_FREXT_GUID,
        (VideoCodecKind::Hevc, false, true) => NV_ENC_HEVC_PROFILE_MAIN10_GUID,
        (VideoCodecKind::Hevc, false, false) => NV_ENC_HEVC_PROFILE_MAIN_GUID,
        _ => NV_ENC_H264_PROFILE_HIGH_GUID,
    };
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    let gop_length = NVENC_INFINITE_GOPLENGTH;
    let (mean_bps, max_bps, vbv_bits) = compute_canonical_rate_control_budget(cfg);

    enc_cfg.write_guid(4, profile_guid);
    enc_cfg.write_u32(20, gop_length);
    enc_cfg.write_i32(24, 1);

    // The preferred tier uses CBR + a 0.5s VBV reservoir + single-pass ultra low latency + spatial
    // adaptive quantization (removing two-pass analysis latency while keeping fine text sharp);
    // the generic compatibility tier switches to P1 single-pass without AQ, compatible with old
    // Maxwell/Pascal/MX GPUs and restricted Baseline drivers, always locking zero reordering.
    let _ = NV_ENC_PARAMS_RC_VBR;
    enc_cfg.write_u32(44, NV_ENC_PARAMS_RC_CBR);
    enc_cfg.write_u32(60, mean_bps);
    enc_cfg.write_u32(64, max_bps);
    if caps_custom_vbv {
        enc_cfg.write_u32(68, vbv_bits);
        enc_cfg.write_u32(72, vbv_bits);
    }
    match tuning_profile {
        NvencTuningProfile::PrimarySharpLowLatency => {
            // `NV_ENC_RC_PARAMS` bitfield word (offset 76):
            // bit 3 (0x0008)=enableAQ=1, bit 5 (0x0020)=enableLookahead=0,
            // bit 9 (0x0200)=zeroReorderDelay=1, bits 12..15 (0xF000)=aqStrength=8.
            enc_cfg.update_bits_u32(76, 0x0000_F228, 0x0000_8208);
            enc_cfg.write_u8(132, 0);
            enc_cfg.write_u32(140, multi_pass_mode);
        }
        NvencTuningProfile::UniversalCompatUltraLowLatency => {
            // Turns off AQ and Lookahead, keeping only zeroReorderDelay=1, so single-pass rate
            // control is as compatible as possible across every NVIDIA GPU generation.
            enc_cfg.update_bits_u32(76, 0x0000_F228, 0x0000_0200);
            enc_cfg.write_u8(132, 0);
            enc_cfg.write_u32(140, multi_pass_mode);
        }
    }

    match codec {
        VideoCodecKind::H264 => {
            enc_cfg.update_bits_u32(168, 0x0000_1000, 0x0000_1000);
            enc_cfg.write_u32(176, gop_length);
            enc_cfg.write_u32(212, h264_policy.entropy_coding_mode);
            enc_cfg.write_u32(
                360,
                if h264_policy.allow_yuv444 && negotiated.is_chroma_444() {
                    3
                } else {
                    1
                },
            );
            enc_cfg.update_bits_u32(248, 0x1, 0x1);
            enc_cfg.update_bits_u32(256, 0x1, 0x0);
            enc_cfg.update_bits_u32(260, 0x1, 0x1);
            enc_cfg.write_u32(264, NV_ENC_VUI_COLOR_PRIMARIES_BT709);
            enc_cfg.write_u32(268, NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709);
            enc_cfg.write_u32(272, NV_ENC_VUI_MATRIX_COEFFS_BT709);
        }
        VideoCodecKind::Hevc => {
            let chroma_idc = if negotiated.is_chroma_444() {
                3u32
            } else {
                1u32
            };
            let depth_minus8 = if negotiated.is_hdr10() { 2u32 } else { 0u32 };
            enc_cfg.update_bits_u32(
                184,
                0x0000_3E80,
                0x0000_0080 | ((chroma_idc & 0x3) << 9) | ((depth_minus8 & 0x7) << 11),
            );
            enc_cfg.write_u32(188, gop_length);
            enc_cfg.update_bits_u32(240, 0x1, 0x1);
            enc_cfg.update_bits_u32(248, 0x1, 0x0);
            enc_cfg.update_bits_u32(252, 0x1, 0x1);
            enc_cfg.write_u32(256, NV_ENC_VUI_COLOR_PRIMARIES_BT709);
            enc_cfg.write_u32(260, NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709);
            enc_cfg.write_u32(264, NV_ENC_VUI_MATRIX_COEFFS_BT709);
        }
        _ => {}
    }

    let mut init_params = NvEncBuf::<1808>::with_version(NV_ENC_INITIALIZE_PARAMS_VER);
    init_params.write_guid(4, encode_guid);
    init_params.write_guid(20, preset_guid);
    init_params.write_u32(36, cfg.width);
    init_params.write_u32(40, cfg.height);
    init_params.write_u32(44, cfg.width);
    init_params.write_u32(48, cfg.height);
    init_params.write_u32(52, fps);
    init_params.write_u32(56, 1);
    init_params.write_u32(60, 0);
    init_params.write_u32(64, 1);
    init_params.write_u32(96, cfg.width);
    init_params.write_u32(100, cfg.height);
    init_params.write_u32(136, tuning);

    Ok((enc_cfg, init_params))
}

/// Creates the target VRAM texture to register with NVENC (AYUV additionally gets an
/// `R8G8B8A8_UINT` RTV for the shader to write directly).
pub(crate) fn create_registered_input_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<(ID3D11Texture2D, Option<ID3D11RenderTargetView>), AppError> {
    if format == DXGI_FORMAT_AYUV {
        let tex = create_ayuv_render_target_texture(device, width, height)?;
        let rtv = create_ayuv_rtv(device, &tex)?;
        return Ok((tex, Some(rtv)));
    }
    let desc = D3D11_TEXTURE2D_DESC {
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
    let mut created = None;
    // SAFETY: creates a default VRAM texture on the owning NVIDIA device for NVENC registration.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut created))
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to create the NVENC {format:?} registered texture: {err}"
                ))
            })?;
    }
    let tex = created.ok_or_else(|| {
        AppError::Media("Creating the NVENC registered texture returned null".to_owned())
    })?;
    Ok((tex, None))
}
