//! Windows helper module for enumerating DXGI physical/IddCx virtual displays, reading real display
//! models from Win32 CCD EDID,
//! extracting the system DPI scale and read-only queries of the global cursor state through
//! `GetCursorInfo`.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    mem::size_of,
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_application::{AppError, ports::media::DisplayInfo};
use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
            DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
            QueryDisplayConfig,
        },
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
        Graphics::{
            Dxgi::{
                CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
                IDXGIAdapter1, IDXGIFactory1, IDXGIOutput,
            },
            Gdi::{
                DEVMODEW, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
                EnumDisplayDevicesW, EnumDisplaySettingsExW, HMONITOR,
            },
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{CURSOR_SHOWING, CURSORINFO, GetCursorInfo},
        },
    },
    core::PCWSTR,
};

pub use crate::capture::{
    compute_display_scale_percent, is_microsoft_basic_render_adapter,
    is_virtual_display_device_string, normalize_display_scale_percent,
    normalize_monitor_model_name, resolve_dxgi_output_geometry, should_include_dxgi_adapter_output,
};

/// Internal output binding entry, mapping the stable public `display_id` to the DXGI adapter and
/// output index.
#[derive(Clone, Debug)]
pub(crate) struct OutputBinding {
    pub info: DisplayInfo,
    pub adapter_index: u32,
    pub output_index: u32,
}

/// Live snapshot of the OS global cursor (read through Win32 `GetCursorInfo` for the second check).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct OsCursorSnapshot {
    pub showing: bool,
    pub screen_x: i32,
    pub screen_y: i32,
}

/// Enumerates every active DXGI display on the current Windows host (including physical GPUs and
/// IddCx indirect display virtual display adapters).
pub fn enumerate_dxgi_displays() -> Result<Vec<DisplayInfo>, AppError> {
    Ok(collect_output_bindings()?
        .into_iter()
        .map(|entry| entry.info)
        .collect())
}

/// GDI display adapter metadata (indexed by lowercase `DeviceName`, for DXGI outputs to cross-check
/// the virtual display flag).
struct GdiAdapterMeta {
    device_string: String,
    device_id: String,
}

/// Summary of the current active display mode (GDI desktop coordinates, physical pixel width/height
/// and refresh rate).
struct CurrentDisplayMode {
    pos_x: i32,
    pos_y: i32,
    physical_width: u32,
    physical_height: u32,
    refresh_hz: u16,
}

/// Walks DXGI adapters and outputs, collecting stably numbered display topology information
/// (including IddCx virtual displays, real EDID models and the system DPI scale).
///
/// Design and constraints:
/// 1. DXGI adapters are scanned in two passes (pass 0 scans physical/hardware render adapters
///    without the software flag, keeping stable `0..k` numbering,
///    pass 1 allows `DXGI_ADAPTER_FLAG_SOFTWARE` to scan IddCx indirect display virtual display
///    adapters, deduped by GDI `DeviceName`),
///    fully fixing missed enumeration or black screens when a virtual display sits on a
///    software-flagged adapter;
/// 2. the display's real EDID friendly model (such as `Q27G2G3R4B`) is extracted through Win32 CCD
///    `DisplayConfigGetDeviceInfo(DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME)`
///    and filled into `DisplayInfo.model_name`, keeping `DisplayInfo.name` as the GDI device name
///    for resolution switching.
pub(crate) fn collect_output_bindings() -> Result<Vec<OutputBinding>, AppError> {
    let gdi_adapters = collect_gdi_adapter_map();
    let ccd_models = collect_ccd_monitor_model_map();
    let mut results = Vec::new();
    let mut claimed_devices = HashSet::<String>::new();
    let mut next_id = 0u16;

    // SAFETY: standard DXGI factory and read-only adapter/output enumeration.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 failed: {err}")))?;

        for software_pass in [false, true] {
            let mut adapter_index = 0u32;
            loop {
                let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_index) {
                    Ok(a) => a,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(err) => {
                        return Err(AppError::Media(format!("EnumAdapters1 failed: {err}")));
                    }
                };
                let adesc = adapter.GetDesc1().map_err(|err| {
                    AppError::Media(format!("IDXGIAdapter1::GetDesc1 failed: {err}"))
                })?;
                let is_software = (adesc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
                if is_software != software_pass {
                    adapter_index += 1;
                    continue;
                }
                let adapter_desc = utf16_null_terminated(&adesc.Description);

                let mut output_index = 0u32;
                loop {
                    let output: IDXGIOutput = match adapter.EnumOutputs(output_index) {
                        Ok(o) => o,
                        Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(err) => {
                            return Err(AppError::Media(format!("EnumOutputs failed: {err}")));
                        }
                    };
                    if let Ok(odesc) = output.GetDesc()
                        && odesc.AttachedToDesktop.as_bool()
                    {
                        let name = utf16_null_terminated(&odesc.DeviceName);
                        let key = name.to_ascii_lowercase();
                        let (is_virtual, monitor_fallback_name) = inspect_output_virtual_and_label(
                            &name,
                            &odesc.DeviceName,
                            &adapter_desc,
                            &gdi_adapters,
                        );
                        if should_include_dxgi_adapter_output(
                            adesc.VendorId,
                            adesc.DeviceId,
                            adesc.Flags,
                            &adapter_desc,
                            is_virtual,
                            claimed_devices.contains(&key),
                            !results.is_empty(),
                        ) {
                            claimed_devices.insert(key.clone());
                            let rect = odesc.DesktopCoordinates;
                            let dxgi_w = rect.right.saturating_sub(rect.left).max(0) as u32;
                            let dxgi_h = rect.bottom.saturating_sub(rect.top).max(0) as u32;
                            let current_mode = query_current_display_mode(&odesc.DeviceName);
                            let devmode_rect = current_mode
                                .as_ref()
                                .map(|m| (m.pos_x, m.pos_y, m.physical_width, m.physical_height));
                            let (x, y, width, height) = resolve_dxgi_output_geometry(
                                (rect.left, rect.top, dxgi_w, dxgi_h),
                                devmode_rect,
                            );
                            let is_primary = x == 0 && y == 0;
                            let refresh_hz = current_mode.as_ref().map_or(60, |m| m.refresh_hz);
                            let physical_width =
                                current_mode.as_ref().map_or(0, |m| m.physical_width);
                            let scale_percent =
                                query_display_scale_percent(odesc.Monitor, physical_width, width);
                            let model_name =
                                ccd_models.get(&key).cloned().or(monitor_fallback_name);

                            results.push(OutputBinding {
                                info: DisplayInfo {
                                    id: next_id,
                                    name,
                                    model_name,
                                    width,
                                    height,
                                    refresh_hz,
                                    x,
                                    y,
                                    is_primary,
                                    is_virtual,
                                    scale_percent,
                                    dpi_scale_percent: scale_percent,
                                },
                                adapter_index,
                                output_index,
                            });
                            next_id = next_id.saturating_add(1);
                        }
                    }
                    output_index += 1;
                }
                adapter_index += 1;
            }
        }
    }

    Ok(results)
}

/// Builds a mapping from lowercase GDI device names (such as `\\.\display1`) to EDID friendly model
/// names (such as `Q27G2G3R4B`)
/// through Win32 CCD (`QueryDisplayConfig` + `DisplayConfigGetDeviceInfo`).
fn collect_ccd_monitor_model_map() -> HashMap<String, String> {
    let mut map = HashMap::new();
    for attempt in 0..3 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: a standard read-only Win32 CCD buffer size query.
        let size_rc = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if size_rc != ERROR_SUCCESS || path_count == 0 {
            return map;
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
            return map;
        }
        paths.truncate(path_count as usize);

        for path in paths {
            let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            let mut dst_name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            // SAFETY: `header.type` and `header.size` of both request structs are initialized
            // strictly.
            let src_ok = unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) }
                == ERROR_SUCCESS.0 as i32;
            // SAFETY: as above, reading the EDID friendly model name of the target connector.
            let dst_ok = unsafe { DisplayConfigGetDeviceInfo(&mut dst_name.header) }
                == ERROR_SUCCESS.0 as i32;
            if !src_ok || !dst_ok {
                continue;
            }
            let gdi_name = utf16_null_terminated(&src_name.viewGdiDeviceName).to_ascii_lowercase();
            let raw_friendly = utf16_null_terminated(&dst_name.monitorFriendlyDeviceName);
            if !gdi_name.is_empty()
                && let Some(model) = normalize_monitor_model_name(&raw_friendly)
            {
                map.insert(gdi_name, model);
            }
        }
        break;
    }
    map
}

/// Enumerates the local GDI display adapters and builds a lowercase `DeviceName` -> adapter
/// description/ID mapping table.
fn collect_gdi_adapter_map() -> HashMap<String, GdiAdapterMeta> {
    const MAX_ADAPTERS: u32 = 128;
    let mut map = HashMap::new();
    for dev_num in 0..MAX_ADAPTERS {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device` is zeroed with the exact struct size set in `cb`, and `lpdevice` `None`
        // means enumerating adapters read-only by index.
        let ok = unsafe { EnumDisplayDevicesW(None, dev_num, &mut device, 0) };
        if !ok.as_bool() {
            break;
        }
        let device_name = utf16_null_terminated(&device.DeviceName);
        if device_name.is_empty() {
            continue;
        }
        map.insert(
            device_name.to_ascii_lowercase(),
            GdiAdapterMeta {
                device_string: utf16_null_terminated(&device.DeviceString),
                device_id: utf16_null_terminated(&device.DeviceID),
            },
        );
    }
    map
}

/// Cross-references the DXGI adapter description, GDI adapter metadata and the `0..16` active child
/// monitor entries, returning `(is_virtual, fallback_model_name)`.
///
/// Design and constraints:
/// - under the same Windows `\\.\DISPLAYx` there may be leftover old monitor records whose
///   `StateFlags` lack `DISPLAY_DEVICE_ACTIVE` (`0x0000_0001`);
///   so all child monitors in `0..16` must be collected and handed to
///   `evaluate_output_virtual_and_fallback_label`, which prefers the real active entry,
///   deciding `is_virtual` precisely with `nndesk_domain::classify_virtual_driver`, so a physical
///   laptop panel is never misjudged as a super display.
fn inspect_output_virtual_and_label(
    device_name: &str,
    device_name_wide: &[u16],
    adapter_desc: &str,
    gdi_adapters: &HashMap<String, GdiAdapterMeta>,
) -> (bool, Option<String>) {
    const MAX_GDI_MONITORS_PER_OUTPUT: u32 = 16;
    let mut monitors = Vec::new();
    for mon_idx in 0..MAX_GDI_MONITORS_PER_OUTPUT {
        let mut monitor_dev = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device_name_wide` comes from `DXGI_OUTPUT_DESC::DeviceName` (a NUL-terminated
        // UTF-16 buffer).
        let has_monitor = unsafe {
            EnumDisplayDevicesW(
                PCWSTR(device_name_wide.as_ptr()),
                mon_idx,
                &mut monitor_dev,
                0,
            )
            .as_bool()
        };
        if !has_monitor {
            break;
        }
        monitors.push(nndesk_domain::GdiMonitorRecord {
            device_string: utf16_null_terminated(&monitor_dev.DeviceString),
            device_id: utf16_null_terminated(&monitor_dev.DeviceID),
            state_flags: monitor_dev.StateFlags.0,
        });
    }

    let gdi_adapter = gdi_adapters
        .get(&device_name.to_ascii_lowercase())
        .map(|meta| (meta.device_string.as_str(), meta.device_id.as_str()));
    crate::capture::evaluate_output_virtual_and_fallback_label(adapter_desc, gdi_adapter, &monitors)
}

/// Queries the current physical pixel width and refresh rate of a given GDI display device (returns
/// `None` on failure).
fn query_current_display_mode(device_name: &[u16]) -> Option<CurrentDisplayMode> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `device_name` comes from `DXGI_OUTPUT_DESC::DeviceName` (a NUL-terminated wide
    // character array).
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(device_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
        .as_bool()
    };
    if !ok {
        return None;
    }
    let refresh_hz =
        if mode.dmDisplayFrequency > 0 && mode.dmDisplayFrequency <= u32::from(u16::MAX) {
            mode.dmDisplayFrequency as u16
        } else {
            60
        };
    // SAFETY: `dmPosition` is a member of the display branch of `DEVMODEW`, which is valid after
    // `EnumDisplaySettingsExW` succeeds.
    let (pos_x, pos_y) = unsafe {
        (
            mode.Anonymous1.Anonymous2.dmPosition.x,
            mode.Anonymous1.Anonymous2.dmPosition.y,
        )
    };
    Some(CurrentDisplayMode {
        pos_x,
        pos_y,
        physical_width: mode.dmPelsWidth,
        physical_height: mode.dmPelsHeight,
        refresh_hz,
    })
}

/// Queries a given display's actual scale percentage (`100..=300`, snapped to standard steps):
/// prefers `GetDpiForMonitor(MDT_EFFECTIVE_DPI)`, with the physical/logical width ratio as a
/// fallback for DPI-virtualized processes.
fn query_display_scale_percent(monitor: HMONITOR, physical_width: u32, logical_width: u32) -> u16 {
    let dpi_scale = if !monitor.0.is_null() {
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        // SAFETY: `monitor` comes from the currently active `DXGI_OUTPUT_DESC::Monitor` handle, and
        // the output parameter is a local mutable reference.
        let ok = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
        if ok.is_ok() && dpi_x >= 96 {
            let raw = ((u64::from(dpi_x) * 100 + 48) / 96) as u32;
            Some(normalize_display_scale_percent(raw))
        } else {
            None
        }
    } else {
        None
    };

    let ratio_scale = compute_display_scale_percent(physical_width, logical_width);
    if let Some(scale) = dpi_scale
        && scale > 100
    {
        return scale;
    }
    if ratio_scale > 100 {
        return ratio_scale;
    }
    dpi_scale.unwrap_or(100)
}

/// Reads the system global cursor visibility (`CURSOR_SHOWING`) and virtual desktop coordinates
/// through Win32 `GetCursorInfo`,
/// for a zero-cost second cross-check when the NVIDIA driver misreports
/// `PointerPosition.Visible = false` while dragging windows.
pub(crate) fn query_os_cursor_snapshot() -> Option<OsCursorSnapshot> {
    let mut ci = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` is initialized exactly to the struct size.
    unsafe {
        if GetCursorInfo(&mut ci).is_ok() {
            Some(OsCursorSnapshot {
                showing: (ci.flags.0 & CURSOR_SHOWING.0) != 0,
                screen_x: ci.ptScreenPos.x,
                screen_y: ci.ptScreenPos.y,
            })
        } else {
            None
        }
    }
}

/// Converts a NUL-terminated fixed UTF-16 buffer into a Rust `String`.
pub(crate) fn utf16_null_terminated(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Returns the current UNIX timestamp in microseconds, for end-to-end frame latency measurement.
pub(crate) fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
