//! MttVDD 全局屏数与进程内槽位归属分离。
//!
//! @author kongweiguang

use super::{
    ControllerInner, IddDriverController, IddDriverProtocol, InfraError,
    MAX_EXTENDED_VIRTUAL_DISPLAYS, PluggedIddSlot, VirtualDisplayDiagKind,
    VirtualDisplayDiagnostic,
};
use crate::platform::virtual_display::{DisplayTopologySnapshot, VirtualDisplayDriverKind};

/// 已登记屏离线时仍允许显式清空恢复记录，身份不明的在线屏则必须阻止整组归零。
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(super) enum MttInventory {
    #[default]
    Matched,
    Missing,
    Unidentified,
}

/// 设备名与槽号必须同时一致，冷启动记录不能覆盖后来复用同一槽位的新绑定。
pub(super) fn same_mtt(left: &PluggedIddSlot, right: &PluggedIddSlot) -> bool {
    left.protocol == IddDriverProtocol::MttVdd
        && right.protocol == left.protocol
        && left.slot == right.slot
        && left
            .device_name
            .trim()
            .eq_ignore_ascii_case(right.device_name.trim())
}

/// 计数不可靠时保留现场，不能用默认一屏或零屏试探全局驱动。
pub(super) fn unsafe_count() -> VirtualDisplayDiagnostic {
    VirtualDisplayDiagnostic {
        kind: VirtualDisplayDiagKind::DisplayModeRejected,
        message: "Cannot confirm the MttVDD display count; the existing displays were kept"
            .to_owned(),
        user_action_hint:
            "Refresh the display list or restore the virtual displays first, then try again"
                .to_owned(),
    }
}

impl ControllerInner {
    /// 收集本进程需要保护的 MttVDD 输出名（按槽位顺序去重，可排除正在移除的槽位）。
    pub(super) fn tracked_mtt_outputs(&self, excluding_slot: Option<u8>) -> Vec<String> {
        let mut names = Vec::new();
        for entry in self.active_slots.iter().chain(self.protected_mtt.iter()) {
            if entry.protocol != IddDriverProtocol::MttVdd || Some(entry.slot) == excluding_slot {
                continue;
            }
            let name = entry.device_name.trim();
            if !name.is_empty()
                && !names
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(name))
            {
                names.push(name.to_owned());
            }
        }
        names
    }

    /// 新增屏要求冷启动记录全部在线（`Matched`）才按记录数递增；离线记录已确认不占在线名额，
    /// 因此卸载只按上次核对到的在线旧屏数递减，既不被 `Missing` 永久阻塞，也不会把仍在线设备算少。
    pub(super) fn mtt_count_after(&self, removing: Option<u8>) -> Option<u8> {
        if self.mtt_inventory == MttInventory::Unidentified {
            return None;
        }
        let owned = self
            .active_slots
            .iter()
            .filter(|entry| {
                entry.protocol == IddDriverProtocol::MttVdd && Some(entry.slot) != removing
            })
            .count();
        let count = match removing {
            None if self.mtt_inventory == MttInventory::Matched => {
                self.protected_mtt.len() + owned + 1
            }
            None => return None,
            Some(_) => self.mtt_live_protected.len() + owned,
        };
        (count <= MAX_EXTENDED_VIRTUAL_DISPLAYS).then_some(count as u8)
    }
}

impl IddDriverController {
    /// 冷启动记录只保护屏数，不授予单槽卸载权。返回是否允许批量清理，挂载时仍可回退到逐槽协议。
    /// 每次核对都用传入的权威记录重建保护集合：已从恢复文件消失的离线屏不得永久占位，
    /// 仍在线却不在记录里的同驱动屏会被未知屏检查拦截，不会因为遗留保护被当成自有设备。
    pub fn observe_idd_slots(
        &self,
        records: &[PluggedIddSlot],
        live: &DisplayTopologySnapshot,
    ) -> Result<bool, InfraError> {
        let mut state = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "The IddCx driver controller state lock is poisoned".to_owned(),
        })?;
        let mut protected = Vec::new();
        for record in records
            .iter()
            .filter(|entry| entry.protocol == IddDriverProtocol::MttVdd)
        {
            let name = record.device_name.trim();
            if let Some(bound) = state.active_slots.iter().chain(&protected).find(|entry| {
                entry.slot == record.slot
                    || (!name.is_empty() && entry.device_name.trim().eq_ignore_ascii_case(name))
            }) {
                if !same_mtt(record, bound) {
                    return Err(InfraError::Conflict {
                        reason: "The restore record conflicts with the current virtual display binding; the current device was kept".to_owned(),
                    });
                }
                continue;
            }
            protected.push(record.clone());
        }
        let mut inventory = MttInventory::Matched;
        let mut live_protected = Vec::new();
        for record in &protected {
            let name = record.device_name.trim();
            let mut matches = live
                .entries
                .iter()
                .filter(|entry| entry.device_name.eq_ignore_ascii_case(name));
            let current = matches.next();
            if name.is_empty() || matches.next().is_some() {
                inventory = MttInventory::Unidentified;
                break;
            }
            let Some(entry) = current.filter(|entry| entry.active) else {
                inventory = MttInventory::Missing;
                continue;
            };
            if entry.width == 0
                || entry.height == 0
                || entry.detected_virtual_driver
                    != Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
            {
                inventory = MttInventory::Unidentified;
                break;
            }
            live_protected.push(record.slot);
        }
        if live.entries.iter().any(|entry| {
            entry.active
                && entry.detected_virtual_driver
                    == Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
                && !state.active_slots.iter().chain(&protected).any(|record| {
                    record.protocol == IddDriverProtocol::MttVdd
                        && record
                            .device_name
                            .trim()
                            .eq_ignore_ascii_case(&entry.device_name)
                })
        }) {
            inventory = MttInventory::Unidentified;
        }
        state.protected_mtt = protected;
        state.mtt_inventory = inventory;
        state.mtt_live_protected = live_protected;
        Ok(inventory != MttInventory::Unidentified)
    }
}
