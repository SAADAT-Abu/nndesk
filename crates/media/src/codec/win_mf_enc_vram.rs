//! `MfHardwareEncoder` 的 `VideoEncoder` 端口实现、纯显存（VRAM）纹理输入与 `ID3D11VideoProcessor` 缩放/色彩转换子模块。
//!
//! @author kongweiguang

use std::time::Instant;

use nndesk_application::{
    AppError,
    ports::media::{
        CapturedFrame, EncodedPacketMeta, EncoderConfig, H264ProfileHint, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use tracing::warn;
use windows::Win32::{
    Graphics::{
        Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D},
        Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_NV12,
            DXGI_FORMAT_P010,
        },
    },
    Media::MediaFoundation::{
        CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncVideoForceKeyFrame,
    },
};

use crate::codec::{
    win_d3d11_vp::{
        D3d11VideoColorConverter, create_dxgi_surface_sample,
        readback_texture_to_captured_frame_cached, texture_belongs_to_device,
    },
    win_mf_common::create_memory_sample,
    win_mf_d3d::codec_api_set_u32,
    win_mf_enc::MfHardwareEncoder,
    win_mf_tuning::{
        D3d11VideoScalingConverter, VideoScaleSpec, clamp_encode_dimensions,
        compute_canonical_mf_rate_control_budget, downscale_captured_frame_into,
        prepare_cpu_input_bytes,
    },
    win_nvenc_native::NvencNativeEncoder,
};

pub(crate) enum VramEncoderBackend {
    Mf(Box<MfHardwareEncoder>),
    NativeNvenc(Box<NvencNativeEncoder>),
}

impl VramEncoderBackend {
    pub(crate) fn kind(&self) -> VideoCodecKind {
        match self {
            Self::Mf(e) => e.kind(),
            Self::NativeNvenc(e) => e.kind(),
        }
    }

    pub(crate) fn d3d11_device(&self) -> Option<&ID3D11Device> {
        match self {
            Self::Mf(e) => e.d3d11_device(),
            Self::NativeNvenc(e) => Some(e.d3d11_device()),
        }
    }

    pub(crate) fn request_keyframe(&mut self) {
        match self {
            Self::Mf(e) => e.request_keyframe(),
            Self::NativeNvenc(e) => e.request_keyframe(),
        }
    }

    pub(crate) fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        match self {
            Self::Mf(e) => e.reconfigure(cfg),
            Self::NativeNvenc(e) => e.reconfigure(cfg),
        }
    }

    /// 连续编码异常或 GPU 设备重置后重建全新硬件编码会话（含 D3D11 上下文），恢复推流。
    pub(crate) fn reset_session(&mut self) -> Result<(), AppError> {
        match self {
            Self::Mf(e) => e.reset_hardware_session(),
            Self::NativeNvenc(e) => e.reset_hardware_session(),
        }
    }

    pub(crate) fn encode_d3d11_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        capture_timestamp_us: u64,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        match self {
            Self::Mf(e) => e.encode_d3d11_texture(texture, capture_timestamp_us, out),
            Self::NativeNvenc(e) => e.encode_d3d11_texture(texture, capture_timestamp_us, out),
        }
    }
}

/// 显存零拷贝编码后端统一实现 CPU 帧编码入口，使 VRAM 运行期降级 GDI 采集后可直接复用同一硬件编码会话。
impl VideoEncoder for VramEncoderBackend {
    /// 转发底层 MF/NVENC 编码标准，供降级后的通用管线完整派发编码包。
    fn kind(&self) -> VideoCodecKind {
        match self {
            Self::Mf(e) => VideoEncoder::kind(e.as_ref()),
            Self::NativeNvenc(e) => VideoEncoder::kind(e.as_ref()),
        }
    }

    /// 两种显存编码后端均运行于硬件编码器。
    fn is_hardware(&self) -> bool {
        true
    }

    /// 将热重配委托给底层硬件编码会话，保持降级前后码率/分辨率参数一致。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        match self {
            Self::Mf(e) => VideoEncoder::reconfigure(e.as_mut(), cfg),
            Self::NativeNvenc(e) => VideoEncoder::reconfigure(e.as_mut(), cfg),
        }
    }

    /// 同步 H.264 档次提示到当前底层编码器。
    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        match self {
            Self::Mf(e) => VideoEncoder::set_h264_profile_hint(e.as_mut(), hint),
            Self::NativeNvenc(e) => VideoEncoder::set_h264_profile_hint(e.as_mut(), hint),
        }
    }

    /// 转发关键帧请求，保证 GDI 降级后的首帧携带完整参数集。
    fn request_keyframe(&mut self) {
        match self {
            Self::Mf(e) => VideoEncoder::request_keyframe(e.as_mut()),
            Self::NativeNvenc(e) => VideoEncoder::request_keyframe(e.as_mut()),
        }
    }

    /// 经底层 CPU 输入路径编码 GDI 采集帧，使降级无需重建硬件编码器或关闭会话。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        match self {
            Self::Mf(e) => VideoEncoder::encode(e.as_mut(), frame, out),
            Self::NativeNvenc(e) => VideoEncoder::encode(e.as_mut(), frame, out),
        }
    }
}

impl MfHardwareEncoder {
    /// 直接接收 GPU `ID3D11Texture2D`（BGRA8 / NV12 / P010）执行纯 VRAM 零 CPU 拷贝编码；
    /// 采集分辨率变化（如 1080P -> 2K / 4K）时自动按 4K 硬件上限平滑热重建编码器（复用同一 D3D11Device）。
    pub fn encode_d3d11_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        capture_timestamp_us: u64,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let started = Instant::now();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` 为有效 COM 接口引用。
        unsafe { texture.GetDesc(&mut desc) };

        let (cap_w, cap_h) = self.effective_resolution_cap(desc.Width, desc.Height);
        let (target_w, target_h) = clamp_encode_dimensions(desc.Width, desc.Height, cap_w, cap_h);
        if target_w != self.config.width || target_h != self.config.height {
            self.reconfigure_preserving_cap(target_w, target_h)?;
        }

        let same_device = self
            .d3d11
            .as_ref()
            .is_some_and(|ctx| texture_belongs_to_device(texture, &ctx.device));

        if self.supports_vram_input() && same_device {
            match self.try_prepare_vram_surface(texture, &desc) {
                Ok(Some(vram_tex)) => {
                    let (timestamp_100ns, duration_100ns) = self.peek_next_sample_timing();
                    match create_dxgi_surface_sample(&vram_tex, timestamp_100ns, duration_100ns) {
                        Ok(sample) => {
                            let had_keyframe_req = self.force_next_keyframe;
                            self.apply_pending_keyframe_request();
                            match self.feed_input_sample(&sample) {
                                Ok(()) => {
                                    self.next_sample_time_100ns =
                                        self.next_sample_time_100ns.saturating_add(duration_100ns);
                                    return self.finish_encoded_frame(started, out);
                                }
                                Err(err) => {
                                    warn!(
                                        "硬件 MFT 拒绝 DXGI 显存输入样本，本会话自动回退至 CPU SIMD 路径：{err}"
                                    );
                                    self.force_next_keyframe |= had_keyframe_req;
                                    self.vram_input_disabled = true;
                                }
                            }
                        }
                        Err(err) => {
                            warn!("封装 DXGI 显存样本失败，回退至 CPU SIMD 路径：{err}");
                            self.vram_input_disabled = true;
                        }
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    warn!(
                        "D3D11VideoProcessor 显存色彩/缩放转换失败，透明回退至 CPU SIMD 路径：{err}"
                    );
                    self.vp_converter = None;
                    self.vp_scaler = None;
                }
            }
        }

        let captured = readback_texture_to_captured_frame_cached(
            texture,
            0,
            capture_timestamp_us,
            &self.fallback_pool,
            &mut self.readback_staging,
        )?;
        let res = self.encode(&captured, out);
        self.fallback_pool.recycle(captured.data);
        res
    }

    /// 在同设备 VRAM 内准备与编码器协商分辨率和格式一致的 GPU 纹理；超限时经 `D3D11VideoProcessor` 硬件缩降。
    pub(crate) fn try_prepare_vram_surface(
        &mut self,
        texture: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<Option<ID3D11Texture2D>, AppError> {
        let target_w = self.config.width;
        let target_h = self.config.height;
        let target_fmt = self.negotiated.dxgi_format;
        let needs_scale = desc.Width != target_w || desc.Height != target_h;
        if !needs_scale && desc.Format == target_fmt {
            return Ok(Some(texture.clone()));
        }

        let is_bgra = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
        let is_yuv = desc.Format == DXGI_FORMAT_NV12 || desc.Format == DXGI_FORMAT_P010;
        if target_fmt != DXGI_FORMAT_NV12 && target_fmt != DXGI_FORMAT_P010 {
            return Ok(None);
        }

        if needs_scale {
            if !is_bgra && !is_yuv {
                return Ok(None);
            }
            let scale_spec = VideoScaleSpec {
                input_width: desc.Width,
                input_height: desc.Height,
                input_is_rgb: is_bgra,
                output_width: target_w,
                output_height: target_h,
                output_format: target_fmt,
            };
            let needs_rebuild = match &self.vp_scaler {
                Some(vp) => !vp.matches(scale_spec),
                None => true,
            };
            if needs_rebuild {
                let d3d = self
                    .d3d11
                    .as_ref()
                    .ok_or_else(|| AppError::Media("缺少编码器 D3D11 上下文".to_owned()))?;
                self.vp_scaler = Some(D3d11VideoScalingConverter::new(
                    d3d.device.clone(),
                    &d3d.context,
                    scale_spec,
                )?);
            }
            let scaler = self
                .vp_scaler
                .as_mut()
                .ok_or_else(|| AppError::Media("VideoProcessor 缩放器初始化异常".to_owned()))?;
            let scaled_tex = scaler.scale_and_convert(texture)?;
            return Ok(Some(scaled_tex));
        }

        if !is_bgra {
            return Ok(None);
        }
        let needs_rebuild = match &self.vp_converter {
            Some(vp) => !vp.matches(desc.Width, desc.Height, target_fmt),
            None => true,
        };
        if needs_rebuild {
            let d3d = self
                .d3d11
                .as_ref()
                .ok_or_else(|| AppError::Media("缺少编码器 D3D11 上下文".to_owned()))?;
            self.vp_converter = Some(D3d11VideoColorConverter::new(
                d3d.device.clone(),
                &d3d.context,
                desc.Width,
                desc.Height,
                target_fmt,
            )?);
        }
        let vp = self
            .vp_converter
            .as_mut()
            .ok_or_else(|| AppError::Media("VideoProcessor 初始化状态异常".to_owned()))?;
        let yuv_tex = vp.convert_bgra_to_yuv(texture)?;
        Ok(Some(yuv_tex))
    }

    /// 预览下一帧单调递增时间戳与当前目标帧率对应的帧时长（100ns 单位）。
    pub(crate) fn peek_next_sample_timing(&self) -> (i64, i64) {
        let fps = u64::from(self.config.target_fps.max(1));
        let duration_100ns = (10_000_000 / fps) as i64;
        (self.next_sample_time_100ns, duration_100ns)
    }

    /// 若挂起强制 IDR 请求，在投喂前通过 `CODECAPI_AVEncVideoForceKeyFrame` 下发并清零标记。
    pub(crate) fn apply_pending_keyframe_request(&mut self) {
        if self.force_next_keyframe {
            if let Some(api) = &self.codec_api {
                let _ = codec_api_set_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
            }
            self.force_next_keyframe = false;
        }
    }

    /// 拉取硬件输出比特流、补全 IDR 内联参数集并封装 `EncodedPacketMeta`。
    pub(crate) fn finish_encoded_frame(
        &mut self,
        started: Instant,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let (produced, clean_point) = self.pull_encoded_output(out)?;
        let summary = if produced {
            let s = self.param_cache.inspect_and_update(self.codec, out);
            self.param_cache
                .ensure_parameter_sets_on_idr(self.codec, s, out);
            s
        } else {
            Default::default()
        };
        let is_keyframe = clean_point || summary.has_idr;

        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            is_hdr10: self.negotiated.is_hdr10(),
            is_chroma_444: self.negotiated.is_chroma_444(),
        })
    }
}

impl VideoEncoder for MfHardwareEncoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        self.backend.is_hardware()
    }

    fn negotiated_config(&self) -> Option<EncoderConfig> {
        let mut cfg = self.config.clone();
        cfg.chroma = self.negotiated.chroma;
        cfg.color_depth = self.negotiated.color_depth;
        Some(cfg)
    }

    /// 热重配同分辨率/格式会话码率：仅在 `codec_api` 存在且 MeanBitRate 原地更新成功时提交新配置。
    ///
    /// 根因约束：驱动拒绝原地更新时必须警告并重建会话，绝不能忽略错误后仍更新 `self.config`，
    /// 否则上层会误以为 64 kbps／16 KiB 生产预算已生效；MaxBitRate/VBV 失败同样走重建恢复路径。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        let same_pipeline = self.config.width == cfg.width
            && self.config.height == cfg.height
            && self.config.chroma == cfg.chroma
            && self.config.color_depth == cfg.color_depth;
        if same_pipeline {
            let Some(api) = self.codec_api.clone() else {
                warn!("MF 同管线热重配缺少 codec_api，改为重建编码会话");
                return self.rebuild_with_config(cfg.clone());
            };
            let (bps, max_bps, vbv_bytes) =
                compute_canonical_mf_rate_control_budget(cfg.bitrate_kbps);
            if let Err(err) = codec_api_set_u32(&api, &CODECAPI_AVEncCommonMeanBitRate, bps) {
                warn!(?err, "MF 原地更新 MeanBitRate 失败，改为重建编码会话");
                return self.rebuild_with_config(cfg.clone());
            }
            if let Err(err) = codec_api_set_u32(&api, &CODECAPI_AVEncCommonMaxBitRate, max_bps) {
                warn!(?err, "MF 原地更新 MaxBitRate 失败，改为重建编码会话");
                return self.rebuild_with_config(cfg.clone());
            }
            if let Err(err) = codec_api_set_u32(&api, &CODECAPI_AVEncCommonBufferSize, vbv_bytes) {
                warn!(?err, "MF 原地更新 VBV 失败，改为重建编码会话");
                return self.rebuild_with_config(cfg.clone());
            }
            self.config = cfg.clone();
            return Ok(());
        }
        self.rebuild_with_config(cfg.clone())
    }

    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        if self.h264_profile_hint == hint {
            return;
        }
        self.h264_profile_hint = hint;
        if self.codec == VideoCodecKind::H264
            && let Err(err) = self.rebuild_with_config(self.config.clone())
        {
            warn!(
                ?hint,
                "切换 MF H.264 档次提示失败，维持现有硬件编码会话：{err}"
            );
        }
    }

    fn request_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let started = Instant::now();
        let (cap_w, cap_h) = self.effective_resolution_cap(frame.width, frame.height);
        let (target_w, target_h) = clamp_encode_dimensions(frame.width, frame.height, cap_w, cap_h);
        if target_w != self.config.width || target_h != self.config.height {
            self.reconfigure_preserving_cap(target_w, target_h)?;
        }

        let (timestamp_100ns, duration_100ns) = self.peek_next_sample_timing();
        let sample = if frame.width != target_w || frame.height != target_h {
            let mut scaled = downscale_captured_frame_into(
                frame,
                target_w,
                target_h,
                &mut self.scaled_cpu_scratch,
            )?;
            let bytes = prepare_cpu_input_bytes(
                &scaled,
                self.negotiated,
                &mut self.nv12_scratch,
                &mut self.alt_format_scratch,
            )?;
            let sample = create_memory_sample(bytes, timestamp_100ns, duration_100ns)?;
            self.scaled_cpu_scratch = std::mem::take(&mut scaled.data);
            sample
        } else {
            let bytes = prepare_cpu_input_bytes(
                frame,
                self.negotiated,
                &mut self.nv12_scratch,
                &mut self.alt_format_scratch,
            )?;
            create_memory_sample(bytes, timestamp_100ns, duration_100ns)?
        };
        self.apply_pending_keyframe_request();
        self.feed_input_sample(&sample)?;
        self.next_sample_time_100ns = self.next_sample_time_100ns.saturating_add(duration_100ns);
        self.finish_encoded_frame(started, out)
    }
}
