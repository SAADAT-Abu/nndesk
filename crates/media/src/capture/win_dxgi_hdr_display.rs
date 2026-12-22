//! Windows DXGI HDR / WCG display output query helper submodule:
//! responsible for enumerating the latest `IDXGIOutput6` color space by GDI `DeviceName` and
//! reading `DISPLAYCONFIG_SDR_WHITE_LEVEL`
//! through Win32 CCD (`QueryDisplayConfig` + `DisplayConfigGetDeviceInfo`).
//!
//! Split out of `win_dxgi_hdr.rs` to keep the single file cohesive at `<500` lines, with an
//! explicit guard against an empty `DeviceName`,
//! avoiding false empty-string matches when a transient `output.GetDesc()` failure produces an
//! all-zero array.
//!
//! @author kongweiguang

use std::mem::size_of;

use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
            GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
        },
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
        Graphics::Dxgi::{
            CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput,
            IDXGIOutput6,
        },
    },
    core::Interface,
};

use crate::capture::hdr_policy::{is_hdr10_dxgi_color_space, wide_device_name_eq};

/// Decides through `IDXGIOutput6::GetDesc1()` whether the output is currently in the HDR10
/// (`G2084_NONE_P2020`) color space.
pub(super) fn output_is_hdr(output6: &IDXGIOutput6) -> Option<bool> {
    // SAFETY: a read-only query of the DXGI 1.6 output descriptor.
    let desc = unsafe { output6.GetDesc1().ok()? };
    Some(is_hdr10_dxgi_color_space(desc.ColorSpace.0))
}

/// Creates a brand-new `IDXGIFactory1` and re-enumerates the matching `IDXGIOutput6` by non-empty
/// GDI `DeviceName` (avoiding a stale factory snapshot).
pub(super) fn enumerate_output6(device_name: &[u16; 32]) -> Option<(IDXGIFactory1, IDXGIOutput6)> {
    if !wide_device_name_eq(device_name, device_name) {
        return None;
    }
    // SAFETY: standard DXGI factory and read-only adapter/output enumeration.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut adapter_index = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_index) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            adapter_index += 1;

            let mut output_index = 0u32;
            loop {
                let output: IDXGIOutput = match adapter.EnumOutputs(output_index) {
                    Ok(o) => o,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                output_index += 1;

                if let Ok(desc) = output.GetDesc()
                    && wide_device_name_eq(&desc.DeviceName, device_name)
                {
                    let output6 = output.cast::<IDXGIOutput6>().ok()?;
                    return Some((factory, output6));
                }
            }
        }
    }
    None
}

/// Reads `DISPLAYCONFIG_SDR_WHITE_LEVEL` (`1000 == 80 nits`) of a given non-empty GDI device
/// through Win32 CCD (`QueryDisplayConfig` + `DisplayConfigGetDeviceInfo`); returns `None` when the
/// query fails or yields `0`.
pub(super) fn query_sdr_white_level(device_name: &[u16; 32]) -> Option<u32> {
    if !wide_device_name_eq(device_name, device_name) {
        return None;
    }
    for attempt in 0..3 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: a standard read-only Win32 CCD active path buffer size query.
        let size_rc = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if size_rc != ERROR_SUCCESS || path_count == 0 {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: the capacities of `paths` and `modes` exactly match `path_count` / `mode_count`.
        let query_rc = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if query_rc == ERROR_INSUFFICIENT_BUFFER && attempt < 2 {
            continue;
        }
        if query_rc != ERROR_SUCCESS {
            return None;
        }

        for path in &paths[..path_count as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            // SAFETY: the type and size of `source.header` are both initialized exactly.
            let src_ok =
                unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } == ERROR_SUCCESS.0 as i32;
            if !src_ok || !wide_device_name_eq(&source.viewGdiDeviceName, device_name) {
                continue;
            }

            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                SDRWhiteLevel: 0,
            };
            // SAFETY: the type and size of `white.header` are both initialized exactly, pointing at
            // the display target of the currently matched path.
            let white_ok =
                unsafe { DisplayConfigGetDeviceInfo(&mut white.header) } == ERROR_SUCCESS.0 as i32;
            if white_ok && white.SDRWhiteLevel != 0 {
                return Some(white.SDRWhiteLevel);
            }
        }
        return None;
    }
    None
}
