//! Windows CCD 三级保底恢复 Win32 执行器（`WindowsCcdConfigApplier`）、活跃路径采集与 POD Base64 编解码子模块。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::sync::{Mutex, OnceLock};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use windows::Win32::{
    Devices::Display::*,
    Foundation::{ERROR_SUCCESS, POINTL},
};

use crate::{
    error::InfraError,
    platform::{
        virtual_display::{DisplayTopologySnapshot, compute_primary_switch_shifts},
        virtual_display_ccd::{query_ccd_buffers, source_gdi_name},
        virtual_display_ccd_restore::{
            CCD_MODE_IDX_INVALID, CCD_PATH_ACTIVE_BIT, CcdActiveTopologySnapshot, CcdConfigApplier,
            CcdLuid, CcdPathValidationEntry, CcdRestoreTier, CcdRouteRecord, CcdRouteTriple,
            execute_three_tier_ccd_restore, validate_ccd_paths_before_apply, vdd_err,
        },
        virtual_display_win::enumerate_host_display_adapters,
    },
};

static CACHED_BASELINE: OnceLock<Mutex<Option<CcdActiveTopologySnapshot>>> = OnceLock::new();

/// 缓存进程内首次观测到的含活跃物理显示器的 CCD 原始基线快照。
pub(crate) fn cache_physical_ccd_baseline(snapshot: Option<CcdActiveTopologySnapshot>) {
    if let Ok(mut g) = CACHED_BASELINE.get_or_init(|| Mutex::new(None)).lock() {
        *g = snapshot;
    }
}

/// 读取进程内已缓存的物理显示器 CCD 原始基线快照。
pub(crate) fn cached_physical_ccd_baseline() -> Option<CcdActiveTopologySnapshot> {
    CACHED_BASELINE.get()?.lock().ok()?.clone()
}

/// 在 Windows 主机采集 `QDC_ONLY_ACTIVE_PATHS` 的硬件路由三元组与原始 `(paths, modes)` 缓冲。
pub(super) fn capture_windows_active_ccd_snapshot() -> Result<CcdActiveTopologySnapshot, InfraError>
{
    let (paths, modes) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)?;
    let adapters = enumerate_host_display_adapters().unwrap_or_default();
    let routes: Vec<CcdRouteRecord> = paths
        .iter()
        .map(|p| {
            let gdi = source_gdi_name(p).unwrap_or_default();
            let is_virtual = adapters.iter().any(|a| {
                a.device_name.eq_ignore_ascii_case(&gdi) && a.detected_virtual_driver.is_some()
            });
            let (position_x, position_y, width, height) = read_source_mode_geometry(p, &modes);
            CcdRouteRecord {
                triple: path_triple(p),
                gdi_device_name: gdi,
                is_virtual,
                position_x,
                position_y,
                width,
                height,
            }
        })
        .collect();
    let snap = CcdActiveTopologySnapshot {
        path_struct_size: std::mem::size_of::<DISPLAYCONFIG_PATH_INFO>() as u32,
        mode_struct_size: std::mem::size_of::<DISPLAYCONFIG_MODE_INFO>() as u32,
        routes,
        paths_b64: encode_pod_slice_b64(&paths),
        modes_b64: encode_pod_slice_b64(&modes),
    };
    if snap.routes.iter().any(|r| !r.is_virtual) {
        cache_physical_ccd_baseline(Some(snap.clone()));
    }
    Ok(snap)
}

/// 在真实 Windows 主机上执行三级保底物理显示器恢复。
pub(super) fn restore_windows_ccd_three_tier(
    saved: Option<&CcdActiveTopologySnapshot>,
    kept: &[String],
) -> Result<CcdRestoreTier, InfraError> {
    let cached = cached_physical_ccd_baseline();
    execute_three_tier_ccd_restore(
        &mut WindowsCcdConfigApplier,
        saved.or(cached.as_ref()),
        kept,
    )
}

/// 驱动真实 Win32 `SetDisplayConfig` 的生产级三级恢复执行器。
struct WindowsCcdConfigApplier;

impl CcdConfigApplier for WindowsCcdConfigApplier {
    /// 第 ① 级：解码并校验会前活跃 `(paths, modes)` 缓冲，合并保留用户扩展虚拟屏后内存态提交。
    fn apply_exact_saved_buffers(
        &mut self,
        snap: &CcdActiveTopologySnapshot,
        kept: &[String],
    ) -> Result<(), InfraError> {
        if snap.path_struct_size != std::mem::size_of::<DISPLAYCONFIG_PATH_INFO>() as u32
            || snap.mode_struct_size != std::mem::size_of::<DISPLAYCONFIG_MODE_INFO>() as u32
        {
            return Err(vdd_err("CCD ABI size mismatch"));
        }
        let saved_paths: Vec<DISPLAYCONFIG_PATH_INFO> = decode_pod_slice_b64(&snap.paths_b64)?;
        let saved_modes: Vec<DISPLAYCONFIG_MODE_INFO> = decode_pod_slice_b64(&snap.modes_b64)?;
        if saved_paths.is_empty() || saved_modes.is_empty() {
            return Err(vdd_err("The CCD raw buffer is empty"));
        }
        let is_kept = |d: &str| kept.iter().any(|k| k.eq_ignore_ascii_case(d));
        let mut base_paths: Vec<DISPLAYCONFIG_PATH_INFO> = saved_paths
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                !snap
                    .routes
                    .get(*i)
                    .is_some_and(|r| r.is_virtual && !is_kept(&r.gdi_device_name))
            })
            .map(|(_, &p)| {
                let mut ap = p;
                ap.flags |= CCD_PATH_ACTIVE_BIT;
                ap
            })
            .collect();
        if base_paths.is_empty() {
            base_paths = saved_paths;
        }

        let (mut merged_paths, mut merged_modes, mut extra) =
            (base_paths.clone(), saved_modes.clone(), false);
        if !kept.is_empty()
            && let Ok((live_paths, live_modes)) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)
        {
            let mut max_right = merged_paths
                .iter()
                .map(|p| {
                    let (x, _, w, _) = read_source_mode_geometry(p, &merged_modes);
                    x.saturating_add(i32::try_from(w.max(1)).unwrap_or(1920))
                })
                .max()
                .unwrap_or(1920);
            for lp in &live_paths {
                if source_gdi_name(lp).is_some_and(|g| is_kept(&g))
                    && !path_conflicts_existing(lp, &merged_paths)
                    && let Some(cp) =
                        append_live_virtual_path(lp, &live_modes, &mut merged_modes, &mut max_right)
                {
                    merged_paths.push(cp);
                    extra = true;
                }
            }
        }
        validate_win32_paths(&merged_paths, merged_modes.len())?;
        let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
        let rc = unsafe { SetDisplayConfig(Some(&merged_paths), Some(&merged_modes), flags) };
        if rc == ERROR_SUCCESS.0 as i32 {
            return Ok(());
        }
        if extra {
            validate_win32_paths(&base_paths, saved_modes.len())?;
            if unsafe { SetDisplayConfig(Some(&base_paths), Some(&saved_modes), flags) }
                == ERROR_SUCCESS.0 as i32
            {
                return Ok(());
            }
        }
        Err(vdd_err(format!("Exact CCD commit failed ({rc})")))
    }

    /// 第 ② 级：从系统已知配置数据库恢复当前硬件连接组合（`SDC_USE_DATABASE_CURRENT`）。
    fn apply_database_current(&mut self) -> Result<(), InfraError> {
        let rc = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_USE_DATABASE_CURRENT) };
        (rc == ERROR_SUCCESS.0 as i32)
            .then_some(())
            .ok_or_else(|| vdd_err(format!("SDC_USE_DATABASE_CURRENT failed ({rc})")))
    }

    /// 第 ③ 级：兜底强制以扩展拓扑点亮所有物理屏（单屏笔记本回退 `SDC_TOPOLOGY_INTERNAL`）。
    fn apply_topology_extend(&mut self) -> Result<(), InfraError> {
        let rc = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
        if rc == ERROR_SUCCESS.0 as i32 {
            return Ok(());
        }
        let irc = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_INTERNAL) };
        (irc == ERROR_SUCCESS.0 as i32)
            .then_some(())
            .ok_or_else(|| vdd_err(format!("Both EXTEND({rc}) and INTERNAL({irc}) failed")))
    }
}

/// 从 Win32 `DISPLAYCONFIG_PATH_INFO` 提取跨平台硬件路由三元组。
fn path_triple(p: &DISPLAYCONFIG_PATH_INFO) -> CcdRouteTriple {
    let adapter_id = CcdLuid {
        low_part: p.sourceInfo.adapterId.LowPart,
        high_part: p.sourceInfo.adapterId.HighPart,
    };
    CcdRouteTriple {
        adapter_id,
        source_id: p.sourceInfo.id,
        target_id: p.targetInfo.id,
    }
}

/// 判定实时虚拟屏路径与待还原路径集合是否存在源或目标硬件端口冲突。
fn path_conflicts_existing(
    lp: &DISPLAYCONFIG_PATH_INFO,
    existing: &[DISPLAYCONFIG_PATH_INFO],
) -> bool {
    existing.iter().any(|p| {
        (p.sourceInfo.adapterId == lp.sourceInfo.adapterId && p.sourceInfo.id == lp.sourceInfo.id)
            || (p.targetInfo.adapterId == lp.targetInfo.adapterId
                && p.targetInfo.id == lp.targetInfo.id)
    })
}

/// 将待提交的 Win32 路径数组转换为纯验证条目并执行越界与冲突校验。
fn validate_win32_paths(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    mode_count: usize,
) -> Result<(), InfraError> {
    let entries: Vec<CcdPathValidationEntry> = paths
        .iter()
        .map(|p| CcdPathValidationEntry {
            triple: path_triple(p),
            active: (p.flags & CCD_PATH_ACTIVE_BIT) != 0,
            source_mode_idx: unsafe { p.sourceInfo.Anonymous.modeInfoIdx },
            target_mode_idx: unsafe { p.targetInfo.Anonymous.modeInfoIdx },
        })
        .collect();
    validate_ccd_paths_before_apply(&entries, mode_count)
}

/// 读取单条活跃 CCD 路径关联源模式的桌面坐标与宽高 `(x, y, width, height)`。
fn read_source_mode_geometry(
    p: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> (i32, i32, u32, u32) {
    let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
    if let Some(m) = modes
        .get(idx)
        .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
    {
        let sm = unsafe { m.Anonymous.sourceMode };
        return (sm.position.x, sm.position.y, sm.width, sm.height);
    }
    (0, 0, 0, 0)
}

/// 将实时受保护的用户扩展虚拟屏路径及其源/目标模式条目安全右移追加至合并模式表。
fn append_live_virtual_path(
    lp: &DISPLAYCONFIG_PATH_INFO,
    live_modes: &[DISPLAYCONFIG_MODE_INFO],
    merged_modes: &mut Vec<DISPLAYCONFIG_MODE_INFO>,
    max_right: &mut i32,
) -> Option<DISPLAYCONFIG_PATH_INFO> {
    let mut src_mode = *live_modes.get(unsafe { lp.sourceInfo.Anonymous.modeInfoIdx } as usize)?;
    if src_mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
        return None;
    }
    let sm = unsafe { src_mode.Anonymous.sourceMode };
    let px = sm.position.x.max(*max_right);
    src_mode.Anonymous.sourceMode.position = POINTL {
        x: px,
        y: sm.position.y,
    };
    *max_right = px.saturating_add(i32::try_from(sm.width.max(640)).unwrap_or(1920));
    let mut cloned = *lp;
    cloned.flags |= CCD_PATH_ACTIVE_BIT;
    cloned.sourceInfo.Anonymous.modeInfoIdx = u32::try_from(merged_modes.len()).ok()?;
    merged_modes.push(src_mode);
    let dst_idx = unsafe { lp.targetInfo.Anonymous.modeInfoIdx };
    if dst_idx != CCD_MODE_IDX_INVALID
        && let Some(&dm) = live_modes.get(dst_idx as usize)
    {
        cloned.targetInfo.Anonymous.modeInfoIdx = u32::try_from(merged_modes.len()).ok()?;
        merged_modes.push(dm);
    }
    Some(cloned)
}

/// 将 POD 结构体切片按原始内存字节编码为 Base64 字符串以支持跨进程 JSON 持久化。
fn encode_pod_slice_b64<T: Copy>(items: &[T]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let len = std::mem::size_of_val(items);
    BASE64_STANDARD.encode(unsafe { std::slice::from_raw_parts(items.as_ptr().cast::<u8>(), len) })
}

/// 将 Base64 字符串按元素对齐校验后解码还原为 POD 结构体数组。
fn decode_pod_slice_b64<T: Copy + Default>(encoded: &str) -> Result<Vec<T>, InfraError> {
    let elem = std::mem::size_of::<T>();
    if encoded.trim().is_empty() || elem == 0 {
        return Ok(Vec::new());
    }
    let bytes = BASE64_STANDARD
        .decode(encoded.trim())
        .map_err(|e| vdd_err(format!("Failed to decode the CCD Base64: {e}")))?;
    if bytes.len() % elem != 0 {
        return Err(vdd_err("The CCD buffer bytes are not aligned"));
    }
    let mut out = vec![T::default(); bytes.len() / elem];
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.as_mut_ptr().cast::<u8>(), bytes.len())
    };
    Ok(out)
}

/// 纯内存态提交 CCD 显示配置；若个别驱动拒绝携带刚停用的非活跃路径，自动裁剪为仅活跃路径重试。
pub(crate) fn apply_ccd_with_active_only_fallback(
    paths: &mut Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: &[DISPLAYCONFIG_MODE_INFO],
    context: &str,
) -> Result<(), InfraError> {
    let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
    let rc = unsafe { SetDisplayConfig(Some(paths), Some(modes), flags) };
    if rc == ERROR_SUCCESS.0 as i32 {
        return Ok(());
    }
    let total = paths.len();
    paths.retain(|p| (p.flags & CCD_PATH_ACTIVE_BIT) != 0);
    if !paths.is_empty()
        && paths.len() < total
        && unsafe { SetDisplayConfig(Some(paths), Some(modes), flags) } == ERROR_SUCCESS.0 as i32
    {
        return Ok(());
    }
    Err(vdd_err(format!(
        "{context}: SetDisplayConfig failed ({rc})"
    )))
}

/// 规范停用单条活跃 CCD 路径：清除 `PATH_ACTIVE_BIT` 并同步将源/目标 `modeInfoIdx` 置为 `INVALID`。
pub(crate) fn deactivate_ccd_path_entry(path: &mut DISPLAYCONFIG_PATH_INFO) {
    path.flags &= !CCD_PATH_ACTIVE_BIT;
    path.sourceInfo.Anonymous.modeInfoIdx = CCD_MODE_IDX_INVALID;
    path.targetInfo.Anonymous.modeInfoIdx = CCD_MODE_IDX_INVALID;
}

/// 修改 CCD `modes` 表中对应源路径的桌面坐标 `(x, y)`。
pub(crate) fn set_source_mode_position(
    modes: &mut [DISPLAYCONFIG_MODE_INFO],
    path: &DISPLAYCONFIG_PATH_INFO,
    x: i32,
    y: i32,
) {
    let idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
    if let Some(mode) = modes.get_mut(idx)
        && mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
    {
        mode.Anonymous.sourceMode.position = POINTL { x, y };
    } else if let Some(mode) = modes.iter_mut().find(|m| {
        m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            && m.adapterId == path.sourceInfo.adapterId
            && m.id == path.sourceInfo.id
    }) {
        mode.Anonymous.sourceMode.position = POINTL { x, y };
    }
}

/// 将目标虚拟屏提升为 `(0, 0)` 主屏；若 `turn_off_physical == true`，关断全部物理屏路径并保留 `preserved_virtual_devices` 右移在线。
pub(crate) fn promote_virtual_to_primary_ccd(
    virtual_device: &str,
    virtual_width: u32,
    snapshot: &DisplayTopologySnapshot,
    turn_off_physical: bool,
    preserved_virtual_devices: &[String],
) -> Result<(), InfraError> {
    let (mut paths, mut modes) = query_ccd_buffers(QDC_ONLY_ACTIVE_PATHS)?;
    let shifts = compute_primary_switch_shifts(snapshot, virtual_device, virtual_width);
    let mut next_virtual_x = i32::try_from(virtual_width.max(640)).unwrap_or(1920);
    let mut found_target_virtual = false;
    for path in &mut paths {
        let Some(gdi) = source_gdi_name(path) else {
            continue;
        };
        if gdi.eq_ignore_ascii_case(virtual_device) {
            path.flags |= CCD_PATH_ACTIVE_BIT;
            set_source_mode_position(&mut modes, path, 0, 0);
            found_target_virtual = true;
        } else if turn_off_physical {
            if preserved_virtual_devices
                .iter()
                .any(|k| k.eq_ignore_ascii_case(&gdi))
            {
                path.flags |= CCD_PATH_ACTIVE_BIT;
                set_source_mode_position(&mut modes, path, next_virtual_x, 0);
                let w = snapshot
                    .entries
                    .iter()
                    .find(|e| e.device_name.eq_ignore_ascii_case(&gdi))
                    .map_or(1920, |e| i32::try_from(e.width.max(640)).unwrap_or(1920));
                next_virtual_x = next_virtual_x.saturating_add(w);
            } else {
                deactivate_ccd_path_entry(path);
            }
        } else if let Some((_, sx, sy)) =
            shifts.iter().find(|(d, _, _)| d.eq_ignore_ascii_case(&gdi))
        {
            set_source_mode_position(&mut modes, path, *sx, *sy);
        }
    }
    if !found_target_virtual {
        return Err(vdd_err(format!(
            "Virtual display {virtual_device} is not in the active CCD topology"
        )));
    }
    apply_ccd_with_active_only_fallback(
        &mut paths,
        &modes,
        "Switching to the virtual primary display / turning off the physical display topology",
    )
}
