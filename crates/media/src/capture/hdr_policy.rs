//! Math and state machine policy module for Windows DXGI HDR / WCG (scRGB FP16) -> SDR (sRGB BGRA8)
//! normalization.
//!
//! Design and cross-platform layering trade-offs:
//! - the math formulas independent of Win32 / D3D11 handles, the SDR white level scale factor, the
//!   `IDXGIOutput6` color space decision,
//!   the dynamic HDR <-> WCG state transition rules and the permanent/device-level degradation
//!   policy are all gathered in this module as the single source of truth for `win_dxgi_hdr.rs`,
//!   while unit tests can run on macOS / Linux / Windows to lock down regressions.
//! - strictly follows the normalization semantics of upstream RustDesk `#16033`: normalizes by
//!   `DISPLAYCONFIG_SDR_WHITE_LEVEL`
//!   (unit: 1000 = 80 nits = scRGB 1.0), clamps to `[0, 1]`, then applies the exact IEC 61966-2-1
//!   sRGB OETF transfer function, so SDR desktop content is restored 1:1 without the darkening of a
//!   tone-map roll-off that compresses the white point.
//!
//! @author kongweiguang

use std::time::Duration;

/// Baseline of Win32 `DISPLAYCONFIG_SDR_WHITE_LEVEL`: `1000` corresponds to 80 nits (scRGB linear
/// value `1.0`).
pub const DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT: u32 = 1000;

/// Underlying enum value of Win32 `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020` (used to tell HDR
/// from WCG).
pub const DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020_RAW: i32 = 12;

/// Minimum period for dynamically refreshing the display output HDR state and SDR content
/// brightness slider (1 second).
pub const HDR_OUTPUT_STATE_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// Linear segment threshold of the IEC 61966-2-1 standard sRGB piecewise transfer function.
pub const SRGB_LINEAR_THRESHOLD: f32 = 0.003_130_8;

/// Snapshot of the current HDR normalization state of a single DXGI display output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HdrOutputState {
    /// Whether the current output is in HDR10 (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`) mode;
    /// `false` means Win11 22H2+ advanced color SDR (WCG) mode, where scRGB `1.0` is already the
    /// reference white point.
    pub is_hdr: bool,
    /// Raw Win32 `DISPLAYCONFIG_SDR_WHITE_LEVEL` reading (`1000 == 80 nits`);
    /// `None` for non-HDR (WCG) or when the query is temporarily unavailable (normalization then
    /// treats it as 80 nits, i.e. `1.0`).
    pub sdr_white_level: Option<u32>,
}

/// Failure classification of HDR normalization pipeline initialization or rendering, telling
/// process-wide permanent disabling from a single device fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HdrTonemapFailureKind {
    /// Unrecoverable in-process failures (such as a missing `d3dcompiler_47.dll` or HLSL shader
    /// compile failure),
    /// after which every capturer should skip FP16 requests directly, avoiding repeated failures
    /// and rebuild jitter.
    Permanent,
    /// Failures related to the current D3D11 device/context (such as texture creation, view binding
    /// or device reset),
    /// where only the current capturer falls back to BGRA8 desktop duplication without polluting
    /// the process-wide switch.
    DeviceScoped,
}

/// Returns whether a given HDR failure class should set the process-wide permanent disable flag.
pub const fn should_mark_hdr_tonemap_unavailable(kind: HdrTonemapFailureKind) -> bool {
    matches!(kind, HdrTonemapFailureKind::Permanent)
}

/// Returns whether a raw `DXGI_OUTPUT_DESC1::ColorSpace` enum value is HDR10 (PQ / BT.2020).
///
/// When Win11 22H2+ enables automatic color management (ACM / WCG), DWM also outputs
/// `R16G16B16A16_FLOAT`,
/// but `ColorSpace` is `DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709`, and this function uses that to
/// tell the two apart precisely.
pub const fn is_hdr10_dxgi_color_space(color_space_raw: i32) -> bool {
    color_space_raw == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020_RAW
}

/// Converts a raw Win32 `DISPLAYCONFIG_SDR_WHITE_LEVEL` reading into the shader constant
/// `inv_sdr_white`.
///
/// - `Some(level)` with `level > 0`: returns `1000.0 / level as f32` (for example 200 nits
///   corresponds to `level = 2500`, returning `0.4`);
/// - `None` or `Some(0)`: for WCG output or when the white level cannot be read yet, conservatively
///   returns `1.0` (applying only the scRGB -> sRGB transfer function).
pub fn sdr_white_level_to_inv_scale(sdr_white_level: Option<u32>) -> f32 {
    let effective = sdr_white_level
        .filter(|&level| level > 0)
        .unwrap_or(DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT);
    DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT as f32 / effective as f32
}

/// Builds the 16-byte aligned D3D11 constant buffer parameters `[inv_sdr_white, 0.0, 0.0, 0.0]`.
pub fn hdr_tonemap_cbuffer_params(sdr_white_level: Option<u32>) -> [f32; 4] {
    [sdr_white_level_to_inv_scale(sdr_white_level), 0.0, 0.0, 0.0]
}

/// Computes the normalization and OETF transfer function from single-channel linear scRGB to sRGB
/// (`0.0..=1.0`), matching the HLSL pixel shader formula 1:1.
pub fn linear_scrgb_to_srgb_channel(linear_value: f32, inv_sdr_white: f32) -> f32 {
    let lin = (linear_value * inv_sdr_white).clamp(0.0, 1.0);
    if lin <= SRGB_LINEAR_THRESHOLD {
        lin * 12.92
    } else {
        1.055 * lin.powf(1.0 / 2.4) - 0.055
    }
}

/// Normalizes a single linear scRGB pixel `[r, g, b]` by the given `sdr_white_level` and encodes it
/// as opaque `BGRA8` bytes.
pub fn tonemap_scrgb_pixel_to_bgra8(rgb: [f32; 3], sdr_white_level: Option<u32>) -> [u8; 4] {
    let inv = sdr_white_level_to_inv_scale(sdr_white_level);
    let to_u8 = |ch: f32| -> u8 { (linear_scrgb_to_srgb_channel(ch, inv) * 255.0).round() as u8 };
    [to_u8(rgb[2]), to_u8(rgb[1]), to_u8(rgb[0]), 0xFF]
}

/// Evaluates whether the latest periodically queried output HDR state and SDR white level require
/// updating the shader constant buffer:
/// - if `queried_is_hdr` is `None` (a transient read failure), `current.is_hdr` is kept;
/// - if still in HDR and `queried_sdr_white_level` fails to read transiently (`None`), the last
///   valid white level is kept without triggering a fallback flicker;
/// - on switching from WCG into HDR, from HDR back to WCG, or a white level slider change in HDR
///   mode, returns `Some(next_state)`.
pub fn evaluate_hdr_output_state_transition(
    current: HdrOutputState,
    queried_is_hdr: Option<bool>,
    queried_sdr_white_level: Option<u32>,
) -> Option<HdrOutputState> {
    let next_is_hdr = queried_is_hdr.unwrap_or(current.is_hdr);
    let next_level = if next_is_hdr {
        queried_sdr_white_level.filter(|&level| level > 0)
    } else {
        None
    };

    if next_is_hdr == current.is_hdr
        && (next_level.is_none() || next_level == current.sdr_white_level)
    {
        return None;
    }

    Some(HdrOutputState {
        is_hdr: next_is_hdr,
        sdr_white_level: next_level,
    })
}

/// Compares two NUL-terminated fixed UTF-16 device name buffers, requiring both to be non-empty and
/// strictly equal in content.
///
/// Design: when `IDXGIOutput::GetDesc()` fails transiently and falls back to all zeros
/// `[0u16; 32]`,
/// a false match against an empty device name must be refused, so the wrong display's HDR / SDR
/// white level state is not read.
pub fn wide_device_name_eq(a: &[u16], b: &[u16]) -> bool {
    fn trim(buf: &[u16]) -> &[u16] {
        let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
        &buf[..end]
    }
    let a = trim(a);
    !a.is_empty() && a == trim(b)
}
