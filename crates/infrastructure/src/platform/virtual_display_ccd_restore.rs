//! Windows CCD 活跃路径原始缓冲快照与三级保底恢复契约模块（根治 inactive 物理屏恢复报 `ERROR_INVALID_PARAMETER (87)`）。
//! 严格执行：① 精确还原保存的原始活跃 `(paths, modes)` 缓冲（保留用户扩展虚拟屏）→ ② `SDC_USE_DATABASE_CURRENT` → ③ `SDC_TOPOLOGY_EXTEND`。
//!
//! @author kongweiguang

#[cfg(windows)]
#[path = "virtual_display_ccd_apply.rs"]
mod virtual_display_ccd_apply;

use serde::{Deserialize, Serialize};
#[cfg(windows)]
pub(crate) use virtual_display_ccd_apply::{
    apply_ccd_with_active_only_fallback, cached_physical_ccd_baseline, deactivate_ccd_path_entry,
    promote_virtual_to_primary_ccd, set_source_mode_position,
};

use crate::error::InfraError;

/// Windows CCD 表示无效模式表下标的常量（`DISPLAYCONFIG_PATH_MODE_IDX_INVALID`）。
pub const CCD_MODE_IDX_INVALID: u32 = 0xFFFF_FFFF;

/// Windows CCD 路径活跃标志位（`DISPLAYCONFIG_PATH_ACTIVE`）。
#[cfg(windows)]
pub(crate) const CCD_PATH_ACTIVE_BIT: u32 = 0x0000_0001;

/// 跨平台可序列化的显卡适配器 LUID 标识。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct CcdLuid {
    pub low_part: u32,
    pub high_part: i32,
}

/// 单条 CCD 显示输出路径的硬件路由三元组 `(adapterId, sourceId, targetId)`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct CcdRouteTriple {
    pub adapter_id: CcdLuid,
    pub source_id: u32,
    pub target_id: u32,
}

/// 会前活跃 CCD 路径的结构化硬件路由与几何快照条目。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CcdRouteRecord {
    pub triple: CcdRouteTriple,
    pub gdi_device_name: String,
    pub is_virtual: bool,
    pub position_x: i32,
    pub position_y: i32,
    pub width: u32,
    pub height: u32,
}

/// 会前 `QDC_ONLY_ACTIVE_PATHS` 采集的完整硬件路由表与原始 `(paths, modes)` 内存缓冲快照。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CcdActiveTopologySnapshot {
    pub path_struct_size: u32,
    pub mode_struct_size: u32,
    pub routes: Vec<CcdRouteRecord>,
    pub paths_b64: String,
    pub modes_b64: String,
}

impl CcdActiveTopologySnapshot {
    /// 判断快照是否包含至少一条活跃物理显示器路由或原始路径缓冲。
    pub fn has_physical_or_raw_paths(&self) -> bool {
        self.routes.iter().any(|r| !r.is_virtual) || !self.paths_b64.is_empty()
    }
}

/// 供跨平台纯函数索引与冲突校验的单条待提交 CCD 路径摘要。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CcdPathValidationEntry {
    pub triple: CcdRouteTriple,
    pub active: bool,
    pub source_mode_idx: u32,
    pub target_mode_idx: u32,
}

/// 三级保底 CCD 物理屏恢复实际命中的成功层级。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CcdRestoreTier {
    ExactSavedActiveBuffers,
    DatabaseCurrent,
    TopologyExtend,
}

/// 底层 CCD 提交执行器抽象：生产环境驱动 Win32 `SetDisplayConfig`，测试环境注入确定性故障验证三级回退。
pub trait CcdConfigApplier {
    /// 第 ① 级：提交精确保存的会前活跃 `(paths, modes)` 缓冲，并合并保留 `kept` 中的扩展虚拟屏。
    fn apply_exact_saved_buffers(
        &mut self,
        snap: &CcdActiveTopologySnapshot,
        kept: &[String],
    ) -> Result<(), InfraError>;
    /// 第 ② 级：回退加载系统配置库中当前连接硬件的已知布局（`SDC_USE_DATABASE_CURRENT`）。
    fn apply_database_current(&mut self) -> Result<(), InfraError>;
    /// 第 ③ 级：兜底以扩展桌面拓扑强制点亮所有已连接物理显示器（`SDC_TOPOLOGY_EXTEND`）。
    fn apply_topology_extend(&mut self) -> Result<(), InfraError>;
}

/// 构造统一的 `VirtualDisplay` 错误值。
pub(super) fn vdd_err(reason: impl Into<String>) -> InfraError {
    InfraError::VirtualDisplay {
        reason: reason.into(),
    }
}

/// 从 `QDC_ALL_PATHS` 候选摘要 `(active, target_available, source_busy, gdi_matched)` 中挑选首个可安全附着的下标。
pub fn pick_attachable_ccd_path_index(candidates: &[(bool, bool, bool, bool)]) -> Option<usize> {
    candidates
        .iter()
        .position(|&(active, avail, busy, gdi_ok)| !active && avail && !busy && gdi_ok)
}

/// 严格校验待提交的活跃 CCD 路径表：拦截 `modeInfoIdx == 0xFFFFFFFF` 越界与同适配器 `sourceId`/`targetId` 冲突。
pub fn validate_ccd_paths_before_apply(
    entries: &[CcdPathValidationEntry],
    mode_count: usize,
) -> Result<(), InfraError> {
    let (mut active_count, mut seen_src, mut seen_dst) = (0usize, Vec::new(), Vec::new());
    for (idx, item) in entries.iter().enumerate().filter(|(_, e)| e.active) {
        active_count += 1;
        let bad_src = item.source_mode_idx == CCD_MODE_IDX_INVALID
            || (item.source_mode_idx as usize) >= mode_count;
        let bad_dst = item.target_mode_idx != CCD_MODE_IDX_INVALID
            && (item.target_mode_idx as usize) >= mode_count;
        if bad_src || bad_dst {
            return Err(vdd_err(format!("CCD path #{idx} modeInfoIdx out of range")));
        }
        let sk = (item.triple.adapter_id, item.triple.source_id);
        let dk = (item.triple.adapter_id, item.triple.target_id);
        if seen_src.contains(&sk) || seen_dst.contains(&dk) {
            return Err(vdd_err(format!(
                "CCD path #{idx} has a duplicate sourceId/targetId"
            )));
        }
        seen_src.push(sk);
        seen_dst.push(dk);
    }
    (active_count > 0)
        .then_some(())
        .ok_or_else(|| vdd_err("Refusing to commit an empty CCD topology with zero active paths"))
}

/// 纯函数合并会前物理屏硬件路由与当前需保留的用户自建扩展虚拟屏路由（自动过滤冲突并右移防重叠）。
pub fn merge_saved_physical_with_preserved_virtual_routes(
    saved_routes: &[CcdRouteRecord],
    live_routes: &[CcdRouteRecord],
    preserved_virtual_devices: &[String],
) -> Vec<CcdRouteRecord> {
    let is_kept = |d: &str| {
        preserved_virtual_devices
            .iter()
            .any(|k| k.eq_ignore_ascii_case(d))
    };
    let right_edge = |x: i32, w: u32| x.saturating_add(i32::try_from(w.max(1)).unwrap_or(1920));
    let mut merged: Vec<CcdRouteRecord> = saved_routes
        .iter()
        .filter(|r| !r.is_virtual || is_kept(&r.gdi_device_name))
        .cloned()
        .collect();
    let mut max_right = merged
        .iter()
        .map(|r| right_edge(r.position_x, r.width))
        .max()
        .unwrap_or(0);
    let conflict_with = |m: &CcdRouteRecord, l: &CcdRouteRecord| {
        m.triple == l.triple
            || m.gdi_device_name.eq_ignore_ascii_case(&l.gdi_device_name)
            || (m.triple.adapter_id == l.triple.adapter_id
                && m.triple.source_id == l.triple.source_id)
    };
    for live in live_routes
        .iter()
        .filter(|r| r.is_virtual && is_kept(&r.gdi_device_name))
    {
        if !merged.iter().any(|m| conflict_with(m, live)) {
            let mut item = live.clone();
            item.position_x = item.position_x.max(max_right);
            max_right = right_edge(item.position_x, item.width);
            merged.push(item);
        }
    }
    merged
}

/// 严格按 **① 精确保存的原始活跃 CCD 缓冲 → ② `SDC_USE_DATABASE_CURRENT` → ③ `SDC_TOPOLOGY_EXTEND`** 执行三级保底恢复。
pub fn execute_three_tier_ccd_restore<A: CcdConfigApplier>(
    applier: &mut A,
    saved: Option<&CcdActiveTopologySnapshot>,
    preserved: &[String],
) -> Result<CcdRestoreTier, InfraError> {
    let e1 = match saved.filter(|s| s.has_physical_or_raw_paths()) {
        Some(s) => match applier.apply_exact_saved_buffers(s, preserved) {
            Ok(()) => return Ok(CcdRestoreTier::ExactSavedActiveBuffers),
            Err(e) => e.to_string(),
        },
        None => "No snapshot".to_owned(),
    };
    let e2 = match applier.apply_database_current() {
        Ok(()) => return Ok(CcdRestoreTier::DatabaseCurrent),
        Err(e) => e.to_string(),
    };
    applier
        .apply_topology_extend()
        .map(|()| CcdRestoreTier::TopologyExtend)
        .map_err(|e3| {
            vdd_err(format!(
                "All three restore levels failed: {e1} -> {e2} -> {e3}"
            ))
        })
}

/// 采集当前主机 `QDC_ONLY_ACTIVE_PATHS` 的完整硬件路由三元组与原始 `(paths, modes)` 缓冲。
pub fn capture_active_ccd_topology_snapshot() -> Result<CcdActiveTopologySnapshot, InfraError> {
    #[cfg(not(windows))]
    {
        Ok(CcdActiveTopologySnapshot::default())
    }
    #[cfg(windows)]
    {
        virtual_display_ccd_apply::capture_windows_active_ccd_snapshot()
    }
}

/// 在真实主机上执行三级保底物理显示器恢复。
pub fn restore_windows_ccd_with_three_tier_fallback(
    saved: Option<&CcdActiveTopologySnapshot>,
    kept: &[String],
) -> Result<CcdRestoreTier, InfraError> {
    #[cfg(not(windows))]
    {
        let _ = (saved, kept);
        Ok(CcdRestoreTier::ExactSavedActiveBuffers)
    }
    #[cfg(windows)]
    {
        virtual_display_ccd_apply::restore_windows_ccd_three_tier(saved, kept)
    }
}
