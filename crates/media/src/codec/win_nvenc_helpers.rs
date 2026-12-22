//! Native NVENC hardware encoder helper submodule for CPU upload texture creation, in-place
//! bitrate/frame rate hot reconfiguration and BGRA8 input bounds checks.
//!
//! @author kongweiguang

use nndesk_application::{AppError, ports::media::EncoderConfig};
use windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Texture2D,
    },
    Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
};

use crate::codec::{
    win_nvenc_config::{NvencSessionHandle, compute_rate_control_budget},
    win_nvenc_ffi::{NV_ENC_RECONFIGURE_PARAMS_VER, NV_ENC_SUCCESS, NvEncBuf, nvenc_err},
};

/// Creates a default BGRA8 texture on the owning NVIDIA D3D11 device for uploading CPU
/// `CapturedFrame`s with `UpdateSubresource`.
pub(crate) fn create_upload_bgra_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, AppError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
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
    let mut created = None;
    // SAFETY: creates a standard default BGRA8 texture on the owning NVIDIA device for
    // `UpdateSubresource`.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut created))
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to create the NVENC CPU upload texture: {err}"
                ))
            })?;
    }
    created.ok_or_else(|| {
        AppError::Media("Creating the upload texture returned a null handle".to_owned())
    })
}

/// Hot updates the NVENC bitrate and target frame rate in place at the same resolution/chroma/bit
/// depth (zero session rebuilds, zero D3D11 device changes).
pub(crate) fn reconfigure_nvenc_rate_control_in_place(
    handle: &NvencSessionHandle,
    enc_cfg: &mut NvEncBuf<3584>,
    init_params: &mut NvEncBuf<1808>,
    caps_custom_vbv: bool,
    cfg: &EncoderConfig,
) -> Result<(), AppError> {
    let (mean_bps, max_bps, vbv_bits) = compute_rate_control_budget(cfg);
    let fps = u32::from(cfg.target_fps.clamp(1, 240));
    enc_cfg.write_u32(60, mean_bps);
    enc_cfg.write_u32(64, max_bps);
    if caps_custom_vbv {
        enc_cfg.write_u32(68, vbv_bits);
        enc_cfg.write_u32(72, vbv_bits);
    }
    init_params.write_u32(52, fps);
    init_params.write_ptr(88, enc_cfg.as_ptr());

    let mut reconf = NvEncBuf::<1824>::with_version(NV_ENC_RECONFIGURE_PARAMS_VER);
    reconf.as_bytes_mut()[8..8 + 1808].copy_from_slice(init_params.as_bytes());
    reconf.update_bits_u32(1816, 0x3, 0x0);
    // SAFETY: hot updates the bitrate and frame rate parameters of the currently active NVENC
    // session; when the driver refuses, it sets resetEncoder+forceIDR and retries.
    let mut status =
        unsafe { (handle.api.reconfigure_encoder)(handle.session, reconf.as_mut_ptr()) };
    if status != NV_ENC_SUCCESS {
        reconf.update_bits_u32(1816, 0x3, 0x3);
        status = unsafe { (handle.api.reconfigure_encoder)(handle.session, reconf.as_mut_ptr()) };
    }
    if status != NV_ENC_SUCCESS {
        return Err(nvenc_err(
            handle.api,
            handle.session,
            "nvEncReconfigureEncoder",
            status,
        ));
    }
    Ok(())
}

/// Strictly checks the row stride and buffer byte length of the CPU BGRA8 input frame, preventing
/// out-of-bounds memory read UB in `UpdateSubresource`.
pub(crate) fn validate_bgra_input_bounds(
    w: u32,
    h: u32,
    stride: u32,
    bytes: &[u8],
) -> Result<(), AppError> {
    if w == 0 || h == 0 {
        return Err(AppError::Media(format!(
            "Invalid BGRA8 input frame size: {w}x{h}"
        )));
    }
    let row = (w as usize)
        .checked_mul(4)
        .ok_or_else(|| AppError::Media("Row bytes overflowed".to_owned()))?;
    let st = stride as usize;
    if st < row {
        return Err(AppError::Media(format!(
            "BGRA8 stride ({stride}) < minimum row width ({row})"
        )));
    }
    let req = (h as usize)
        .saturating_sub(1)
        .checked_mul(st)
        .and_then(|v| v.checked_add(row))
        .ok_or_else(|| AppError::Media("Total bytes overflowed".to_owned()))?;
    if bytes.len() < req {
        return Err(AppError::Media(format!(
            "BGRA8 buffer too short: actual={}, req={req}",
            bytes.len()
        )));
    }
    Ok(())
}
