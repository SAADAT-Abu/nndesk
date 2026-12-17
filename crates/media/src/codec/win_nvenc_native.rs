//! Windows 原生 NVIDIA NVENC DirectX 11 超低延迟零拷贝视频编码器：
//! 通过运行时动态加载 `nvEncodeAPI64.dll` 直接绑定 `ID3D11Texture2D`，配置低延迟零 B 帧模式，
//! 解锁 **YUV 4:4:4（AYUV + HLSL 着色器）** 与 **10-bit HDR（P010）** 硬件编码；
//! 热重建时严格遵循「先彻底销毁旧 NVENC 会话与已注册资源，再在同一 `ID3D11Device` 上开新会话」生命周期顺序。
//!
//! @author kongweiguang

#[path = "win_nvenc_helpers.rs"]
mod helpers;

use std::{
    ptr,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use tracing::{debug, warn};
use windows::{
    Win32::Graphics::Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
    },
    core::Interface,
};

use crate::{
    codec::{
        annex_b::ParameterSetCache,
        probe::CodecBackendKind,
        win_d3d11_shader::D3d11Yuv444ShaderConverter,
        win_d3d11_vp::{D3d11VideoColorConverter, ReadbackStagingCache},
        win_mf_tuning::{D3d11VideoScalingConverter, NegotiatedInputFormat},
        win_nvenc_config::{
            NvencBuildSpec, NvencSessionHandle, NvencTuningProfile, build_nvenc_configs,
            create_nvidia_d3d11_device, create_registered_input_texture, negotiate_nvenc_format,
            open_nvenc_session, query_encode_cap, session_supports_codec_guid,
        },
        win_nvenc_ffi::{
            NV_ENC_CAPS_HEIGHT_MAX, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE, NV_ENC_CAPS_SUPPORT_CABAC,
            NV_ENC_CAPS_SUPPORT_CUSTOM_VBV_BUF_SIZE, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE,
            NV_ENC_CAPS_WIDTH_MAX, NV_ENC_CODEC_H264_GUID, NV_ENC_CODEC_HEVC_GUID,
            NV_ENC_CREATE_BITSTREAM_BUFFER_VER, NV_ENC_INPUT_IMAGE,
            NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX, NV_ENC_REGISTER_RESOURCE_VER, NV_ENC_SUCCESS,
            NvEncBuf, NvEncodeApi, load_nvenc_api, nvenc_err,
        },
    },
    frame_pool::{DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool},
};
pub(crate) use helpers::validate_bgra_input_bounds;
use helpers::{create_upload_bgra_texture, reconfigure_nvenc_rate_control_in_place};

pub use crate::codec::win_nvenc_config::{
    NativeNvencCapabilities, probe_native_nvenc_capabilities,
};

static NVENC_TEARDOWN_BEFORE_REBUILD_COUNT: AtomicU64 = AtomicU64::new(0);

/// 返回进程启动以来原生 NVENC 热重建执行「先拆旧会话、后建新会话」的累计完成次数（供生命周期测试核验）。
pub fn nvenc_teardown_before_rebuild_count() -> u64 {
    NVENC_TEARDOWN_BEFORE_REBUILD_COUNT.load(Ordering::Acquire)
}

/// Windows 原生 NVIDIA NVENC DirectX 11 超低延迟硬件编码器。
pub struct NvencNativeEncoder {
    pub(crate) handle: NvencSessionHandle,
    pub(crate) ayuv_shader: Option<D3d11Yuv444ShaderConverter>,
    pub(crate) vp_converter: Option<D3d11VideoColorConverter>,
    pub(crate) vp_scaler: Option<D3d11VideoScalingConverter>,
    pub(crate) readback_staging: ReadbackStagingCache,
    pub(crate) registered_tex: ID3D11Texture2D,
    pub(crate) registered_ayuv_rtv: Option<ID3D11RenderTargetView>,
    pub(crate) upload_bgra_tex: Option<ID3D11Texture2D>,
    pub(crate) context: ID3D11DeviceContext,
    pub(crate) device: ID3D11Device,
    pub(crate) codec: VideoCodecKind,
    pub(crate) config: EncoderConfig,
    pub(crate) max_hw_width: u32,
    pub(crate) max_hw_height: u32,
    pub(crate) h264_profile_hint: H264ProfileHint,
    pub(crate) negotiated: NegotiatedInputFormat,
    pub(crate) nv_buffer_format: u32,
    pub(crate) enc_cfg: NvEncBuf<3584>,
    pub(crate) init_params: NvEncBuf<1808>,
    pub(crate) caps_custom_vbv: bool,
    pub(crate) force_next_keyframe: bool,
    pub(crate) frame_index: u64,
    pub(crate) param_cache: ParameterSetCache,
    pub(crate) cpu_bgra_scratch: Vec<u8>,
    pub(crate) scaled_cpu_scratch: Vec<u8>,
    pub(crate) fallback_pool: FrameBufferPool,
}

// SAFETY: `NvencNativeEncoder` 仅由单一编码线程独占访问，底层 D3D11 设备已启用多线程保护。
unsafe impl Send for NvencNativeEncoder {}

impl NvencNativeEncoder {
    /// 在本机 NVIDIA GPU 上初始化原生 NVENC DirectX 11 编码器（支持 NV12 / P010 / 真 4:4:4 AYUV）。
    pub fn new(codec: VideoCodecKind, config: EncoderConfig) -> Result<Self, AppError> {
        Self::new_with_profile_hint(codec, config, H264ProfileHint::High)
    }

    /// 以指定 `H264ProfileHint` 初始化原生 NVENC DirectX 11 编码器。
    pub fn new_with_profile_hint(
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
    ) -> Result<Self, AppError> {
        let api = load_nvenc_api()?;
        let (device, context) = create_nvidia_d3d11_device()?;
        Self::new_with_device(api, codec, config, h264_profile_hint, device, context)
    }

    /// 返回当前生效的 H.264 编码档次提示。
    pub fn h264_profile_hint(&self) -> H264ProfileHint {
        self.h264_profile_hint
    }

    /// 返回绑定到当前原生 NVENC 会话的 NVIDIA `ID3D11Device`。
    pub fn d3d11_device(&self) -> &ID3D11Device {
        &self.device
    }

    /// 返回固定后端标识 `CodecBackendKind::NvencNative`。
    pub fn backend(&self) -> CodecBackendKind {
        CodecBackendKind::NvencNative
    }

    /// 返回当前编码器最终协商落地的输入表面格式、色深与色度元信息。
    pub fn negotiated_format(&self) -> NegotiatedInputFormat {
        self.negotiated
    }

    /// 返回当前编码器友好名称。
    pub fn friendly_name(&self) -> &'static str {
        match self.codec {
            VideoCodecKind::H264 => "NVIDIA Native NVENC H.264 (D3D11)",
            VideoCodecKind::Hevc => "NVIDIA Native NVENC HEVC (D3D11)",
            VideoCodecKind::Av1 => "NVIDIA Native NVENC AV1 (D3D11)",
        }
    }

    /// 先彻底反注册并销毁当前旧 NVENC 会话及关联着色器/VideoProcessor 视图，冲刷 D3D11 上下文引用。
    fn teardown_active_session_before_rebuild(&mut self) {
        self.ayuv_shader = None;
        self.vp_converter = None;
        self.vp_scaler = None;
        self.registered_ayuv_rtv = None;
        self.upload_bgra_tex = None;
        let api = self.handle.api;
        let old_handle = std::mem::replace(
            &mut self.handle,
            NvencSessionHandle::new(api, ptr::null_mut()),
        );
        let had_live_session = !old_handle.session.is_null();
        drop(old_handle);
        // SAFETY: 清理即时上下文绑定的残留视图并刷空命令队列，确保旧会话显存表面立即解绑。
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
        if had_live_session {
            NVENC_TEARDOWN_BEFORE_REBUILD_COUNT.fetch_add(1, Ordering::Release);
        }
    }

    /// 确保存在用于 CPU `CapturedFrame` 上传的同尺寸默认 BGRA8 显存纹理。
    pub(crate) fn ensure_upload_bgra_texture(&mut self) -> Result<ID3D11Texture2D, AppError> {
        if let Some(tex) = &self.upload_bgra_tex {
            return Ok(tex.clone());
        }
        let tex = create_upload_bgra_texture(&self.device, self.config.width, self.config.height)?;
        self.upload_bgra_tex = Some(tex.clone());
        Ok(tex)
    }

    /// 在已有 NVIDIA D3D11 设备上打开 NVENC 会话、协商格式、配置超低延迟参数并注册显存表面。
    pub(crate) fn new_with_device(
        api: &'static NvEncodeApi,
        codec: VideoCodecKind,
        config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
    ) -> Result<Self, AppError> {
        let encode_guid = match codec {
            VideoCodecKind::H264 => NV_ENC_CODEC_H264_GUID,
            VideoCodecKind::Hevc => NV_ENC_CODEC_HEVC_GUID,
            VideoCodecKind::Av1 => {
                return Err(AppError::Media(
                    "原生 NVENC 当前聚焦 H.264 / HEVC".to_owned(),
                ));
            }
        };
        if config.width == 0
            || config.height == 0
            || !config.width.is_multiple_of(2)
            || !config.height.is_multiple_of(2)
        {
            return Err(AppError::Media(format!(
                "原生 NVENC 要求正偶数分辨率，实际 {}x{}",
                config.width, config.height
            )));
        }

        let session = open_nvenc_session(api, &device)?;
        let mut handle = NvencSessionHandle::new(api, session);
        if !session_supports_codec_guid(api, session, encode_guid)? {
            return Err(AppError::Media(format!(
                "当前 NVIDIA GPU 不支持 {codec:?} 原生编码"
            )));
        }

        let cap = |id| query_encode_cap(api, session, encode_guid, id);
        let (max_w, max_h) = (
            cap(NV_ENC_CAPS_WIDTH_MAX) as u32,
            cap(NV_ENC_CAPS_HEIGHT_MAX) as u32,
        );
        if (max_w > 0 && config.width > max_w) || (max_h > 0 && config.height > max_h) {
            return Err(AppError::Media(format!(
                "请求分辨率 {}x{} 超出 NVENC 上限 {max_w}x{max_h}",
                config.width, config.height
            )));
        }
        let max_hw_width = if max_w > 0 { max_w & !1 } else { 4096 };
        let max_hw_height = if max_h > 0 { max_h & !1 } else { 4096 };
        let caps_444 = cap(NV_ENC_CAPS_SUPPORT_YUV444_ENCODE) != 0;
        let caps_10bit = cap(NV_ENC_CAPS_SUPPORT_10BIT_ENCODE) != 0;
        let caps_cabac = cap(NV_ENC_CAPS_SUPPORT_CABAC) != 0;
        let caps_custom_vbv = cap(NV_ENC_CAPS_SUPPORT_CUSTOM_VBV_BUF_SIZE) != 0;

        let (negotiated, nv_buffer_format) =
            negotiate_nvenc_format(codec, &config, h264_profile_hint, caps_444, caps_10bit);
        let mut spec = NvencBuildSpec {
            codec,
            encode_guid,
            cfg: &config,
            negotiated,
            h264_profile_hint,
            caps_cabac,
            caps_custom_vbv,
            tuning_profile: NvencTuningProfile::PrimarySharpLowLatency,
        };
        let (mut enc_cfg, mut init_params) = build_nvenc_configs(api, session, &spec)?;
        init_params.write_ptr(88, enc_cfg.as_ptr());

        // SAFETY: `init_params` 与 `enc_cfg` 版本、尺寸与对齐严格符合 NVENC v12.0 ABI。
        let mut init_status =
            unsafe { (api.initialize_encoder)(session, init_params.as_mut_ptr()) };
        if init_status != NV_ENC_SUCCESS {
            warn!(
                ?codec,
                status = init_status,
                "NVENC P3 锐度档被拒绝，回退 P1 兼容档重试"
            );
            spec.tuning_profile = NvencTuningProfile::UniversalCompatUltraLowLatency;
            (enc_cfg, init_params) = build_nvenc_configs(api, session, &spec)?;
            init_params.write_ptr(88, enc_cfg.as_ptr());
            init_status = unsafe { (api.initialize_encoder)(session, init_params.as_mut_ptr()) };
        }
        if init_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(
                api,
                session,
                "nvEncInitializeEncoder",
                init_status,
            ));
        }

        let mut bs_req = NvEncBuf::<776>::with_version(NV_ENC_CREATE_BITSTREAM_BUFFER_VER);
        // SAFETY: 调用 `nvEncCreateBitstreamBuffer` 分配 GPU 编码输出缓冲。
        let bs_status = unsafe { (api.create_bitstream_buffer)(session, bs_req.as_mut_ptr()) };
        if bs_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(
                api,
                session,
                "nvEncCreateBitstreamBuffer",
                bs_status,
            ));
        }
        handle.bitstream = bs_req.read_ptr(16);

        let (registered_tex, registered_ayuv_rtv) = create_registered_input_texture(
            &device,
            config.width,
            config.height,
            negotiated.dxgi_format,
        )?;
        let mut reg = NvEncBuf::<1536>::with_version(NV_ENC_REGISTER_RESOURCE_VER);
        reg.write_u32(4, NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX);
        reg.write_u32(8, config.width);
        reg.write_u32(12, config.height);
        reg.write_ptr(24, registered_tex.as_raw());
        reg.write_u32(40, nv_buffer_format);
        reg.write_u32(44, NV_ENC_INPUT_IMAGE);
        // SAFETY: 注册同设备 D3D11 纹理至 NVENC 会话，由 `NvencSessionHandle::drop` 保证反注册。
        let reg_status = unsafe { (api.register_resource)(session, reg.as_mut_ptr()) };
        if reg_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(api, session, "nvEncRegisterResource", reg_status));
        }
        handle.registered_resource = reg.read_ptr(32);
        debug!(
            ?codec,
            w = config.width,
            h = config.height,
            "NVENC 初始化完成"
        );
        Ok(Self {
            handle,
            ayuv_shader: None,
            vp_converter: None,
            vp_scaler: None,
            readback_staging: ReadbackStagingCache::new(),
            registered_tex,
            registered_ayuv_rtv,
            upload_bgra_tex: None,
            context,
            device,
            codec,
            config,
            max_hw_width,
            max_hw_height,
            h264_profile_hint,
            negotiated,
            nv_buffer_format,
            enc_cfg,
            init_params,
            caps_custom_vbv,
            force_next_keyframe: true,
            frame_index: 0,
            param_cache: ParameterSetCache::new(),
            cpu_bgra_scratch: Vec::new(),
            scaled_cpu_scratch: Vec::new(),
            fallback_pool: FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES),
        })
    }

    /// 连续编码异常或 GPU 设备丢失后，先彻底销毁旧 NVENC 会话再重建全新 D3D11 上下文与会话。
    pub(crate) fn reset_hardware_session(&mut self) -> Result<(), AppError> {
        let preserved_index = self.frame_index;
        let next_cfg = self.config.clone();
        let hint = self.h264_profile_hint;
        self.teardown_active_session_before_rebuild();
        let mut rebuilt = Self::new_with_profile_hint(self.codec, next_cfg, hint)?;
        rebuilt.frame_index = preserved_index;
        rebuilt.force_next_keyframe = true;
        *self = rebuilt;
        Ok(())
    }

    /// 先销毁当前旧 NVENC 会话释放槽位与设备引用，再在复用的同一 `ID3D11Device` 上打开新会话。
    fn rebuild_on_reused_device(
        &mut self,
        next_cfg: EncoderConfig,
        next_hint: H264ProfileHint,
    ) -> Result<(), AppError> {
        let (api, dev, ctx) = (self.handle.api, self.device.clone(), self.context.clone());
        let (prev_cfg, prev_hint, idx) = (
            self.config.clone(),
            self.h264_profile_hint,
            self.frame_index,
        );
        self.teardown_active_session_before_rebuild();
        let created = Self::new_with_device(
            api,
            self.codec,
            next_cfg.clone(),
            next_hint,
            dev.clone(),
            ctx.clone(),
        )
        .or_else(|_| Self::new_with_profile_hint(self.codec, next_cfg, next_hint));
        match created {
            Ok(mut rebuilt) => {
                (rebuilt.frame_index, rebuilt.force_next_keyframe) = (idx, true);
                *self = rebuilt;
                Ok(())
            }
            Err(err) => {
                if let Ok(mut restored) =
                    Self::new_with_device(api, self.codec, prev_cfg, prev_hint, dev, ctx)
                {
                    (restored.frame_index, restored.force_next_keyframe) = (idx, true);
                    *self = restored;
                }
                Err(err)
            }
        }
    }
}

impl VideoEncoder for NvencNativeEncoder {
    /// 返回当前原生 NVENC 编码器对应的视频编码协议类型。
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    /// 标识原生 NVENC 编码器为硬件加速实现。
    fn is_hardware(&self) -> bool {
        self.negotiated_format().is_hardware()
    }

    fn negotiated_config(&self) -> Option<EncoderConfig> {
        let mut cfg = self.config.clone();
        cfg.chroma = self.negotiated.chroma;
        cfg.color_depth = self.negotiated.color_depth;
        Some(cfg)
    }

    /// 仅变更码率/帧率时原地热调速率控制，分辨率或色度变化时先销毁旧会话再在复用设备上重建。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        let same_pipeline = self.config.width == cfg.width
            && self.config.height == cfg.height
            && self.config.chroma == cfg.chroma
            && self.config.color_depth == cfg.color_depth;
        if same_pipeline && !self.handle.session.is_null() {
            reconfigure_nvenc_rate_control_in_place(
                &self.handle,
                &mut self.enc_cfg,
                &mut self.init_params,
                self.caps_custom_vbv,
                cfg,
            )?;
            self.config = cfg.clone();
            return Ok(());
        }

        let mut aligned = cfg.clone();
        aligned.width = (aligned.width & !1).max(2).min(self.max_hw_width);
        aligned.height = (aligned.height & !1).max(2).min(self.max_hw_height);
        self.rebuild_on_reused_device(aligned, self.h264_profile_hint)
    }

    /// 更新 H.264 档次提示；对 H.264 会话立即在复用设备上重建以生效。
    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        if self.h264_profile_hint == hint {
            return;
        }
        if self.codec == VideoCodecKind::H264 {
            if let Err(err) = self.rebuild_on_reused_device(self.config.clone(), hint) {
                warn!(?hint, "切换原生 NVENC H.264 档次提示失败：{err}");
            }
        } else {
            self.h264_profile_hint = hint;
        }
    }

    /// 标记下一帧强制输出 IDR 关键帧与内联参数集。
    fn request_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    /// 将 CPU 内存采集帧上传至 D3D11 表面并经原生 NVENC 硬编输出。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        if self.handle.session.is_null() {
            self.reset_hardware_session()?;
        }
        let started = Instant::now();
        self.encode_cpu_frame_internal(frame, started, out)
    }
}
