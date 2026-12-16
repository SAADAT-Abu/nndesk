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
    host::slot_ownership::is_opaque_display_token,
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

    /// 在拓扑编号对齐前，把底层 PnP 重启产生的旧输出名映射同步到已存句柄令牌，
    /// 避免句柄仍携带重启前的 `\\.\DISPLAY#` 名称而无法按稳定设备身份认领新编号。
    pub(crate) fn apply_device_rebindings(&mut self, rebindings: &[(String, String)]) {
        if rebindings.is_empty() {
            return;
        }
        for handle in self
            .super_screen
            .iter_mut()
            .chain(self.extend_slots.values_mut())
        {
            rewrite_handle_device_rebinding(handle, rebindings);
        }
    }

    /// 根据最新系统显示器拓扑中的设备名（如 `\\.\DISPLAY2`）对齐全部活跃虚拟屏句柄的真实 `display_id`，
    /// 返回所有发生重映射的 `(old_id, new_id)` 列表供上层同步活跃屏编号。
    ///
    /// 设计意图：在多块扩展虚拟屏中关闭前序虚拟屏时，Windows DXGI/GDI 会对剩余活跃显示器重新从 0 顺序编号；
    /// 按设备名自动校正 `handle.display_id` 与分窗订阅映射，可防止后续关闭剩余虚拟屏时出现编号漂移。
    ///
    /// 唯一性约束（根因修复）：编号是重绑、退订与按 id 定位的唯一键。若前序虚拟屏已离线、未确认或已超时，
    /// 而另一块屏（含新热插拔物理屏、其他会话的屏）占用了它的旧号，在线屏必须保留自己的编号，
    /// 该句柄则让位到按槽位区分的保留占位号；否则后续重映射会把在线屏的主流与订阅一起迁给这个句柄，
    /// 回滚也会按同一编号误删订阅。只保留“无设备名句柄的合成屏”与旧式不透明令牌的既有身份契约。
    pub(crate) fn reconcile_display_ids(
        &mut self,
        displays: &[DisplayDescriptor],
    ) -> Vec<(u16, u16)> {
        // (槽位, 旧编号, 枚举中恰一匹配的真实编号, 是否可保留在线合成编号)，
        // 顺序与后续句柄写入顺序严格一致。
        let entries: Vec<(u8, u16, Option<u16>, bool)> = self
            .super_screen
            .iter()
            .chain(self.extend_slots.values())
            .map(|handle| {
                let target = handle
                    .device_name()
                    .and_then(|name| unique_virtual_display_id(displays, name));
                let keeps_online = owns_synthetic_display_entry(handle, displays);
                (handle.slot, handle.display_id, target, keeps_online)
            })
            .collect();
        // 全部在线屏编号（含物理屏、其他会话的屏）都必须被保留：未确认/离线句柄的旧号
        // 若正被某块在线屏占用，它只能让位；否则后一步会把该屏的主流与订阅一起迁给这个句柄。
        let online_ids: BTreeSet<u16> = displays.iter().map(|display| display.id).collect();
        let mut claimed: BTreeSet<u16> = BTreeSet::new();
        // 在线屏优先占用真实编号；同名重名导致同一编号被多块屏认领时，后来者让位。
        let mut assigned: Vec<Option<u16>> =
            entries.iter().map(|(_, _, target, _)| *target).collect();
        for (index, (_, _, target, _)) in entries.iter().enumerate() {
            if let Some(id) = target
                && !claimed.insert(*id)
            {
                assigned[index] = None;
            }
        }
        let mut finals: Vec<u16> = Vec::with_capacity(entries.len());
        for (index, (slot, old, _, keeps_online)) in entries.iter().enumerate() {
            let final_id = match assigned[index] {
                Some(id) => id,
                // 旧号未被其他句柄占用，且（不在线、或属于自身合成描述）时保留；
                // 否则改取与全部在线编号隔离的保留占位号（无可用候选时保留旧号，不静默丢句柄）。
                None if !claimed.contains(old) && (!online_ids.contains(old) || *keeps_online) => {
                    *old
                }
                None => reserved_display_id(*slot, |id| {
                    claimed.contains(&id) || online_ids.contains(&id)
                })
                .unwrap_or(*old),
            };
            claimed.insert(final_id);
            finals.push(final_id);
        }
        let remapped: Vec<(u16, u16)> = entries
            .iter()
            .zip(finals.iter())
            .filter(|((_, old, _, _), new)| old != *new)
            .map(|((_, old, _, _), new)| (*old, *new))
            .collect();
        if remapped.is_empty() {
            return remapped;
        }
        // 先按顺序写入句柄，再一次性搬移订阅，支持 A/B 目标号互相占用的重排。
        let mut cursor = finals.into_iter();
        if let Some(handle) = self.super_screen.as_mut()
            && let Some(id) = cursor.next()
        {
            handle.display_id = id;
        }
        for handle in self.extend_slots.values_mut() {
            if let Some(id) = cursor.next() {
                handle.display_id = id;
            }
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

    /// 拓扑已刷新时按设备名排除占用旧编号的过期句柄，枚举尚未完成时仍保护新挂载的槽位。
    pub(crate) fn contains_display_id(
        &self,
        display_id: u16,
        live: Option<&DisplayDescriptor>,
    ) -> bool {
        self.find_display_handle(display_id, live).is_some()
    }

    /// 归属判断与实际卸载必须选中同一个设备，避免旧槽位先于重编号后的在线设备命中。
    /// 宿主合成拓扑时展示名并非设备名，仅允许已登记的不透明令牌匹配该编号的完整占位名称与型号。
    fn find_display_handle(
        &self,
        display_id: u16,
        live: Option<&DisplayDescriptor>,
    ) -> Option<&VirtualDisplayHandle> {
        self.super_screen
            .iter()
            .chain(self.extend_slots.values())
            .find(|handle| {
                handle.display_id == display_id
                    && live.is_none_or(|display| {
                        display.is_virtual
                            && (handle
                                .device_name()
                                .is_none_or(|name| name.eq_ignore_ascii_case(&display.name))
                                || (display.model_name.as_deref() == Some("nnDesk Virtual")
                                    && is_opaque_display_token(&handle.token)
                                    && display.name
                                        == format!("NNDesk Virtual Display #{display_id}")))
                    })
            })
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

    /// 仅摘出待还原的句柄，待驱动成功且拓扑核对后再退订，避免误删复用旧编号的新屏订阅。
    pub(crate) fn take_all_handles_for_teardown(
        &mut self,
    ) -> (
        Option<VirtualDisplayHandle>,
        Vec<(u8, VirtualDisplayHandle)>,
    ) {
        let super_handle = self.super_screen.take();
        let extend_handles = std::mem::take(&mut self.extend_slots)
            .into_iter()
            .rev()
            .collect();
        (super_handle, extend_handles)
    }

    /// 失败项的订阅始终保留，只需恢复句柄即可按原槽位重试。
    pub(crate) fn restore_handle_after_failed_teardown(&mut self, handle: VirtualDisplayHandle) {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                self.super_screen = Some(handle);
            }
            VirtualDisplayMode::Extend => {
                self.extend_slots.insert(handle.slot, handle);
            }
        }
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

    /// 先校验扩展槽位与配额，避免请求被拒时丢失独占屏及其订阅。
    /// 扩展屏以驱动实际分配的槽位登记，零号槽同样有效，令牌格式不参与选槽。
    /// 返回槽位异常时拒绝登记，只允许按可核实的新设备身份回滚，不能凭错误槽号拆屏。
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
                    self.detach_by_display_id(port, prev_super.display_id)?;
                }
                let mut handle = port.attach_virtual_display(VirtualDisplaySpec::super_screen(
                    width, height, refresh_hz,
                ))?;
                handle.mode = VirtualDisplayMode::SuperScreenExclusive;
                self.super_screen = Some(handle.clone());
                Ok(handle)
            }
            VirtualDisplayMode::Extend => {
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
                    if let Some(prev_super) = self.super_screen.as_ref() {
                        self.detach_by_display_id(port, prev_super.display_id)?;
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
                let invalid = if usize::from(handle.slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                    Some(AppError::InvalidState(format!(
                        "驱动返回的扩展虚拟显示器槽位 #{} 越界",
                        handle.slot
                    )))
                } else if self.extend_slots.contains_key(&handle.slot) {
                    Some(AppError::Conflict(format!(
                        "驱动返回的扩展虚拟显示器槽位 #{} 已被占用",
                        handle.slot
                    )))
                } else {
                    None
                };
                if let Some(error) = invalid {
                    if self.is_distinct_device(&handle)
                        && let Err(rollback) = port.detach_virtual_display(&handle)
                        && !matches!(rollback, AppError::NotFound(_))
                    {
                        return Err(AppError::Internal(format!(
                            "{error}，新屏回滚失败：{rollback}"
                        )));
                    }
                    return Err(error);
                }
                handle.mode = VirtualDisplayMode::Extend;
                self.extend_slots.insert(handle.slot, handle.clone());
                Ok(handle)
            }
        }
    }

    /// 驱动只按槽位给出临时编号（Windows IddCx 为 `slot + 1`），第二块屏的临时号会与第一块已重绑的真实号，
    /// 甚至与在线物理屏编号重复。等待真实身份回填期间按槽位改用高位保留号，使重绑与退订只命中本次新屏，
    /// 既不迁移原屏编号与订阅，也不会因同号让 `active_handles` 无法定位当前主流。
    /// 占位号只存在于会话内部，真实编号回填后即失效，因此不写入对外拓扑，也不参与跨会话归属。
    pub(crate) fn ensure_unique_display_id(
        &mut self,
        handle: &VirtualDisplayHandle,
        live: &[DisplayDescriptor],
    ) -> VirtualDisplayHandle {
        // 先摘出本次登记的句柄，避免把自身编号当作冲突来源。
        let stored = match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => self.super_screen.take(),
            VirtualDisplayMode::Extend => self.extend_slots.remove(&handle.slot),
        };
        let Some(mut updated) = stored else {
            return handle.clone();
        };
        let taken = |id: u16| {
            live.iter().any(|display| display.id == id)
                || self
                    .super_screen
                    .iter()
                    .chain(self.extend_slots.values())
                    .any(|item| item.display_id == id)
        };
        if taken(updated.display_id)
            && let Some(reserved) = reserved_display_id(updated.slot, taken)
        {
            updated.display_id = reserved;
        }
        match updated.mode {
            VirtualDisplayMode::SuperScreenExclusive => self.super_screen = Some(updated.clone()),
            VirtualDisplayMode::Extend => {
                self.extend_slots.insert(updated.slot, updated.clone());
            }
        }
        updated
    }

    /// 为本次拓扑提交规划旧编号到真实编号的完整对应关系，只按稳定设备身份匹配。
    ///
    /// 设计原因：真实主机会在追加虚拟屏时把既有屏整体重排（例如 A: 2 -> 3、新屏 B 占用 2）。
    /// 若提交前只判断“目标编号是否已被其他句柄占用”，合法重排会被永久拒绝；而直接放宽又会让
    /// 两块屏绑到同一编号。这里先要求每个可定位句柄在枚举中恰有一块同名虚拟屏，再要求规划后的
    /// 编号两两不同；旧句柄编号本身重合或目标编号仍重复时返回 `None`，由调用方保持拒绝且不产生局部写入。
    /// 约束：调用方确认计划后才交给 `apply_displays_locked` 在同一临界区完成原子迁移，本方法不修改任何状态。
    pub(crate) fn plan_display_rebind(
        &self,
        displays: &[DisplayDescriptor],
    ) -> Option<Vec<(u16, u16)>> {
        let mut plan = Vec::new();
        for handle in self.super_screen.iter().chain(self.extend_slots.values()) {
            let target = handle
                .device_name()
                .and_then(|name| unique_virtual_display_id(displays, name));
            plan.push((handle.display_id, target.unwrap_or(handle.display_id)));
        }
        let mut olds: Vec<u16> = plan.iter().map(|(old, _)| *old).collect();
        let mut finals: Vec<u16> = plan.iter().map(|(_, new)| *new).collect();
        olds.sort_unstable();
        olds.dedup();
        finals.sort_unstable();
        finals.dedup();
        (olds.len() == plan.len() && finals.len() == plan.len()).then_some(plan)
    }

    /// 以挂载前后的“槽位 + 工作模式 + 令牌”差集定位本次请求新建的句柄。
    ///
    /// 设计原因：驱动临时编号会在重排或重绑后失效，不能用作身份；只有在差集恰为一个句柄时才返回，
    /// 多个同时新增（并发请求或状态已污染）时由调用方放弃定向回收，交给会话级还原处理。
    pub(crate) fn newly_attached_handle(
        before: &[VirtualDisplayHandle],
        after: &[VirtualDisplayHandle],
    ) -> Option<VirtualDisplayHandle> {
        let mut created = after.iter().filter(|handle| {
            !before.iter().any(|old| {
                old.slot == handle.slot && old.mode == handle.mode && old.token == handle.token
            })
        });
        let first = created.next()?;
        created.next().is_none().then(|| first.clone())
    }

    /// 按槽位、工作模式与令牌定向卸载本次尝试的句柄，绝不依赖可能重排或复用的编号。
    ///
    /// 设计原因：驱动临时号会在热插拔重排后与已迁移的旧屏重合；若按编号卸载，可能拆掉另一块屏
    /// 并删掉它的订阅。这里先按（槽位 + 模式 + 令牌）确认存储句柄仍是本次尝试创建的那一块，
    /// 再仅移除该句柄与其自身订阅；句柄已被替换或已不在槽位表中时不做任何动作。
    pub(crate) fn detach_exact(
        &mut self,
        port: &dyn VirtualDisplayPort,
        expected: &VirtualDisplayHandle,
    ) -> Result<bool, AppError> {
        let stored = self
            .super_screen
            .iter()
            .chain(self.extend_slots.values())
            .find(|handle| {
                handle.slot == expected.slot
                    && handle.mode == expected.mode
                    && handle.token == expected.token
            })
            .cloned();
        let Some(stored) = stored else {
            return Ok(false);
        };
        match port.detach_virtual_display(&stored) {
            Ok(()) | Err(AppError::NotFound(_)) => {
                match stored.mode {
                    VirtualDisplayMode::SuperScreenExclusive => {
                        if self
                            .super_screen
                            .as_ref()
                            .is_some_and(|handle| handle.token == stored.token)
                        {
                            self.super_screen = None;
                        }
                    }
                    VirtualDisplayMode::Extend => {
                        if self
                            .extend_slots
                            .get(&stored.slot)
                            .is_some_and(|handle| handle.token == stored.token)
                        {
                            self.extend_slots.remove(&stored.slot);
                        }
                    }
                }
                self.subscribed_displays.remove(&stored.display_id);
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    /// 仅接受明确的系统设备路径，令牌缺失、纯槽号、编号复用或设备重名时都保留现场。
    fn is_distinct_device(&self, handle: &VirtualDisplayHandle) -> bool {
        let identity = |item: &VirtualDisplayHandle| {
            let name = item.device_name()?.to_ascii_lowercase();
            let (platform, suffix) = if let Some(number) = name.strip_prefix(r"\\.\display") {
                ("windows", number)
            } else {
                let number = name.strip_prefix("cgdisplay:")?;
                ("macos", number.strip_prefix("virtual:").unwrap_or(number))
            };
            let number = suffix.parse::<u32>().ok()?;
            (number != 0 && number.to_string() == suffix).then_some((platform, number))
        };
        let Some(device) = identity(handle) else {
            return false;
        };
        self.extend_slots.values().all(|existing| {
            existing.display_id != handle.display_id
                && identity(existing).is_some_and(|known| known != device)
        })
    }

    /// 保留未提供拓扑快照的调用入口，控制路由使用带设备身份校验的卸载路径。
    pub fn detach_by_display_id(
        &mut self,
        port: &dyn VirtualDisplayPort,
        display_id: u16,
    ) -> Result<VirtualDisplayHandle, AppError> {
        self.detach_in_topology(port, display_id, None)
    }

    /// 同号设备身份不符时拒绝兜底，只有驱动确认卸载或离线后才释放对应槽位与订阅。
    pub(crate) fn detach_in_topology(
        &mut self,
        port: &dyn VirtualDisplayPort,
        display_id: u16,
        live: Option<&DisplayDescriptor>,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let Some(handle) = self.find_display_handle(display_id, live).cloned() else {
            if self.contains_display_id(display_id, None) {
                return Err(AppError::Conflict(format!(
                    "显示器 #{display_id} 的设备身份已变化，请刷新后重试"
                )));
            }
            return Err(AppError::NotFound(format!(
                "未找到已激活的虚拟显示器 #{display_id}"
            )));
        };
        match port.detach_virtual_display(&handle) {
            Ok(()) | Err(AppError::NotFound(_)) => {
                match handle.mode {
                    VirtualDisplayMode::SuperScreenExclusive => self.super_screen = None,
                    VirtualDisplayMode::Extend => {
                        self.extend_slots.remove(&handle.slot);
                    }
                }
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

/// 按槽位派生不会被在线编号占用的保留编号，供“等待身份确认”与“离线让位”共用。
///
/// 设计原因：驱动临时编号与重排后的真实编号随时可能变化，会话内必须先有一个永不与真实编号重叠的占位区间，
/// 重绑、退订与按 id 定位才能始终精确命中单一设备；占位号不进对外拓扑，真实编号回填即失效。
fn reserved_display_id(slot: u8, taken: impl Fn(u16) -> bool) -> Option<u16> {
    let slot = u16::from(slot);
    (0..=MAX_EXTEND_VIRTUAL_DISPLAYS as u16)
        .map(|offset| u16::MAX.saturating_sub(slot).saturating_sub(offset))
        .find(|candidate| !taken(*candidate))
}

/// 宿主合成的无设备名占位屏只以编号表示身份：判断当前句柄能否据此保留在线编号。
///
/// 设计原因：物理屏或其他设备名明确的在线屏永远不属于虚拟句柄，若让未确认/离线句柄占用它们的编号，
/// 后续重映射会把这些屏的主流与订阅一起迁走。但有两类句柄本来就没有稳定设备路径，编号是它唯一的身份载体：
/// ① 设备名为空的句柄；② 旧式不透明令牌（无 `=`/路径分隔符，如历史持久化句柄与测试替身）。
/// 只要该编号在线条目是虚拟屏，就承认这是它自己的合成描述（与 `find_display_handle` / `exclusive_snapshot` 的旧契约一致）；
/// 生产驱动的 `slot=…;device=…` 令牌始终带稳定路径，因此永远靠设备名认身、对任何在线编号让位。
fn owns_synthetic_display_entry(
    handle: &VirtualDisplayHandle,
    displays: &[DisplayDescriptor],
) -> bool {
    let id = handle.display_id;
    let Some(online) = displays.iter().find(|display| display.id == id) else {
        return false;
    };
    online.is_virtual && (handle.device_name().is_none() || is_opaque_display_token(&handle.token))
}

/// 按链式映射重写句柄令牌中的设备名，保留 `slot=N` 前缀与无设备名/不透明令牌原样。
///
/// 设计原因：PnP 重启映射可能是多次操作链式累积（`A -> B` 后又 `B -> C`），必须一次折叠到
/// 最终设备名，且在映射对命中句柄时保留槽位归属信息。
pub(super) fn rewrite_handle_device_rebinding(
    handle: &mut VirtualDisplayHandle,
    rebindings: &[(String, String)],
) {
    let Some(original) = handle.device_name().map(str::to_owned) else {
        return;
    };
    let mut current = original.clone();
    for (old, new) in rebindings {
        if old.eq_ignore_ascii_case(&current) {
            current = new.clone();
        }
    }
    if current.eq_ignore_ascii_case(&original) {
        return;
    }
    let slot = handle
        .token
        .split(';')
        .find_map(|segment| segment.trim().strip_prefix("slot=").map(str::trim));
    handle.token = match slot {
        Some(slot) => format!("slot={slot};device={current}"),
        None => current,
    };
}

/// 枚举中恰有一块虚拟屏使用该稳定设备名时才承认其真实编号；缺失或重名都视为身份无法确定。
///
/// 设计原因：重绑、卸载与重排判断都必须先确认身份，这里是唯一的判定入口，
/// 避免各处自行“取第一个同名”而把重名屏当成同一设备。
fn unique_virtual_display_id(displays: &[DisplayDescriptor], device_name: &str) -> Option<u16> {
    let mut matches = displays
        .iter()
        .filter(|display| display.is_virtual && display.name.eq_ignore_ascii_case(device_name));
    let id = matches.next()?.id;
    matches.next().is_none().then_some(id)
}
