//! Windows DXGI 物理/IddCx 虚拟显示器枚举、Win32 CCD EDID 真实显示器型号读取、
//! 系统 DPI 缩放比例提取与 `GetCursorInfo` 全局光标状态只读查询辅助模块。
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

/// 内部输出绑定条目，将对外稳定 `display_id` 映射到 DXGI 适配器与输出索引。
#[derive(Clone, Debug)]
pub(crate) struct OutputBinding {
    pub info: DisplayInfo,
    pub adapter_index: u32,
    pub output_index: u32,
}

/// 操作系统全局光标实时快照（由 Win32 `GetCursorInfo` 二次校验读取）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct OsCursorSnapshot {
    pub showing: bool,
    pub screen_x: i32,
    pub screen_y: i32,
}

/// 枚举当前 Windows 主机所有活跃 DXGI 显示器（包含物理 GPU 与 IddCx 间接显示虚拟屏适配器）。
pub fn enumerate_dxgi_displays() -> Result<Vec<DisplayInfo>, AppError> {
    Ok(collect_output_bindings()?
        .into_iter()
        .map(|entry| entry.info)
        .collect())
}

/// GDI 显示适配器元数据（以小写 `DeviceName` 建索引，供 DXGI 输出交叉核验虚拟屏标记）。
struct GdiAdapterMeta {
    device_string: String,
    device_id: String,
}

/// 当前活跃显示模式摘要（GDI 桌面坐标、物理像素宽高与刷新率）。
struct CurrentDisplayMode {
    pos_x: i32,
    pos_y: i32,
    physical_width: u32,
    physical_height: u32,
    refresh_hz: u16,
}

/// 遍历 DXGI 适配器与输出，收集稳定编号后的显示器拓扑信息（含 IddCx 虚拟屏、EDID 真实型号与系统 DPI 缩放比）。
///
/// 设计原因与约束：
/// 1. 分两轮扫描 DXGI 适配器（第 0 轮扫描非软件标志物理/硬件渲染适配器保持 `0..k` 稳定编号，
///    第 1 轮放开 `DXGI_ADAPTER_FLAG_SOFTWARE` 扫描 IddCx 间接显示虚拟屏适配器并按 GDI `DeviceName` 去重），
///    彻底修复虚拟屏落在软件标志适配器上时枚举漏失或黑屏的问题；
/// 2. 通过 Win32 CCD `DisplayConfigGetDeviceInfo(DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME)` 提取显示器 EDID
///    真实友好型号（如 `Q27G2G3R4B`），填入 `DisplayInfo.model_name`，保留 `DisplayInfo.name` 为 GDI 设备名供切分辨率使用。
pub(crate) fn collect_output_bindings() -> Result<Vec<OutputBinding>, AppError> {
    let gdi_adapters = collect_gdi_adapter_map();
    let ccd_models = collect_ccd_monitor_model_map();
    let mut results = Vec::new();
    let mut claimed_devices = HashSet::<String>::new();
    let mut next_id = 0u16;

    // SAFETY: 标准 DXGI 工厂与适配器/输出只读枚举。
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 失败：{err}")))?;

        for software_pass in [false, true] {
            let mut adapter_index = 0u32;
            loop {
                let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_index) {
                    Ok(a) => a,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(err) => {
                        return Err(AppError::Media(format!("EnumAdapters1 失败：{err}")));
                    }
                };
                let adesc = adapter.GetDesc1().map_err(|err| {
                    AppError::Media(format!("IDXGIAdapter1::GetDesc1 失败：{err}"))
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
                            return Err(AppError::Media(format!("EnumOutputs 失败：{err}")));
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

/// 通过 Win32 CCD (`QueryDisplayConfig` + `DisplayConfigGetDeviceInfo`) 构建
/// 小写 GDI 设备名（如 `\\.\display1`）到 EDID 友好型号名称（如 `Q27G2G3R4B`）的映射表。
fn collect_ccd_monitor_model_map() -> HashMap<String, String> {
    let mut map = HashMap::new();
    for attempt in 0..3 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: 标准 Win32 CCD 缓冲区尺寸只读查询。
        let size_rc = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if size_rc != ERROR_SUCCESS || path_count == 0 {
            return map;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: `paths` 与 `modes` 容量严格匹配 `path_count` / `mode_count`。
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
            // SAFETY: 两个请求结构的 `header.type` 与 `header.size` 均严格初始化。
            let src_ok = unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) }
                == ERROR_SUCCESS.0 as i32;
            // SAFETY: 同上，读取目标连接器 EDID 友好型号名称。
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

/// 枚举本机 GDI 显示适配器并构建小写 `DeviceName` -> 适配器描述/ID 映射表。
fn collect_gdi_adapter_map() -> HashMap<String, GdiAdapterMeta> {
    const MAX_ADAPTERS: u32 = 128;
    let mut map = HashMap::new();
    for dev_num in 0..MAX_ADAPTERS {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device` 已清零并设置准确结构体大小 `cb`，`lpdevice` 为 `None` 表示按序号只读枚举适配器。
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

/// 综合对照 DXGI 适配器描述、GDI 适配器元数据及 `0..16` 活跃子监视器条目，返回 `(is_virtual, fallback_model_name)`。
///
/// 设计原因与约束：
/// - Windows 同一 `\\.\DISPLAYx` 下可能残留 `StateFlags` 未置 `DISPLAY_DEVICE_ACTIVE`（`0x0000_0001`）的旧监视器记录；
///   因此必须遍历 `0..16` 收集全部子监视器并交由 `evaluate_output_virtual_and_fallback_label` 优先选取真实活跃条目，
///   使用 `nndesk_domain::classify_virtual_driver` 精确判定 `is_virtual`，杜绝物理笔记本内屏被误判为超级屏。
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
        // SAFETY: `device_name_wide` 来自 `DXGI_OUTPUT_DESC::DeviceName`（以 NUL 结尾的 UTF-16 缓冲区）。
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

/// 查询指定 GDI 显示设备的当前物理像素宽度与刷新率（失败时返回 `None`）。
fn query_current_display_mode(device_name: &[u16]) -> Option<CurrentDisplayMode> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `device_name` 来自 `DXGI_OUTPUT_DESC::DeviceName`（以 NUL 结尾的宽字符数组）。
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
    // SAFETY: `dmPosition` 属于 `DEVMODEW` 显示分支成员，调用 `EnumDisplaySettingsExW` 成功后该分支有效。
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

/// 查询指定显示器的实际缩放百分比（`100..=300` 并吸附至标准档位）：
/// 优先使用 `GetDpiForMonitor(MDT_EFFECTIVE_DPI)`，并在 DPI 虚拟化进程下结合物理/逻辑宽度比值兜底。
fn query_display_scale_percent(monitor: HMONITOR, physical_width: u32, logical_width: u32) -> u16 {
    let dpi_scale = if !monitor.0.is_null() {
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        // SAFETY: `monitor` 来自当前活跃 `DXGI_OUTPUT_DESC::Monitor` 句柄，输出参数为本地可变引用。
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

/// 通过 Win32 `GetCursorInfo` 读取系统全局光标可见性（`CURSOR_SHOWING`）与虚拟桌面坐标，
/// 供 NVIDIA 驱动拖拽窗口误报 `PointerPosition.Visible = false` 时做零开销二次交叉校验。
pub(crate) fn query_os_cursor_snapshot() -> Option<OsCursorSnapshot> {
    let mut ci = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` 已按结构大小精确初始化。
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

/// 将以 NUL 结尾的 UTF-16 固定缓冲转换为 Rust `String`。
pub(crate) fn utf16_null_terminated(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// 返回当前 UNIX 微秒时间戳，用于端到端帧延迟测量。
pub(crate) fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
