//! Windows CCD（Connecting and Configuring Displays）系统 DPI 缩放实时读写与按分辨率记忆持久化子模块。
//!
//! 设计说明：
//! - 封装 `DisplayConfigGetDeviceInfo(-3)` 与 `DisplayConfigSetDeviceInfo(-4)` 对指定显示器实时读写
//!   `100% / 125% / 150% / 175% / 200%` 系统级 DPI 缩放；
//! - 维护 `ResolutionDpiMemory` 进程内缓存并持久化至 `display_dpi_memory.json`。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{
    mem::size_of,
    sync::{Mutex, OnceLock},
};

use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
            DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
            QueryDisplayConfig,
        },
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID},
        Graphics::Gdi::{
            CDS_TYPE, ChangeDisplaySettingsExW, DEVMODE_FIELD_FLAGS, DEVMODEW, DM_BITSPERPEL,
            DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
            ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplaySettingsExW,
        },
    },
    core::PCWSTR,
};

use crate::{
    error::InfraError,
    paths::DataDirLayout,
    platform::{
        virtual_display_win::{to_wide_null, utf16_null_terminated},
        win_display_mode::{
            ResolutionDpiMemory, WINDOWS_DPI_SCALE_TABLE, ccd_relative_to_dpi_percent,
            compute_relative_dpi_scale,
        },
    },
};

const DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE =
    DISPLAYCONFIG_DEVICE_INFO_TYPE(-3);
const DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE =
    DISPLAYCONFIG_DEVICE_INFO_TYPE(-4);

#[repr(C)]
pub(crate) struct DisplayConfigSourceDpiScaleGet {
    pub(crate) header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    pub(crate) min_scale_rel: i32,
    pub(crate) cur_scale_rel: i32,
    pub(crate) max_scale_rel: i32,
}

#[repr(C)]
struct DisplayConfigSourceDpiScaleSet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale_rel: i32,
}

/// 会话修改分辨率或 DPI 前保存的原始绝对缩放百分比（避免分辨率变更平移 CCD `min_scale_rel` 导致还原漂移）。
#[derive(Clone, Copy)]
pub(crate) struct SavedDpiScale {
    pub(crate) scale_percent: u16,
}

/// 会话修改分辨率前保存的原始分辨率、刷新率与色深快照。
#[derive(Clone, Copy)]
pub(crate) struct SavedResolution {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) refresh_hz: u32,
    pub(crate) bits_per_pel: u32,
}

/// 读取指定 GDI 显示设备的当前分辨率、刷新率与色深快照，供会话结束时精确还原。
pub(crate) fn read_current_saved_resolution(
    device_name: &str,
) -> Result<SavedResolution, InfraError> {
    let wide_name = to_wide_null(device_name);
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `wide_name` 以 NUL 结尾，`dm` 已填充准确 `dmSize`。
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(wide_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    if !ok.as_bool() || dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
        return Err(InfraError::SystemControl {
            action: "set_display_mode",
            reason: format!("Cannot read the current native resolution of display {device_name}"),
        });
    }
    Ok(SavedResolution {
        width: dm.dmPelsWidth,
        height: dm.dmPelsHeight,
        refresh_hz: dm.dmDisplayFrequency.max(30),
        bits_per_pel: if dm.dmBitsPerPel >= 16 {
            dm.dmBitsPerPel
        } else {
            32
        },
    })
}

/// 以 `CDS_TYPE(0)`（`dwFlags = 0` 纯内存临时态）应用分辨率与刷新率变更，绝不污染系统注册表。
pub(crate) fn apply_volatile_devmode(device_name: &str, w: u32, h: u32, hz: u32, bpp: u32) -> i32 {
    let wide_name = to_wide_null(device_name);
    let dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmPelsWidth: w,
        dmPelsHeight: h,
        dmDisplayFrequency: hz,
        dmBitsPerPel: if bpp >= 16 { bpp } else { 32 },
        dmFields: DEVMODE_FIELD_FLAGS(
            DM_PELSWIDTH.0 | DM_PELSHEIGHT.0 | DM_DISPLAYFREQUENCY.0 | DM_BITSPERPEL.0,
        ),
        ..Default::default()
    };
    // SAFETY: 强制使用 `CDS_TYPE(0)`（`dwFlags = 0` 内存临时态），绝不触碰注册表。
    unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(wide_name.as_ptr()),
            Some(&dm),
            None,
            CDS_TYPE(0),
            None,
        )
        .0
    }
}

static DPI_MEMORY_CACHE: OnceLock<Mutex<Option<ResolutionDpiMemory>>> = OnceLock::new();

/// 加载或读取内存缓存的分辨率最适 DPI 记忆表。
pub(crate) fn with_dpi_memory<T>(f: impl FnOnce(&mut ResolutionDpiMemory) -> T) -> T {
    let slot = DPI_MEMORY_CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = match slot.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.is_none() {
        let loaded = DataDirLayout::resolve_default()
            .ok()
            .and_then(|layout| {
                ResolutionDpiMemory::load_from_path(&layout.display_dpi_memory_path()).ok()
            })
            .unwrap_or_default();
        *guard = Some(loaded);
    }
    let mem = guard.get_or_insert_with(ResolutionDpiMemory::default);
    f(mem)
}

/// 将更新后的分辨率 DPI 记忆表尽力持久化至配置目录。
pub(crate) fn persist_dpi_memory_snapshot(snapshot: &ResolutionDpiMemory) {
    if let Ok(layout) = DataDirLayout::resolve_default() {
        let _ = snapshot.save_to_path(&layout.display_dpi_memory_path());
    }
}

/// 读取指定 GDI 设备名的实时系统 DPI 缩放百分比（如 `100` / `150` / `200`）。
pub(crate) fn get_ccd_scale_percent_for_device(device_name: &str) -> Result<u16, InfraError> {
    let (_, _, dpi_get) = read_ccd_dpi_info(device_name)?;
    Ok(ccd_relative_to_dpi_percent(
        dpi_get.min_scale_rel,
        dpi_get.cur_scale_rel,
    ))
}

/// 计算并应用指定 GDI 设备名的目标系统 DPI 缩放，返回会话前原始 `SavedDpiScale` 与实际应用的百分比。
pub(crate) fn apply_ccd_scale_percent_for_device(
    device_name: &str,
    scale_percent: u16,
    clamp_to_monitor_bounds: bool,
) -> Result<(SavedDpiScale, u16), InfraError> {
    let (adapter_id, source_id, dpi_get) = read_ccd_dpi_info(device_name)?;
    let effective_pct = if clamp_to_monitor_bounds {
        let rec_idx = dpi_get.min_scale_rel.unsigned_abs() as i32;
        let max_idx = (rec_idx + dpi_get.max_scale_rel)
            .clamp(0, (WINDOWS_DPI_SCALE_TABLE.len() - 1) as i32) as usize;
        scale_percent.min(WINDOWS_DPI_SCALE_TABLE[max_idx])
    } else {
        scale_percent
    };

    let target_rel =
        compute_relative_dpi_scale(effective_pct, dpi_get.min_scale_rel, dpi_get.max_scale_rel)?;
    let original_dpi = SavedDpiScale {
        scale_percent: ccd_relative_to_dpi_percent(dpi_get.min_scale_rel, dpi_get.cur_scale_rel),
    };
    write_ccd_dpi_scale_raw(device_name, adapter_id, source_id, target_rel)?;
    Ok((original_dpi, effective_pct))
}

/// 直接向 Windows CCD 写入原始相对缩放偏移值（供修改与会话还原共用）。
pub(crate) fn write_ccd_dpi_scale_raw(
    device_name: &str,
    adapter_id: LUID,
    source_id: u32,
    scale_rel: i32,
) -> Result<(), InfraError> {
    let dpi_set = DisplayConfigSourceDpiScaleSet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE,
            size: size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        scale_rel,
    };
    // SAFETY: `dpi_set` 匹配 Windows CCD `-4` 写入结构布局。
    let set_rc = unsafe { DisplayConfigSetDeviceInfo(&dpi_set.header) };
    if set_rc != ERROR_SUCCESS.0 as i32 {
        return Err(InfraError::SystemControl {
            action: "set_display_scale",
            reason: format!(
                "Failed to set the system DPI scaling of display {device_name} (error code {set_rc})"
            ),
        });
    }
    Ok(())
}

fn query_active_ccd_paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, InfraError> {
    const MAX_ATTEMPTS: usize = 3;
    for attempt in 0..MAX_ATTEMPTS {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: 只读查询活跃显示路径长度。
        let size_err = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if size_err != ERROR_SUCCESS {
            return Err(InfraError::SystemControl {
                action: "set_display_scale",
                reason: format!(
                    "GetDisplayConfigBufferSizes failed (error code {})",
                    size_err.0
                ),
            });
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: 缓冲区长度严格匹配。
        let query_err = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if query_err == ERROR_SUCCESS {
            paths.truncate(path_count as usize);
            return Ok(paths);
        }
        if query_err == ERROR_INSUFFICIENT_BUFFER && attempt + 1 < MAX_ATTEMPTS {
            continue;
        }
        return Err(InfraError::SystemControl {
            action: "set_display_scale",
            reason: format!("QueryDisplayConfig failed (error code {})", query_err.0),
        });
    }
    Err(InfraError::SystemControl {
        action: "set_display_scale",
        reason: "The QueryDisplayConfig buffer is still too small after several retries".to_owned(),
    })
}

fn find_ccd_source_for_device(device_name: &str) -> Result<(LUID, u32), InfraError> {
    for path in query_active_ccd_paths()? {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: `src_name.header` 已填写精确类型与大小。
        let rc = unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) };
        if rc == ERROR_SUCCESS.0 as i32
            && utf16_null_terminated(&src_name.viewGdiDeviceName).eq_ignore_ascii_case(device_name)
        {
            return Ok((path.sourceInfo.adapterId, path.sourceInfo.id));
        }
    }
    Err(InfraError::SystemControl {
        action: "set_display_scale",
        reason: format!("Display {device_name} was not found in the active Windows CCD paths"),
    })
}

fn read_ccd_dpi_info(
    device_name: &str,
) -> Result<(LUID, u32, DisplayConfigSourceDpiScaleGet), InfraError> {
    let (adapter_id, source_id) = find_ccd_source_for_device(device_name)?;
    let mut dpi_get = DisplayConfigSourceDpiScaleGet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE,
            size: size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        min_scale_rel: 0,
        cur_scale_rel: 0,
        max_scale_rel: 0,
    };
    // SAFETY: `dpi_get` 匹配 Windows CCD `-3` 查询布局。
    let get_rc = unsafe { DisplayConfigGetDeviceInfo(&mut dpi_get.header) };
    if get_rc != ERROR_SUCCESS.0 as i32 {
        return Err(InfraError::SystemControl {
            action: "get_display_scale",
            reason: format!(
                "Failed to read the current DPI scaling of display {device_name} (error code {get_rc})"
            ),
        });
    }
    Ok((adapter_id, source_id, dpi_get))
}
