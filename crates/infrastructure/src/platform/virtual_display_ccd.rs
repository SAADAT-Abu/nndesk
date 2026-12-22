//! Windows CCD 内存态显示拓扑编排（主屏切换、超级屏/防窥真熄屏旁路、单虚拟屏分离与三级保底物理基线还原）。
//! 零注册表写入（不含 `SDC_SAVE_TO_DATABASE`）；存在已关闭物理屏时一律走 `virtual_display_ccd_restore` 三级保底点亮。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::mem::size_of;

#[cfg(windows)]
use windows::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ALL_PATHS,
        QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS, QueryDisplayConfig, SDC_ALLOW_CHANGES,
        SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
    },
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
};

#[cfg(windows)]
use crate::platform::{
    virtual_display::{
        TopologyRestoreOp, is_virtual_topology_entry, plan_topology_restore_preserving_virtuals,
    },
    virtual_display_ccd_restore::*,
    virtual_display_win::{
        apply_in_memory_display_mode, capture_host_topology_snapshot, utf16_null_terminated,
    },
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::{DisplayAdapterInfo, DisplayTopologySnapshot},
        virtual_display_ccd_restore::CcdActiveTopologySnapshot,
        win_idd_driver::VirtualDisplayMountMode,
    },
};

/// 构造统一的 Windows CCD 虚拟显示器错误对象。
fn ccd_err(reason: impl Into<String>) -> InfraError {
    InfraError::VirtualDisplay {
        reason: reason.into(),
    }
}

/// 在已就绪的 Windows 虚拟显示器上应用内存态分辨率/高刷，并按挂载模式编排 CCD 拓扑。
#[cfg(windows)]
pub(crate) fn activate_windows_virtual_adapter(
    adapter: &DisplayAdapterInfo,
    snapshot: &DisplayTopologySnapshot,
    width: u32,
    height: u32,
    refresh_hz: u16,
    mount_mode: VirtualDisplayMountMode,
) -> Result<(), InfraError> {
    if cached_physical_ccd_baseline().is_none() && snapshot.active_physical_count() > 0 {
        let _ = capture_active_ccd_topology_snapshot();
    }
    if !adapter.active {
        let _ = attach_path_in_memory_ccd(&adapter.device_name);
    }
    let (actual_width, _) =
        apply_in_memory_display_mode(&adapter.device_name, width, height, refresh_hz)?;

    match mount_mode {
        VirtualDisplayMountMode::Extended => Ok(()),
        VirtualDisplayMountMode::HeadlessPrimary => {
            promote_virtual_to_primary_ccd(&adapter.device_name, actual_width, snapshot, false, &[])
        }
        VirtualDisplayMountMode::SuperScreenExclusive => {
            promote_virtual_to_primary_ccd(&adapter.device_name, actual_width, snapshot, true, &[])
        }
    }
}

/// 专供 `MonitorPowerOff` 真断信号熄屏：将防窥虚拟屏置为 `(0, 0)` 主桌面，用 CCD 关断所有物理屏信号，同时保留用户自建扩展虚拟屏在线。
#[cfg(windows)]
pub(crate) fn blank_physical_displays_keep_virtual_ccd(
    primary_virtual_device: &str,
    virtual_width: u32,
    preserved_virtual_devices: &[String],
) -> Result<(), InfraError> {
    let snapshot = capture_host_topology_snapshot()?;
    if cached_physical_ccd_baseline().is_none() && snapshot.active_physical_count() > 0 {
        let _ = capture_active_ccd_topology_snapshot();
    }
    promote_virtual_to_primary_ccd(
        primary_virtual_device,
        virtual_width,
        &snapshot,
        true,
        preserved_virtual_devices,
    )
}

/// 分离并停用指定 Windows 虚拟显示器（内存态 CCD 清除 `DISPLAYCONFIG_PATH_ACTIVE`，零注册表写入）。
#[cfg(windows)]
pub(crate) fn detach_windows_virtual_adapter(device_name: &str) -> Result<(), InfraError> {
    let live_snapshot = capture_host_topology_snapshot()?;
    let Some(target_entry) = live_snapshot
        .entries
        .iter()
        .find(|entry| entry.device_name.eq_ignore_ascii_case(device_name))
    else {
        return Ok(());
    };
    if !target_entry.active {
        return Ok(());
    }
    if !is_virtual_topology_entry(target_entry) {
        return Err(ccd_err(format!(
            "Refused to detach physical display {}",
            target_entry.device_name
        )));
    }
    let has_other_active = live_snapshot
        .entries
        .iter()
        .any(|entry| entry.active && !entry.device_name.eq_ignore_ascii_case(device_name));
    if !has_other_active {
        return Err(InfraError::WouldBlackout {
            reason: format!("Refused to detach the only active display {device_name}"),
        });
    }

    let (mut paths, mut modes) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)?;
    let mut detached_any = false;
    for path in &mut paths {
        if let Some(gdi) = source_gdi_name(path)
            && gdi.eq_ignore_ascii_case(device_name)
        {
            deactivate_ccd_path_entry(path);
            detached_any = true;
        }
    }
    if !detached_any {
        return Ok(());
    }

    if target_entry.primary
        && let Some(promote_path) = paths.iter().find(|p| (p.flags & CCD_PATH_ACTIVE_BIT) != 0)
    {
        set_source_mode_position(&mut modes, promote_path, 0, 0);
    }
    apply_ccd_with_active_only_fallback(&mut paths, &modes, "Detaching the virtual display path")
}

/// 按之前保存的 `DisplayTopologySnapshot` 在内存态安全还原物理/虚拟显示拓扑与分辨率。
#[cfg(windows)]
pub(crate) fn restore_host_topology_snapshot(
    snapshot: &DisplayTopologySnapshot,
) -> Result<(), InfraError> {
    restore_host_topology_with_ccd(snapshot, None, &[])
}

/// 结合会前原始 `CcdActiveTopologySnapshot` 执行三级保底物理屏恢复，并保留 `preserved_virtual_devices` 中的用户扩展虚拟屏。
#[cfg(windows)]
pub(crate) fn restore_host_topology_with_ccd(
    snapshot: &DisplayTopologySnapshot,
    ccd_snapshot: Option<&CcdActiveTopologySnapshot>,
    preserved_virtual_devices: &[String],
) -> Result<(), InfraError> {
    if snapshot.entries.is_empty() && ccd_snapshot.is_none() {
        return Ok(());
    }
    let live_snapshot = capture_host_topology_snapshot()?;
    let plan = plan_topology_restore_preserving_virtuals(
        snapshot,
        &live_snapshot,
        preserved_virtual_devices,
    );
    if plan.ops.is_empty() {
        return Ok(());
    }

    let mut need_relight_inactive_physical = false;
    let mut mode_targets = Vec::new();
    for op in &plan.ops {
        if let TopologyRestoreOp::RestoreActive { entry, .. } = op {
            if !live_snapshot
                .entries
                .iter()
                .any(|l| l.active && l.device_name.eq_ignore_ascii_case(&entry.device_name))
            {
                need_relight_inactive_physical = true;
            }
            if entry.width > 0 && entry.height > 0 {
                mode_targets.push((
                    entry.device_name.clone(),
                    entry.width,
                    entry.height,
                    entry.refresh_hz.max(60),
                ));
            }
        }
    }

    if need_relight_inactive_physical || ccd_snapshot.is_some() {
        restore_windows_ccd_with_three_tier_fallback(ccd_snapshot, preserved_virtual_devices)?;
    } else {
        let (mut paths, mut modes) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)?;
        let mut touched = false;
        for op in &plan.ops {
            match op {
                TopologyRestoreOp::RestoreActive { entry, .. } => {
                    touched |= move_gdi_paths(
                        &paths,
                        &mut modes,
                        &entry.device_name,
                        entry.position_x,
                        entry.position_y,
                    );
                }
                TopologyRestoreOp::ShiftLivePhysical {
                    device_name,
                    position_x,
                    position_y,
                } => {
                    touched |=
                        move_gdi_paths(&paths, &mut modes, device_name, *position_x, *position_y);
                }
                TopologyRestoreOp::DetachVirtual { device_name } => {
                    for path in &mut paths {
                        if source_gdi_name(path)
                            .is_some_and(|g| g.eq_ignore_ascii_case(device_name))
                        {
                            deactivate_ccd_path_entry(path);
                            touched = true;
                        }
                    }
                }
            }
        }
        if touched {
            apply_ccd_with_active_only_fallback(
                &mut paths,
                &modes,
                "Restoring the online display layout",
            )?;
        }
    }

    let mut mode_errors = Vec::new();
    for (dev_name, w, h, hz) in mode_targets {
        if let Err(err) = apply_in_memory_display_mode(&dev_name, w, h, hz) {
            mode_errors.push(format!("{dev_name}: {err}"));
        }
    }
    mode_errors.is_empty().then_some(()).ok_or_else(|| {
        ccd_err(format!(
            "Restoring the resolution partly failed: {}",
            mode_errors.join("; ")
        ))
    })
}

/// 查询 Windows CCD 路径与模式表（内置 `ERROR_INSUFFICIENT_BUFFER` 重试）。
#[cfg(windows)]
pub(crate) fn query_ccd_buffers(
    flags: QUERY_DISPLAY_CONFIG_FLAGS,
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), InfraError> {
    const MAX_ATTEMPTS: usize = 3;
    for attempt in 0..MAX_ATTEMPTS {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        let rc = unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        if rc != ERROR_SUCCESS {
            return Err(ccd_err(format!(
                "GetDisplayConfigBufferSizes failed ({})",
                rc.0
            )));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let qrc = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if qrc == ERROR_SUCCESS {
            paths.truncate(path_count as usize);
            modes.truncate(mode_count as usize);
            return Ok((paths, modes));
        }
        if qrc == ERROR_INSUFFICIENT_BUFFER && attempt + 1 < MAX_ATTEMPTS {
            continue;
        }
        return Err(ccd_err(format!("QueryDisplayConfig failed ({})", qrc.0)));
    }
    Err(ccd_err(
        "The QueryDisplayConfig buffer is still too small after several retries",
    ))
}

/// 尝试在内存态激活刚通过 IddCx 握手但尚未附着桌面的虚拟屏路径（过滤无效目标与已占用 `sourceId`，重置 `INVALID` 索引交内核分配）。
#[cfg(windows)]
fn attach_path_in_memory_ccd(device_name: &str) -> Result<(), InfraError> {
    let (mut paths, modes) = query_ccd_buffers(QDC_ALL_PATHS)?;
    let active_src: Vec<_> = paths
        .iter()
        .filter(|p| (p.flags & CCD_PATH_ACTIVE_BIT) != 0)
        .map(|p| (p.sourceInfo.adapterId, p.sourceInfo.id))
        .collect();
    let cands: Vec<_> = paths
        .iter()
        .map(|p| {
            let active = (p.flags & CCD_PATH_ACTIVE_BIT) != 0;
            let avail = p.targetInfo.targetAvailable.as_bool();
            let busy = active_src.contains(&(p.sourceInfo.adapterId, p.sourceInfo.id));
            let hit = !active
                && avail
                && !busy
                && source_gdi_name(p).is_some_and(|g| g.eq_ignore_ascii_case(device_name));
            (active, avail, busy, hit)
        })
        .collect();
    let Some(idx) = pick_attachable_ccd_path_index(&cands) else {
        return Ok(());
    };
    paths[idx].flags |= CCD_PATH_ACTIVE_BIT;
    paths[idx].sourceInfo.Anonymous.modeInfoIdx = CCD_MODE_IDX_INVALID;
    paths[idx].targetInfo.Anonymous.modeInfoIdx = CCD_MODE_IDX_INVALID;
    paths.retain(|p| (p.flags & CCD_PATH_ACTIVE_BIT) != 0);
    let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
    let rc = unsafe { SetDisplayConfig(Some(&paths), Some(&modes), flags) };
    (rc == ERROR_SUCCESS.0 as i32).then_some(()).ok_or_else(|| {
        ccd_err(format!(
            "In-memory activation of the virtual display output path failed (error code {rc})"
        ))
    })
}

/// 查询单条 CCD 路径源端对应的 GDI 设备名（如 `\\.\DISPLAY1`）。
#[cfg(windows)]
pub(crate) fn source_gdi_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: `src_name.header` 已填写精确类型与结构体字节数。
    let rc = unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) };
    if rc != ERROR_SUCCESS.0 as i32 {
        return None;
    }
    Some(utf16_null_terminated(&src_name.viewGdiDeviceName))
}

/// 将匹配目标 GDI 设备名的所有活跃 CCD 路径源坐标更新为 `(x, y)`。
#[cfg(windows)]
fn move_gdi_paths(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &mut [DISPLAYCONFIG_MODE_INFO],
    dev: &str,
    x: i32,
    y: i32,
) -> bool {
    let mut hit = false;
    for path in paths {
        if source_gdi_name(path).is_some_and(|g| g.eq_ignore_ascii_case(dev)) {
            set_source_mode_position(modes, path, x, y);
            hit = true;
        }
    }
    hit
}

/// 非 Windows 平台占位：拒绝调用 Windows CCD/IddCx 虚拟屏激活。
#[cfg(not(windows))]
pub(crate) fn activate_windows_virtual_adapter(
    _: &DisplayAdapterInfo,
    _: &DisplayTopologySnapshot,
    _: u32,
    _: u32,
    _: u16,
    _: VirtualDisplayMountMode,
) -> Result<(), InfraError> {
    Err(ccd_err(
        "CCD/IddCx activation is not supported on non-Windows platforms",
    ))
}
/// 非 Windows 平台占位：拒绝调用 Windows CCD 物理屏信号关断。
#[cfg(not(windows))]
pub(crate) fn blank_physical_displays_keep_virtual_ccd(
    _: &str,
    _: u32,
    _: &[String],
) -> Result<(), InfraError> {
    Err(ccd_err(
        "CCD screen-off is not supported on non-Windows platforms",
    ))
}
/// 非 Windows 平台空操作：虚拟屏分离在非 Windows 宿主无需执行 CCD 调用。
#[cfg(not(windows))]
pub(crate) fn detach_windows_virtual_adapter(_: &str) -> Result<(), InfraError> {
    Ok(())
}
/// 非 Windows 平台空操作：拓扑快照恢复在非 Windows 宿主无需执行 CCD 调用。
#[cfg(not(windows))]
pub(crate) fn restore_host_topology_snapshot(
    _: &DisplayTopologySnapshot,
) -> Result<(), InfraError> {
    Ok(())
}
/// 非 Windows 平台空操作：三级保底拓扑恢复在非 Windows 宿主无需执行 CCD 调用。
#[cfg(not(windows))]
pub(crate) fn restore_host_topology_with_ccd(
    _: &DisplayTopologySnapshot,
    _: Option<&CcdActiveTopologySnapshot>,
    _: &[String],
) -> Result<(), InfraError> {
    Ok(())
}
