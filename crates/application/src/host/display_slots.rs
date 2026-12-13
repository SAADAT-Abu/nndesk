//! 被控端单会话多槽位虚拟显示器状态机与多屏分窗订阅集合管理。
//!
//! 严格执行不变量：
//! 1. 手动扩展虚拟屏最多 `MAX_EXTEND_VIRTUAL_DISPLAYS = 3` 块（槽位 `0..3`），挂载新槽位绝不误拆既有槽位；
//! 2. 物理显示器 + 激活虚拟显示器总数上限为 `MAX_TOTAL_DISPLAYS = 5` 块；
//! 3. 「超级屏」（`VirtualDisplayMode::SuperScreenExclusive`）与扩展虚拟屏显式互斥切换，退出或会话断开时逆序全量恢复物理拓扑。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use nndesk_domain::{
    MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_TOTAL_DISPLAYS, StreamProfile, VirtualDisplayMode,
};
use nndesk_protocol::DisplayDescriptor;

use crate::{
    error::AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};

/// 自动挑选首个空闲扩展虚拟屏槽位的哨兵值。
pub const AUTO_VIRTUAL_DISPLAY_SLOT: u8 = u8::MAX;

/// 单条入站远控会话持有的多槽位虚拟屏与多屏流订阅集合。
#[derive(Clone, Debug, Default)]
pub struct SessionVirtualDisplaySlots {
    extend_slots: BTreeMap<u8, VirtualDisplayHandle>,
    super_screen: Option<VirtualDisplayHandle>,
    subscribed_displays: BTreeMap<u16, StreamProfile>,
}

impl SessionVirtualDisplaySlots {
    /// 创建初始会话拓扑状态，默认将协商主屏登记入订阅表。
    pub fn with_primary_subscription(display_id: u16, profile: StreamProfile) -> Self {
        let mut subscribed_displays = BTreeMap::new();
        subscribed_displays.insert(display_id, profile);
        Self {
            extend_slots: BTreeMap::new(),
            super_screen: None,
            subscribed_displays,
        }
    }

    /// 返回当前会话已激活的全部虚拟显示器句柄（含扩展槽位与超级屏）。
    pub fn active_handles(&self) -> Vec<VirtualDisplayHandle> {
        let mut out: Vec<VirtualDisplayHandle> = self.extend_slots.values().cloned().collect();
        if let Some(super_handle) = &self.super_screen {
            out.push(super_handle.clone());
        }
        out
    }

    /// 返回当前已激活的扩展虚拟屏槽位数。
    pub fn extend_count(&self) -> usize {
        self.extend_slots.len()
    }

    /// 返回当前是否处于独占超级屏模式。
    pub fn is_super_screen_active(&self) -> bool {
        self.super_screen.is_some()
    }

    /// 判断本会话是否已占用指定的扩展虚拟屏槽位。
    pub(crate) fn has_extend_slot(&self, slot: u8) -> bool {
        self.extend_slots.contains_key(&slot)
    }

    /// 在宿主机轮询到真实 DXGI/OS `display_id` 后，将对应虚拟屏句柄及分窗订阅从驱动临时编号重绑定至真实编号。
    ///
    /// 设计意图：Windows 预挂虚拟适配器、多物理屏主机或 macOS `CGVirtualDisplay` 返回的驱动句柄 `display_id`
    /// 往往与 DXGI/OS 0-based 枚举序号不一致；及时重绑定可保证后续 `DetachVirtualDisplay { display_id }` 精确命中。
    pub(crate) fn rebind_display_id(&mut self, old_display_id: u16, new_display_id: u16) -> bool {
        if old_display_id == new_display_id {
            return false;
        }
        let mut updated = false;
        if let Some(super_handle) = self.super_screen.as_mut()
            && super_handle.display_id == old_display_id
        {
            super_handle.display_id = new_display_id;
            updated = true;
        }
        for handle in self.extend_slots.values_mut() {
            if handle.display_id == old_display_id {
                handle.display_id = new_display_id;
                updated = true;
            }
        }
        if updated && let Some(profile) = self.subscribed_displays.remove(&old_display_id) {
            self.subscribed_displays
                .entry(new_display_id)
                .or_insert(profile);
        }
        updated
    }

    /// 根据最新系统显示器拓扑中的设备名（如 `\\.\DISPLAY2`）对齐全部活跃虚拟屏句柄的真实 `display_id`，
    /// 返回所有发生重映射的 `(old_id, new_id)` 列表供上层同步活跃屏编号。
    ///
    /// 设计意图：在多块扩展虚拟屏中关闭前序虚拟屏时，Windows DXGI/GDI 会对剩余活跃显示器重新从 0 顺序编号；
    /// 按设备名自动校正 `handle.display_id` 与分窗订阅映射，可防止后续关闭剩余虚拟屏时出现编号漂移。
    pub(crate) fn reconcile_display_ids(
        &mut self,
        displays: &[DisplayDescriptor],
    ) -> Vec<(u16, u16)> {
        let mut remapped: Vec<(u16, u16)> = Vec::new();
        let find_live_id = |handle: &VirtualDisplayHandle| -> Option<u16> {
            let dev = handle.device_name()?;
            displays
                .iter()
                .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
                .map(|d| d.id)
        };
        if let Some(super_handle) = self.super_screen.as_mut()
            && let Some(live_id) = find_live_id(super_handle)
            && super_handle.display_id != live_id
        {
            remapped.push((super_handle.display_id, live_id));
            super_handle.display_id = live_id;
        }
        for handle in self.extend_slots.values_mut() {
            if let Some(live_id) = find_live_id(handle)
                && handle.display_id != live_id
            {
                remapped.push((handle.display_id, live_id));
                handle.display_id = live_id;
            }
        }
        if remapped.is_empty() {
            return remapped;
        }
        let mut migrated = Vec::new();
        for &(old_id, new_id) in &remapped {
            if let Some(profile) = self.subscribed_displays.remove(&old_id) {
                migrated.push((new_id, profile));
            }
        }
        for (new_id, profile) in migrated {
            self.subscribed_displays.entry(new_id).or_insert(profile);
        }
        remapped
    }

    /// 在新会话重连时重新纳管此前因「断开远控后保留虚拟显示器」留存的虚拟屏句柄，
    /// 返回 `(adopted, still_retained, discarded_offline)`。
    ///
    /// 严格安全约束：
    /// 1. 仅接管能在 `live_displays` 中按稳定设备名精确确认在线身份的虚拟屏，并刷新为实时 `display_id`；
    ///    若原设备已离线或已被外部移除（即便旧数字 ID 被另一块屏复用），绝不按旧 ID 误纳管，
    ///    归入 `discarded_offline` 供调用方记录告警日志并清理；
    /// 2. 若目标槽位或独占超级屏正被其他活跃会话占用（归属冲突），绝不抢占，也绝不丢失该句柄，
    ///    而是原样放入 `still_retained` 交由上层放回 `retained_virtual_displays`。
    pub(crate) fn adopt_retained_handles(
        &mut self,
        handles: Vec<VirtualDisplayHandle>,
        live_displays: &[DisplayDescriptor],
        occupied_extend_slots: &BTreeSet<u8>,
        other_session_has_super_screen: bool,
        other_session_has_any_virtual: bool,
    ) -> (
        Vec<VirtualDisplayHandle>,
        Vec<VirtualDisplayHandle>,
        Vec<VirtualDisplayHandle>,
    ) {
        let mut adopted = Vec::new();
        let mut still_retained = Vec::new();
        let mut discarded_offline = Vec::new();
        for mut handle in handles {
            let Some(dev) = handle.device_name() else {
                discarded_offline.push(handle);
                continue;
            };
            let Some(live) = live_displays
                .iter()
                .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            else {
                // 原虚拟屏已离线或被外部移除：显式上报至 discarded_offline，杜绝复用旧 ID 误操作其他屏幕。
                discarded_offline.push(handle);
                continue;
            };
            handle.display_id = live.id;
            match handle.mode {
                VirtualDisplayMode::SuperScreenExclusive => {
                    if other_session_has_any_virtual
                        || self.super_screen.is_some()
                        || !self.extend_slots.is_empty()
                    {
                        still_retained.push(handle);
                    } else {
                        self.super_screen = Some(handle.clone());
                        adopted.push(handle);
                    }
                }
                VirtualDisplayMode::Extend => {
                    if usize::from(handle.slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                        discarded_offline.push(handle);
                        continue;
                    }
                    if other_session_has_super_screen
                        || occupied_extend_slots.contains(&handle.slot)
                        || self.super_screen.is_some()
                        || self.extend_slots.contains_key(&handle.slot)
                    {
                        still_retained.push(handle);
                    } else {
                        self.extend_slots.insert(handle.slot, handle.clone());
                        adopted.push(handle);
                    }
                }
            }
        }
        (adopted, still_retained, discarded_offline)
    }

    /// 摘出本会话持有的超级屏与逆序扩展屏句柄并同步清理对应分窗订阅，供编排器按全局归属表执行安全还原。
    pub(crate) fn take_all_handles_for_teardown(
        &mut self,
    ) -> (
        Option<VirtualDisplayHandle>,
        Vec<(u8, VirtualDisplayHandle)>,
    ) {
        let super_handle = self.super_screen.take();
        if let Some(ref handle) = super_handle {
            self.subscribed_displays.remove(&handle.display_id);
        }
        let slots_desc: Vec<u8> = self.extend_slots.keys().copied().rev().collect();
        let mut extend_handles = Vec::with_capacity(slots_desc.len());
        for slot in slots_desc {
            if let Some(handle) = self.extend_slots.remove(&slot) {
                self.subscribed_displays.remove(&handle.display_id);
                extend_handles.push((slot, handle));
            }
        }
        (super_handle, extend_handles)
    }

    /// 返回当前单会话内所有已订阅的 `(display_id -> StreamProfile)` 映射快照。
    pub fn subscribed_displays(&self) -> &BTreeMap<u16, StreamProfile> {
        &self.subscribed_displays
    }

    /// 登记或更新单个显示器的分窗视频流订阅。
    pub fn subscribe_display(
        &mut self,
        display_id: u16,
        profile: StreamProfile,
    ) -> Result<(), AppError> {
        profile.validate()?;
        self.subscribed_displays.insert(display_id, profile);
        Ok(())
    }

    /// 退订指定副屏视频流（关闭独立副屏窗口时调用，不影响主会话或其他已订阅屏幕）。
    pub fn unsubscribe_display(&mut self, display_id: u16) -> bool {
        self.subscribed_displays.remove(&display_id).is_some()
    }

    /// 按槽位挂载或更新扩展虚拟屏，或互斥切换至独占超级屏。
    pub fn attach_virtual_display(
        &mut self,
        port: &dyn VirtualDisplayPort,
        physical_display_count: usize,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let requested_slot = spec.slot;
        let width = spec.width;
        let height = spec.height;
        let refresh_hz = spec.refresh_hz;
        let mode = spec.mode;
        if width == 0 || height == 0 || refresh_hz == 0 {
            return Err(AppError::InvalidState(
                "虚拟显示器宽高与刷新率均必须大于 0".to_owned(),
            ));
        }

        match mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                // 切入独占超级屏前，先按槽位逆序安全卸下所有已挂载的扩展虚拟屏。
                self.detach_all_extend_slots(port)?;
                if let Some(prev_super) = self.super_screen.as_ref() {
                    match port.detach_virtual_display(prev_super) {
                        Ok(()) | Err(AppError::NotFound(_)) => {
                            let old_id = prev_super.display_id;
                            self.subscribed_displays.remove(&old_id);
                            self.super_screen = None;
                        }
                        Err(err) => return Err(err),
                    }
                }
                let mut handle = port.attach_virtual_display(VirtualDisplaySpec::super_screen(
                    width, height, refresh_hz,
                ))?;
                handle.mode = VirtualDisplayMode::SuperScreenExclusive;
                self.super_screen = Some(handle.clone());
                Ok(handle)
            }
            VirtualDisplayMode::Extend => {
                // 若此前处于独占超级屏模式，先退出超级屏再挂载扩展虚拟屏。
                if let Some(prev_super) = self.super_screen.as_ref() {
                    match port.detach_virtual_display(prev_super) {
                        Ok(()) | Err(AppError::NotFound(_)) => {
                            let old_id = prev_super.display_id;
                            self.subscribed_displays.remove(&old_id);
                            self.super_screen = None;
                        }
                        Err(err) => return Err(err),
                    }
                }

                let target_slot = self.resolve_extend_slot(requested_slot)?;
                let replacing_same_slot = self.extend_slots.contains_key(&target_slot);

                if !replacing_same_slot {
                    if self.extend_slots.len() >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                        return Err(AppError::InvalidState(format!(
                            "扩展虚拟显示器数量已达上限（最多 {MAX_EXTEND_VIRTUAL_DISPLAYS} 块）"
                        )));
                    }
                    let total_after =
                        physical_display_count.saturating_add(self.extend_slots.len() + 1);
                    if total_after > MAX_TOTAL_DISPLAYS {
                        return Err(AppError::InvalidState(format!(
                            "显示器总数已达上限（物理屏 {physical_display_count} 块 + 虚拟屏最多合计 {MAX_TOTAL_DISPLAYS} 块）"
                        )));
                    }
                } else if let Some(existing) = self.extend_slots.get(&target_slot) {
                    // 仅更新同一槽位自身的旧句柄，绝不触碰其他槽位的扩展虚拟屏！
                    match port.detach_virtual_display(existing) {
                        Ok(()) | Err(AppError::NotFound(_)) => {
                            let old_id = existing.display_id;
                            self.subscribed_displays.remove(&old_id);
                            self.extend_slots.remove(&target_slot);
                        }
                        Err(err) => return Err(err),
                    }
                }

                let mut handle = port.attach_virtual_display(VirtualDisplaySpec::extend(
                    target_slot,
                    width,
                    height,
                    refresh_hz,
                ))?;
                handle.slot = target_slot;
                handle.mode = VirtualDisplayMode::Extend;
                self.extend_slots.insert(target_slot, handle.clone());
                Ok(handle)
            }
        }
    }

    /// 精确拔除指定 `display_id` 对应的单块虚拟显示器（保留其余虚拟屏与主屏完好无损）。
    pub fn detach_by_display_id(
        &mut self,
        port: &dyn VirtualDisplayPort,
        display_id: u16,
    ) -> Result<VirtualDisplayHandle, AppError> {
        if let Some(super_handle) = self.super_screen.as_ref()
            && super_handle.display_id == display_id
        {
            match port.detach_virtual_display(super_handle) {
                Ok(()) | Err(AppError::NotFound(_)) => {
                    let removed = self.super_screen.take().expect("checked some");
                    self.subscribed_displays.remove(&display_id);
                    return Ok(removed);
                }
                Err(err) => return Err(err),
            }
        }

        let slot = self
            .extend_slots
            .iter()
            .find_map(|(&slot_idx, handle)| (handle.display_id == display_id).then_some(slot_idx))
            .ok_or_else(|| AppError::NotFound(format!("未找到已激活的虚拟显示器 #{display_id}")))?;

        let handle = self
            .extend_slots
            .get(&slot)
            .cloned()
            .expect("slot just matched");
        match port.detach_virtual_display(&handle) {
            Ok(()) | Err(AppError::NotFound(_)) => {
                self.extend_slots.remove(&slot);
                self.subscribed_displays.remove(&display_id);
                Ok(handle)
            }
            Err(err) => Err(err),
        }
    }

    /// 逆序卸载本会话持有的全部扩展虚拟屏与超级屏，精确恢复物理显示器拓扑。
    pub fn restore_all_for_session(
        &mut self,
        port: &dyn VirtualDisplayPort,
    ) -> Result<(), AppError> {
        let mut first_error: Option<AppError> = None;

        if let Some(super_handle) = self.super_screen.as_ref() {
            match port.restore_physical_topology(super_handle) {
                Ok(()) | Err(AppError::NotFound(_)) => {
                    self.subscribed_displays.remove(&super_handle.display_id);
                    self.super_screen = None;
                }
                Err(err) => first_error = Some(err),
            }
        }

        let slots_desc: Vec<u8> = self.extend_slots.keys().copied().rev().collect();
        for slot in slots_desc {
            if let Some(handle) = self.extend_slots.get(&slot) {
                match port.restore_physical_topology(handle) {
                    Ok(()) | Err(AppError::NotFound(_)) => {
                        self.subscribed_displays.remove(&handle.display_id);
                        self.extend_slots.remove(&slot);
                    }
                    Err(err) if first_error.is_none() => first_error = Some(err),
                    Err(_) => {}
                }
            }
        }

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(())
        }
    }

    fn detach_all_extend_slots(&mut self, port: &dyn VirtualDisplayPort) -> Result<(), AppError> {
        let slots_desc: Vec<u8> = self.extend_slots.keys().copied().rev().collect();
        for slot in slots_desc {
            if let Some(handle) = self.extend_slots.get(&slot) {
                match port.detach_virtual_display(handle) {
                    Ok(()) | Err(AppError::NotFound(_)) => {
                        self.subscribed_displays.remove(&handle.display_id);
                        self.extend_slots.remove(&slot);
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(())
    }

    fn resolve_extend_slot(&self, requested_slot: u8) -> Result<u8, AppError> {
        if requested_slot == AUTO_VIRTUAL_DISPLAY_SLOT {
            for candidate in 0..(MAX_EXTEND_VIRTUAL_DISPLAYS as u8) {
                if !self.extend_slots.contains_key(&candidate) {
                    return Ok(candidate);
                }
            }
            return Err(AppError::InvalidState(format!(
                "扩展虚拟显示器数量已达上限（最多 {MAX_EXTEND_VIRTUAL_DISPLAYS} 块）"
            )));
        }
        if usize::from(requested_slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
            return Err(AppError::InvalidState(format!(
                "扩展虚拟显示器槽位 #{requested_slot} 越界（仅允许 0..{}）",
                MAX_EXTEND_VIRTUAL_DISPLAYS - 1
            )));
        }
        Ok(requested_slot)
    }
}
