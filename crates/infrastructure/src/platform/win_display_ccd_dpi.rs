//! Windows DXGI/GDI 内存态分辨率切换（`dwFlags = 0`）、双遍枚举 `display_id` 对齐、拒止物理屏“假成功”、
//! 分辨率-DPI 记忆联动与物理屏 DPI Write-Ahead 崩溃恢复实现。
//!
//! @author kongweiguang

#[cfg(windows)]
pub(crate) use win_impl::{
    get_scale as get_scale_entry, list_modes as list_modes_entry,
    recover_physical_dpi_in_root as recover_physical_dpi_entry, restore_all as restore_all_entry,
    set_mode as set_mode_entry, set_scale as set_scale_entry,
};

#[cfg(windows)]
mod win_impl {
    use std::{
        collections::{BTreeMap, HashSet},
        path::Path,
        sync::{Mutex, MutexGuard, OnceLock},
    };

    use nndesk_application::ports::system::DisplayModeDescriptor;
    use nndesk_domain::classify_virtual_driver;
    use windows::Win32::Graphics::Gdi::DISP_CHANGE_SUCCESSFUL;

    use crate::{
        error::InfraError,
        platform::{
            virtual_display::format_disp_change_error,
            virtual_display_win::{enumerate_host_display_adapters, enumerate_supported_modes},
            win_display_ccd_scale::{
                SavedDpiScale, SavedResolution, apply_ccd_scale_percent_for_device,
                apply_volatile_devmode, get_ccd_scale_percent_for_device,
                persist_dpi_memory_snapshot, read_current_saved_resolution, with_dpi_memory,
            },
            win_display_dpi_state::{
                PhysicalDpiRecoveryStore, PhysicalDpiRestoreReport,
                resolve_default_physical_dpi_state_path,
            },
            win_display_dxgi_enum::enumerate_dxgi_active_devices,
            win_display_mode::{
                DisplayRestoreTracker, PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
                filter_and_sort_display_modes, select_closest_physical_mode,
            },
        },
    };

    static RESTORE_REGISTRY: OnceLock<
        Mutex<DisplayRestoreTracker<SavedResolution, SavedDpiScale>>,
    > = OnceLock::new();

    /// 获取全局显示器原始分辨率与 DPI 恢复注册表互斥锁守卫。
    fn lock_restore_registry(
        action: &'static str,
    ) -> Result<
        MutexGuard<'static, DisplayRestoreTracker<SavedResolution, SavedDpiScale>>,
        InfraError,
    > {
        RESTORE_REGISTRY
            .get_or_init(|| Mutex::new(DisplayRestoreTracker::new()))
            .lock()
            .map_err(|_| InfraError::SystemControl {
                action,
                reason: "The display restore table lock is poisoned".to_owned(),
            })
    }

    /// 构造默认路径的物理屏 DPI 崩溃恢复存储。
    fn default_physical_dpi_store() -> Result<PhysicalDpiRecoveryStore, InfraError> {
        Ok(PhysicalDpiRecoveryStore::new(
            resolve_default_physical_dpi_state_path()?,
        ))
    }

    /// 将 0-based `display_id` 解析为 `(活跃 GDI 设备名, 是否虚拟显示器)`。
    fn resolve_active_device_info(display_id: u16) -> Result<(String, bool), InfraError> {
        if let Ok(dxgi_devices) = enumerate_dxgi_active_devices() {
            if let Some((found, is_virtual)) = dxgi_devices.get(usize::from(display_id))
                && !found.is_empty()
            {
                return Ok((found.clone(), *is_virtual));
            }
            return Err(InfraError::invalid_input(
                "display_id",
                format!(
                    "Display number {display_id} exceeds the number of active displays ({} in total)",
                    dxgi_devices.len()
                ),
            ));
        }

        let active: Vec<_> = enumerate_host_display_adapters()?
            .into_iter()
            .filter(|item| item.active && !item.mirroring_driver && !item.device_name.is_empty())
            .collect();
        if let Some(found) = active.get(usize::from(display_id)) {
            let is_virtual = found.detected_virtual_driver.is_some()
                || classify_virtual_driver(&found.device_string, &found.device_id).is_some();
            return Ok((found.device_name.clone(), is_virtual));
        }
        Err(InfraError::invalid_input(
            "display_id",
            format!(
                "Display number {display_id} exceeds the number of active displays ({} in total)",
                active.len()
            ),
        ))
    }

    /// 将 0-based `display_id` 解析为活跃 GDI 设备名（如 `\\.\DISPLAY1`）。
    fn resolve_active_device_name(display_id: u16) -> Result<String, InfraError> {
        resolve_active_device_info(display_id).map(|(name, _)| name)
    }

    /// 查询当前全部活跃 GDI 显示设备的小写集合，用于过滤已热拔除或卸载的设备。
    fn query_active_device_keys() -> Option<HashSet<String>> {
        enumerate_host_display_adapters().ok().map(|adapters| {
            adapters
                .into_iter()
                .filter(|item| item.active && !item.device_name.is_empty())
                .map(|item| item.device_name.to_ascii_lowercase())
                .collect()
        })
    }

    /// 枚举指定 `display_id` 支持并经宽高降序过滤去重后的显示模式列表。
    pub(crate) fn list_modes(display_id: u16) -> Result<Vec<DisplayModeDescriptor>, InfraError> {
        let device_name = resolve_active_device_name(display_id)?;
        let raw_modes = enumerate_supported_modes(&device_name)?;
        Ok(filter_and_sort_display_modes(&raw_modes))
    }

    /// 切换指定显示器分辨率与刷新率（`dwFlags = 0`），并在成功后自动联动该分辨率对应的记忆/推荐 DPI。
    pub(crate) fn set_mode(
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), InfraError> {
        if width.max(height) < 640 || width.min(height) < 480 {
            return Err(InfraError::invalid_input(
                "resolution",
                format!("Target resolution {width}x{height} is too small; refused to apply it"),
            ));
        }
        let (device_name, is_virtual) = resolve_active_device_info(display_id)?;
        let original = read_current_saved_resolution(&device_name)?;
        let pre_switch_dpi = get_ccd_scale_percent_for_device(&device_name).ok();
        let supported = enumerate_supported_modes(&device_name)?;

        let Some(chosen) = select_closest_physical_mode(&supported, width, height, refresh_hz)
        else {
            if is_virtual {
                return Err(InfraError::SystemControl {
                    action: "set_display_mode",
                    reason: format!(
                        "The driver mode table of virtual display {device_name} does not support {width}x{height}@{refresh_hz}Hz. Choose a resolution this virtual display supports",
                    ),
                });
            }
            return Err(InfraError::Unsupported {
                feature: PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
                reason: format!(
                    "The EDID of physical display {device_name} does not support the target resolution {width}x{height}@{refresh_hz}Hz. Switch to virtual display or super display mode to fit it",
                ),
            });
        };

        if (width != original.width || height != original.height)
            && chosen.width == original.width
            && chosen.height == original.height
            && (refresh_hz == 0 || u32::from(refresh_hz) == original.refresh_hz)
        {
            if is_virtual {
                return Err(InfraError::SystemControl {
                    action: "set_display_mode",
                    reason: format!(
                        "Virtual display {device_name} can only keep its current {}x{} and cannot switch to {width}x{height}",
                        original.width, original.height
                    ),
                });
            }
            return Err(InfraError::Unsupported {
                feature: PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
                reason: format!(
                    "Physical display {device_name} can only keep its current {}x{} and cannot match the target {width}x{height}; virtual display/super display fitting must be enabled",
                    original.width, original.height
                ),
            });
        }

        let rc = apply_volatile_devmode(
            &device_name,
            chosen.width,
            chosen.height,
            u32::from(chosen.refresh_hz.max(30)),
            chosen.bits_per_pel,
        );
        if rc != DISP_CHANGE_SUCCESSFUL.0 {
            return Err(InfraError::SystemControl {
                action: "set_display_mode",
                reason: format!(
                    "Switching display {device_name} to {}x{}@{}Hz failed: {}",
                    chosen.width,
                    chosen.height,
                    chosen.refresh_hz,
                    format_disp_change_error(rc)
                ),
            });
        }

        if !is_virtual {
            let mut guard = lock_restore_registry("set_display_mode")?;
            guard.record_resolution_if_absent(device_name.clone(), original);
            if let Some(orig_pct) = pre_switch_dpi {
                guard.record_dpi_scale_if_absent(
                    device_name.clone(),
                    SavedDpiScale {
                        scale_percent: orig_pct,
                    },
                );
            }
        }

        let preferred_dpi =
            with_dpi_memory(|mem| mem.resolve_scale_for(chosen.width, chosen.height));
        let _ = apply_scale_for_device(
            &device_name,
            !is_virtual,
            preferred_dpi,
            pre_switch_dpi,
            true,
            false,
        );
        Ok(())
    }

    /// 查询指定显示器实时系统 DPI 缩放百分比。
    pub(crate) fn get_scale(display_id: u16) -> Result<u16, InfraError> {
        let device_name = resolve_active_device_name(display_id)?;
        get_ccd_scale_percent_for_device(&device_name)
    }

    /// 实时调整指定显示器系统 DPI 缩放百分比并持久化记忆到当前分辨率档位。
    pub(crate) fn set_scale(display_id: u16, scale_percent: u16) -> Result<(), InfraError> {
        let (device_name, is_virtual) = resolve_active_device_info(display_id)?;
        apply_scale_for_device(&device_name, !is_virtual, scale_percent, None, false, true)
    }

    /// 为指定设备应用系统 DPI 缩放：对物理屏先 Write-Ahead 原子落盘原始值再调用 CCD，
    /// 修改后更新磁盘实际生效值，同时同步内存恢复表与按分辨率 DPI 记忆表。
    fn apply_scale_for_device(
        device_name: &str,
        record_for_restore: bool,
        scale_percent: u16,
        baseline_override: Option<u16>,
        clamp_to_monitor_bounds: bool,
        persist_for_current_res: bool,
    ) -> Result<(), InfraError> {
        let (original_dpi, effective_pct) = if record_for_restore {
            let current_pct = get_ccd_scale_percent_for_device(device_name)?;
            let baseline_pct = baseline_override.unwrap_or(current_pct);
            let store = default_physical_dpi_store()?;
            let effective = store.apply_dpi_scale_with_recovery(
                device_name,
                baseline_pct,
                scale_percent,
                || {
                    let (_, applied_pct) = apply_ccd_scale_percent_for_device(
                        device_name,
                        scale_percent,
                        clamp_to_monitor_bounds,
                    )?;
                    Ok(applied_pct)
                },
            )?;
            (
                SavedDpiScale {
                    scale_percent: baseline_pct,
                },
                effective,
            )
        } else {
            apply_ccd_scale_percent_for_device(device_name, scale_percent, clamp_to_monitor_bounds)?
        };

        if record_for_restore && let Ok(mut guard) = lock_restore_registry("set_display_scale") {
            guard.record_dpi_scale_if_absent(device_name.to_owned(), original_dpi);
        }
        if persist_for_current_res && let Ok(cur_res) = read_current_saved_resolution(device_name) {
            let snapshot = with_dpi_memory(|mem| {
                let _ = mem.remember(cur_res.width, cur_res.height, effective_pct);
                mem.clone()
            });
            persist_dpi_memory_snapshot(&snapshot);
        }
        Ok(())
    }

    /// 冷启动自愈入口：从 `<config_root>/physical_display_dpi_state.json` 恢复硬崩溃遗留的物理屏 DPI 缩放。
    /// 若状态文件不存在或为空，零 Win32 调用直接返回空报告。
    pub(crate) fn recover_physical_dpi_in_root(
        config_root: &Path,
    ) -> Result<PhysicalDpiRestoreReport, InfraError> {
        let store = PhysicalDpiRecoveryStore::in_config_root(config_root);
        if store.load()?.is_empty() {
            return Ok(PhysicalDpiRestoreReport::default());
        }
        let active_devices = query_active_device_keys();
        store.restore_persisted_with(
            |device_name| {
                active_devices
                    .as_ref()
                    .is_none_or(|set| set.contains(&device_name.to_ascii_lowercase()))
            },
            |device_name, original_pct| {
                apply_ccd_scale_percent_for_device(device_name, original_pct, true).map(|_| ())
            },
        )
    }

    /// 恢复本次会话及磁盘持久化中残留的全部物理显示器原始分辨率与系统 DPI 缩放比例（幂等，不持锁调 Win32 API）。
    pub(crate) fn restore_all() -> Result<(), InfraError> {
        let (resolutions, mem_dpi_scales) = if RESTORE_REGISTRY.get().is_some() {
            lock_restore_registry("restore_display_settings")?.snapshot_entries()
        } else {
            (Vec::new(), Vec::new())
        };
        let dpi_store = default_physical_dpi_store().ok();
        let persisted_dpi = dpi_store
            .as_ref()
            .and_then(|store| store.load().ok())
            .unwrap_or_default();

        // 合并内存表与磁盘持久化 DPI 条目；磁盘基线经 Write-Ahead 写入，冲突时优先采信磁盘原始值。
        let mut merged_dpi: BTreeMap<String, (String, u16)> = BTreeMap::new();
        for (device_name, saved) in mem_dpi_scales {
            merged_dpi.insert(
                device_name.to_ascii_lowercase(),
                (device_name, saved.scale_percent),
            );
        }
        for (key, entry) in persisted_dpi.entries {
            merged_dpi.insert(key, (entry.device_name, entry.original_scale_percent));
        }
        if resolutions.is_empty() && merged_dpi.is_empty() {
            return Ok(());
        }

        let active_devices = query_active_device_keys();
        let mut failures = Vec::new();
        let mut succeeded_resolutions = Vec::new();
        for (device_name, saved) in resolutions {
            if active_devices
                .as_ref()
                .is_some_and(|set| !set.contains(&device_name.to_ascii_lowercase()))
            {
                succeeded_resolutions.push(device_name);
                continue;
            }
            let rc = apply_volatile_devmode(
                &device_name,
                saved.width,
                saved.height,
                saved.refresh_hz,
                saved.bits_per_pel,
            );
            if rc == DISP_CHANGE_SUCCESSFUL.0 {
                succeeded_resolutions.push(device_name);
            } else {
                failures.push(format!(
                    "Restoring the resolution of {device_name} failed: {}",
                    format_disp_change_error(rc)
                ));
            }
        }

        let mut succeeded_dpi = Vec::new();
        for (_, (device_name, original_pct)) in merged_dpi {
            if active_devices
                .as_ref()
                .is_some_and(|set| !set.contains(&device_name.to_ascii_lowercase()))
            {
                succeeded_dpi.push(device_name);
                continue;
            }
            match apply_ccd_scale_percent_for_device(&device_name, original_pct, true) {
                Ok(_) => succeeded_dpi.push(device_name),
                Err(err) => failures.push(err.to_string()),
            }
        }

        if (!succeeded_resolutions.is_empty() || !succeeded_dpi.is_empty())
            && RESTORE_REGISTRY.get().is_some()
        {
            lock_restore_registry("restore_display_settings")?
                .remove_restored(&succeeded_resolutions, &succeeded_dpi);
        }
        if !succeeded_dpi.is_empty()
            && let Some(store) = dpi_store
            && let Err(err) = store.remove_devices(&succeeded_dpi)
        {
            failures.push(err.to_string());
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "restore_display_settings",
                reason: failures.join("; "),
            })
        }
    }
}
