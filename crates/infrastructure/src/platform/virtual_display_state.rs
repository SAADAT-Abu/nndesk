//! 虚拟显示器跨进程恢复状态原子落盘（`virtual_display_state.json`）、所有权内存状态簿与驱动模式匹配模块。
//!
//! @author kongweiguang

#[path = "virtual_display_restore_tracker.rs"]
mod virtual_display_restore_tracker;

use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_application::{AppError, ports::media::VirtualDisplayHandle};
pub use nndesk_domain::{VirtualDisplayDriverKind, classify_virtual_driver};
use serde::{Deserialize, Serialize};
pub use virtual_display_restore_tracker::{
    DeviceSettingEntry, DisplayRestoreSnapshot, DisplayRestoreTracker, device_name_from_token,
    slot_from_token,
};

pub use crate::platform::virtual_display_topology::{
    TopologyRestoreOp, TopologyRestorePlan, compute_primary_switch_shifts,
    is_device_currently_attached, is_virtual_topology_entry, plan_primary_detach_promotion,
    plan_topology_restore, plan_topology_restore_preserving_virtuals,
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::{
            DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologySnapshot,
            SystemVirtualDisplayPort, VirtualDisplayProbeReport, idd_slot_handle,
        },
        virtual_display_ccd_restore::CcdActiveTopologySnapshot,
        win_idd_driver::{MAX_EXTENDED_VIRTUAL_DISPLAYS, PluggedIddSlot},
    },
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 跨进程共享的虚拟显示器拓扑恢复状态文件名。
pub const VIRTUAL_DISPLAY_STATE_FILENAME: &str = "virtual_display_state.json";

/// 持久化拓扑恢复状态文件的当前 schema 版本号。
pub const VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION: u32 = 1;

const MAX_PERSISTED_STATE_BYTES: u64 = 2 * 1024 * 1024;

/// 构造统一的虚拟显示器状态错误对象。
fn state_err(reason: impl Into<String>) -> InfraError {
    InfraError::VirtualDisplay {
        reason: reason.into(),
    }
}

/// 虚拟显示器槽位的所有权角色：隔离无头自动主屏、防窥真熄屏接管与用户手动扩展/超级屏。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayOwnerKind {
    #[default]
    UserManual,
    HeadlessPrimary,
    PrivacyTakeover,
}

/// 进程内虚拟显示器活跃槽位、所有权与引用计数状态簿。
#[derive(Default)]
pub(crate) struct VirtualDisplayRuntimeState {
    pub(crate) active_handles: Vec<VirtualDisplayHandle>,
    pub(crate) active_idd_slots: Vec<PluggedIddSlot>,
    pub(crate) in_process_slots: Vec<u8>,
    pub(crate) slot_owners: HashMap<u8, VirtualDisplayOwnerKind>,
    pub(crate) baseline_snapshot: Option<DisplayTopologySnapshot>,
    pub(crate) baseline_ccd_snapshot: Option<CcdActiveTopologySnapshot>,
    pub(crate) headless_session_refs: usize,
    pub(crate) headless_generation: u64,
    pub(crate) privacy_takeover_refs: usize,
    pub(crate) privacy_reused_slot: Option<u8>,
}

impl VirtualDisplayRuntimeState {
    /// 解析虚拟显示器句柄对应的有效槽位编号（优先使用复合令牌中的 `slot=N`）。
    pub(crate) fn effective_slot(handle: &VirtualDisplayHandle) -> u8 {
        slot_from_token(&handle.token).unwrap_or(handle.slot)
    }

    /// 按所有权角色查找首个匹配的活跃虚拟屏句柄。
    pub(crate) fn find_handle_by_owner(
        &self,
        owner: VirtualDisplayOwnerKind,
    ) -> Option<VirtualDisplayHandle> {
        self.active_handles
            .iter()
            .find(|h| self.slot_owners.get(&Self::effective_slot(h)) == Some(&owner))
            .cloned()
    }

    /// 收集当前所有非 `PrivacyTakeover` 角色持有的虚拟屏 GDI 设备名列表。
    pub(crate) fn collect_non_privacy_virtual_devices(&self) -> Vec<String> {
        self.active_handles
            .iter()
            .filter(|h| {
                self.slot_owners.get(&Self::effective_slot(h))
                    != Some(&VirtualDisplayOwnerKind::PrivacyTakeover)
            })
            .filter_map(|h| device_name_from_token(&h.token).map(str::to_owned))
            .collect()
    }

    /// 判断指定槽位是否已被活跃句柄或已持久化/在途的底层 IddCx 槽位记录占用（统一真值源）。
    pub(crate) fn is_slot_occupied(&self, slot: u8) -> bool {
        self.active_handles
            .iter()
            .any(|h| Self::effective_slot(h) == slot)
            || self.active_idd_slots.iter().any(|entry| entry.slot == slot)
    }

    /// 分配下一个未被活跃句柄与底层 IddCx 槽位记录占用的空闲虚拟显示器槽位编号。
    pub(crate) fn next_free_slot(&self) -> Result<u8, InfraError> {
        if let Some(c) =
            (0..(MAX_EXTENDED_VIRTUAL_DISPLAYS as u8)).find(|&c| !self.is_slot_occupied(c))
        {
            return Ok(c);
        }
        u8::try_from(MAX_EXTENDED_VIRTUAL_DISPLAYS).map_err(|_| state_err("槽位编号溢出"))
    }

    /// 当全部活跃虚拟屏句柄与持久化插屏槽位均已清空时重置基线快照与引用计数。
    pub(crate) fn clear_all_if_drained(&mut self) {
        if self.active_handles.is_empty() && self.active_idd_slots.is_empty() {
            self.in_process_slots.clear();
            self.slot_owners.clear();
            (self.baseline_snapshot, self.baseline_ccd_snapshot) = (None, None);
            (
                self.headless_session_refs,
                self.privacy_takeover_refs,
                self.privacy_reused_slot,
            ) = (0, 0, None);
        }
    }

    /// 将磁盘持久化状态合并进当前内存状态簿，确保跨进程残留槽位不会遗漏清理。
    pub(crate) fn merge_disk(&mut self, disk: PersistedVirtualDisplayState) {
        if self.baseline_snapshot.is_none() {
            self.baseline_snapshot = disk.baseline_snapshot;
        }
        if self.baseline_ccd_snapshot.is_none() {
            self.baseline_ccd_snapshot = disk.baseline_ccd_snapshot;
        }
        for (slot, owner) in disk.slot_owners {
            self.slot_owners.entry(slot).or_insert(owner);
        }
        for h in disk.active_handles {
            if !self.active_handles.contains(&h) {
                self.active_handles.push(h);
            }
        }
        for s in disk.active_idd_slots {
            if !self.active_idd_slots.iter().any(|x| x.slot == s.slot) {
                self.active_idd_slots.push(s);
            }
        }
    }

    /// 移除指定已卸载虚拟屏句柄与槽位归属记录，并在槽位全部排空后清理基线快照。
    pub(crate) fn remove_slot_records(&mut self, handle: &VirtualDisplayHandle, slot: u8) {
        self.active_handles.retain(|item| item != handle);
        self.active_idd_slots.retain(|item| item.slot != slot);
        self.in_process_slots.retain(|&s| s != slot);
        if self.slot_owners.remove(&slot) == Some(VirtualDisplayOwnerKind::HeadlessPrimary) {
            self.headless_session_refs = 0;
        }
        self.clear_all_if_drained();
    }
}

/// 磁盘记录不可用时，仅正在防窥的实例有可靠的会前基线。锁外尝试点亮物理屏并保留所有虚拟屏。
fn relight_from_live_takeover(port: &SystemVirtualDisplayPort) -> Result<(), InfraError> {
    let (baseline, ccd, preserved) = {
        let state = port.lock_state()?;
        let Some(base) = &state.baseline_snapshot else {
            return Ok(());
        };
        if state.privacy_takeover_refs == 0 || base.active_physical_count() == 0 {
            return Ok(());
        }
        let devices = state
            .active_handles
            .iter()
            .filter_map(|handle| handle.device_name().map(str::to_owned))
            .collect::<Vec<_>>();
        (base.clone(), state.baseline_ccd_snapshot.clone(), devices)
    };
    port.backend()
        .restore_topology_preserving_virtuals(&baseline, ccd.as_ref(), &preserved)
}

/// 恢复文件加载失败时尝试解除防窥熄屏，禁止拔屏或覆盖重试依据。
/// 批量拔屏会将 MttVDD 全局屏数归零，任一单屏失败都必须推迟整批操作。
/// 先前已分离但尚未完成驱动清理的设备可能重新上线，每轮都要补齐临时句柄重新核验 CCD。
pub(crate) fn drain_all_virtual_displays_on_port(
    port: &SystemVirtualDisplayPort,
) -> Result<(), AppError> {
    if let Err(load_error) = port.merge_persisted() {
        relight_from_live_takeover(port).map_err(|restore_error| {
            state_err(format!("{load_error}，物理屏恢复失败，{restore_error}"))
        })?;
        return Err(load_error.into());
    }
    let (mut handles, idd_slots, in_proc_slots, baseline, ccd_base) = {
        let g = port.lock_state()?;
        (
            g.active_handles.clone(),
            g.active_idd_slots.clone(),
            g.in_process_slots.clone(),
            g.baseline_snapshot.clone(),
            g.baseline_ccd_snapshot.clone(),
        )
    };
    let mut failures = Vec::new();
    for entry in &idd_slots {
        let mut matched = false;
        for handle in &handles {
            let same_slot = VirtualDisplayRuntimeState::effective_slot(handle) == entry.slot;
            let same_device = handle
                .device_name()
                .is_some_and(|device| device.eq_ignore_ascii_case(&entry.device_name));
            if same_slot != same_device {
                return Err(AppError::InvalidState(format!(
                    "虚拟屏槽位 {} 的设备记录冲突，已停止清理并保留恢复记录",
                    entry.slot
                )));
            }
            matched |= same_slot;
        }
        if !matched {
            handles.push(idd_slot_handle(entry));
        }
    }
    if !handles.is_empty()
        && let Some(ref snap) = baseline
        && let Err(e) =
            port.backend()
                .restore_topology_preserving_virtuals(snap, ccd_base.as_ref(), &[])
    {
        failures.push(format!("topology_restore: {e}"));
    }
    let handle_count = handles.len();
    let (mut restored, mut destroyed_in_proc) = (Vec::new(), Vec::new());
    for handle in handles {
        let slot_id = VirtualDisplayRuntimeState::effective_slot(&handle);
        match port.backend().destroy_virtual_display(&handle) {
            Ok(()) => {
                if in_proc_slots.contains(&slot_id) {
                    destroyed_in_proc.push(slot_id);
                }
                restored.push(handle);
            }
            Err(err) => failures.push(format!("display_id={}: {err}", handle.display_id)),
        }
    }
    let rem_idd: Vec<PluggedIddSlot> = idd_slots
        .into_iter()
        .filter(|s| !destroyed_in_proc.contains(&s.slot))
        .collect();
    let batch_completed = restored.len() == handle_count
        && !rem_idd.is_empty()
        && port
            .backend()
            .unplug_persisted_idd_slots(&rem_idd)
            .map_err(|e| failures.push(format!("unplug_idd_slots: {e}")))
            .is_ok();
    {
        let mut g = port.lock_state()?;
        for h in &restored {
            g.slot_owners
                .remove(&VirtualDisplayRuntimeState::effective_slot(h));
        }
        g.active_handles.retain(|x| !restored.contains(x));
        g.in_process_slots
            .retain(|s| !destroyed_in_proc.contains(s));
        g.active_idd_slots.retain(|entry| {
            !destroyed_in_proc.contains(&entry.slot)
                && !(batch_completed && rem_idd.contains(entry))
        });
        g.clear_all_if_drained();
    }
    if let Err(err) = port.sync_persisted() {
        failures.push(format!("sync_persisted_state: {err}"));
    }
    failures.is_empty().then_some(()).ok_or_else(|| {
        AppError::from(state_err(format!(
            "部分虚拟显示器未完全还原：{}",
            failures.join("；")
        )))
    })
}

/// 落盘的虚拟显示器恢复状态，供跨进程看门狗与冷启动自愈精确拔除 IddCx 槽位并还原物理主屏。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PersistedVirtualDisplayState {
    pub(crate) schema_version: u32,
    pub(crate) active_handles: Vec<VirtualDisplayHandle>,
    pub(crate) active_idd_slots: Vec<PluggedIddSlot>,
    pub(crate) slot_owners: HashMap<u8, VirtualDisplayOwnerKind>,
    pub(crate) baseline_snapshot: Option<DisplayTopologySnapshot>,
    pub(crate) baseline_ccd_snapshot: Option<CcdActiveTopologySnapshot>,
}

/// 计算指定配置根目录下跨进程虚拟显示器恢复状态文件的完整路径。
pub fn virtual_display_state_path(config_root: &Path) -> PathBuf {
    config_root.join(VIRTUAL_DISPLAY_STATE_FILENAME)
}

/// 从磁盘加载跨进程虚拟显示器恢复状态；文件不存在返回 `Ok(None)`。
pub(crate) fn load_persisted_state(
    path: &Path,
) -> Result<Option<PersistedVirtualDisplayState>, InfraError> {
    ensure_regular_or_missing(path)?;
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(InfraError::storage_io("读取状态元数据", e)),
    };
    if len > MAX_PERSISTED_STATE_BYTES {
        return Err(state_err(format!("状态文件过大（{len} 字节）")));
    }
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(InfraError::storage_io("读取虚拟显示器状态文件", e)),
    };
    let parsed: PersistedVirtualDisplayState =
        serde_json::from_str(&raw).map_err(|e| state_err(format!("解析状态文件失败：{e}")))?;
    if parsed.schema_version != VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION {
        return Err(state_err("不支持的状态版本"));
    }
    Ok(Some(parsed))
}

/// 原子持久化虚拟显示器活跃句柄、槽位归属与 GDI/CCD 双基线快照；全部为空时删除状态文件。
pub(crate) fn save_persisted_state(
    path: &Path,
    g: &VirtualDisplayRuntimeState,
) -> Result<(), InfraError> {
    if g.active_handles.is_empty() && g.active_idd_slots.is_empty() && g.baseline_snapshot.is_none()
    {
        return remove_persisted_state(path);
    }
    let payload = PersistedVirtualDisplayState {
        schema_version: VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION,
        active_handles: g.active_handles.clone(),
        active_idd_slots: g.active_idd_slots.clone(),
        slot_owners: g.slot_owners.clone(),
        baseline_snapshot: g.baseline_snapshot.clone(),
        baseline_ccd_snapshot: g.baseline_ccd_snapshot.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| state_err(format!("序列化状态失败：{e}")))?;
    atomic_write_file(path, &bytes)
}

/// 幂等移除虚拟显示器恢复状态文件。
pub(crate) fn remove_persisted_state(path: &Path) -> Result<(), InfraError> {
    ensure_regular_or_missing(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(InfraError::storage_io("清理虚拟显示器恢复状态文件", err)),
    }
}

/// 从驱动上报的候选显示模式中选择与客户端请求 `(width, height, refresh_hz)` 最匹配的条目。
pub fn select_best_display_mode(
    candidates: &[DisplayModeCandidate],
    target_width: u32,
    target_height: u32,
    target_hz: u16,
) -> Option<DisplayModeCandidate> {
    candidates.iter().copied().min_by_key(|m| {
        (
            u8::from(m.width != target_width || m.height != target_height),
            u64::from(m.width.abs_diff(target_width)) + u64::from(m.height.abs_diff(target_height)),
            u32::from(m.refresh_hz.abs_diff(target_hz)),
            u8::from(m.bits_per_pel < 32),
        )
    })
}

/// 从已枚举适配器切片聚合探测报告并去重识别到的虚拟驱动种类。
pub fn probe_from_adapters(adapters: &[DisplayAdapterInfo]) -> VirtualDisplayProbeReport {
    let mut virtual_drivers = Vec::new();
    for a in adapters {
        if let Some(k) = a
            .detected_virtual_driver
            .or_else(|| classify_virtual_driver(&a.device_string, &a.device_id))
            && !virtual_drivers.contains(&k)
        {
            virtual_drivers.push(k);
        }
    }
    VirtualDisplayProbeReport {
        adapters: adapters.to_vec(),
        virtual_drivers,
    }
}

/// 规范化首选驱动选择器（空白或 `"auto"` 视为无偏好）。
fn normalize_preferred_selector(sel: Option<&str>) -> Option<&str> {
    sel.map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
}

/// 筛选当前可用的虚拟显示器候选适配器并按驱动优先级排序。
pub fn rank_usable_virtual_adapters(
    adapters: &[DisplayAdapterInfo],
    is_usable: impl FnMut(&DisplayAdapterInfo) -> bool,
) -> Vec<(usize, DisplayAdapterInfo)> {
    rank_usable_virtual_adapters_with_preference(adapters, is_usable, None)
}

/// 筛选当前可用的虚拟显示器候选适配器，优先将命中 `preferred_selector` 的驱动置顶。
pub fn rank_usable_virtual_adapters_with_preference(
    adapters: &[DisplayAdapterInfo],
    mut is_usable: impl FnMut(&DisplayAdapterInfo) -> bool,
    preferred_selector: Option<&str>,
) -> Vec<(usize, DisplayAdapterInfo)> {
    let pref = normalize_preferred_selector(preferred_selector);
    let mut candidates: Vec<(usize, VirtualDisplayDriverKind, DisplayAdapterInfo)> = adapters
        .iter()
        .enumerate()
        .filter_map(|(idx, a)| {
            if a.mirroring_driver || !is_usable(a) {
                return None;
            }
            let kind = a
                .detected_virtual_driver
                .or_else(|| classify_virtual_driver(&a.device_string, &a.device_id))?;
            Some((
                idx,
                kind,
                DisplayAdapterInfo {
                    detected_virtual_driver: Some(kind),
                    ..a.clone()
                },
            ))
        })
        .collect();
    candidates.sort_by_key(|(_, kind, a)| {
        (
            u8::from(pref.is_some_and(|s| !kind.matches_selector(s))),
            kind.priority_rank(),
            !a.active,
            a.device_name.to_ascii_lowercase(),
        )
    });
    candidates.into_iter().map(|(i, _, a)| (i, a)).collect()
}

/// 从当前在线显示适配器列表中挑选刚完成插屏握手的未认领虚拟显示适配器。
pub fn pick_plugged_virtual_adapter(
    adapters: &[DisplayAdapterInfo],
    is_usable: impl FnMut(&DisplayAdapterInfo) -> bool,
    previously_claimed: &[String],
    preferred_selector: Option<&str>,
    allow_fallback: bool,
) -> Option<DisplayAdapterInfo> {
    let pref = normalize_preferred_selector(preferred_selector);
    let mut unclaimed = rank_usable_virtual_adapters_with_preference(adapters, is_usable, pref)
        .into_iter()
        .map(|(_, item)| item)
        .filter(|item| {
            !previously_claimed
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&item.device_name))
        });
    if let Some(sel) = pref
        && !allow_fallback
    {
        return unclaimed.find(|i| {
            i.detected_virtual_driver
                .is_some_and(|k| k.matches_selector(sel))
        });
    }
    unclaimed.next()
}

/// 将 Win32 `ChangeDisplaySettingsExW` 返回的 `DISP_CHANGE_*` 状态码翻译为可读中文诊断文案。
pub fn format_disp_change_error(code: i32) -> String {
    let desc = match code {
        0 => "显示配置变更成功（DISP_CHANGE_SUCCESSFUL, code=0）",
        1 => "驱动要求重启或尚未插入虚拟监视器（DISP_CHANGE_RESTART, code=1）",
        -1 => "显示驱动拒绝了该显示配置变更（DISP_CHANGE_FAILED, code=-1）",
        -2 => "不支持该分辨率或刷新率（DISP_CHANGE_BADMODE, code=-2）",
        -3 => "无法将显示配置写入系统注册表（DISP_CHANGE_NOTUPDATED, code=-3）",
        -4 => "显示配置标志组合无效（DISP_CHANGE_BADFLAGS, code=-4）",
        -5 => "显示配置参数无效（DISP_CHANGE_BADPARAM, code=-5）",
        -6 => "系统 DualView 状态阻止了本次显示配置变更（DISP_CHANGE_BADDUALVIEW, code=-6）",
        other => return format!("未知 Windows 显示配置错误（DISP_CHANGE code={other}）"),
    };
    desc.to_owned()
}
