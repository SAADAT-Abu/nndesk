//! Windows helper module for DXGI cross-GPU LUID texture bridging, the preferred
//! `IDXGIOutput5::DuplicateOutput1` handshake
//! and synthesizing an initial GDI desktop snapshot when the first frame hits `WAIT_TIMEOUT`.
//!
//! Design and physical constraints:
//! 1. strictly obeys the D3D11 physical adapter rule: when the capture adapter (such as a virtual
//!    display on the iGPU or an IddCx indirect display driver) and the hardware encoder adapter
//!    (such as dGPU NVENC)
//!    have different `AdapterLuid`s, feeding a raw capture-side `ID3D11Texture2D` straight into the
//!    encoder `ID3D11Device` is strictly forbidden (it would inevitably crash with `E_INVALIDARG`
//!    or go fully black);
//!    this module maps a persistent capture-side staging texture and passes it directly to the
//!    encode side's `UpdateSubresource`, uploading to the encode GPU's VRAM in one step with zero
//!    extra heap copies;
//! 2. if the first frame hits `DXGI_ERROR_WAIT_TIMEOUT` at the moment of startup, a display switch
//!    or an `AccessLost` rebuild, `still_cache` is initialized immediately from a GDI desktop
//!    snapshot (falling back to a neutral dark grey frame on the secure desktop),
//!    so a `RequestIdr` received at any still moment can produce an IDR keyframe with inline
//!    parameter sets in `0ms`.
//!
//! @author kongweiguang

use std::{mem::size_of, ptr};

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, DisplayInfo, PixelFormat},
};
use tracing::{debug, info, warn};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
            D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext,
            ID3D11Resource, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
            },
            IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutput6, IDXGIOutputDuplication,
        },
        Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HGDIOBJ, ReleaseDC, SRCCOPY,
            SelectObject,
        },
    },
    core::Interface,
};

use crate::{
    capture::{win_dxgi_enum::now_unix_micros, win_dxgi_hdr::is_hdr_tonemap_unavailable},
    frame_pool::FrameBufferPool,
};

/// Format list requested first when `IDXGIOutput6` (Win10 1703+) is available and the HDR shader is
/// usable (exactly matching Microsoft's official sample and RustDesk #16033):
/// only the valid scanout formats `[R16G16B16A16_FLOAT, B8G8R8A8_UNORM]` are passed, avoiding
/// `_SRGB` triggering `E_INVALIDARG` fallbacks on some drivers;
/// HDR / WCG desktops return linear scRGB `R16G16B16A16_FLOAT` for GPU normalization, while
/// ordinary SDR desktops still return BGRA8 directly with zero extra overhead.
const PREFERRED_HDR_DUPLICATION_FORMATS: [DXGI_FORMAT; 2] =
    [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];

/// Plain BGRA8 desktop duplication fallback format list (for when HDR normalization is unavailable
/// or degraded after a failure).
const PREFERRED_BGRA_DUPLICATION_FORMATS: [DXGI_FORMAT; 2] =
    [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB];

/// Desktop duplication handshake failure details: keeps the underlying `HRESULT` so the upper layer
/// can tell transient dark screens/desktop switches from unrecoverable errors.
pub(crate) struct DxgiDuplicateFailure {
    pub(crate) error: AppError,
    pub(crate) hresult: Option<i32>,
}

/// Prefers requesting `[R16G16B16A16_FLOAT, B8G8R8A8_UNORM]` through
/// `IDXGIOutput5::DuplicateOutput1`
/// (FP16 is enabled only when the system supports `IDXGIOutput6` and process-wide HDR normalization
/// is available, so HDR can later be told precisely from WCG);
/// on failure or no support it falls back smoothly to plain BGRA8 `DuplicateOutput1` and the
/// standard `IDXGIOutput1::DuplicateOutput`.
pub(crate) unsafe fn duplicate_output_prefer_v5(
    output: &IDXGIOutput,
    device: &ID3D11Device,
) -> Result<IDXGIOutputDuplication, DxgiDuplicateFailure> {
    if !is_hdr_tonemap_unavailable()
        && output.cast::<IDXGIOutput6>().is_ok()
        && let Ok(output5) = output.cast::<IDXGIOutput5>()
    {
        // SAFETY: `device` is valid, and the format slice passed contains FP16 and BGRA8; SDR
        // desktops negotiate BGRA8 automatically, while HDR/WCG return FP16.
        match unsafe { output5.DuplicateOutput1(device, 0, &PREFERRED_HDR_DUPLICATION_FORMATS) } {
            Ok(dup) => {
                info!("已通过 IDXGIOutput5::DuplicateOutput1(FP16/BGRA8) 建立桌面复制会话");
                return Ok(dup);
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "HDR DuplicateOutput1(FP16) 握手失败，自动回退纯 BGRA8 桌面复制"
                );
            }
        }
    }
    // SAFETY: follows the same `output` / `device` validity preconditions as the caller.
    unsafe { duplicate_output_bgra_only(output, device) }
}

/// Sets up a desktop duplication session requesting only the BGRA8 format (preferring
/// `DuplicateOutput1`, falling back to `IDXGIOutput1::DuplicateOutput` when unsupported),
/// reused when HDR normalization is unavailable or degraded at runtime.
pub(crate) unsafe fn duplicate_output_bgra_only(
    output: &IDXGIOutput,
    device: &ID3D11Device,
) -> Result<IDXGIOutputDuplication, DxgiDuplicateFailure> {
    if let Ok(output5) = output.cast::<IDXGIOutput5>() {
        // SAFETY: `device` is valid, and requesting only BGRA8 matches the legacy behaviour.
        if let Ok(dup) =
            unsafe { output5.DuplicateOutput1(device, 0, &PREFERRED_BGRA_DUPLICATION_FORMATS) }
        {
            debug!("已通过 IDXGIOutput5::DuplicateOutput1(BGRA8) 建立桌面复制会话");
            return Ok(dup);
        }
    }
    let output1: IDXGIOutput1 = output.cast().map_err(|err| DxgiDuplicateFailure {
        hresult: Some(err.code().0),
        error: AppError::Media(format!("Querying IDXGIOutput1 failed: {err}")),
    })?;
    // SAFETY: falls back to the standard DXGI 1.2 `DuplicateOutput`.
    unsafe {
        output1
            .DuplicateOutput(device)
            .map_err(|err| DxgiDuplicateFailure {
                hresult: Some(err.code().0),
                error: AppError::Media(format!("DuplicateOutput failed: {err}")),
            })
    }
}

/// VRAM upload bridge cache across physical GPU adapters (different `AdapterLuid`s):
/// maintains a persistent `D3D11_USAGE_DEFAULT` texture dedicated to the encode-side
/// `ID3D11Device`, preventing black screens or crashes from passing raw textures across devices.
pub(crate) struct CrossAdapterTextureBridge {
    textures: super::win_dxgi_gpu::GpuCopyTextureCache,
}

#[cfg(test)]
#[path = "../../tests/unit/bridge_ring.rs"]
mod bridge_tests;

impl CrossAdapterTextureBridge {
    /// Shares the four-slot cache with the same-card path, so the previous frame still referenced
    /// by async encoding and the still frame cache is not overwritten.
    pub(crate) fn new() -> Self {
        Self {
            textures: super::win_dxgi_gpu::GpuCopyTextureCache::new(),
        }
    }

    /// When the device is unbound every slot and the cursor are cleared together.
    pub(crate) fn reset(&mut self) {
        self.textures.reset();
    }

    /// Maps the capture-side GPU `desktop_tex` read-only to the CPU through the persistent
    /// capture-side `staging_tex`,
    /// then DMA-uploads it directly with `UpdateSubresource` into a GPU default texture owned by
    /// `encoder_device` and returns it.
    pub(crate) fn transfer_via_staging(
        &mut self,
        capture_ctx: &ID3D11DeviceContext,
        desktop_tex: &ID3D11Texture2D,
        staging_tex: &ID3D11Texture2D,
        src_desc: &D3D11_TEXTURE2D_DESC,
        encoder_device: &ID3D11Device,
    ) -> Result<ID3D11Texture2D, AppError> {
        let enc_tex = self.ensure_encoder_texture(encoder_device, src_desc)?;
        let min_row_bytes = (src_desc.Width as usize) * 4;

        // SAFETY:
        // 1. `desktop_tex` and `staging_tex` both belong to the capturer's `ID3D11Device`, so an
        //    in-device `CopyResource` + `Map` runs;
        // 2. `enc_tex` belongs to `encoder_device`, and `UpdateSubresource` is called through
        //    `encoder_device`'s ImmediateContext
        //    to upload safely across adapters from the locked system memory pointer, unmapping the
        //    capture-side staging texture immediately afterwards.
        unsafe {
            let staging_res: ID3D11Resource = staging_tex.cast().map_err(|err| {
                AppError::Media(format!(
                    "Converting staging to ID3D11Resource failed: {err}"
                ))
            })?;
            let desktop_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
                AppError::Media(format!(
                    "Converting desktop_tex to ID3D11Resource failed: {err}"
                ))
            })?;
            let enc_dst_res: ID3D11Resource = enc_tex.cast().map_err(|err| {
                AppError::Media(format!(
                    "Converting the cross-adapter target texture to ID3D11Resource failed: {err}"
                ))
            })?;

            capture_ctx.CopyResource(&staging_res, &desktop_res);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            capture_ctx
                .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|err| {
                    AppError::Media(format!(
                        "Mapping the cross-adapter capture staging texture failed: {err}"
                    ))
                })?;

            if mapped.pData.is_null() || (mapped.RowPitch as usize) < min_row_bytes {
                capture_ctx.Unmap(&staging_res, 0);
                return Err(AppError::Media(format!(
                    "Abnormal cross-adapter staging mapping stride: null={}, pitch={}, min={min_row_bytes}",
                    mapped.pData.is_null(),
                    mapped.RowPitch
                )));
            }

            let enc_ctx = match encoder_device.GetImmediateContext() {
                Ok(ctx) => ctx,
                Err(err) => {
                    capture_ctx.Unmap(&staging_res, 0);
                    return Err(AppError::Media(format!(
                        "Failed to get the encoding device ImmediateContext: {err}"
                    )));
                }
            };
            enc_ctx.UpdateSubresource(&enc_dst_res, 0, None, mapped.pData, mapped.RowPitch, 0);
            capture_ctx.Unmap(&staging_res, 0);
        }

        Ok(enc_tex)
    }

    /// Uploads already rotated CPU BGRA bytes directly to the encode-side four-slot ring, avoiding
    /// falling back to a single shared texture or a second readback.
    pub(crate) fn upload_rotated_bgra(
        &mut self,
        encoder_device: &ID3D11Device,
        desc: &D3D11_TEXTURE2D_DESC,
        data: &[u8],
        src_stride: u32,
    ) -> Result<ID3D11Texture2D, AppError> {
        // SAFETY: the caller guarantees the encode device is valid, and the immediate context is
        // used only for this synchronous upload.
        let encoder_context = unsafe { encoder_device.GetImmediateContext() }.map_err(|err| {
            AppError::Media(format!(
                "Failed to get the encoding device CPU upload context: {err}"
            ))
        })?;
        self.textures
            .upload_bgra(encoder_device, &encoder_context, desc, data, src_stride)
    }

    /// The encode side only receives single-layer textures, without inheriting the capture device's
    /// shared flags; device or format changes are invalidated uniformly by the ring pool.
    fn ensure_encoder_texture(
        &mut self,
        encoder_device: &ID3D11Device,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        let dst_desc = D3D11_TEXTURE2D_DESC {
            Width: src_desc.Width,
            Height: src_desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: src_desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        self.textures.ensure(encoder_device, &dst_desc)
    }
}

/// Grabs an initial BGRA8 snapshot of the target display's current desktop (to write into the still
/// frame cache immediately when the first frame hits `DXGI_ERROR_WAIT_TIMEOUT`):
/// prefers reading the real still desktop image through GDI `BitBlt`; in contexts where GDI cannot
/// be accessed, such as the secure desktop, a same-resolution dark grey fallback frame is
/// generated.
pub(crate) fn capture_gdi_desktop_snapshot_bgra(
    info: &DisplayInfo,
    pool: &FrameBufferPool,
) -> CapturedFrame {
    let width = (info.width & !1).max(2);
    let height = (info.height & !1).max(2);
    let row_bytes = (width as usize) * 4;
    let total_bytes = row_bytes * (height as usize);
    let mut pooled = pool.acquire_sized(total_bytes);
    let dst = pooled.as_vec_mut();

    let copied = try_bitblt_desktop_rect(info.x, info.y, width, height, dst);
    if !copied {
        for px in dst.as_chunks_mut::<4>().0 {
            *px = [24, 26, 30, 255];
        }
    }

    CapturedFrame {
        display_id: info.id,
        width,
        height,
        stride: row_bytes as u32,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: now_unix_micros(),
        dirty_rects: Vec::new(),
        data: pooled.into_vec(),
        cursor: None,
    }
}

/// Uploads an in-memory BGRA8 `CapturedFrame` in one go as a default VRAM texture on the target
/// `ID3D11Device`.
pub(crate) fn upload_bgra_frame_to_d3d11_texture(
    device: &ID3D11Device,
    frame: &CapturedFrame,
) -> Result<ID3D11Texture2D, AppError> {
    let min_bytes = (frame.stride as usize).saturating_mul(frame.height as usize);
    if frame.width == 0 || frame.height == 0 || frame.data.len() < min_bytes {
        return Err(AppError::Media(
            "The initial desktop snapshot frame size or byte length is insufficient".to_owned(),
        ));
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: frame.width,
        Height: frame.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: frame.data.as_ptr().cast(),
        SysMemPitch: frame.stride,
        SysMemSlicePitch: 0,
    };
    let mut created = None;
    // SAFETY: `frame.data` lives for the duration of the `CreateTexture2D` call and has
    // `>= stride * height` bytes.
    unsafe {
        device
            .CreateTexture2D(&desc, Some(&init), Some(&mut created))
            .map_err(|err| {
                AppError::Media(format!(
                    "Uploading the initial desktop snapshot to a D3D11 texture failed: {err}"
                ))
            })?;
    }
    created.ok_or_else(|| {
        AppError::Media("CreateTexture2D returned a null snapshot texture".to_owned())
    })
}

/// Persistent CPU-readable `D3D11_USAGE_STAGING` texture cache on the capture side.
pub(crate) struct StagingTextureCache {
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl StagingTextureCache {
    pub(crate) fn new() -> Self {
        Self {
            texture: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.texture = None;
        self.width = 0;
        self.height = 0;
        self.format = DXGI_FORMAT_UNKNOWN;
    }

    pub(crate) fn ensure(
        &mut self,
        device: &ID3D11Device,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        if let Some(existing) = &self.texture
            && self.width == desc.Width
            && self.height == desc.Height
            && self.format == desc.Format
        {
            return Ok(existing.clone());
        }
        let mut sdesc = *desc;
        sdesc.Usage = D3D11_USAGE_STAGING;
        sdesc.BindFlags = 0;
        sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        sdesc.MiscFlags = 0;
        sdesc.MipLevels = 1;
        sdesc.ArraySize = 1;
        let mut texture = None;
        // SAFETY: `device` is valid and the `sdesc` fields are legal.
        unsafe {
            device
                .CreateTexture2D(&sdesc, None, Some(&mut texture))
                .map_err(|err| {
                    AppError::Media(format!("Failed to create the DXGI staging texture: {err}"))
                })?;
        }
        let tex = texture.ok_or_else(|| {
            AppError::Media("CreateTexture2D returned a null staging texture".to_owned())
        })?;
        self.texture = Some(tex.clone());
        self.width = desc.Width;
        self.height = desc.Height;
        self.format = desc.Format;
        Ok(tex)
    }
}

/// Reads the capture-device-side `desktop_tex` back through a `staging` copy and map into a
/// `FrameBufferPool` pooled buffer, returning `(stride, bgra_vec)`.
pub(crate) unsafe fn readback_desktop_via_staging(
    context: &ID3D11DeviceContext,
    desktop_tex: &ID3D11Texture2D,
    staging: &ID3D11Texture2D,
    desc: &D3D11_TEXTURE2D_DESC,
    pool: &FrameBufferPool,
) -> Result<(u32, Vec<u8>), AppError> {
    // SAFETY: a same-device GPU -> staging copy, unmapped immediately after reading row by row.
    unsafe {
        let dst_res: ID3D11Resource = staging.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting staging to ID3D11Resource failed: {err}"
            ))
        })?;
        let src_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting desktop_tex to ID3D11Resource failed: {err}"
            ))
        })?;
        context.CopyResource(&dst_res, &src_res);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|err| AppError::Media(format!("Failed to map the staging texture: {err}")))?;

        let row_bytes = (desc.Width as usize) * 4;
        let total_bytes = row_bytes * (desc.Height as usize);
        let src_pitch = mapped.RowPitch as usize;
        let src_base = mapped.pData.cast::<u8>();
        if src_base.is_null() || src_pitch < row_bytes {
            context.Unmap(&dst_res, 0);
            return Err(AppError::Media(format!(
                "Invalid DXGI staging texture mapping: null={}, row_pitch={src_pitch}, min={row_bytes}",
                src_base.is_null()
            )));
        }
        let mut pooled = pool.acquire_sized(total_bytes);
        let dst_slice = pooled.as_vec_mut();
        if src_pitch == row_bytes {
            ptr::copy_nonoverlapping(src_base, dst_slice.as_mut_ptr(), total_bytes);
        } else {
            for row in 0..desc.Height as usize {
                ptr::copy_nonoverlapping(
                    src_base.add(row * src_pitch),
                    dst_slice.as_mut_ptr().add(row * row_bytes),
                    row_bytes,
                );
            }
        }
        context.Unmap(&dst_res, 0);
        Ok((row_bytes as u32, pooled.into_vec()))
    }
}

/// Copies `width x height` 32bpp top-down BGRA pixels from the virtual desktop at `(src_x, src_y)`
/// using Win32 GDI.
fn try_bitblt_desktop_rect(
    src_x: i32,
    src_y: i32,
    width: u32,
    height: u32,
    dst_bgra: &mut [u8],
) -> bool {
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if dst_bgra.len() < expected {
        return false;
    }

    // SAFETY: a standard GDI screen DC -> compatible memory DC -> top-down 32-bit DIBSection copy,
    // with every GDI handle released in pairs.
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return false;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return false;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut core::ffi::c_void = ptr::null_mut();
        let dib_res = CreateDIBSection(
            Some(screen_dc),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            None,
            0,
        );
        let Ok(dib) = dib_res else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return false;
        };
        if dib.is_invalid() || bits_ptr.is_null() {
            if !dib.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return false;
        }

        let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));
        let blt_ok = BitBlt(
            mem_dc,
            0,
            0,
            width as i32,
            height as i32,
            Some(screen_dc),
            src_x,
            src_y,
            SRCCOPY,
        )
        .is_ok();

        if blt_ok {
            ptr::copy_nonoverlapping(bits_ptr.cast::<u8>(), dst_bgra.as_mut_ptr(), expected);
            for px in dst_bgra[..expected].as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
        }

        let _ = SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        blt_ok
    }
}
