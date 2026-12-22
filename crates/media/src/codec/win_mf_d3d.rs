//! Windows Media Foundation helper module for D3D11 device manager binding and `ICodecAPI`
//! low-latency scalar property configuration.
//!
//! @author kongweiguang

use std::{ffi::c_void, ptr};

use nndesk_application::AppError;
use windows::{
    Win32::{
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
            },
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
                ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
                    DXGI_FORMAT_UNKNOWN,
                },
                CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory1,
            },
        },
        Media::MediaFoundation::{
            ICodecAPI, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFTransform, MF_SA_D3D11_AWARE,
            MFCreateDXGIDeviceManager, MFT_MESSAGE_SET_D3D_MANAGER,
        },
    },
    core::{GUID, HRESULT, Interface},
};

use crate::codec::{hw_guard::score_dxgi_hardware_adapter_candidate, probe::CodecBackendKind};

/// Win32 `VT_BOOL` type constant (for scalar `VARIANT`s, needing no `VariantClear`).
const VT_BOOL: u16 = 11;
/// Win32 `VT_UI4` type constant (for scalar `VARIANT`s, needing no `VariantClear`).
const VT_UI4: u16 = 19;
/// `VARIANT_TRUE` (-1).
const VARIANT_TRUE: i16 = -1;
/// `VARIANT_FALSE` (0).
const VARIANT_FALSE: i16 = 0;

/// `VARIANT` scalar ABI struct aligned exactly with Windows `oaidl.h` (24 bytes on 64-bit, 16 bytes
/// on 32-bit),
/// used only for `ICodecAPI::SetValue` to write `VT_BOOL` / `VT_UI4` parameters with no heap
/// ownership.
#[repr(C)]
#[derive(Clone, Copy)]
struct RawScalarVariant {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    #[cfg(target_pointer_width = "64")]
    data: [u64; 2],
    #[cfg(target_pointer_width = "32")]
    data: [u32; 2],
}

impl RawScalarVariant {
    /// Builds a `VT_BOOL` scalar variant.
    fn from_bool(value: bool) -> Self {
        let mut raw = Self::zeroed(VT_BOOL);
        let bool_val: i16 = if value { VARIANT_TRUE } else { VARIANT_FALSE };
        // SAFETY: the start offset of `data` is the first byte of the Win32 `VARIANT` union, and
        // writing a 2-byte `i16` is fully in bounds.
        unsafe {
            ptr::write_unaligned(raw.data.as_mut_ptr().cast::<i16>(), bool_val);
        }
        raw
    }

    /// Builds a `VT_UI4` scalar variant.
    fn from_u32(value: u32) -> Self {
        let mut raw = Self::zeroed(VT_UI4);
        // SAFETY: the start offset of `data` is the first byte of the Win32 `VARIANT` union, and
        // writing a 4-byte `u32` is fully in bounds.
        unsafe {
            ptr::write_unaligned(raw.data.as_mut_ptr().cast::<u32>(), value);
        }
        raw
    }

    /// Initializes an all-zero scalar variant header.
    fn zeroed(vt: u16) -> Self {
        Self {
            vt,
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            #[cfg(target_pointer_width = "64")]
            data: [0; 2],
            #[cfg(target_pointer_width = "32")]
            data: [0; 2],
        }
    }
}

/// Calls `ICodecAPI::SetValue` directly through slot 9 of the COM vtable, avoiding changing the
/// locked dependency feature set.
pub fn codec_api_set_bool(codec_api: &ICodecAPI, key: &GUID, value: bool) -> Result<(), AppError> {
    let variant = RawScalarVariant::from_bool(value);
    codec_api_set_raw(codec_api, key, &variant)
}

/// Sets a `u32` (`VT_UI4`) encode parameter through `ICodecAPI::SetValue` (bitrate, B-frame count,
/// forced IDR and so on).
pub fn codec_api_set_u32(codec_api: &ICodecAPI, key: &GUID, value: u32) -> Result<(), AppError> {
    let variant = RawScalarVariant::from_u32(value);
    codec_api_set_raw(codec_api, key, &variant)
}

/// Calls the `ICodecAPI::SetValue` vtable slot (slot 9: IUnknown 0..2, IsSupported 3, IsModifiable
/// 4,
/// GetParameterRange 5, GetParameterValues 6, GetDefaultValue 7, GetValue 8, SetValue 9).
fn codec_api_set_raw(
    codec_api: &ICodecAPI,
    key: &GUID,
    variant: &RawScalarVariant,
) -> Result<(), AppError> {
    type SetValueFn =
        unsafe extern "system" fn(*mut c_void, *const GUID, *const RawScalarVariant) -> HRESULT;
    // SAFETY: `ICodecAPI` inherits from `IUnknown`, and slot 9 of its COM ABI vtable is fixed as
    // `SetValue`;
    // `RawScalarVariant` only carries scalar types and its memory layout strictly matches Win32
    // `VARIANT`.
    let hr = unsafe {
        let raw = codec_api.as_raw();
        let vtbl_ptr = *(raw.cast::<*const usize>());
        let fn_addr = *vtbl_ptr.add(9);
        let set_value: SetValueFn = std::mem::transmute(fn_addr);
        set_value(raw, key, variant)
    };
    hr.ok()
        .map_err(|err| AppError::Media(format!("ICodecAPI::SetValue failed: {err}")))
}

/// Combination of the D3D11 device, context and MF DXGI device manager, for driving hardware MFTs
/// that support D3D11 acceleration.
#[derive(Clone)]
pub struct MfD3d11Context {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub manager: IMFDXGIDeviceManager,
}

/// Enumerates every local DXGI adapter and returns the `IDXGIAdapter1` best suited for creating
/// hardware video codec devices by
/// "exclude software/Basic Render/virtual display adapters > matches the target vendor > real GPU
/// vendor > dedicated video memory".
pub(crate) fn select_best_hardware_dxgi_adapter(
    preferred_vendor: Option<u32>,
) -> Result<IDXGIAdapter1, AppError> {
    // SAFETY: enumerates local DXGI adapters read-only and sorts them by scoring descriptor fields.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 failed: {err}")))?;
        let mut best: Option<(u64, IDXGIAdapter1)> = None;
        let mut idx = 0u32;
        loop {
            let adapter = match factory.EnumAdapters1(idx) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            if let Ok(desc) = adapter.GetDesc1() {
                let end = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                let desc_text = String::from_utf16_lossy(&desc.Description[..end]);
                if let Some(score) = score_dxgi_hardware_adapter_candidate(
                    desc.VendorId,
                    desc.DeviceId,
                    desc.Flags,
                    desc.DedicatedVideoMemory,
                    &desc_text,
                    preferred_vendor,
                ) && best
                    .as_ref()
                    .is_none_or(|(best_score, _)| score > *best_score)
                {
                    best = Some((score, adapter));
                }
            }
            idx += 1;
        }
        best.map(|(_, adapter)| adapter).ok_or_else(|| {
            AppError::Media(
                "No real DXGI hardware GPU adapter usable for hardware encoding was found"
                    .to_owned(),
            )
        })
    }
}

/// Creates a D3D11 device for the given hardware backend (preferring the matching vendor PCI
/// VendorId) and binds `IMFDXGIDeviceManager`.
pub fn create_d3d11_context_for_backend(
    backend: CodecBackendKind,
) -> Result<MfD3d11Context, AppError> {
    let preferred_vendor = match backend {
        CodecBackendKind::NvencNative | CodecBackendKind::MfNvenc => Some(0x10DEu32),
        CodecBackendKind::MfAmf => Some(0x1002u32),
        CodecBackendKind::MfQsv => Some(0x8086u32),
        _ => None,
    };
    let adapter = select_best_hardware_dxgi_adapter(preferred_vendor)?;

    // SAFETY: creates a D3D11 device supporting video and multithread protection on a real GPU with
    // virtual/software adapters filtered out.
    unsafe {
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
                "Failed to create the D3D11 device for the hardware MFT: {err}"
            ))
        })?;

        let device = device
            .ok_or_else(|| AppError::Media("D3D11CreateDevice returned no device".to_owned()))?;
        let context = context
            .ok_or_else(|| AppError::Media("D3D11CreateDevice returned no context".to_owned()))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }

        let mut reset_token = 0u32;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)
            .map_err(|err| AppError::Media(format!("MFCreateDXGIDeviceManager failed: {err}")))?;
        let manager = manager
            .ok_or_else(|| AppError::Media("MFCreateDXGIDeviceManager returned null".to_owned()))?;
        manager.ResetDevice(&device, reset_token).map_err(|err| {
            AppError::Media(format!("IMFDXGIDeviceManager::ResetDevice failed: {err}"))
        })?;

        Ok(MfD3d11Context {
            device,
            context,
            manager,
        })
    }
}

/// If the hardware MFT declares `MF_SA_D3D11_AWARE`, it prefers reusing the existing
/// `MfD3d11Context` to bind the device manager,
/// keeping the underlying `ID3D11Device` unchanged across hot resolution rebuilds, so the DXGI
/// capture session sharing the device is not interrupted.
pub fn try_attach_or_reuse_d3d11_manager(
    transform: &IMFTransform,
    backend: CodecBackendKind,
    existing: Option<MfD3d11Context>,
) -> Option<MfD3d11Context> {
    // SAFETY: sends `MFT_MESSAGE_SET_D3D_MANAGER` after querying `MF_SA_D3D11_AWARE`.
    unsafe {
        let aware = transform
            .GetAttributes()
            .ok()
            .and_then(|attrs| attrs.GetUINT32(&MF_SA_D3D11_AWARE).ok())
            .unwrap_or(0)
            != 0;
        if !aware {
            return None;
        }
        if let Some(ctx) = existing {
            let raw_mgr = ctx.manager.as_raw() as usize;
            if transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_mgr)
                .is_ok()
            {
                return Some(ctx);
            }
        }
        let ctx = create_d3d11_context_for_backend(backend).ok()?;
        let raw_mgr = ctx.manager.as_raw() as usize;
        if transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_mgr)
            .is_ok()
        {
            Some(ctx)
        } else {
            None
        }
    }
}

/// If the hardware MFT declares `MF_SA_D3D11_AWARE`, it tries binding a newly created D3D11 device
/// manager to enable the VRAM path acceleration.
pub fn try_attach_d3d11_manager(
    transform: &IMFTransform,
    backend: CodecBackendKind,
) -> Option<MfD3d11Context> {
    try_attach_or_reuse_d3d11_manager(transform, backend, None)
}

/// Decoder D3D11 NV12 staging texture cache (checking changes to width, height and pixel format
/// together).
pub struct StagingTextureCache {
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl StagingTextureCache {
    /// Creates an empty staging cache.
    pub fn new() -> Self {
        Self {
            texture: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
        }
    }
}

impl Default for StagingTextureCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Pixel layout metadata after the hardware decoder reads back into the scratch buffer (supporting
/// NV12, 10-bit P010, 4:4:4 AYUV and the compatibility fallback I420).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodedSurfaceLayout {
    Nv12 { stride_bytes: u32 },
    P010 { stride_bytes: u32 },
    Ayuv { stride_bytes: u32 },
    I420 { stride_bytes: u32 },
}

/// Lazily creates/rebuilds on demand a single-layer CPU-readable `D3D11_USAGE_STAGING` texture from
/// the source texture description, reused by the readback path.
fn ensure_staging_texture<'a>(
    d3d: &MfD3d11Context,
    cache: &'a mut StagingTextureCache,
    src_desc: &D3D11_TEXTURE2D_DESC,
) -> Result<&'a ID3D11Texture2D, AppError> {
    if cache.texture.is_none()
        || cache.width != src_desc.Width
        || cache.height != src_desc.Height
        || cache.format != src_desc.Format
    {
        let mut stg_desc = *src_desc;
        stg_desc.ArraySize = 1;
        stg_desc.MipLevels = 1;
        stg_desc.Usage = D3D11_USAGE_STAGING;
        stg_desc.BindFlags = 0;
        stg_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        stg_desc.MiscFlags = 0;
        let mut created = None;
        unsafe {
            d3d.device
                .CreateTexture2D(&stg_desc, None, Some(&mut created))
                .map_err(|err| {
                    AppError::Media(format!(
                        "Failed to create the decode staging texture: {err}"
                    ))
                })?;
        }
        cache.texture = created;
        cache.width = src_desc.Width;
        cache.height = src_desc.Height;
        cache.format = src_desc.Format;
    }
    cache
        .texture
        .as_ref()
        .ok_or_else(|| AppError::Media("The decode staging texture is empty".to_owned()))
}

/// Target picture parameters for DXGI NV12 direct-to-BGRA8 output with no intermediate copy
/// (aggregating width, height and row stride to keep the interface clear).
#[derive(Clone, Copy, Debug)]
pub struct DirectBgraOutputSpec {
    pub width: u32,
    pub height: u32,
    pub bgra_stride: u32,
}

/// Zero-intermediate fast path: when the D3D11VA decode output is `DXGI_FORMAT_NV12`, Y/UV are
/// converted to BGRA8 in one SIMD step directly inside the `Map` window,
/// fully saving the 5.5~12.4 MiB whole-frame `surface_scratch` read/write intermediate copy; it
/// supports both `RowPitch == width` and strides with row alignment padding,
/// returning `Ok(false)` before copying only for non-NV12 (such as P010 / AYUV) or unusual odd
/// sizes, never triggering a second `CopySubresourceRegion`.
pub fn try_convert_dxgi_nv12_direct_to_bgra(
    d3d: &MfD3d11Context,
    cache: &mut StagingTextureCache,
    dxgi_buf: &IMFDXGIBuffer,
    output: DirectBgraOutputSpec,
    uv_scratch: &mut Vec<u8>,
    dst_bgra: &mut Vec<u8>,
) -> Result<bool, AppError> {
    let DirectBgraOutputSpec {
        width,
        height,
        bgra_stride,
    } = output;
    let mut raw_tex: *mut c_void = ptr::null_mut();
    // SAFETY: queries the underlying texture by `ID3D11Texture2D::IID` and builds an owned handle.
    let (src_tex, subresource) = unsafe {
        dxgi_buf
            .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
            .map_err(|err| AppError::Media(format!("IMFDXGIBuffer::GetResource failed: {err}")))?;
        let tex = ID3D11Texture2D::from_raw(raw_tex);
        let sub = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
        (tex, sub)
    };

    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `src_tex` is a valid COM texture.
    unsafe { src_tex.GetDesc(&mut src_desc) };
    if src_desc.Format != DXGI_FORMAT_NV12
        || width == 0
        || height == 0
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || src_desc.Width < width
        || src_desc.Height < height
    {
        return Ok(false);
    }

    let staging = ensure_staging_texture(d3d, cache, &src_desc)?;

    // SAFETY: maps the single-layer staging texture, checks the pointer and `RowPitch >= width`,
    // then reads the Y/UV slices directly at the aligned stride and Unmaps immediately.
    unsafe {
        let dst_res: ID3D11Resource = staging.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting staging to ID3D11Resource failed: {err}"
            ))
        })?;
        let src_res: ID3D11Resource = src_tex.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting src_tex to ID3D11Resource failed: {err}"
            ))
        })?;
        d3d.context
            .CopySubresourceRegion(&dst_res, 0, 0, 0, 0, &src_res, subresource, None);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        d3d.context
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|err| {
                AppError::Media(format!("Failed to map the decode staging texture: {err}"))
            })?;
        let row_pitch = mapped.RowPitch as usize;
        let width_usize = width as usize;
        if mapped.pData.is_null() || row_pitch < width_usize {
            d3d.context.Unmap(&dst_res, 0);
            return Err(AppError::Media(format!(
                "Invalid D3D11VA decode staging mapping: null={}, row_pitch={row_pitch}, min={width_usize}",
                mapped.pData.is_null()
            )));
        }

        let nv12_layout =
            crate::color::Nv12Layout::with_strides(width, height, mapped.RowPitch, mapped.RowPitch);
        let convert_res = match nv12_layout {
            Ok(layout) => {
                let base = mapped.pData.cast::<u8>();
                let y_plane = std::slice::from_raw_parts(base, layout.y_len);
                let uv_base = base.add((src_desc.Height as usize) * row_pitch);
                let uv_plane = std::slice::from_raw_parts(uv_base, layout.uv_len);
                crate::color::nv12_planes_to_bgra_into_with_scratch(
                    y_plane,
                    uv_plane,
                    layout,
                    crate::color::ColorSpace::Bt709Limited,
                    bgra_stride,
                    uv_scratch,
                    dst_bgra,
                )
            }
            Err(err) => Err(err),
        };
        d3d.context.Unmap(&dst_res, 0);
        convert_res?;
    }
    Ok(true)
}

/// Copies an `NV12` / `P010` / `AYUV` `ID3D11Texture2D` subresource output by D3D11VA decoding into
/// the cached staging texture and reads it back into `dst_bytes`,
/// strictly checking the pixel format, surface size, mapped pointer and row stride.
pub fn copy_dxgi_surface_to_scratch(
    d3d: &MfD3d11Context,
    cache: &mut StagingTextureCache,
    dxgi_buf: &IMFDXGIBuffer,
    width: u32,
    height: u32,
    dst_bytes: &mut Vec<u8>,
) -> Result<DecodedSurfaceLayout, AppError> {
    let mut raw_tex: *mut c_void = ptr::null_mut();
    // SAFETY: queries the underlying texture by `ID3D11Texture2D::IID` and builds an owned handle.
    let (src_tex, subresource) = unsafe {
        dxgi_buf
            .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
            .map_err(|err| AppError::Media(format!("IMFDXGIBuffer::GetResource failed: {err}")))?;
        let tex = ID3D11Texture2D::from_raw(raw_tex);
        let sub = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
        (tex, sub)
    };

    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `src_tex` is a valid COM texture.
    unsafe { src_tex.GetDesc(&mut src_desc) };
    if width == 0 || height == 0 || src_desc.Width < width || src_desc.Height < height {
        return Err(AppError::Media(format!(
            "The D3D11VA decode texture size ({}x{}) is incompatible with the target output ({width}x{height})",
            src_desc.Width, src_desc.Height
        )));
    }
    let (row_bytes, is_semiplanar, layout_kind) = match src_desc.Format {
        DXGI_FORMAT_NV12 => (
            width as usize,
            true,
            DecodedSurfaceLayout::Nv12 {
                stride_bytes: width,
            },
        ),
        DXGI_FORMAT_P010 => {
            let stride = width
                .checked_mul(2)
                .ok_or_else(|| AppError::Media("P010 row byte width overflowed".to_owned()))?;
            (
                stride as usize,
                true,
                DecodedSurfaceLayout::P010 {
                    stride_bytes: stride,
                },
            )
        }
        DXGI_FORMAT_AYUV => {
            let stride = width
                .checked_mul(4)
                .ok_or_else(|| AppError::Media("AYUV row byte width overflowed".to_owned()))?;
            (
                stride as usize,
                false,
                DecodedSurfaceLayout::Ayuv {
                    stride_bytes: stride,
                },
            )
        }
        other => {
            return Err(AppError::Media(format!(
                "The D3D11VA decode output format {other:?} is not a supported NV12 / P010 / AYUV"
            )));
        }
    };

    let staging = ensure_staging_texture(d3d, cache, &src_desc)?;

    // SAFETY: copies the given subresource into the single-layer staging texture and maps it for
    // readback, unmapping immediately after strictly checking the pointer and row stride.
    unsafe {
        let dst_res: ID3D11Resource = staging.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting staging to ID3D11Resource failed: {err}"
            ))
        })?;
        let src_res: ID3D11Resource = src_tex.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting src_tex to ID3D11Resource failed: {err}"
            ))
        })?;
        d3d.context
            .CopySubresourceRegion(&dst_res, 0, 0, 0, 0, &src_res, subresource, None);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        d3d.context
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|err| {
                AppError::Media(format!("Failed to map the decode staging texture: {err}"))
            })?;
        let row_pitch = mapped.RowPitch as usize;
        if mapped.pData.is_null() || row_pitch < row_bytes {
            d3d.context.Unmap(&dst_res, 0);
            return Err(AppError::Media(format!(
                "Invalid D3D11VA decode staging mapping: null={}, row_pitch={row_pitch}, min={row_bytes}",
                mapped.pData.is_null()
            )));
        }
        if is_semiplanar {
            copy_semiplanar_strided(
                mapped.pData.cast::<u8>(),
                row_pitch,
                src_desc.Height as usize,
                row_bytes,
                height as usize,
                dst_bytes,
            );
        } else {
            copy_packed_rows_strided(
                mapped.pData.cast::<u8>(),
                row_pitch,
                row_bytes,
                height as usize,
                dst_bytes,
            );
        }
        d3d.context.Unmap(&dst_res, 0);
    }
    Ok(layout_kind)
}

/// Compactly copies semi-planar NV12 / P010 with row stride and coding-aligned height (such as 1088
/// aligned for 1080) into the target slice,
/// fully removing the blurry green edges on the right and bottom.
///
/// # Safety
/// The caller must ensure `src_base` is non-null and the readable memory covers at least
/// `src_stride * (src_coded_height + height / 2)` bytes.
pub(crate) unsafe fn copy_semiplanar_strided(
    src_base: *const u8,
    src_stride: usize,
    src_coded_height: usize,
    row_bytes: usize,
    height: usize,
    dst_bytes: &mut Vec<u8>,
) {
    let y_len = row_bytes * height;
    let uv_rows = height / 2;
    let total = y_len + row_bytes * uv_rows;
    dst_bytes.resize(total, 0);
    let (dst_y, dst_uv) = dst_bytes.split_at_mut(y_len);

    // SAFETY: the caller has checked that `src_base` is non-null and the underlying planes cover
    // `src_stride * (src_coded_height + uv_rows)`.
    unsafe {
        for row in 0..height {
            ptr::copy_nonoverlapping(
                src_base.add(row * src_stride),
                dst_y.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
        let uv_base = src_base.add(src_coded_height * src_stride);
        for row in 0..uv_rows {
            ptr::copy_nonoverlapping(
                uv_base.add(row * src_stride),
                dst_uv.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
    }
}

/// Compactly copies single-plane packed pixels (such as `AYUV`) into the target slice by the valid
/// row width.
///
/// # Safety
/// The caller must ensure `src_base` is non-null and the readable memory covers at least
/// `(height - 1) * src_stride + row_bytes` bytes.
pub(crate) unsafe fn copy_packed_rows_strided(
    src_base: *const u8,
    src_stride: usize,
    row_bytes: usize,
    height: usize,
    dst_bytes: &mut Vec<u8>,
) {
    let total = row_bytes * height;
    dst_bytes.resize(total, 0);
    // SAFETY: the caller has checked that `src_base` is non-null, along with the valid stride and
    // bounds.
    unsafe {
        for row in 0..height {
            ptr::copy_nonoverlapping(
                src_base.add(row * src_stride),
                dst_bytes.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
    }
}

/// Compactly copies three-plane I420 / IYUV (Y + U + V) with row stride and coding-aligned height
/// into the target slice,
/// ensuring compatible decoding with correct green edge removal when virtual machines/no
/// D3D11VA/old drivers only output IYUV.
///
/// # Safety
/// The caller must ensure `src_base` is non-null and the readable memory covers at least
/// `src_stride * src_coded_height + (src_stride / 2) * (src_coded_height / 2) * 2` bytes.
pub(crate) unsafe fn copy_i420_planar_strided(
    src_base: *const u8,
    src_stride: usize,
    src_coded_height: usize,
    row_bytes: usize,
    height: usize,
    dst_bytes: &mut Vec<u8>,
) {
    let y_len = row_bytes * height;
    let uv_row_bytes = row_bytes / 2;
    let uv_rows = height / 2;
    let uv_plane_len = uv_row_bytes * uv_rows;
    let src_uv_stride = src_stride / 2;
    let src_coded_uv_rows = src_coded_height / 2;
    let total = y_len + uv_plane_len * 2;
    dst_bytes.resize(total, 0);

    let (dst_y, dst_rest) = dst_bytes.split_at_mut(y_len);
    let (dst_u, dst_v) = dst_rest.split_at_mut(uv_plane_len);

    // SAFETY: the caller has checked that `src_base` is non-null and the total memory of the three
    // planes covers every valid Y/U/V row.
    unsafe {
        for row in 0..height {
            ptr::copy_nonoverlapping(
                src_base.add(row * src_stride),
                dst_y.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
        let u_base = src_base.add(src_coded_height * src_stride);
        for row in 0..uv_rows {
            ptr::copy_nonoverlapping(
                u_base.add(row * src_uv_stride),
                dst_u.as_mut_ptr().add(row * uv_row_bytes),
                uv_row_bytes,
            );
        }
        let v_base = u_base.add(src_coded_uv_rows * src_uv_stride);
        for row in 0..uv_rows {
            ptr::copy_nonoverlapping(
                v_base.add(row * src_uv_stride),
                dst_v.as_mut_ptr().add(row * uv_row_bytes),
                uv_row_bytes,
            );
        }
    }
}
