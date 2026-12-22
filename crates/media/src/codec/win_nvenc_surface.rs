//! Submodule of `NvencNativeEncoder` implementing VRAM surface preparation, GPU scaling/color space
//! conversion, bitstream lock copy and CPU input upload.
//!
//! @author kongweiguang

use std::{ffi::c_void, time::Instant};

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, EncodedPacketMeta, PixelFormat, VideoEncoder},
};
use tracing::warn;
use windows::{
    Win32::Graphics::{
        Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Resource, ID3D11Texture2D},
        Dxgi::Common::{
            DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
        },
    },
    core::Interface,
};

use crate::{
    codec::{
        win_d3d11_shader::D3d11Yuv444ShaderConverter,
        win_d3d11_vp::{
            D3d11VideoColorConverter, readback_texture_to_captured_frame_cached,
            texture_belongs_to_device,
        },
        win_mf_tuning::{
            D3d11VideoScalingConverter, VideoScaleSpec, clamp_encode_dimensions,
            downscale_captured_frame_into,
        },
        win_nvenc_ffi::{
            NV_ENC_LOCK_BITSTREAM_VER, NV_ENC_MAP_INPUT_RESOURCE_VER, NV_ENC_PIC_FLAG_FORCEIDR,
            NV_ENC_PIC_FLAG_OUTPUT_SPSPPS, NV_ENC_PIC_PARAMS_VER, NV_ENC_PIC_STRUCT_FRAME,
            NV_ENC_PIC_TYPE_IDR, NV_ENC_SUCCESS, NvEncBuf, NvEncodeApi, nvenc_err,
        },
        win_nvenc_native::{NvencNativeEncoder, validate_bgra_input_bounds},
    },
    color::{ColorSpace, I420Layout, Nv12Layout, i420_to_bgra_into, nv12_to_bgra_into},
};

impl NvencNativeEncoder {
    /// Takes a GPU `ID3D11Texture2D` (BGRA8 / NV12 / P010 / AYUV) for pure VRAM encoding with zero
    /// CPU copies;
    /// capture size changes hot reconfigure smoothly, over-cap or odd sizes are scaled down in
    /// hardware automatically, and textures from other GPU devices are read back and uploaded
    /// safely.
    pub fn encode_d3d11_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        capture_timestamp_us: u64,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        if self.handle.session.is_null() {
            self.reset_hardware_session()?;
        }
        let started = Instant::now();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` is a valid COM reference.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width < 2 || desc.Height < 2 {
            return Err(AppError::Media(format!(
                "The native NVENC input texture size is too small: {}x{}",
                desc.Width, desc.Height
            )));
        }

        let (target_w, target_h) = clamp_encode_dimensions(
            desc.Width,
            desc.Height,
            self.max_hw_width,
            self.max_hw_height,
        );
        if target_w != self.config.width || target_h != self.config.height {
            let mut next_cfg = self.config.clone();
            next_cfg.width = target_w;
            next_cfg.height = target_h;
            self.reconfigure(&next_cfg)?;
        }

        let needs_scale = desc.Width != target_w || desc.Height != target_h;
        let can_gpu_stage = texture_belongs_to_device(texture, &self.device)
            && (!needs_scale || self.negotiated.dxgi_format != DXGI_FORMAT_AYUV);
        if can_gpu_stage {
            self.stage_same_device_texture(texture, &desc)?;
            return self.encode_registered_surface(started, out);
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

    /// Writes a same-device input texture into the registered NVENC texture through a pure VRAM
    /// path (HLSL AYUV shader / VideoProcessor scaling or color conversion / GPU CopyResource).
    pub(crate) fn stage_same_device_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(), AppError> {
        let needs_scale = desc.Width != self.config.width || desc.Height != self.config.height;
        if !needs_scale && desc.Format == self.negotiated.dxgi_format {
            return self.copy_gpu_texture_to_registered(texture);
        }

        let is_bgra = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
        let is_yuv = desc.Format == DXGI_FORMAT_NV12 || desc.Format == DXGI_FORMAT_P010;

        if needs_scale {
            if !is_bgra && !is_yuv {
                return Err(AppError::Media(format!(
                    "Native NVENC video memory scaling does not support input format {:?}",
                    desc.Format
                )));
            }
            let spec = VideoScaleSpec {
                input_width: desc.Width,
                input_height: desc.Height,
                input_is_rgb: is_bgra,
                output_width: self.config.width,
                output_height: self.config.height,
                output_format: self.negotiated.dxgi_format,
            };
            let rebuild_scaler = self
                .vp_scaler
                .as_ref()
                .is_none_or(|scaler| !scaler.matches(spec));
            if rebuild_scaler {
                self.vp_scaler = Some(D3d11VideoScalingConverter::new(
                    self.device.clone(),
                    &self.context,
                    spec,
                )?);
            }
            let scaled_tex = self
                .vp_scaler
                .as_mut()
                .ok_or_else(|| {
                    AppError::Media("The NVENC VideoProcessor scaler is not ready".to_owned())
                })?
                .scale_and_convert(texture)?;
            return self.copy_gpu_texture_to_registered(&scaled_tex);
        }

        if !is_bgra {
            return Err(AppError::Media(format!(
                "Native NVENC video memory conversion does not support input format {:?}",
                desc.Format
            )));
        }

        if self.negotiated.dxgi_format == DXGI_FORMAT_AYUV {
            let needs_init = match &self.ayuv_shader {
                Some(shader) => !shader.matches(self.config.width, self.config.height),
                None => true,
            };
            if needs_init {
                self.ayuv_shader = Some(D3d11Yuv444ShaderConverter::new(
                    self.device.clone(),
                    &self.context,
                    self.config.width,
                    self.config.height,
                )?);
            }
            let rtv = self.registered_ayuv_rtv.as_ref().ok_or_else(|| {
                AppError::Media("Missing the AYUV registered texture RTV".to_owned())
            })?;
            let shader = self
                .ayuv_shader
                .as_mut()
                .ok_or_else(|| AppError::Media("The AYUV shader is not ready".to_owned()))?;
            shader.convert_bgra_into_rtv(texture, rtv)?;
            return Ok(());
        }

        let target_fmt = self.negotiated.dxgi_format;
        let needs_vp = match &self.vp_converter {
            Some(vp) => !vp.matches(self.config.width, self.config.height, target_fmt),
            None => true,
        };
        if needs_vp {
            self.vp_converter = Some(D3d11VideoColorConverter::new(
                self.device.clone(),
                &self.context,
                self.config.width,
                self.config.height,
                target_fmt,
            )?);
        }
        let yuv_tex = self
            .vp_converter
            .as_mut()
            .ok_or_else(|| AppError::Media("The VideoProcessor is not ready".to_owned()))?
            .convert_bgra_to_yuv(texture)?;
        self.copy_gpu_texture_to_registered(&yuv_tex)
    }

    /// Copies a same-device same-format source texture directly into the NVENC registered VRAM
    /// texture with `CopyResource`.
    fn copy_gpu_texture_to_registered(&self, src_tex: &ID3D11Texture2D) -> Result<(), AppError> {
        // SAFETY: a same-device, same-format, same-size VRAM copy.
        unsafe {
            let dst: ID3D11Resource = self.registered_tex.cast().map_err(|err| {
                AppError::Media(format!(
                    "Converting registered_tex to Resource failed: {err}"
                ))
            })?;
            let src: ID3D11Resource = src_tex.cast().map_err(|err| {
                AppError::Media(format!(
                    "Converting the source texture to Resource failed: {err}"
                ))
            })?;
            self.context.CopyResource(&dst, &src);
            self.context.Flush();
        }
        Ok(())
    }

    /// Maps the registered VRAM surface, submits a synchronous ultra-low-latency encode and locks
    /// to copy out the bitstream (ensuring error paths pair Unmap/Unlock).
    pub(crate) fn encode_registered_surface(
        &mut self,
        started: Instant,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let api = self.handle.api;
        let session = self.handle.session;
        if session.is_null()
            || self.handle.registered_resource.is_null()
            || self.handle.bitstream.is_null()
        {
            return Err(AppError::Media(
                "The native NVENC session or video memory input/bitstream handle is null; refusing to call the encoding FFI".to_owned(),
            ));
        }

        let mut map_req = NvEncBuf::<1544>::with_version(NV_ENC_MAP_INPUT_RESOURCE_VER);
        map_req.write_ptr(16, self.handle.registered_resource);
        // SAFETY: maps the registered GPU texture, and the local guard below guarantees a paired
        // Unmap whether it succeeds or fails.
        let map_status = unsafe { (api.map_input_resource)(session, map_req.as_mut_ptr()) };
        if map_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(api, session, "nvEncMapInputResource", map_status));
        }
        let mapped_res = map_req.read_ptr(24);
        let mapped_fmt = map_req.read_u32(32);

        struct UnmapGuard {
            api: &'static NvEncodeApi,
            session: *mut c_void,
            mapped: *mut c_void,
        }
        impl Drop for UnmapGuard {
            /// Unmaps the mapped NVENC input VRAM resource in a pair when leaving scope.
            fn drop(&mut self) {
                // SAFETY: strictly paired with `nvEncMapInputResource`.
                let _ = unsafe { (self.api.unmap_input_resource)(self.session, self.mapped) };
            }
        }
        let _unmap_guard = UnmapGuard {
            api,
            session,
            mapped: mapped_res,
        };

        let force_idr = self.force_next_keyframe;
        let fps = u64::from(self.config.target_fps.max(1));
        let duration_100ns = 10_000_000 / fps;
        let timestamp_100ns = self.frame_index.saturating_mul(duration_100ns);

        let mut pic = NvEncBuf::<3360>::with_version(NV_ENC_PIC_PARAMS_VER);
        pic.write_u32(4, self.config.width);
        pic.write_u32(8, self.config.height);
        pic.write_u32(12, self.config.width);
        pic.write_u32(
            16,
            if force_idr {
                NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
            } else {
                0
            },
        );
        pic.write_u32(20, (self.frame_index & 0xFFFF_FFFF) as u32);
        pic.write_u64(24, timestamp_100ns);
        pic.write_u64(32, duration_100ns);
        pic.write_ptr(40, mapped_res);
        pic.write_ptr(48, self.handle.bitstream);
        pic.write_u32(
            64,
            if mapped_fmt != 0 {
                mapped_fmt
            } else {
                self.nv_buffer_format
            },
        );
        pic.write_u32(68, NV_ENC_PIC_STRUCT_FRAME);

        // SAFETY: `pic` contains the mapped VRAM input and output bitstream buffer, running a zero
        // B-frame synchronous encode.
        let enc_status = unsafe { (api.encode_picture)(session, pic.as_mut_ptr()) };
        if enc_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(api, session, "nvEncEncodePicture", enc_status));
        }
        self.force_next_keyframe = false;
        self.frame_index = self.frame_index.saturating_add(1);

        let mut lock = NvEncBuf::<1544>::with_version(NV_ENC_LOCK_BITSTREAM_VER);
        lock.write_ptr(8, self.handle.bitstream);
        // SAFETY: locks the output bitstream to read the Annex-B payload, with a local RAII guard
        // immediately ensuring a paired unlock on every exit/unwind path.
        let lock_status = unsafe { (api.lock_bitstream)(session, lock.as_mut_ptr()) };
        if lock_status != NV_ENC_SUCCESS {
            return Err(nvenc_err(api, session, "nvEncLockBitstream", lock_status));
        }

        struct UnlockBitstreamGuard {
            api: &'static NvEncodeApi,
            session: *mut c_void,
            bitstream: *mut c_void,
        }
        impl Drop for UnlockBitstreamGuard {
            /// Unlocks the NVENC output bitstream buffer in a pair before unmapping the input.
            fn drop(&mut self) {
                // SAFETY: declared after `_unmap_guard`, strictly guaranteeing `UnlockBitstream`
                // runs before `UnmapInputResource`.
                let status = unsafe { (self.api.unlock_bitstream)(self.session, self.bitstream) };
                if status != NV_ENC_SUCCESS {
                    warn!("nvEncUnlockBitstream 返回非零状态：{status}");
                }
            }
        }
        let unlock_guard = UnlockBitstreamGuard {
            api,
            session,
            bitstream: self.handle.bitstream,
        };

        let bs_len = lock.read_u32(36) as usize;
        let bs_ptr = lock.read_ptr(56).cast::<u8>();
        let pic_type = lock.read_u32(64);
        out.clear();
        if !bs_ptr.is_null() && bs_len > 0 {
            // SAFETY: `nvEncLockBitstream` guarantees `[bs_ptr, bs_ptr + bs_len)` stays read-only
            // valid until `unlock_guard` is dropped.
            let slice = unsafe { std::slice::from_raw_parts(bs_ptr, bs_len) };
            out.extend_from_slice(slice);
        }
        drop(unlock_guard);

        let summary = self.param_cache.inspect_and_update(self.codec, out);
        self.param_cache
            .ensure_parameter_sets_on_idr(self.codec, summary, out);
        let is_keyframe = pic_type == NV_ENC_PIC_TYPE_IDR || summary.has_idr;

        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            is_hdr10: self.negotiated.is_hdr10(),
            is_chroma_444: self.negotiated.is_chroma_444(),
        })
    }

    /// Uploads a CPU `CapturedFrame` to the GPU and completes a single-frame synchronous hardware
    /// encode (supporting automatic downscaling of odd or over-cap resolutions).
    pub(crate) fn encode_cpu_frame_internal(
        &mut self,
        frame: &CapturedFrame,
        started: Instant,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        if frame.width < 2 || frame.height < 2 {
            return Err(AppError::Media(format!(
                "The native NVENC input frame size is too small: {}x{}",
                frame.width, frame.height
            )));
        }
        let (target_w, target_h) = clamp_encode_dimensions(
            frame.width,
            frame.height,
            self.max_hw_width,
            self.max_hw_height,
        );
        if target_w != self.config.width || target_h != self.config.height {
            let mut next_cfg = self.config.clone();
            next_cfg.width = target_w;
            next_cfg.height = target_h;
            self.reconfigure(&next_cfg)?;
        }

        let mut scaled_holder: Option<CapturedFrame> = None;
        let active_frame = if frame.width != target_w || frame.height != target_h {
            scaled_holder = Some(downscale_captured_frame_into(
                frame,
                target_w,
                target_h,
                &mut self.scaled_cpu_scratch,
            )?);
            scaled_holder.as_ref().unwrap_or(frame)
        } else {
            frame
        };

        let upload_tex = self.ensure_upload_bgra_texture()?;
        let res = self.upload_and_stage_cpu_frame(active_frame, &upload_tex);
        if let Some(mut scaled) = scaled_holder {
            self.scaled_cpu_scratch = std::mem::take(&mut scaled.data);
        }
        res?;
        self.encode_registered_surface(started, out)
    }

    /// Checks the CPU frame pixel format and bounds, uploads it into a temporary D3D11 texture,
    /// then writes it into the registered surface through GPU color conversion.
    fn upload_and_stage_cpu_frame(
        &mut self,
        frame: &CapturedFrame,
        upload_tex: &ID3D11Texture2D,
    ) -> Result<(), AppError> {
        let (bgra_bytes, bgra_stride) = match frame.pixel_format {
            PixelFormat::Bgra8 => {
                validate_bgra_input_bounds(frame.width, frame.height, frame.stride, &frame.data)?;
                (frame.data.as_slice(), frame.stride)
            }
            PixelFormat::Nv12 => {
                let layout = Nv12Layout::with_strides(
                    frame.width,
                    frame.height,
                    frame.stride,
                    frame.stride,
                )?;
                let stride = frame.width * 4;
                nv12_to_bgra_into(
                    &frame.data,
                    layout,
                    ColorSpace::Bt709Limited,
                    stride,
                    &mut self.cpu_bgra_scratch,
                )?;
                (self.cpu_bgra_scratch.as_slice(), stride)
            }
            PixelFormat::I420 => {
                let layout = I420Layout::packed(frame.width, frame.height)?;
                let stride = frame.width * 4;
                i420_to_bgra_into(
                    &frame.data,
                    layout,
                    ColorSpace::Bt709Limited,
                    stride,
                    &mut self.cpu_bgra_scratch,
                )?;
                (self.cpu_bgra_scratch.as_slice(), stride)
            }
            other => {
                return Err(AppError::Media(format!(
                    "The native NVENC CPU path does not support input pixel format {other:?} yet"
                )));
            }
        };

        validate_bgra_input_bounds(frame.width, frame.height, bgra_stride, bgra_bytes)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: checked multiplication has verified `bgra_stride >= width * 4` and that
        // `bgra_bytes` covers every image row, so there are no out-of-bounds reads.
        unsafe {
            upload_tex.GetDesc(&mut desc);
            let dst_res: ID3D11Resource = upload_tex.cast().map_err(|err| {
                AppError::Media(format!("Converting upload_tex to Resource failed: {err}"))
            })?;
            self.context.UpdateSubresource(
                &dst_res,
                0,
                None,
                bgra_bytes.as_ptr().cast(),
                bgra_stride,
                0,
            );
        }
        self.stage_same_device_texture(upload_tex, &desc)
    }
}
