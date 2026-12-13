//! 被控端跨会话虚拟显示器槽位归属表、物理拓扑快照自愈与同对端断线重连顶替回收。
//!
//! 根因设计说明：
//! 1. **同对端重连顶替（Supersede）**：移动端/桌面端因 Wi-Fi↔5G 切网在 QUIC 20s idle timeout 之前用同一
//!    `peer_endpoint` 重新完成鉴权握手时，立即摘除同角色（带视频 vs 纯 Plane 0+3 免视频）的僵尸旧会话，
//!    先行同步还原旧会话独占的虚拟屏并清洗残留虚拟屏拓扑，再有界（200ms）关闭旧传输，杜绝双编码器并存与新握手阻塞；
//! 2. **全局槽位归属保护（`VirtualDisplaySlotRegistry`）**：记录每个扩展槽位 `0..3` 与 `SuperScreenExclusive`
//!    当前归属的权威 `SessionId`，任何滞后到达的旧会话清理或跨会话并发请求均无法误拆其他活跃会话已接管的虚拟屏；
//! 3. **严格单向锁序**：凡同时涉及硬件拓扑操作与内存状态更新时，统一遵循 `virtual_display_op_lock -> state` 单向锁序，
//!    且绝不跨 `.await` 持有同步互斥锁。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use nndesk_domain::{EndpointIdentity, MAX_EXTEND_VIRTUAL_DISPLAYS, SessionId, VirtualDisplayMode};
use nndesk_protocol::DisplayDescriptor;

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    host::{
        display_slots::{AUTO_VIRTUAL_DISPLAY_SLOT, SessionVirtualDisplaySlots},
        host_orchestrator::{ActiveHostSession, HostSessionOrchestrator},
    },
    ports::media::VirtualDisplayHandle,
};

/// 顶替旧会话时关闭可能已黑洞化的旧 QUIC 连接的最大等待预算，防止拖慢新连接握手。
const SUPERSEDED_TRANSPORT_CLOSE_BUDGET: Duration = Duration::from_millis(200);

/// 跨会话虚拟显示器硬件槽位与独占超级屏归属登记表。
#[derive(Clone, Debug, Default)]
pub(crate) struct VirtualDisplaySlotRegistry {
    extend_slot_owners: BTreeMap<u8, SessionId>,
    super_screen_owner: Option<SessionId>,
    pending_revocations: Vec<VirtualDisplayHandle>,
}

impl VirtualDisplaySlotRegistry {
    /// 创建空的跨会话虚拟屏槽位归属表。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 返回当前由其他活跃会话（`!= session_id`）占用的全部扩展虚拟屏槽位集合。
    pub(crate) fn occupied_slots_excluding(&self, session_id: SessionId) -> BTreeSet<u8> {
        self.extend_slot_owners
            .iter()
            .filter_map(|(&slot, &owner)| (owner != session_id).then_some(slot))
            .collect()
    }

    /// 判断是否存在其他活跃会话正持有独占超级屏。
    pub(crate) fn has_other_session_super_screen(&self, session_id: SessionId) -> bool {
        self.super_screen_owner
            .is_some_and(|owner| owner != session_id)
    }

    /// 判断是否存在其他活跃会话正持有超级屏或任意扩展虚拟屏。
    pub(crate) fn has_other_session_virtual_displays(&self, session_id: SessionId) -> bool {
        self.super_screen_owner
            .is_some_and(|owner| owner != session_id)
            || self
                .extend_slot_owners
                .values()
                .any(|&owner| owner != session_id)
    }

    /// 为指定会话解析并校验目标虚拟屏槽位，拦截跨会话槽位冲突与独占超级屏抢占。
    pub(crate) fn resolve_slot_for_session(
        &self,
        session_slots: &SessionVirtualDisplaySlots,
        session_id: SessionId,
        requested_slot: u8,
        mode: VirtualDisplayMode,
    ) -> Result<u8, AppError> {
        match mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                if self.has_other_session_virtual_displays(session_id) {
                    return Err(AppError::Conflict(
                        "当前其他活跃远控会话正占用虚拟显示器，禁止抢占独占超级屏".to_owned(),
                    ));
                }
                Ok(0)
            }
            VirtualDisplayMode::Extend => {
                if self
                    .super_screen_owner
                    .is_some_and(|owner| owner != session_id)
                {
                    return Err(AppError::Conflict(
                        "当前已有其他远控会话处于独占超级屏模式，无法并发挂载扩展虚拟屏".to_owned(),
                    ));
                }
                let occupied_by_others = self.occupied_slots_excluding(session_id);
                if requested_slot == AUTO_VIRTUAL_DISPLAY_SLOT {
                    for candidate in 0..(MAX_EXTEND_VIRTUAL_DISPLAYS as u8) {
                        if !session_slots.has_extend_slot(candidate)
                            && !occupied_by_others.contains(&candidate)
                        {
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
                if occupied_by_others.contains(&requested_slot) {
                    return Err(AppError::Conflict(format!(
                        "虚拟显示器槽位 #{requested_slot} 正被另一活跃会话占用"
                    )));
                }
                Ok(requested_slot)
            }
        }
    }

    /// 在驱动挂载成功后登记槽位或独占超级屏的最新权威归属。
    pub(crate) fn record_attached(&mut self, session_id: SessionId, handle: &VirtualDisplayHandle) {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                self.extend_slot_owners
                    .retain(|_, owner| *owner != session_id);
                self.super_screen_owner = Some(session_id);
            }
            VirtualDisplayMode::Extend => {
                if self.super_screen_owner == Some(session_id) {
                    self.super_screen_owner = None;
                }
                self.extend_slot_owners.insert(handle.slot, session_id);
            }
        }
    }

    /// 释放单个已卸载句柄的归属记录，返回该句柄释放前是否确属本会话所有。
    pub(crate) fn release_detached_handle(
        &mut self,
        session_id: SessionId,
        handle: &VirtualDisplayHandle,
    ) -> bool {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                if self.super_screen_owner == Some(session_id) {
                    self.super_screen_owner = None;
                    true
                } else {
                    false
                }
            }
            VirtualDisplayMode::Extend => {
                if self.extend_slot_owners.get(&handle.slot) == Some(&session_id) {
                    self.extend_slot_owners.remove(&handle.slot);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// 在会话退出或 `RestoreDisplays` 时原子认领仍归属 `session_id` 的虚拟屏句柄并解除登记；
    /// 若某槽位已被新会话接管，则自动跳过该句柄防止滞后清理误还原新会话屏幕。
    pub(crate) fn claim_owned_handles_for_teardown(
        &mut self,
        session_id: SessionId,
        slots: &mut SessionVirtualDisplaySlots,
    ) -> Vec<VirtualDisplayHandle> {
        let (super_handle, extend_handles) = slots.take_all_handles_for_teardown();
        let mut owned = Vec::new();
        if let Some(handle) = super_handle
            && self.super_screen_owner == Some(session_id)
        {
            self.super_screen_owner = None;
            owned.push(handle);
        }
        for (slot, handle) in extend_handles {
            if self.extend_slot_owners.get(&slot) == Some(&session_id) {
                self.extend_slot_owners.remove(&slot);
                owned.push(handle);
            }
        }
        owned
    }

    /// 整机退出由端口统一清理，不能把此前的强制撤销重试带到下一轮运行。
    pub(crate) fn clear_all(&mut self) {
        self.extend_slot_owners.clear();
        self.super_screen_owner = None;
        self.pending_revocations.clear();
    }
}

/// 从显示器列表中提取全部非虚拟物理显示器，并确保非空时至少有一块标记为主屏供恢复兜底。
pub(crate) fn extract_physical_displays(displays: &[DisplayDescriptor]) -> Vec<DisplayDescriptor> {
    let mut physical: Vec<DisplayDescriptor> =
        displays.iter().filter(|d| !d.is_virtual).cloned().collect();
    if !physical.is_empty() && !physical.iter().any(|d| d.is_primary) {
        physical[0].is_primary = true;
    }
    physical
}

/// 从缓存拓扑中剔除刚卸载的虚拟显示器 `display_id`；若独占超级屏退出导致列表为空则回填最近已知物理屏快照。
pub(crate) fn purge_detached_virtual_displays(
    current_displays: &mut Vec<DisplayDescriptor>,
    last_physical: &[DisplayDescriptor],
    detached_ids: &[u16],
) {
    if detached_ids.is_empty() {
        return;
    }
    current_displays.retain(|d| !(d.is_virtual && detached_ids.contains(&d.id)));
    if current_displays.is_empty() && !last_physical.is_empty() {
        *current_displays = last_physical.to_vec();
    } else if !current_displays.is_empty() && !current_displays.iter().any(|d| d.is_primary) {
        if let Some(first_phys) = current_displays.iter_mut().find(|d| !d.is_virtual) {
            first_phys.is_primary = true;
        } else {
            current_displays[0].is_primary = true;
        }
    }
}

/// 按稳定设备名在最新拓扑中解析实际被卸载虚拟屏的真实 `display_id`，避免重编号后按旧数字 ID 误清复用该编号的其他虚拟屏。
pub(super) fn resolve_detached_display_ids_in_topology(
    current_displays: &[DisplayDescriptor],
    detached_handles: &[VirtualDisplayHandle],
) -> Vec<u16> {
    let mut ids = Vec::with_capacity(detached_handles.len());
    for handle in detached_handles {
        let Some(dev) = handle.device_name() else {
            continue;
        };
        if let Some(id) = current_displays
            .iter()
            .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            .map(|d| d.id)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

/// 单屏关闭与断开清理共用判定，避免将 Windows 设备路径、macOS 显示标识或复合令牌当作不透明令牌。
pub(super) fn is_opaque_display_token(token: &str) -> bool {
    let token = token.trim();
    !token.is_empty() && !token.contains(['=', '\\', '/', ':'])
}

impl HostSessionOrchestrator {
    /// 按 `virtual_display_op_lock -> state` 锁序原子认领并还原指定会话仍持有的全部虚拟显示器，同步净化缓存拓扑。
    ///
    /// 约束：`force_restore == true`（如宿主主动撤销/踢出远控会话）必须无条件卸载虚拟屏；
    /// 先解除会话归属，再按驱动结果提交缓存变更，强制撤销失败的句柄不得参与重连接管。
    /// 仅旧式不透明令牌允许通过独占快照回填物理屏，避免同号新设备被误清。
    pub(crate) fn restore_session_owned_displays(
        &self,
        session_id: SessionId,
        display_slots: &mut SessionVirtualDisplaySlots,
        force_restore: bool,
    ) -> Result<(), AppError> {
        let vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let (owned_handles, exclusive_snapshot) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let handles = guard
                .slot_registry
                .claim_owned_handles_for_teardown(session_id, display_slots);
            if !force_restore && guard.keep_virtual_displays_on_disconnect {
                for handle in handles {
                    let same_identity = guard.retained_virtual_displays.iter().any(|existing| {
                        (!handle.token.is_empty() && existing.token == handle.token)
                            || (handle.device_name().is_some()
                                && existing.device_name().is_some_and(|dev| {
                                    dev.eq_ignore_ascii_case(handle.device_name().unwrap_or(""))
                                }))
                    });
                    if same_identity {
                        continue;
                    }
                    // 即使同 `(mode, slot)` 已存在其他设备名句柄，也绝不静默丢弃，避免驱动层虚拟屏泄漏。
                    guard.retained_virtual_displays.push(handle);
                }
                return Ok(());
            }
            let exclusive_snapshot = match (handles.as_slice(), guard.config.displays.as_slice()) {
                ([handle], [display])
                    if handle.mode == VirtualDisplayMode::SuperScreenExclusive
                        && is_opaque_display_token(&handle.token)
                        && display.is_virtual
                        && display.is_primary
                        && display.id == handle.display_id =>
                {
                    Some(display.clone())
                }
                _ => None,
            };
            (handles, exclusive_snapshot)
        };
        self.restore_claimed_displays(&vdd_guard, owned_handles, force_restore, exclusive_snapshot)
    }

    /// 握手采样拓扑前总是重试强制撤销，常驻开关只决定是否同时清理普通暂存屏。
    pub(crate) fn cleanup_retained_virtual_displays_if_disabled(&self) -> Result<(), AppError> {
        let vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let (revoked, retained) = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let revoked = std::mem::take(&mut guard.slot_registry.pending_revocations);
            let retained = if guard.keep_virtual_displays_on_disconnect {
                Vec::new()
            } else {
                std::mem::take(&mut guard.retained_virtual_displays)
            };
            (revoked, retained)
        };
        let revoke_result = self.restore_claimed_displays(&vdd_guard, revoked, true, None);
        let retained_result = self.restore_claimed_displays(&vdd_guard, retained, false, None);
        revoke_result.and(retained_result)
    }

    /// 持有硬件操作锁但不带状态锁调用驱动，返回后按最新设备名对账。失败项留在原策略对应的重试队列。
    /// 旧端口仅有不透明令牌时，只有刚认领的唯一独占主屏明确卸载成功且完整快照未变，才能回填物理屏。
    fn restore_claimed_displays(
        &self,
        _vdd_guard: &std::sync::MutexGuard<'_, ()>,
        handles: Vec<VirtualDisplayHandle>,
        force_restore: bool,
        exclusive_snapshot: Option<DisplayDescriptor>,
    ) -> Result<(), AppError> {
        if handles.is_empty() {
            return Ok(());
        }
        let mut detached_handles = Vec::with_capacity(handles.len());
        let mut retry_handles = Vec::new();
        let mut first_error: Option<AppError> = None;
        let mut restored_exclusive = None;
        for handle in handles {
            let result = match self.virtual_display_port.as_deref() {
                None => Err(AppError::InvalidState(
                    "当前主机未启用虚拟显示器能力".to_owned(),
                )),
                Some(_) if handle.token.trim().is_empty() => Err(AppError::InvalidState(
                    "无法确认待卸载虚拟显示器身份".to_owned(),
                )),
                Some(port) => port.restore_physical_topology(&handle),
            };
            match result {
                Ok(()) => {
                    restored_exclusive = exclusive_snapshot.as_ref();
                    detached_handles.push(handle);
                }
                Err(AppError::NotFound(_)) => detached_handles.push(handle),
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                    retry_handles.push(handle);
                }
            }
        }

        {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let mut detached_ids =
                resolve_detached_display_ids_in_topology(&guard.config.displays, &detached_handles);
            if detached_ids.is_empty()
                && let Some(snapshot) = restored_exclusive
                && guard.config.displays == std::slice::from_ref(snapshot)
            {
                detached_ids.push(snapshot.id);
            }
            let last_physical = guard.last_physical_displays.clone();
            purge_detached_virtual_displays(
                &mut guard.config.displays,
                &last_physical,
                &detached_ids,
            );
            let pending = if force_restore {
                &mut guard.slot_registry.pending_revocations
            } else {
                &mut guard.retained_virtual_displays
            };
            for handle in retry_handles {
                let handle_dev = handle.device_name().map(str::to_ascii_lowercase);
                let already_retained = pending.iter().any(|existing| {
                    (!handle.token.is_empty() && existing.token == handle.token)
                        || handle_dev.as_deref().is_some_and(|dev| {
                            existing
                                .device_name()
                                .is_some_and(|edev| edev.eq_ignore_ascii_case(dev))
                        })
                });
                if !already_retained {
                    pending.push(handle);
                }
            }
        }

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(())
        }
    }

    /// 当同一 `peer_endpoint` 的新视频远控会话（`!supported_codecs.is_empty()`）完成鉴权后，
    /// 立即顶替并回收该对端残留的旧视频会话（同步还原其独占虚拟屏、净化拓扑并有界 200ms 关闭黑洞旧连接），
    /// 同时保留同对端并发打开的免视频 Plane 0+3 轻量工具连接不受影响。
    pub(crate) async fn supersede_same_peer_video_sessions(
        &self,
        peer_id: &EndpointIdentity,
        deadline: ShutdownDeadline,
    ) {
        let superseded: Vec<ActiveHostSession> = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let stale_ids: Vec<SessionId> = guard
                .sessions
                .iter()
                .filter_map(|(&sid, entry)| {
                    (entry.record.peer_endpoint == *peer_id
                        && !entry.record.peer_capabilities.supported_codecs.is_empty())
                    .then_some(sid)
                })
                .collect();
            stale_ids
                .into_iter()
                .filter_map(|sid| guard.sessions.remove(&sid))
                .collect()
        };

        for mut stale in superseded {
            let _ = self.restore_session_owned_displays(
                stale.record.session_id,
                &mut stale.display_slots,
                false,
            );
            let close_until = deadline
                .as_instant()
                .min(Instant::now() + SUPERSEDED_TRANSPORT_CLOSE_BUDGET);
            let _ = tokio::time::timeout(
                SUPERSEDED_TRANSPORT_CLOSE_BUDGET,
                stale.transport.close(
                    "superseded by newer desktop session from same peer",
                    close_until,
                ),
            )
            .await;
        }
    }
}
