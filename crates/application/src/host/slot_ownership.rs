//! 被控端跨会话虚拟显示器槽位归属表、物理拓扑快照自愈与同对端断线重连顶替回收。
//!
//! 根因设计说明：
//! 1. 仅在同端点、同用途、同逻辑会话的新代次完成协商后原子换主；失败时原有虚拟屏与传输保持不变。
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

    /// 清空全部归属登记（供宿主整机 `shutdown_all` 使用）。
    pub(crate) fn clear_all(&mut self) {
        self.extend_slot_owners.clear();
        self.super_screen_owner = None;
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

impl HostSessionOrchestrator {
    /// 按 `virtual_display_op_lock -> state` 锁序原子认领并还原指定会话仍持有的全部虚拟显示器，同步净化缓存拓扑。
    pub(crate) fn restore_session_owned_displays(
        &self,
        session_id: SessionId,
        display_slots: &mut SessionVirtualDisplaySlots,
    ) -> Result<(), AppError> {
        let _vdd_guard = self
            .virtual_display_op_lock
            .lock()
            .expect("virtual display op mutex poisoned");
        let owned_handles = {
            let mut guard = self.state.lock().expect("host state mutex poisoned");
            let handles = guard
                .slot_registry
                .claim_owned_handles_for_teardown(session_id, display_slots);
            let detached_ids: Vec<u16> = handles.iter().map(|h| h.display_id).collect();
            let last_physical = guard.last_physical_displays.clone();
            purge_detached_virtual_displays(
                &mut guard.config.displays,
                &last_physical,
                &detached_ids,
            );
            handles
        };

        let Some(port) = self.virtual_display_port.as_deref() else {
            return Ok(());
        };
        let mut first_error: Option<AppError> = None;
        for handle in &owned_handles {
            match port.restore_physical_topology(handle) {
                Ok(()) | Err(AppError::NotFound(_)) => {}
                Err(err) if first_error.is_none() => first_error = Some(err),
                Err(_) => {}
            }
        }
        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(())
        }
    }

    /// 在准入锁内只读检查所有权，握手写失败时无需回滚驱动或恢复旧连接。
    pub(crate) fn check_slot_owner(
        &self,
        peer_id: &EndpointIdentity,
        purpose: crate::ports::transport::ConnectionPurpose,
        claim: Option<(uuid::Uuid, u64)>,
    ) -> Result<Option<SessionId>, AppError> {
        let guard = self.state.lock().expect("host state mutex poisoned");
        if purpose == crate::ports::transport::ConnectionPurpose::StandaloneApp
            && let Some((id, _)) = claim
            && guard
                .revoked_app_claims
                .iter()
                .any(|(peer, revoked)| peer == peer_id && *revoked == id)
        {
            return Err(AppError::PermissionDenied(
                "单应用会话已由被控端撤权".into(),
            ));
        }
        let Some(owner) = guard
            .sessions
            .values()
            .map(|entry| &entry.record)
            .find(|record| record.owns_interactive_slot())
        else {
            return Ok(None);
        };
        if owner.peer_endpoint == *peer_id
            && owner.connection_purpose == purpose
            && claim.is_some_and(|(id, generation)| {
                id == owner.logical_session_id && generation > owner.session_generation
            })
        {
            Ok(Some(owner.session_id))
        } else {
            Err(AppError::Conflict(format!(
                "SessionConflict {{ active_kind: {:?} }}",
                owner.connection_purpose
            )))
        }
    }

    /// 先按驱动锁序恢复旧屏，再于同一临界区换主。驱动失败时保留旧连接与未成功卸载的槽位。
    pub(crate) fn commit_admission(
        &self,
        replaced: Option<SessionId>,
        incoming: ActiveHostSession,
    ) -> Result<Option<ActiveHostSession>, AppError> {
        let _hardware = replaced.map(|_| {
            self.virtual_display_op_lock
                .lock()
                .expect("virtual display op mutex poisoned")
        });
        let mut guard = self.state.lock().expect("host state mutex poisoned");
        let state = &mut *guard;
        if let Some(id) = replaced
            && let Some(owner) = state.sessions.get_mut(&id)
            && owner.record.is_desktop_video_session()
            && let Some(port) = self.virtual_display_port.as_deref()
        {
            let before = owner.display_slots.active_handles();
            let result = owner.display_slots.restore_all_for_session(port);
            let remaining = owner.display_slots.active_handles();
            let detached: Vec<_> = before
                .iter()
                .filter(|handle| {
                    !remaining
                        .iter()
                        .any(|current| current.display_id == handle.display_id)
                })
                .filter(|handle| state.slot_registry.release_detached_handle(id, handle))
                .map(|handle| handle.display_id)
                .collect();
            purge_detached_virtual_displays(
                &mut state.config.displays,
                &state.last_physical_displays,
                &detached,
            );
            owner.record.subscribed_displays = owner.display_slots.subscribed_displays().clone();
            result?;
        }
        let stale = replaced.and_then(|id| state.remove_session(id));
        state.sessions.insert(incoming.record.session_id, incoming);
        Ok(stale)
    }

    /// 仅关闭已经原子摘出的精确旧连接，黑洞网络不得无限拖住新连接。
    pub(crate) async fn retire_superseded(stale: ActiveHostSession, deadline: ShutdownDeadline) {
        let close_until = deadline
            .as_instant()
            .min(Instant::now() + SUPERSEDED_TRANSPORT_CLOSE_BUDGET);
        let _ = tokio::time::timeout(
            SUPERSEDED_TRANSPORT_CLOSE_BUDGET,
            stale
                .transport
                .close("superseded by authenticated reconnect", close_until),
        )
        .await;
    }
}
