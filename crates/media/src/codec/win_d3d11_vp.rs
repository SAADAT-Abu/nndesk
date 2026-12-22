//! Pure VRAM BGRA8 -> NV12 / P010 color space converter based on `ID3D11VideoDevice` +
//! `ID3D11VideoContext` + `ID3D11VideoProcessor`,
//! and the zero CPU copy sample builder `MFCreateDXGISurfaceBuffer`.
//!
//! @author kongweiguang

use std::{mem::ManuallyDrop, ptr};

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, PixelFormat},
};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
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
            DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_UNKNOWN, DXGI_RATIONAL,
            DXGI_SAMPLE_DESC,
        },
    },
    Win32::Media::MediaFoundation::{
        IMF2DBuffer, IMFSample, MFCreateDXGISurfaceBuffer, MFCreateSample,
    },
    core::Interface,
};

use crate::frame_pool::FrameBufferPool;

/// Depth of the VRAM output texture rotating ring: prevents the next frame overwriting a texture
/// the async hardware encoder (NVENC/AMF) is still reading.
const OUTPUT_SURFACE_RING_LEN: usize = 3;

/// Input RGB full range (0..255) + BT.709 color space bitmap (RGB_Range=0, YCbCr_Matrix=BT.709,
/// Nominal=0..255).
const VP_COLOR_SPACE_RGB_FULL_709: u32 = (1 << 2) | (2 << 4);
/// Output YUV limited range (16..235) + BT.709 color space bitmap (YCbCr_Matrix=BT.709,
/// Nominal=16..235).
const VP_COLOR_SPACE_YUV_LIMITED_709: u32 = (1 << 2) | (1 << 4);

/// A single pooled GPU output slot (the texture itself + a precreated VideoProcessorOutputView).
struct OutputSurfaceSlot {
    texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

/// The cached previous input texture view (also holding a strong reference to the source texture,
/// fully removing the ABA hazard of COM address reuse).
struct CachedInputView {
    source_raw: usize,
    _source_texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorInputView,
}

/// D3D11 VideoProcessor pure VRAM color converter: performs BGRA8 -> NV12 / P010 conversion in GPU
/// memory with zero CPU involvement.
pub struct D3d11VideoColorConverter {
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    width: u32,
    height: u32,
    output_format: DXGI_FORMAT,
    ring: Vec<OutputSurfaceSlot>,
    ring_cursor: usize,
    cached_input: Option<CachedInputView>,
}

// SAFETY: `D3d11VideoColorConverter` is accessed exclusively by a single encode thread, and the
// owning `ID3D11Device` has multithread protection on.
unsafe impl Send for D3d11VideoColorConverter {}

impl D3d11VideoColorConverter {
    /// Creates a GPU color converter on the given `ID3D11Device` with the given resolution and
    /// target format (`DXGI_FORMAT_NV12` / `DXGI_FORMAT_P010`).
    pub fn new(
        device: ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        output_format: DXGI_FORMAT,
    ) -> Result<Self, AppError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor requires a positive even resolution, actual {width}x{height}"
            )));
        }
        if output_format != DXGI_FORMAT_NV12 && output_format != DXGI_FORMAT_P010 {
            return Err(AppError::Media(format!(
                "D3D11VideoProcessor only supports NV12 / P010 output, actual {output_format:?}"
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
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        // SAFETY: creates the VideoProcessor enumerator, processor and 3-slot GPU output ring,
        // checking every return value strictly.
        let (enumerator, processor, ring) = unsafe {
            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|err| {
                    AppError::Media(format!("CreateVideoProcessorEnumerator failed: {err}"))
                })?;
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|err| AppError::Media(format!("CreateVideoProcessor failed: {err}")))?;

            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: VP_COLOR_SPACE_RGB_FULL_709,
            };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: VP_COLOR_SPACE_YUV_LIMITED_709,
            };
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            // Explicitly turns off driver automatic video enhancement (denoise/sharpen/auto
            // contrast), preventing filters from smearing 1px thin desktop text before encoding.
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            let mut ring = Vec::with_capacity(OUTPUT_SURFACE_RING_LEN);
            for _ in 0..OUTPUT_SURFACE_RING_LEN {
                ring.push(create_output_slot(
                    &device,
                    &video_device,
                    &enumerator,
                    width,
                    height,
                    output_format,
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
            width,
            height,
            output_format,
            ring,
            ring_cursor: 0,
            cached_input: None,
        })
    }

    /// Returns whether the current converter matches the given size and target format.
    pub fn matches(&self, width: u32, height: u32, output_format: DXGI_FORMAT) -> bool {
        self.width == width && self.height == height && self.output_format == output_format
    }

    /// Converts a same-device `ID3D11Texture2D` (BGRA8) in VRAM into an NV12/P010 texture and
    /// returns the GPU texture handle from the rotating ring.
    pub fn convert_bgra_to_yuv(
        &mut self,
        src_bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, AppError> {
        if !texture_belongs_to_device(src_bgra, &self.device) {
            return Err(AppError::Media(
                "The input texture does not belong to the GPU device of the current D3D11VideoProcessor".to_owned(),
            ));
        }

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_bgra` is a valid COM texture.
        unsafe { src_bgra.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(AppError::Media(format!(
                "The D3D11VideoProcessor input format {:?} is not BGRA8",
                desc.Format
            )));
        }
        if desc.Width != self.width || desc.Height != self.height {
            return Err(AppError::Media(format!(
                "The D3D11VideoProcessor input size ({}x{}) does not match the config ({}x{})",
                desc.Width, desc.Height, self.width, self.height
            )));
        }

        let input_view = self.get_or_create_input_view(src_bgra)?;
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

        // SAFETY: the COM view reference held by `ManuallyDrop` is released right after
        // `VideoProcessorBlt`, never leaking.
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
        blt_res.map_err(|err| AppError::Media(format!("VideoProcessorBlt failed: {err}")))?;
        // SAFETY: submits the GPU command queue immediately, so the async hardware encode engine
        // (NVENC/AMF) sees the latest pixels before reading the texture across engines.
        unsafe { self.device_context.Flush() };
        Ok(slot.texture.clone())
    }

    /// Gets or reuses the `ID3D11VideoProcessorInputView` for the input texture.
    fn get_or_create_input_view(
        &mut self,
        src_bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView, AppError> {
        let raw_ptr = src_bgra.as_raw() as usize;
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
        // SAFETY: `src_bgra` and `self.video_device` have been verified to belong to the same D3D11
        // device.
        unsafe {
            let src_res: ID3D11Resource = src_bgra.cast().map_err(|err| {
                AppError::Media(format!(
                    "Converting the input texture to ID3D11Resource failed: {err}"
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
                    AppError::Media(format!("CreateVideoProcessorInputView failed: {err}"))
                })?;
        }
        let view = created.ok_or_else(|| {
            AppError::Media("CreateVideoProcessorInputView returned a null handle".to_owned())
        })?;
        self.cached_input = Some(CachedInputView {
            source_raw: raw_ptr,
            _source_texture: src_bgra.clone(),
            view: view.clone(),
        });
        Ok(view)
    }
}

/// Checks whether the given `ID3D11Texture2D` was created on the given `ID3D11Device` (the
/// precondition for same-adapter zero-copy).
pub fn texture_belongs_to_device(texture: &ID3D11Texture2D, expected: &ID3D11Device) -> bool {
    // SAFETY: `GetDevice` returns the texture's owning D3D11 device handle, and comparing COM
    // `IUnknown` pointers decides whether it is the same device.
    unsafe {
        texture
            .GetDevice()
            .is_ok_and(|owner| owner.as_raw() == expected.as_raw())
    }
}

/// Wraps a GPU `ID3D11Texture2D` zero-copy as an `IMFSample` through `MFCreateDXGISurfaceBuffer`,
/// so hardware encoders supporting `MF_SA_D3D11_AWARE` (NVENC/AMF/QSV) read and encode directly
/// from VRAM.
pub fn create_dxgi_surface_sample(
    texture: &ID3D11Texture2D,
    timestamp_100ns: i64,
    duration_100ns: i64,
) -> Result<IMFSample, AppError> {
    // SAFETY: binds a valid D3D11 texture to an `IMFMediaBuffer` and sets the valid length through
    // `IMF2DBuffer::GetContiguousLength`.
    unsafe {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
            .map_err(|err| AppError::Media(format!("MFCreateDXGISurfaceBuffer failed: {err}")))?;
        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>()
            && let Ok(len) = buf2d.GetContiguousLength()
        {
            let _ = buffer.SetCurrentLength(len);
        }
        let sample = MFCreateSample()
            .map_err(|err| AppError::Media(format!("MFCreateSample(DXGI) failed: {err}")))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|err| AppError::Media(format!("IMFSample::AddBuffer(DXGI) failed: {err}")))?;
        let _ = sample.SetSampleTime(timestamp_100ns);
        let _ = sample.SetSampleDuration(duration_100ns);
        Ok(sample)
    }
}

/// `D3D11_USAGE_STAGING` texture cache reused by the cross-adapter/degraded readback path:
/// - the staging texture is only rebuilt when the source texture's owning `ID3D11Device`, width,
///   height or `DXGI_FORMAT` changes;
/// - it holds a strong `_owner_device` reference, preventing the ABA hazard of a new device reusing
///   the same COM address after the old one is released,
///   and removing the kernel VRAM page table allocation churn of calling `CreateTexture2D` every
///   frame.
pub struct ReadbackStagingCache {
    device_raw: usize,
    _owner_device: Option<ID3D11Device>,
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl ReadbackStagingCache {
    /// Builds an empty readback staging texture cache.
    pub fn new() -> Self {
        Self {
            device_raw: 0,
            _owner_device: None,
            texture: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
        }
    }

    /// Returns or rebuilds on demand a CPU-readable `D3D11_USAGE_STAGING` texture matching the
    /// target device and geometry/format.
    fn ensure_staging(
        &mut self,
        owner_device: &ID3D11Device,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<&ID3D11Texture2D, AppError> {
        let dev_raw = owner_device.as_raw() as usize;
        let matches = self.texture.is_some()
            && self.device_raw == dev_raw
            && self.width == desc.Width
            && self.height == desc.Height
            && self.format == desc.Format;
        if !matches {
            let mut stg_desc = *desc;
            stg_desc.Usage = D3D11_USAGE_STAGING;
            stg_desc.BindFlags = 0;
            stg_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            stg_desc.MiscFlags = 0;
            stg_desc.MipLevels = 1;
            stg_desc.ArraySize = 1;
            let mut staging = None;
            // SAFETY: creates a single-layer CPU-readable staging texture on the texture's own
            // device.
            unsafe {
                owner_device
                    .CreateTexture2D(&stg_desc, None, Some(&mut staging))
                    .map_err(|err| {
                        AppError::Media(format!(
                            "Failed to create the fallback staging texture: {err}"
                        ))
                    })?;
            }
            let staging = staging.ok_or_else(|| {
                AppError::Media(
                    "Creating the fallback staging texture returned a null handle".to_owned(),
                )
            })?;
            self.device_raw = dev_raw;
            self._owner_device = Some(owner_device.clone());
            self.texture = Some(staging);
            self.width = desc.Width;
            self.height = desc.Height;
            self.format = desc.Format;
        }
        self.texture.as_ref().ok_or_else(|| {
            AppError::Media("The fallback staging texture cache is empty".to_owned())
        })
    }
}

impl Default for ReadbackStagingCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Cross-adapter/degraded safe readback (reusing `ReadbackStagingCache`): `D3D11_USAGE_STAGING` is
/// only rebuilt when the size/format/device changes,
/// so the degraded path does not call `CreateTexture2D` every frame.
pub fn readback_texture_to_captured_frame_cached(
    texture: &ID3D11Texture2D,
    display_id: u16,
    capture_timestamp_us: u64,
    pool: &FrameBufferPool,
    staging_cache: &mut ReadbackStagingCache,
) -> Result<CapturedFrame, AppError> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: reuses/creates the staging texture on the texture's own device and reads back, fully
    // supporting cross-GPU-adapter fallback.
    unsafe {
        texture.GetDesc(&mut desc);
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(AppError::Media(format!(
                "Cross-device fallback readback only supports BGRA8 textures, actual {:?}",
                desc.Format
            )));
        }
        let owner_device = texture.GetDevice().map_err(|err| {
            AppError::Media(format!(
                "Failed to get the D3D11 device that owns the texture: {err}"
            ))
        })?;
        let owner_ctx = owner_device.GetImmediateContext().map_err(|err| {
            AppError::Media(format!("Failed to get the texture device context: {err}"))
        })?;

        let staging = staging_cache.ensure_staging(&owner_device, &desc)?;

        let dst_res: ID3D11Resource = staging.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting staging to ID3D11Resource failed: {err}"
            ))
        })?;
        let src_res: ID3D11Resource = texture.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting texture to ID3D11Resource failed: {err}"
            ))
        })?;
        owner_ctx.CopyResource(&dst_res, &src_res);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        owner_ctx
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|err| {
                AppError::Media(format!("Failed to map the fallback staging texture: {err}"))
            })?;

        let row_bytes = (desc.Width as usize) * 4;
        let total_bytes = row_bytes * (desc.Height as usize);
        let src_pitch = mapped.RowPitch as usize;
        let src_base = mapped.pData.cast::<u8>();
        if src_base.is_null() || src_pitch < row_bytes {
            owner_ctx.Unmap(&dst_res, 0);
            return Err(AppError::Media(
                "Invalid fallback staging texture mapping pointer or stride".to_owned(),
            ));
        }
        let mut pooled = pool.acquire_reusable_len(total_bytes);
        let dst_slice = pooled.as_vec_mut();
        if dst_slice.len() != total_bytes {
            dst_slice.resize(total_bytes, 0);
        }
        for row in 0..desc.Height as usize {
            ptr::copy_nonoverlapping(
                src_base.add(row * src_pitch),
                dst_slice.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
        owner_ctx.Unmap(&dst_res, 0);

        Ok(CapturedFrame {
            display_id,
            width: desc.Width,
            height: desc.Height,
            stride: row_bytes as u32,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us,
            dirty_rects: Vec::new(),
            data: pooled.into_vec(),
            cursor: None,
        })
    }
}

/// Cross-adapter/degraded safe readback (single-shot convenience entry, delegating internally to
/// `readback_texture_to_captured_frame_cached`).
pub fn readback_texture_to_captured_frame(
    texture: &ID3D11Texture2D,
    display_id: u16,
    capture_timestamp_us: u64,
    pool: &FrameBufferPool,
) -> Result<CapturedFrame, AppError> {
    let mut cache = ReadbackStagingCache::new();
    readback_texture_to_captured_frame_cached(
        texture,
        display_id,
        capture_timestamp_us,
        pool,
        &mut cache,
    )
}

/// Creates a single NV12/P010 GPU output texture and its `ID3D11VideoProcessorOutputView`.
unsafe fn create_output_slot(
    device: &ID3D11Device,
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<OutputSurfaceSlot, AppError> {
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
    // SAFETY: creates the default VRAM texture and output view from the valid COM device pointer
    // the caller provides.
    unsafe {
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut texture))
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to create the VRAM {format:?} output texture: {err}"
                ))
            })?;
        let texture = texture.ok_or_else(|| {
            AppError::Media("Creating the VRAM output texture returned null".to_owned())
        })?;
        let out_res: ID3D11Resource = texture.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting the output texture to ID3D11Resource failed: {err}"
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
                AppError::Media(format!("CreateVideoProcessorOutputView failed: {err}"))
            })?;
        let output_view = output_view.ok_or_else(|| {
            AppError::Media("CreateVideoProcessorOutputView returned a null handle".to_owned())
        })?;
        Ok(OutputSurfaceSlot {
            texture,
            output_view,
        })
    }
}
