//! 虚拟显示器跨进程恢复状态原子落盘（`virtual_display_state.json`）、所有权内存状态簿与驱动模式匹配模块。
//!
//! @author kongweiguang

#[path = "virtual_display_restore_tracker.rs"]
mod virtual_display_restore_tracker;

use std::{
    collections::{BTreeSet, HashMap},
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
        win_idd_driver::{IddDriverProtocol, MAX_EXTENDED_VIRTUAL_DISPLAYS, PluggedIddSlot},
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
    /// 本次防窥借用的设备名：仅用于退出时把该屏写进 CCD 保留名单，不参与驱动归属/计数，
    /// 也不随恢复文件落盘，避免把已撤销/已刷新的旧记录重新赋予所有权。
    pub(crate) privacy_reused_devices: Vec<String>,
    pub(crate) privacy_recovery_pending: bool,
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

    /// 判断指定槽位是否已被活跃句柄或已持久化/在途的底层 IddCx 槽位记录占用（统一真值源）。
    pub(crate) fn is_slot_occupied(&self, slot: u8) -> bool {
        self.active_handles
            .iter()
            .any(|h| Self::effective_slot(h) == slot)
            || self.active_idd_slots.iter().any(|entry| entry.slot == slot)
    }

    /// 选屏、防窥熄屏和单屏卸载共用设备名单，尚无句柄的 IDD 记录也要保护，只排除调用方明确指定要拆卸的槽位。
    /// 正在借用的防窥屏设备名单独并入，只用于 CCD 保留，不授予旧恢复记录的驱动归属。
    pub(crate) fn claimed_devices(&self, detaching: Option<u8>) -> Vec<String> {
        let handles = self.active_handles.iter().filter_map(|handle| {
            Some((
                Self::effective_slot(handle),
                device_name_from_token(&handle.token)?,
            ))
        });
        let records = self
            .active_idd_slots
            .iter()
            .map(|record| (record.slot, record.device_name.trim()));
        let mut claimed = Vec::<String>::new();
        for (slot, name) in handles.chain(records) {
            if Some(slot) != detaching
                && !name.is_empty()
                && !claimed.iter().any(|item| item.eq_ignore_ascii_case(name))
            {
                claimed.push(name.to_owned());
            }
        }
        for name in &self.privacy_reused_devices {
            let name = name.trim();
            if !name.is_empty() && !claimed.iter().any(|item| item.eq_ignore_ascii_case(name)) {
                claimed.push(name.to_owned());
            }
        }
        claimed
    }

    /// 仅当实时拓扑确认旧虚拟屏在线时才补计配额，按槽位去重，不据恢复记录推断句柄或所有权。
    pub(crate) fn active_slot_count(&self, live: &DisplayTopologySnapshot) -> usize {
        let mut slots: BTreeSet<_> = self
            .active_handles
            .iter()
            .map(Self::effective_slot)
            .collect();
        for record in &self.active_idd_slots {
            let name = record.device_name.trim();
            if name.is_empty() {
                continue;
            }
            if live.entries.iter().any(|entry| {
                entry.active
                    && entry.width > 0
                    && entry.device_name.eq_ignore_ascii_case(name)
                    && is_virtual_topology_entry(entry)
            }) {
                slots.insert(record.slot);
            }
        }
        slots.len()
    }

    /// 按编号升序跳过活跃句柄和持久化 IDD 占槽，满槽时直接报告资源冲突，避免配额校验误报输入越界。
    pub(crate) fn next_free_slot(&self) -> Result<u8, InfraError> {
        (0..MAX_EXTENDED_VIRTUAL_DISPLAYS as u8)
            .find(|&slot| !self.is_slot_occupied(slot))
            .ok_or_else(|| InfraError::Conflict {
                reason: "The virtual display slots are full. Close a virtual display you no longer use and try again".to_owned(),
            })
    }

    /// 全部设备释放后才能丢弃基线和未完成的防窥恢复标记，避免重试时误认仍在熄屏。
    pub(crate) fn clear_all_if_drained(&mut self) {
        if self.active_handles.is_empty() && self.active_idd_slots.is_empty() {
            self.in_process_slots.clear();
            self.slot_owners.clear();
            self.privacy_recovery_pending = false;
            (self.baseline_snapshot, self.baseline_ccd_snapshot) = (None, None);
            (
                self.headless_session_refs,
                self.privacy_takeover_refs,
                self.privacy_reused_slot,
            ) = (0, 0, None);
            self.privacy_reused_devices.clear();
        }
    }

    /// 判断指定句柄是否来自跨进程恢复：只有不在本进程绑定里的槽位才需要在单独关闭后补写驱动屏数。
    pub(crate) fn recovered_idd_record(
        &self,
        handle: &VirtualDisplayHandle,
    ) -> Option<PluggedIddSlot> {
        let slot = Self::effective_slot(handle);
        if self.in_process_slots.contains(&slot) {
            return None;
        }
        let device = handle.device_name()?.trim();
        self.active_idd_slots
            .iter()
            .find(|record| {
                record.slot == slot && record.device_name.trim().eq_ignore_ascii_case(device)
            })
            .cloned()
    }

    /// 同一槽位的句柄与恢复记录必须同时一致：只允许槽位和设备都不同的其他设备共存。
    /// 单屏卸载、防窥释放与全量恢复共用这一判据，避免拿旧句柄拆新设备或删错同名记录。
    pub(crate) fn conflicting_slot_device(&self) -> Option<u8> {
        for entry in &self.active_idd_slots {
            for handle in &self.active_handles {
                let same_slot = Self::effective_slot(handle) == entry.slot;
                let same_device = handle
                    .device_name()
                    .is_some_and(|device| device.eq_ignore_ascii_case(entry.device_name.trim()));
                if same_slot != same_device {
                    return Some(entry.slot);
                }
            }
        }
        None
    }

    /// 恢复项一律以磁盘为准：先移除所有非本进程绑定的条目，再由 `merge_disk` 重新采纳磁盘版本，
    /// 避免另一个实例重建同一槽位后仍沿用旧的协议/驱动索引。借用身份由独立的仅内存列表保留，
    /// 不占句柄/记录/owner，因此旧恢复项不会遮住新索引，也不会在恢复文件删除后被复活。
    pub(crate) fn drop_recovered_entries(&mut self) {
        let in_process = self.in_process_slots.clone();
        self.active_handles
            .retain(|handle| in_process.contains(&Self::effective_slot(handle)));
        self.active_idd_slots
            .retain(|record| in_process.contains(&record.slot));
        self.slot_owners.retain(|slot, _| in_process.contains(slot));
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

/// 清理预检失败时只点亮本进程接管的物理屏。未登记的在线设备也要保留，不能因为点屏而误拆。
fn relight_from_live_takeover(
    port: &SystemVirtualDisplayPort,
    live: Option<&DisplayTopologySnapshot>,
) -> Result<(), InfraError> {
    let (baseline, ccd, mut preserved) = {
        let mut state = port.lock_state()?;
        let Some(base) = &state.baseline_snapshot else {
            return Ok(());
        };
        if state.privacy_takeover_refs == 0 || base.active_physical_count() == 0 {
            return Ok(());
        }
        let baseline = base.clone();
        state.privacy_recovery_pending = true;
        (
            baseline,
            state.baseline_ccd_snapshot.clone(),
            state.claimed_devices(None),
        )
    };
    if let Some(snapshot) = live {
        for entry in &snapshot.entries {
            if entry.active
                && is_virtual_topology_entry(entry)
                && !entry.device_name.is_empty()
                && !preserved
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&entry.device_name))
            {
                preserved.push(entry.device_name.clone());
            }
        }
    }
    port.backend()
        .restore_topology_preserving_virtuals(&baseline, ccd.as_ref(), &preserved)
}

/// 点屏成功也必须保留清理失败的原始类型，点屏失败则同时报告两项原因，供调用方安全重试。
pub(super) fn recovery_error(
    port: &SystemVirtualDisplayPort,
    error: AppError,
    live: Option<&DisplayTopologySnapshot>,
) -> AppError {
    match relight_from_live_takeover(port, live) {
        Ok(()) => error,
        Err(restore) => state_err(format!(
            "{error}, restoring the physical display failed, {restore}"
        ))
        .into(),
    }
}

/// 崩溃恢复的 Parsec/Amyuni 屏无法确认旧驱动索引归属，逐个拔除可能误伤复用槽位，只能交给全量恢复。
pub(super) fn recovered_index_unconfirmed(record: &PluggedIddSlot) -> bool {
    matches!(
        record.protocol,
        IddDriverProtocol::ParsecVdd | IddDriverProtocol::AmyuniUsbmmiddV2
    )
}

/// 恢复索引无法确认时统一提示显式全量还原，避免用户反复点单个关闭或防窥退出。
pub(super) fn unconfirmed_recovered_index_error(device: &str) -> AppError {
    AppError::InvalidState(format!(
        "Virtual display {device} comes from a previous session's restore record and its driver index ownership cannot be confirmed. Run “Restore physical displays” (full restore) to clean up the old session's virtual displays first, then retry"
    ))
}

/// 退出防窥与全量恢复先复核全局计数，失败时允许保底点亮被接管的物理屏。
pub(super) fn verify_idd_recovery(
    port: &SystemVirtualDisplayPort,
    records: &[PluggedIddSlot],
) -> Result<(), AppError> {
    verify_idd_recovery_impl(port, records, true)
}

/// 普通单屏卸载只做只读复核：冲突必须零硬件副作用返回，不能借机点亮或改写物理拓扑。
pub(super) fn verify_idd_recovery_without_relight(
    port: &SystemVirtualDisplayPort,
    records: &[PluggedIddSlot],
) -> Result<(), AppError> {
    verify_idd_recovery_impl(port, records, false)
}

/// 两类调用共用同一判据，只有“明确退出防窥/全量恢复”才允许在校验失败时点亮物理屏。
fn verify_idd_recovery_impl(
    port: &SystemVirtualDisplayPort,
    records: &[PluggedIddSlot],
    relight: bool,
) -> Result<(), AppError> {
    if !records
        .iter()
        .any(|record| record.protocol == IddDriverProtocol::MttVdd)
    {
        return Ok(());
    }
    let fail = |error: AppError, live: Option<&DisplayTopologySnapshot>| {
        if relight {
            recovery_error(port, error, live)
        } else {
            error
        }
    };
    let live = port
        .backend()
        .capture_topology_snapshot()
        .map_err(|error| fail(error.into(), None))?;
    if !port
        .backend()
        .observe_idd_slots(records, &live)
        .map_err(|error| fail(error.into(), Some(&live)))?
    {
        let error = AppError::Conflict(
            "Cannot confirm the ownership of all virtual displays; the existing displays were kept and the operation paused. Check the display list and try again".to_owned(),
        );
        return Err(fail(error, Some(&live)));
    }
    Ok(())
}

/// 恢复文件或设备归属核验失败时尝试解除防窥熄屏，禁止拔屏或覆盖重试依据。
/// 先前已分离但尚未完成驱动清理的设备可能重新上线，每轮都要补齐临时句柄重新核验 CCD。
pub(crate) fn drain_all_virtual_displays_on_port(
    port: &SystemVirtualDisplayPort,
) -> Result<(), AppError> {
    let has_live = {
        let state = port.lock_state()?;
        !state.active_handles.is_empty() || !state.active_idd_slots.is_empty()
    };
    if !has_live && port.backend().mtt_reclamation_busy()? {
        return Err(AppError::from(state_err(
            "MttVDD is in use by another process; the existing displays and restore records were kept",
        )));
    }
    port.merge_persisted()
        .map_err(|error| recovery_error(port, error.into(), None))?;
    let (mut handles, idd_slots, in_proc_slots, baseline, ccd_base, conflict) = {
        let g = port.lock_state()?;
        (
            g.active_handles.clone(),
            g.active_idd_slots.clone(),
            g.in_process_slots.clone(),
            g.baseline_snapshot.clone(),
            g.baseline_ccd_snapshot.clone(),
            g.conflicting_slot_device(),
        )
    };
    if let Some(slot) = conflict {
        let error = AppError::InvalidState(format!(
            "The device record of virtual display slot {slot} conflicts; cleanup was stopped and the restore record kept"
        ));
        return Err(recovery_error(port, error, None));
    }
    let mut failures = Vec::new();
    for entry in &idd_slots {
        let matched = handles
            .iter()
            .any(|handle| VirtualDisplayRuntimeState::effective_slot(handle) == entry.slot);
        if !matched {
            handles.push(idd_slot_handle(entry));
        }
    }
    verify_idd_recovery(port, &idd_slots)?;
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
            "Some virtual displays were not fully restored: {}",
            failures.join("; ")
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
        Err(e) => return Err(InfraError::storage_io("Reading the state metadata", e)),
    };
    if len > MAX_PERSISTED_STATE_BYTES {
        return Err(state_err(format!(
            "The state file is too large ({len} bytes)"
        )));
    }
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(InfraError::storage_io(
                "Reading the virtual display state file",
                e,
            ));
        }
    };
    let parsed: PersistedVirtualDisplayState = serde_json::from_str(&raw)
        .map_err(|e| state_err(format!("Failed to parse the state file: {e}")))?;
    if parsed.schema_version != VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION {
        return Err(state_err("Unsupported state version"));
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
        .map_err(|e| state_err(format!("Failed to serialize the state: {e}")))?;
    atomic_write_file(path, &bytes)
}

/// 幂等移除虚拟显示器恢复状态文件。
pub(crate) fn remove_persisted_state(path: &Path) -> Result<(), InfraError> {
    ensure_regular_or_missing(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(InfraError::storage_io(
            "Cleaning up the virtual display restore state file",
            err,
        )),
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
        0 => "Display config change succeeded (DISP_CHANGE_SUCCESSFUL, code=0)",
        1 => {
            "The driver requires a restart or the virtual monitor is not plugged in yet (DISP_CHANGE_RESTART, code=1)"
        }
        -1 => "The display driver rejected the display config change (DISP_CHANGE_FAILED, code=-1)",
        -2 => "The resolution or refresh rate is not supported (DISP_CHANGE_BADMODE, code=-2)",
        -3 => {
            "Cannot write the display config to the system registry (DISP_CHANGE_NOTUPDATED, code=-3)"
        }
        -4 => "Invalid display config flag combination (DISP_CHANGE_BADFLAGS, code=-4)",
        -5 => "Invalid display config parameter (DISP_CHANGE_BADPARAM, code=-5)",
        -6 => {
            "The system DualView state blocked this display config change (DISP_CHANGE_BADDUALVIEW, code=-6)"
        }
        other => return format!("Unknown Windows display config error (DISP_CHANGE code={other})"),
    };
    desc.to_owned()
}
