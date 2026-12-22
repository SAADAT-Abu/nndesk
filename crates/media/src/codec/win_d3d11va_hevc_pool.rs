//! Helper submodule of `WinD3d11vaHevcDecoder` for underlying D3D11 video device creation, real
//! hardware Profile/Config probing,
//! the 128-aligned decode surface pool and DXVA Short Slice buffer submission.
//!
//! @author kongweiguang

use std::{ptr, sync::OnceLock, time::Duration};

use nndesk_application::AppError;
use tracing::info;
use windows::{
    Win32::{
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_BIND_DECODER, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, D3D11_SDK_VERSION, D3D11_TEX2D_VDOV,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
                D3D11_VDOV_DIMENSION_TEXTURE2D, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
                D3D11_VIDEO_DECODER_BUFFER_DESC,
                D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
                D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS,
                D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, D3D11_VIDEO_DECODER_BUFFER_TYPE,
                D3D11_VIDEO_DECODER_CONFIG, D3D11_VIDEO_DECODER_DESC,
                D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC, D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0,
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
                ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDecoder,
                ID3D11VideoDecoderOutputView, ID3D11VideoDevice,
            },
            Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC},
        },
        Media::MediaFoundation::DXVA2_NoEncrypt,
    },
    core::{GUID, HRESULT, Interface},
};

use crate::codec::{
    win_hevc_dxva::{
        DxvaQmatrixHevc, DxvaSliceHevcShort, dxva_struct_bytes, pack_dxva_hevc_bitstream_and_slices,
    },
    win_hevc_syntax::HevcSps,
    win_mf_d3d::select_best_hardware_dxgi_adapter,
};

/// Standard GUID of `DXVA_ModeHEVC_VLD_Main_444` (`{4008018f-f537-4b36-98cf-61af8a2c1a33}`).
pub const PROFILE_HEVC_VLD_MAIN_444: GUID = GUID::from_u128(0x4008018f_f537_4b36_98cf_61af8a2c1a33);

const HR_E_PENDING: HRESULT = HRESULT(0x8000_000Au32 as i32);
const HR_DXGI_WAS_STILL_DRAWING: HRESULT = HRESULT(0x887A_000Au32 as i32);

pub(crate) type D3dResult<T> = Result<T, (AppError, Option<HRESULT>)>;

/// Wraps Windows COM/D3D errors as `(AppError, Some(HRESULT))` for device-lost decisions.
pub(crate) fn d3d_err(ctx: &str, err: windows::core::Error) -> (AppError, Option<HRESULT>) {
    (AppError::Media(format!("{ctx}: {err}")), Some(err.code()))
}

/// Returns whether an `HRESULT` is a GPU device lost/reset state recoverable by rebuilding the
/// D3D11 device.
pub const fn is_dxgi_device_lost_hresult(hr: HRESULT) -> bool {
    matches!(
        hr.0 as u32,
        0x887A_0005 | 0x887A_0006 | 0x887A_0007 | 0x887A_0020
    )
}

/// Snapshot of the real D3D11VA HEVC hardware decode support of the local default GPU.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct D3d11vaHevcProbe {
    pub main_nv12: bool,
    pub main_444_ayuv: bool,
}

/// Process-wide cached check of the `HEVC_VLD_MAIN (NV12)` and `HEVC_VLD_Main_444 (AYUV)` hardware
/// decode capability of `ID3D11VideoDevice`.
pub fn probe_d3d11va_hevc_support() -> D3d11vaHevcProbe {
    static PROBE: OnceLock<D3d11vaHevcProbe> = OnceLock::new();
    *PROBE.get_or_init(|| {
        let Ok((_dev, _ctx, vdev, _vctx)) = create_protected_video_device() else {
            return D3d11vaHevcProbe::default();
        };
        let main_nv12 = check_decoder_profile_and_config(
            &vdev,
            D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
            DXGI_FORMAT_NV12,
            1920,
            1080,
        )
        .is_ok();
        let main_444_ayuv = check_decoder_profile_and_config(
            &vdev,
            PROFILE_HEVC_VLD_MAIN_444,
            DXGI_FORMAT_AYUV,
            1920,
            1080,
        )
        .is_ok();
        D3d11vaHevcProbe {
            main_nv12,
            main_444_ayuv,
        }
    })
}

pub(crate) struct DecoderSurfacePool {
    pub key: (u32, u32, usize, u8),
    pub aligned_width: u32,
    pub aligned_height: u32,
    pub decoder: ID3D11VideoDecoder,
    pub texture: ID3D11Texture2D,
    pub views: Vec<ID3D11VideoDecoderOutputView>,
    pub next_cursor: usize,
}

impl DecoderSurfacePool {
    /// Creates the 128-aligned decode texture array and output views by SPS coded size, DPB depth
    /// and chroma format.
    pub fn create(
        device: &ID3D11Device,
        vdev: &ID3D11VideoDevice,
        sps: &HevcSps,
        count: usize,
        key: (u32, u32, usize, u8),
    ) -> D3dResult<Self> {
        let (profile, format, label) = if sps.chroma_format_idc == 3 {
            (
                PROFILE_HEVC_VLD_MAIN_444,
                DXGI_FORMAT_AYUV,
                "HEVC Main 4:4:4 AYUV",
            )
        } else {
            (
                D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
                DXGI_FORMAT_NV12,
                "HEVC Main NV12",
            )
        };
        let (desc, config) = check_decoder_profile_and_config(
            vdev,
            profile,
            format,
            sps.coded_width,
            sps.coded_height,
        )?;
        let (aligned_w, aligned_h) = (
            (sps.coded_width + 127) & !127,
            (sps.coded_height + 127) & !127,
        );
        // SAFETY: creates a 128-aligned `D3D11_BIND_DECODER` texture array and per-slice output
        // views per the DXVA HEVC spec.
        unsafe {
            let decoder = vdev
                .CreateVideoDecoder(&desc, &config)
                .map_err(|e| d3d_err("CreateVideoDecoder", e))?;
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: aligned_w,
                Height: aligned_h,
                MipLevels: 1,
                ArraySize: count as u32,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_DECODER.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture = None;
            device
                .CreateTexture2D(&tex_desc, None, Some(&mut texture))
                .map_err(|e| d3d_err("Create the decode surface pool", e))?;
            let texture = texture.ok_or_else(|| {
                (
                    AppError::Media("The decode texture is empty".to_owned()),
                    None,
                )
            })?;
            let tex_res: ID3D11Resource = texture
                .cast()
                .map_err(|e| d3d_err("Convert the decode texture to Resource", e))?;
            let mut views = Vec::with_capacity(count);
            for slice in 0..count as u32 {
                let vd = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
                    DecodeProfile: profile,
                    ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VDOV { ArraySlice: slice },
                    },
                };
                let mut view = None;
                vdev.CreateVideoDecoderOutputView(&tex_res, &vd, Some(&mut view))
                    .map_err(|e| d3d_err("CreateVideoDecoderOutputView", e))?;
                views.push(
                    view.ok_or_else(|| (AppError::Media("The VDOV is empty".to_owned()), None))?,
                );
            }
            info!(
                "D3D11VA {label} 就绪：{}x{}（对齐 {aligned_w}x{aligned_h} x {count} 槽）",
                sps.display_width, sps.display_height
            );
            Ok(Self {
                key,
                aligned_width: aligned_w,
                aligned_height: aligned_h,
                decoder,
                texture,
                views,
                next_cursor: 0,
            })
        }
    }
}

/// Creates a hardware device with `VIDEO_SUPPORT` and
/// `ID3D11Multithread::SetMultithreadProtected(true)` on.
/// Skips software rasterizers and virtual display adapters through
/// `select_best_hardware_dxgi_adapter(None)`, avoiding picking a non-GPU adapter in
/// multi-virtual-display environments.
pub(crate) fn create_protected_video_device() -> Result<
    (
        ID3D11Device,
        ID3D11DeviceContext,
        ID3D11VideoDevice,
        ID3D11VideoContext,
    ),
    AppError,
> {
    let adapter = select_best_hardware_dxgi_adapter(None)?;
    let (mut device, mut context) = (None, None);
    // SAFETY: creates a video-accelerated D3D11 device on a real hardware GPU with virtual/software
    // adapters filtered out, enabling multithread lock protection.
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| AppError::Media(format!("D3D11CreateDevice(VIDEO_SUPPORT) failed: {e}")))?;
        let device =
            device.ok_or_else(|| AppError::Media("The D3D11Device is empty".to_owned()))?;
        let context =
            context.ok_or_else(|| AppError::Media("The D3D11DeviceContext is empty".to_owned()))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let vdev = device
            .cast::<ID3D11VideoDevice>()
            .map_err(|e| AppError::Media(format!("ID3D11VideoDevice is not supported: {e}")))?;
        let vctx = context
            .cast::<ID3D11VideoContext>()
            .map_err(|e| AppError::Media(format!("ID3D11VideoContext is not supported: {e}")))?;
        Ok((device, context, vdev, vctx))
    }
}

/// Really checks whether `ID3D11VideoDevice` supports the given decode Profile and output format
/// with at least 1 `ConfigBitstreamRaw == 1` config.
pub fn check_decoder_profile_and_config(
    vdev: &ID3D11VideoDevice,
    profile: GUID,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
) -> D3dResult<(D3D11_VIDEO_DECODER_DESC, D3D11_VIDEO_DECODER_CONFIG)> {
    // SAFETY: enumerates decode Profiles read-only, checks the boolean true value
    // `CheckVideoDecoderFormat` returns and retrieves the Short Slice config.
    unsafe {
        let has_profile = (0..vdev.GetVideoDecoderProfileCount())
            .any(|i| vdev.GetVideoDecoderProfile(i).is_ok_and(|g| g == profile));
        let fmt_ok = has_profile
            && vdev
                .CheckVideoDecoderFormat(&profile, format)
                .is_ok_and(|b| b.as_bool());
        if !fmt_ok {
            return Err((
                AppError::Media(format!(
                    "The graphics card does not support decoding profile {profile:?} / format {format:?}"
                )),
                None,
            ));
        }
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: profile,
            SampleWidth: width,
            SampleHeight: height,
            OutputFormat: format,
        };
        let count = vdev
            .GetVideoDecoderConfigCount(&desc)
            .map_err(|e| d3d_err("GetVideoDecoderConfigCount", e))?;
        let mut best = None;
        for idx in 0..count {
            let mut cfg = D3D11_VIDEO_DECODER_CONFIG::default();
            if vdev.GetVideoDecoderConfig(&desc, idx, &mut cfg).is_err()
                || cfg.ConfigBitstreamRaw != 1
            {
                continue;
            }
            let plain = cfg.guidConfigBitstreamEncryption == DXVA2_NoEncrypt;
            if best.is_none() || plain {
                best = Some(cfg);
                if plain {
                    break;
                }
            }
        }
        best.map(|cfg| (desc, cfg)).ok_or_else(|| {
            (
                AppError::Media(format!(
                    "The graphics card has no {width}x{height} Short-Slice decode config"
                )),
                None,
            )
        })
    }
}

/// Submits a single frame's DXVA picture parameters, optional quantization matrix, 128B-aligned
/// bitstream and Short Slice control table to `ID3D11VideoContext`.
pub(crate) fn submit_dxva_frame_buffers(
    vctx: &ID3D11VideoContext,
    pool: &DecoderSurfacePool,
    surface_idx: usize,
    pic_params_bytes: &[u8],
    qmatrix: Option<&DxvaQmatrixHevc>,
    slices: &[&[u8]],
) -> D3dResult<()> {
    // SAFETY: pairs `DecoderBeginFrame` / `DecoderEndFrame` and every `GetDecoderBuffer` /
    // `ReleaseDecoderBuffer`.
    unsafe {
        let mut tries = 0u32;
        loop {
            match vctx.DecoderBeginFrame(&pool.decoder, &pool.views[surface_idx], 0, None) {
                Ok(()) => break,
                Err(e)
                    if matches!(e.code(), HR_E_PENDING | HR_DXGI_WAS_STILL_DRAWING)
                        && tries < 200 =>
                {
                    tries += 1;
                    std::thread::sleep(Duration::from_micros(500));
                }
                Err(e) => return Err(d3d_err("DecoderBeginFrame", e)),
            }
        }
        let submit_res = upload_all_buffers(vctx, pool, pic_params_bytes, qmatrix, slices);
        let end_res = vctx.DecoderEndFrame(&pool.decoder);
        submit_res?;
        end_res.map_err(|e| d3d_err("DecoderEndFrame", e))
    }
}

/// Within the `DecoderBeginFrame` scope it uploads the picture parameters, optional quantization
/// matrix, 128B-aligned bitstream and short slice control block in turn.
unsafe fn upload_all_buffers(
    vctx: &ID3D11VideoContext,
    pool: &DecoderSurfacePool,
    pic_params_bytes: &[u8],
    qmatrix: Option<&DxvaQmatrixHevc>,
    slices: &[&[u8]],
) -> D3dResult<()> {
    // SAFETY: the caller is already inside the `DecoderBeginFrame` scope, and every mapped pointer
    // has its capacity checked before copying and is released immediately.
    unsafe {
        let mut descs = Vec::with_capacity(4);
        descs.push(upload_single_buffer(
            vctx,
            &pool.decoder,
            D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS,
            pic_params_bytes,
        )?);
        if let Some(qm) = qmatrix {
            descs.push(upload_single_buffer(
                vctx,
                &pool.decoder,
                D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
                dxva_struct_bytes(qm),
            )?);
        }
        let (mut bs_cap, mut bs_ptr) = (0u32, ptr::null_mut());
        vctx.GetDecoderBuffer(
            &pool.decoder,
            D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
            &mut bs_cap,
            &mut bs_ptr,
        )
        .map_err(|e| d3d_err("GetDecoderBuffer(Bitstream)", e))?;
        if bs_ptr.is_null() || bs_cap == 0 {
            let _ = vctx.ReleaseDecoderBuffer(&pool.decoder, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM);
            return Err((
                AppError::Media("The driver returned an empty bitstream buffer".to_owned()),
                None,
            ));
        }
        let dst = std::slice::from_raw_parts_mut(bs_ptr.cast::<u8>(), bs_cap as usize);
        let packed = pack_dxva_hevc_bitstream_and_slices(slices, dst);
        let rel = vctx.ReleaseDecoderBuffer(&pool.decoder, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM);
        let (aligned_bytes, slice_ctls) = packed.map_err(|e| (e, None))?;
        rel.map_err(|e| d3d_err("ReleaseDecoderBuffer(Bitstream)", e))?;
        descs.push(D3D11_VIDEO_DECODER_BUFFER_DESC {
            BufferType: D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
            DataSize: aligned_bytes as u32,
            ..Default::default()
        });
        let ctl_bytes = std::slice::from_raw_parts(
            slice_ctls.as_ptr().cast::<u8>(),
            slice_ctls.len() * std::mem::size_of::<DxvaSliceHevcShort>(),
        );
        descs.push(upload_single_buffer(
            vctx,
            &pool.decoder,
            D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
            ctl_bytes,
        )?);
        vctx.SubmitDecoderBuffers(&pool.decoder, &descs)
            .map_err(|e| d3d_err("SubmitDecoderBuffers", e))
    }
}

/// Maps a single DXVA decode buffer, writes the byte slice and pairs `ReleaseDecoderBuffer`
/// immediately.
unsafe fn upload_single_buffer(
    vctx: &ID3D11VideoContext,
    decoder: &ID3D11VideoDecoder,
    kind: D3D11_VIDEO_DECODER_BUFFER_TYPE,
    bytes: &[u8],
) -> D3dResult<D3D11_VIDEO_DECODER_BUFFER_DESC> {
    // SAFETY: maps a single driver buffer and pairs `ReleaseDecoderBuffer`.
    unsafe {
        let (mut cap, mut raw) = (0u32, ptr::null_mut());
        vctx.GetDecoderBuffer(decoder, kind, &mut cap, &mut raw)
            .map_err(|e| d3d_err("GetDecoderBuffer", e))?;
        if raw.is_null() || (cap as usize) < bytes.len() {
            let _ = vctx.ReleaseDecoderBuffer(decoder, kind);
            return Err((
                AppError::Media(format!(
                    "The decode buffer {:?} capacity is insufficient: {cap} < {}",
                    kind.0,
                    bytes.len()
                )),
                None,
            ));
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), raw.cast::<u8>(), bytes.len());
        vctx.ReleaseDecoderBuffer(decoder, kind)
            .map_err(|e| d3d_err("ReleaseDecoderBuffer", e))?;
        Ok(D3D11_VIDEO_DECODER_BUFFER_DESC {
            BufferType: kind,
            DataSize: bytes.len() as u32,
            ..Default::default()
        })
    }
}

/// Lazily allocates or reuses on demand a single-layer 128-aligned CPU-readable `DXGI_FORMAT_NV12`
/// staging texture.
pub(crate) fn ensure_nv12_staging(
    device: &ID3D11Device,
    cache: &mut Option<(u32, u32, ID3D11Texture2D)>,
    aligned_w: u32,
    aligned_h: u32,
) -> D3dResult<ID3D11Texture2D> {
    if let Some((w, h, tex)) = cache.as_ref()
        && *w == aligned_w
        && *h == aligned_h
    {
        return Ok(tex.clone());
    }
    let stg_desc = D3D11_TEXTURE2D_DESC {
        Width: aligned_w,
        Height: aligned_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut stg = None;
    // SAFETY: creates a single-layer CPU-readable NV12 staging texture reused for decode readback.
    unsafe {
        device
            .CreateTexture2D(&stg_desc, None, Some(&mut stg))
            .map_err(|e| d3d_err("Create the NV12 staging", e))?;
    }
    let stg = stg.ok_or_else(|| {
        (
            AppError::Media("The NV12 staging is empty".to_owned()),
            None,
        )
    })?;
    *cache = Some((aligned_w, aligned_h, stg.clone()));
    Ok(stg)
}

/// Copies the latest valid reference frame content between slices of the same decode texture array
/// into the stand-in reference slot, preventing corruption from uninitialized VRAM.
pub(crate) fn copy_stand_in_texture_slices(
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    src_slice: u32,
    dst_slices: impl IntoIterator<Item = u32>,
) {
    if let Ok(tex_res) = texture.cast::<ID3D11Resource>() {
        for dst_slice in dst_slices {
            // SAFETY: a VRAM copy between different slices of the same decode texture array fills
            // the stand-in frame, preventing uninitialized corruption.
            unsafe {
                context
                    .CopySubresourceRegion(&tex_res, dst_slice, 0, 0, 0, &tex_res, src_slice, None);
            }
        }
    }
}
