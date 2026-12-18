//! Windows 原生 NVIDIA NVENC DirectX 11 会话 RAII 守卫、能力探测、NVIDIA 适配器初始化
//! 与 `ULTRA_LOW_LATENCY` / 4:4:4 / 10-bit 配置构造辅助模块。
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

/// NVIDIA PCI VendorId（仅在真实 NVIDIA GPU 上激活原生 NVENC，非 NVIDIA 显卡自动透明回退）。
const PCI_VENDOR_NVIDIA: u32 = 0x10DE;

/// NVIDIA NVENC H.264 Baseline Profile GUID（`0727bcaa-78c4-4c83-8c2f-ef3dff267c6a`，无 B 帧、无 8x8 DCT、无 CABAC）。
pub const NV_ENC_H264_PROFILE_BASELINE_GUID: GUID = GUID::from_values(
    0x0727_bcaa,
    0x78c4,
    0x4c83,
    [0x8c, 0x2f, 0xef, 0x3d, 0xff, 0x26, 0x7c, 0x6a],
);

/// NVIDIA NVENC H.264 CAVLC 熵编码模式枚举值（与 `nvEncodeAPI.h` `NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC` 一致）。
pub const NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC: u32 = 2;

/// NVENC H.264 档次与熵编码策略解析结果（供编码会话配置与外置回归测试共享校验）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NvencH264ProfilePolicy {
    pub profile_guid: GUID,
    pub entropy_coding_mode: u32,
    pub allow_yuv444: bool,
}

/// 按对端 `H264ProfileHint` 与硬件能力推导 NVENC H.264 Profile GUID 与熵编码模式：
/// - `ConstrainedBaseline` 强制采用 Baseline Profile + CAVLC（自动禁用 8x8 DCT、CABAC 与 4:4:4），
///   确保 macOS/Linux OpenH264 软解端稳定解码；
/// - `High` 保持 `HIGH` / `HIGH_444` + `CABAC` 高锐度模式。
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

/// 原生 NVENC 硬件能力查询结果（支持 H.264 / HEVC 的 4:4:4 与 10-bit 真实探测）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NativeNvencCapabilities {
    pub supports_h264: bool,
    pub supports_hevc: bool,
    pub h264_yuv444: bool,
    pub hevc_yuv444: bool,
    pub hevc_10bit: bool,
    pub driver_max_version: u32,
}

/// 已打开 NVENC 硬件会话与全部注册资源的 RAII 句柄（保证任何初始化错误或退出均按序归还 GPU 槽位）。
pub(crate) struct NvencSessionHandle {
    pub(crate) api: &'static NvEncodeApi,
    pub(crate) session: *mut c_void,
    pub(crate) bitstream: *mut c_void,
    pub(crate) registered_resource: *mut c_void,
}

impl NvencSessionHandle {
    /// 创建仅持有刚打开 `session` 的 RAII 守卫，后续资源逐项绑定。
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
        // SAFETY: 严格按照 NVENC 资源依赖逆序释放：先销毁码流缓冲与反注册纹理，最后销毁编码器会话。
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

/// 原生 NVENC 预设调优档位：优先启用 P3 + ULTRA_LOW_LATENCY 单遍码控 + Spatial AQ（兼顾极致交互低延迟与细文字锐度），
/// 若老旧显卡（Maxwell/Pascal/MX 或 Baseline 驱动组合）拒绝初始化，则自动回退通用 P1 单遍超低延迟无 AQ 档位。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NvencTuningProfile {
    /// 首选档位：P3 + ULTRA_LOW_LATENCY + Single-Pass + Spatial AQ（消除双遍四分之一分辨率额外耗时，降低单帧编码延迟）。
    PrimarySharpLowLatency,
    /// 通用兼容兜底档位：P1 + ULTRA_LOW_LATENCY + Single-Pass（兼容老旧 NVENC 硬件与受限驱动）。
    UniversalCompatUltraLowLatency,
}

/// 解析给定 `NvencTuningProfile` 对应的 `(preset_guid, tuning_info, multi_pass_mode)` 组合。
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

/// 构建 NVENC 初始化配置所需的参数包。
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

/// 探测本机 NVIDIA GPU 原生 NVENC 对 H.264 / HEVC、真 4:4:4 与 10-bit 的真实硬件能力（进程级缓存，即时释放会话）。
pub fn probe_native_nvenc_capabilities() -> Option<NativeNvencCapabilities> {
    *CACHED_NVENC_CAPS.get_or_init(probe_native_nvenc_capabilities_uncached)
}

/// 执行单次真实硬件会话查询以获取原生 NVENC 能力，完成后立即由 RAII 守卫释放 GPU 槽位。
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

/// 在 NVIDIA 硬件适配器（PCI VendorId `0x10DE`）上创建开启视频与多线程保护的 D3D11 设备。
pub(crate) fn create_nvidia_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext), AppError>
{
    // SAFETY: 仅枚举 DXGI 硬件适配器并精准匹配 NVIDIA VendorId。
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 失败：{err}")))?;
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
        let adapter = nvidia_adapter
            .ok_or_else(|| AppError::Media("未检测到 NVIDIA 硬件 DXGI 适配器".to_owned()))?;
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
            AppError::Media(format!("为原生 NVENC 创建 NVIDIA D3D11 设备失败：{err}"))
        })?;
        let device =
            device.ok_or_else(|| AppError::Media("D3D11CreateDevice 未返回设备".to_owned()))?;
        let context =
            context.ok_or_else(|| AppError::Media("D3D11CreateDevice 未返回上下文".to_owned()))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok((device, context))
    }
}

/// 打开绑定至 NVIDIA `ID3D11Device` 的原生 NVENC 编码会话。
pub(crate) fn open_nvenc_session(
    api: &NvEncodeApi,
    device: &ID3D11Device,
) -> Result<*mut c_void, AppError> {
    let mut open = NvEncBuf::<1552>::with_version(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
    open.write_u32(4, NV_ENC_DEVICE_TYPE_DIRECTX);
    open.write_ptr(8, device.as_raw());
    open.write_u32(24, NVENCAPI_VERSION);
    let mut session = ptr::null_mut();
    // SAFETY: 传入有效 NVIDIA `ID3D11Device` 与精确 ABI 尺寸/版本；若被同进程 NVIDIA MFT 覆写过 DLL 版本状态则自动重刷 v12.0 重试。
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

/// 检查当前 NVENC 会话是否支持给定编码标准 GUID。
pub(crate) fn session_supports_codec_guid(
    api: &NvEncodeApi,
    session: *mut c_void,
    target: GUID,
) -> Result<bool, AppError> {
    let mut count = 0u32;
    // SAFETY: 查询编码 GUID 数量并读取列表。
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

/// 查询指定编码标准与能力键的整型返回值。
pub(crate) fn query_encode_cap(
    api: &NvEncodeApi,
    session: *mut c_void,
    codec_guid: GUID,
    cap: u32,
) -> i32 {
    let mut param = NvEncBuf::<256>::with_version(NV_ENC_CAPS_PARAM_VER);
    param.write_u32(4, cap);
    let mut val: c_int = 0;
    // SAFETY: 只读查询编码器能力。
    let status =
        unsafe { (api.get_encode_caps)(session, codec_guid, param.as_mut_ptr(), &mut val) };
    if status == NV_ENC_SUCCESS { val } else { 0 }
}

/// 按请求色度/色深、H.264 档次约束与真实硬件能力协商最终 NVENC D3D11 表面格式（不虚报、不崩溃）。
pub(crate) fn negotiate_nvenc_format(
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    h264_profile_hint: H264ProfileHint,
    caps_444: bool,
    caps_10bit: bool,
) -> (NegotiatedInputFormat, u32) {
    // H.264 Constrained Baseline 仅支持 8-bit 4:2:0，强制回落 NV12 防止对端 OpenH264 软解黑屏。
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

/// NVENC SDK 官方无限 GOP 常量：远控在按需 `RequestIdr` 保障下不插周期大 I 帧，彻底消除每 2 秒呼吸糊屏。
const NVENC_INFINITE_GOPLENGTH: u32 = 0xFFFF_FFFF;

/// 兼容旧调用方的 NVENC 码率预算三元组 `(mean_bps, max_bps, vbv_bits)`（32 kbps／8 KiB 口径）。
///
/// 约束：该公共 helper 仅保持存量 API 行为；实际 NVENC 会话构建必须调用
/// `compute_canonical_rate_control_budget`，不得把兼容口径混入生产配置。
pub fn resolve_nvenc_rate_control_budget(bitrate_kbps: u32) -> (u32, u32, u32) {
    (
        resolve_encoder_bitrate_bps(bitrate_kbps),
        resolve_encoder_max_bitrate_bps(bitrate_kbps),
        resolve_encoder_vbv_bits(bitrate_kbps),
    )
}

/// 兼容旧测试与存量调用方的 NVENC 预算入口，明确保留 32 kbps／8 KiB 行为。
pub fn compute_rate_control_budget(cfg: &EncoderConfig) -> (u32, u32, u32) {
    resolve_nvenc_rate_control_budget(cfg.bitrate_kbps)
}

/// 计算实际 NVENC 会话使用的平均码率、1.5x 突发上限及 0.5 秒 VBV（bits）。
///
/// 设计原因：生产路径统一使用 64 kbps／16 KiB canonical 真源，避免公共兼容 wrapper
/// 把低预算多屏份额抬高或把 VBV 地板改回 8 KiB；初始化与热重配均只消费此函数。
pub(crate) fn compute_canonical_rate_control_budget(cfg: &EncoderConfig) -> (u32, u32, u32) {
    let mean_bps = clamp_encoder_bitrate_bps(cfg.bitrate_kbps);
    let max_bps = clamp_encoder_max_bitrate_bps(cfg.bitrate_kbps);
    let vbv_bits = encoder_vbv_bytes_for_half_second(mean_bps).saturating_mul(8);
    (mean_bps, max_bps, vbv_bits)
}

/// 拉取官方预设基线并构建超低延迟零 B 帧 `NV_ENC_CONFIG` + `NV_ENC_INITIALIZE_PARAMS`。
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
    // SAFETY: 从驱动拉取该编解码器 + 预设 + `ULTRA_LOW_LATENCY` 推荐基线配置。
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

    // 首选档位采用 CBR + 0.5s VBV 水库 + 单遍超低延迟 + 空间自适应量化（消除双遍分析额外延迟同时维持细文字锐度）；
    // 通用兼容档位切为 P1 单遍无 AQ，兼容老旧 Maxwell/Pascal/MX 显卡与受限 Baseline 驱动，始终锁定零重排。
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
            // `NV_ENC_RC_PARAMS` 位域字（偏移 76）：
            // bit 3 (0x0008)=enableAQ=1, bit 5 (0x0020)=enableLookahead=0,
            // bit 9 (0x0200)=zeroReorderDelay=1, bits 12..15 (0xF000)=aqStrength=8。
            enc_cfg.update_bits_u32(76, 0x0000_F228, 0x0000_8208);
            enc_cfg.write_u8(132, 0);
            enc_cfg.write_u32(140, multi_pass_mode);
        }
        NvencTuningProfile::UniversalCompatUltraLowLatency => {
            // 关闭 AQ 与 Lookahead，仅保留 zeroReorderDelay=1，单遍码控最大程度兼容全代 NVIDIA 显卡。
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

/// 创建用于注册给 NVENC 的目标显存纹理（AYUV 额外创建 `R8G8B8A8_UINT` RTV 供着色器直写）。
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
    // SAFETY: 在所属 NVIDIA 设备上创建默认显存纹理供 NVENC 注册。
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut created))
            .map_err(|err| AppError::Media(format!("创建 NVENC {format:?} 注册纹理失败：{err}")))?;
    }
    let tex = created.ok_or_else(|| AppError::Media("创建 NVENC 注册纹理返回空".to_owned()))?;
    Ok((tex, None))
}
