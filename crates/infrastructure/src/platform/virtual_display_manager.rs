//! 多槽位虚拟显示器、所有权隔离（`HeadlessPrimary` / `PrivacyTakeover` / `UserManual`）与多会话引用计数安全管理器。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_domain::VirtualDisplayMode;

use crate::{
    error::InfraError,
    platform::{
        state_watchdog::{
            recover_lingering_global_state_on_startup,
            recover_lingering_global_state_with_custom_healer,
        },
        virtual_display::{
            DisplayTopologySnapshot, VirtualDisplayDriverBackend, VirtualDisplayOwnerKind,
            VirtualDisplayProbeReport, device_name_from_token, probe_from_adapters,
        },
        virtual_display_state::*,
        virtual_display_topology::validate_virtual_display_spec,
        win_idd_driver::*,
        win_privacy_curtain::{acquire_privacy_takeover_on_port, release_privacy_takeover_on_port},
    },
};

/// 最后一个认证会话断开后，无头自动主虚拟屏保留等待断线重连的宽限期（15 秒）。
pub const HEADLESS_RECLAIM_GRACE: Duration = Duration::from_secs(15);

/// 实现 `VirtualDisplayPort` 的多槽位虚拟屏与超级屏拓扑安全管理器。
#[derive(Clone)]
pub struct SystemVirtualDisplayPort {
    backend: Arc<dyn VirtualDisplayDriverBackend>,
    state: Arc<Mutex<VirtualDisplayRuntimeState>>,
    state_path: Option<PathBuf>,
    uses_os_backend: bool,
}

impl Default for SystemVirtualDisplayPort {
    /// 构造默认生产虚拟显示器管理器。
    fn default() -> Self {
        Self::new()
    }
}

impl SystemVirtualDisplayPort {
    /// 构造绑定当前操作系统默认生产虚拟显示器驱动后端的管理器。
    pub fn new() -> Self {
        Self {
            backend: Self::default_platform_backend(),
            state: Arc::new(Mutex::new(VirtualDisplayRuntimeState::default())),
            state_path: None,
            uses_os_backend: true,
        }
    }

    /// 构造启用跨进程恢复状态落盘（`virtual_display_state.json`）的虚拟显示器管理器。
    pub fn with_state_file(state_path: PathBuf) -> Self {
        Self {
            backend: Self::default_platform_backend(),
            state: Arc::new(Mutex::new(VirtualDisplayRuntimeState::default())),
            state_path: Some(state_path),
            uses_os_backend: true,
        }
    }

    /// 按编译目标平台选择默认虚拟屏驱动后端（macOS 选 `MacVirtualDisplayBackend`，其余选 `WindowsDisplayBackend`）。
    fn default_platform_backend() -> Arc<dyn VirtualDisplayDriverBackend> {
        #[cfg(target_os = "macos")]
        return Arc::new(crate::platform::mac_virtual_display::MacVirtualDisplayBackend::new());
        #[cfg(not(target_os = "macos"))]
        Arc::new(crate::platform::virtual_display::WindowsDisplayBackend::new())
    }

    /// 注入自定义驱动后端。
    pub fn with_backend(backend: Arc<dyn VirtualDisplayDriverBackend>) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(VirtualDisplayRuntimeState::default())),
            state_path: None,
            uses_os_backend: false,
        }
    }

    /// 注入自定义驱动后端并启用跨进程持久化状态文件。
    pub fn with_backend_and_state_file(
        backend: Arc<dyn VirtualDisplayDriverBackend>,
        state_path: PathBuf,
    ) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(VirtualDisplayRuntimeState::default())),
            state_path: Some(state_path),
            uses_os_backend: false,
        }
    }

    /// 获取底层驱动后端引用供内部模块协同编排。
    pub(crate) fn backend(&self) -> &dyn VirtualDisplayDriverBackend {
        self.backend.as_ref()
    }
    /// 设置用户首选虚拟显示器驱动标识（`None` 或 `"auto"` 表示自动选择）。
    pub fn set_preferred_driver(&self, preferred: Option<String>) {
        self.backend.set_preferred_driver(preferred);
    }
    /// 执行只读显示适配器探测。
    pub fn probe(&self) -> Result<VirtualDisplayProbeReport, AppError> {
        Ok(probe_from_adapters(&self.backend.enumerate_adapters()?))
    }
    /// 执行只读物理拓扑快照采集。
    pub fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, AppError> {
        Ok(self.backend.capture_topology_snapshot()?)
    }
    /// 返回当前活跃虚拟屏句柄列表。
    pub fn active_handles(&self) -> Result<Vec<VirtualDisplayHandle>, AppError> {
        Ok(self.lock_state()?.active_handles.clone())
    }
    /// 返回首次激活前保存的物理拓扑基线快照。
    pub fn saved_baseline_snapshot(&self) -> Result<Option<DisplayTopologySnapshot>, AppError> {
        Ok(self.lock_state()?.baseline_snapshot.clone())
    }
    /// 查询指定虚拟屏槽位当前的所有权分类。
    pub fn slot_owner(&self, slot: u8) -> Result<Option<VirtualDisplayOwnerKind>, AppError> {
        Ok(self.lock_state()?.slot_owners.get(&slot).copied())
    }
    /// 查询当前无头自动主虚拟屏的并发活跃认证会话引用计数。
    pub fn headless_session_ref_count(&self) -> Result<usize, AppError> {
        Ok(self.lock_state()?.headless_session_refs)
    }
    /// 查询当前防窥真熄屏接管（`PrivacyTakeover`）的活跃引用计数。
    pub fn privacy_takeover_ref_count(&self) -> Result<usize, AppError> {
        Ok(self.lock_state()?.privacy_takeover_refs)
    }

    /// 进程冷启动自检入口：防重入幂等还原强杀遗留看门狗状态、虚拟屏槽位、物理屏 DPI 缩放及活动窗口账本。
    pub fn startup_self_heal(&self) -> Result<(), AppError> {
        let Some(root) = self.state_path.as_deref().and_then(std::path::Path::parent) else {
            return self.restore_all();
        };
        if self.uses_os_backend {
            let _ = recover_lingering_global_state_on_startup(root);
        } else {
            let mut hook = || {
                let _ = self.restore_all();
            };
            let _ = recover_lingering_global_state_with_custom_healer(root, Some(&mut hook));
        }
        let vdd_res = self.restore_all();
        let (dpi, _) =
            crate::platform::viewport_ledger::recover_host_display_and_viewport_on_startup(
                root,
                crate::platform::viewport_ledger::OwnerKind::UserWorker,
            )?;
        vdd_res?;
        if !dpi.is_clean() {
            return Err(AppError::from(InfraError::SystemControl {
                action: "recover_physical_display_dpi",
                reason: dpi.failures.join("；"),
            }));
        }
        Ok(())
    }

    /// 无物理显示器（无头主机）单次幂等确保存在 1 块虚拟主屏（已有任意活跃屏时返回 `Ok(None)`）。
    pub fn ensure_headless_primary_display(
        &self,
        w: u32,
        h: u32,
        hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        if self
            .backend
            .capture_topology_snapshot()?
            .active_physical_count()
            > 0
            || !self.active_handles()?.is_empty()
        {
            return Ok(None);
        }
        let spec = VirtualDisplaySpec::super_screen(w, h, hz);
        self.attach_slot_with_owner(
            0,
            spec,
            VirtualDisplayMountMode::HeadlessPrimary,
            VirtualDisplayOwnerKind::HeadlessPrimary,
        )
        .map(Some)
    }

    /// 入站会话鉴权通过后申请或复用无头主虚拟屏（支持多控端并发引用计数，自动作废在途 15s 延迟回收令牌）。
    pub fn acquire_headless_session(
        &self,
        w: u32,
        h: u32,
        hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        self.merge_persisted()?;
        {
            let mut g = self.lock_state()?;
            g.headless_generation = g.headless_generation.wrapping_add(1);
            if let Some(hd) = g.find_handle_by_owner(VirtualDisplayOwnerKind::HeadlessPrimary) {
                g.headless_session_refs = g.headless_session_refs.saturating_add(1);
                return Ok(Some(hd));
            }
        }
        let Some(handle) = self.ensure_headless_primary_display(w, h, hz)? else {
            return Ok(None);
        };
        let mut g = self.lock_state()?;
        g.headless_session_refs = g.headless_session_refs.saturating_add(1);
        g.headless_generation = g.headless_generation.wrapping_add(1);
        Ok(Some(handle))
    }

    /// 认证会话断开时释放一次无头主虚拟屏引用；末个会话断开时返回 `Some(reclaim_epoch)` 供 15s 延迟回收。
    pub fn release_headless_session(&self) -> Result<Option<u64>, AppError> {
        let mut g = self.lock_state()?;
        if g.headless_session_refs == 0 {
            return Ok(None);
        }
        g.headless_session_refs -= 1;
        let idle = g.headless_session_refs == 0
            && g.find_handle_by_owner(VirtualDisplayOwnerKind::HeadlessPrimary)
                .is_some();
        Ok(idle.then(|| {
            g.headless_generation = g.headless_generation.wrapping_add(1);
            g.headless_generation
        }))
    }

    /// 15s 宽限期满后二次原子核验：`active_sessions == 0` 且无重连时才精确卸载 `HeadlessPrimary` 虚拟屏。
    pub fn reclaim_headless_if_idle(
        &self,
        epoch: u64,
        active_sessions: usize,
    ) -> Result<bool, AppError> {
        let target = {
            let g = self.lock_state()?;
            (active_sessions == 0 && g.headless_session_refs == 0 && g.headless_generation == epoch)
                .then(|| g.find_handle_by_owner(VirtualDisplayOwnerKind::HeadlessPrimary))
                .flatten()
        };
        target.map_or(Ok(false), |h| {
            self.restore_physical_topology(&h).map(|()| true)
        })
    }

    /// 开启 `MonitorPowerOff` 真断信号熄屏：挂载或复用虚拟主屏并用 CCD 关断物理屏，同时完整保留用户自建扩展虚拟屏槽位。
    pub fn acquire_privacy_takeover(
        &self,
        w: u32,
        h: u32,
        hz: u16,
    ) -> Result<VirtualDisplayHandle, AppError> {
        acquire_privacy_takeover_on_port(self, w, h, hz)
    }

    /// 退出 `MonitorPowerOff` 真熄屏：先三级保底点亮物理屏（保留用户扩展屏与无头屏），再仅拆卸 `PrivacyTakeover` 专属槽位。
    pub fn release_privacy_takeover(&self) -> Result<(), AppError> {
        release_privacy_takeover_on_port(self)
    }

    /// 按槽位动态挂载虚拟屏（`HeadlessPrimary` 标记为无头所有权，其余默认 `UserManual`）。
    pub fn attach_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let owner = if mode == VirtualDisplayMountMode::HeadlessPrimary {
            VirtualDisplayOwnerKind::HeadlessPrimary
        } else {
            VirtualDisplayOwnerKind::UserManual
        };
        self.attach_slot_with_owner(slot, spec, mode, owner)
    }

    /// 按显式所有权角色动态挂载虚拟屏槽位。
    pub fn attach_slot_with_owner(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        owner: VirtualDisplayOwnerKind,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        self.merge_persisted()?;
        let live_snapshot = self.backend.capture_topology_snapshot()?;
        let (virt_count, claimed, need_base) = {
            let g = self.lock_state()?;
            let c = g
                .active_handles
                .iter()
                .filter_map(|h| device_name_from_token(&h.token).map(str::to_owned))
                .collect::<Vec<_>>();
            (g.active_handles.len(), c, g.baseline_snapshot.is_none())
        };
        let live_ccd = need_base
            .then(|| self.backend.capture_ccd_topology_snapshot())
            .transpose()?
            .flatten();
        let qmode = if owner == VirtualDisplayOwnerKind::PrivacyTakeover {
            VirtualDisplayMountMode::SuperScreenExclusive
        } else {
            mode
        };
        validate_virtual_slot_quota(
            slot,
            virt_count,
            live_snapshot.active_physical_count(),
            qmode,
        )
        .map_err(VirtualDisplayDiagnostic::into_infra_error)?;

        let (mut handle, maybe_idd) = self
            .backend
            .create_virtual_display_in_slot(slot, spec, mode, &claimed)?;
        handle.slot = slot;
        handle.mode = if qmode == VirtualDisplayMountMode::SuperScreenExclusive {
            VirtualDisplayMode::SuperScreenExclusive
        } else {
            VirtualDisplayMode::Extend
        };
        {
            let mut g = self.lock_state()?;
            if need_base && g.baseline_snapshot.is_none() {
                (g.baseline_snapshot, g.baseline_ccd_snapshot) = (Some(live_snapshot), live_ccd);
            }
            g.slot_owners.insert(slot, owner);
            if !g.active_handles.contains(&handle) {
                g.active_handles.push(handle.clone());
            }
            if let Some(idd) = maybe_idd {
                if !g.in_process_slots.contains(&idd.slot) {
                    g.in_process_slots.push(idd.slot);
                }
                if !g.active_idd_slots.iter().any(|s| s.slot == idd.slot) {
                    g.active_idd_slots.push(idd);
                }
            }
        }
        self.sync_persisted()?;
        Ok(handle)
    }

    /// 按槽位号单独拔除指定虚拟屏而不影响其余活跃虚拟屏。
    pub fn detach_slot(&self, slot: u8) -> Result<(), AppError> {
        self.merge_persisted()?;
        let target = self
            .lock_state()?
            .active_handles
            .iter()
            .find(|h| VirtualDisplayRuntimeState::effective_slot(h) == slot)
            .cloned()
            .ok_or_else(|| AppError::NotFound(format!("未找到槽位 slot={slot}")))?;
        self.restore_physical_topology(&target)
    }

    /// 获取虚拟显示器运行时状态互斥锁守卫。
    pub(crate) fn lock_state(
        &self,
    ) -> Result<MutexGuard<'_, VirtualDisplayRuntimeState>, InfraError> {
        self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "虚拟显示器状态锁已中毒".to_owned(),
        })
    }

    /// 合并跨进程持久化状态文件中的遗留句柄与基线快照。
    pub(crate) fn merge_persisted(&self) -> Result<(), InfraError> {
        let Some(ref path) = self.state_path else {
            return Ok(());
        };
        let Some(disk) = load_persisted_state(path)? else {
            return Ok(());
        };
        if disk.active_handles.is_empty() && disk.active_idd_slots.is_empty() {
            let _ = remove_persisted_state(path);
            return Ok(());
        }
        self.lock_state()?.merge_disk(disk);
        Ok(())
    }

    /// 将当前内存态活跃句柄与基线快照同步原子落盘。
    pub(crate) fn sync_persisted(&self) -> Result<(), InfraError> {
        let Some(ref path) = self.state_path else {
            return Ok(());
        };
        save_persisted_state(path, &*self.lock_state()?)
    }
}

impl VirtualDisplayPort for SystemVirtualDisplayPort {
    /// 创建或激活用户手动请求的扩展/独占虚拟显示器。
    fn create_or_activate(
        &self,
        mut spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let slot = {
            let g = self.lock_state()?;
            let free = usize::from(spec.slot) < MAX_EXTENDED_VIRTUAL_DISPLAYS
                && !g
                    .active_handles
                    .iter()
                    .any(|h| VirtualDisplayRuntimeState::effective_slot(h) == spec.slot);
            if free { spec.slot } else { g.next_free_slot()? }
        };
        let mode = if spec.make_primary || spec.mode == VirtualDisplayMode::SuperScreenExclusive {
            VirtualDisplayMountMode::SuperScreenExclusive
        } else {
            VirtualDisplayMountMode::Extended
        };
        spec.slot = slot;
        self.attach_slot_with_owner(slot, spec, mode, VirtualDisplayOwnerKind::UserManual)
    }

    /// 销毁指定虚拟显示器句柄，并在最后一块虚拟屏卸载时恢复物理显示拓扑基线。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.merge_persisted()?;
        let (matched, restore_base, restore_ccd) = {
            let g = self.lock_state()?;
            let has_stable_token = !handle.token.trim().is_empty();
            let found = if has_stable_token {
                // 有稳定令牌时严格全表按 token 精确匹配，绝不回退到可能已被其他虚拟屏复用的数字 display_id。
                g.active_handles
                    .iter()
                    .find(|x| x.token == handle.token)
                    .cloned()
            } else {
                g.active_handles
                    .iter()
                    .find(|x| *x == handle || x.display_id == handle.display_id)
                    .cloned()
            };
            let last = g.active_handles.len() == 1 && found.is_some();
            (
                found,
                last.then(|| g.baseline_snapshot.clone()).flatten(),
                last.then(|| g.baseline_ccd_snapshot.clone()).flatten(),
            )
        };
        let target = matched
            .ok_or_else(|| AppError::NotFound(format!("未找到句柄 id={}", handle.display_id)))?;
        if let Some(ref base) = restore_base {
            self.backend
                .restore_topology_preserving_virtuals(base, restore_ccd.as_ref(), &[])?;
        }
        self.backend.destroy_virtual_display(&target)?;
        let slot = VirtualDisplayRuntimeState::effective_slot(&target);
        self.lock_state()?.remove_slot_records(&target, slot);
        self.sync_persisted()?;
        Ok(())
    }

    /// 兜底拔除尚未登记在当前会话槽位表中的孤儿/预存在虚拟显示器（严格按稳定设备名匹配，绝不按数字 ID 回退）。
    /// 明确区分「身份无法确认」（空名/合成展示名等返回 `InvalidState`）与「已确认离线」（合法设备名已不存在或非活跃返回 `NotFound`）。
    fn detach_untracked_virtual_display(
        &self,
        display_id: u16,
        device_name: &str,
    ) -> Result<(), AppError> {
        self.merge_persisted()?;
        let trimmed_dev = device_name.trim();
        if trimmed_dev.is_empty() {
            return Err(AppError::InvalidState(format!(
                "无法确认虚拟显示器 #{display_id} 的设备身份（设备名为空），已保留当前状态"
            )));
        }
        // 严格按句柄稳定设备名匹配活跃/持久化句柄，绝不回退到可能复用的数字 display_id。
        let matched = {
            let g = self.lock_state()?;
            g.active_handles
                .iter()
                .find(|x| {
                    x.device_name()
                        .is_some_and(|dev| dev.eq_ignore_ascii_case(trimmed_dev))
                })
                .cloned()
        };
        if let Some(found) = matched {
            return self.restore_physical_topology(&found);
        }
        // 校验目标设备名确实对应真实在线虚拟适配器，区分「已确认离线」与「合成名/身份无法确认」。
        let adapters = self.backend.enumerate_adapters()?;
        let matched_adapter = adapters.iter().find(|a| {
            a.device_name.eq_ignore_ascii_case(trimmed_dev) && a.detected_virtual_driver.is_some()
        });
        match matched_adapter {
            Some(adapter) if adapter.active => {
                let fallback_handle =
                    VirtualDisplayHandle::new(display_id, format!("device={trimmed_dev}"));
                self.backend
                    .destroy_virtual_display(&fallback_handle)
                    .map_err(AppError::from)
            }
            Some(_) => Err(AppError::NotFound(format!(
                "虚拟显示设备 {trimmed_dev}（#{display_id}）已确认离线"
            ))),
            None => {
                // 合成显示名称（含空白字符，例如 `NNDesk Virtual Display #1`）无法对应真实显示设备身份，
                // 必须返回 `InvalidState` 以便上层保留状态并提示用户，而非当作已离线清理。
                if trimmed_dev.chars().any(char::is_whitespace) {
                    return Err(AppError::InvalidState(format!(
                        "无法确认虚拟显示器 #{display_id}（{trimmed_dev}）的真实设备身份，已保留当前状态"
                    )));
                }
                Err(AppError::NotFound(format!(
                    "未找到在线虚拟显示设备 {trimmed_dev}（#{display_id}）"
                )))
            }
        }
    }

    /// 全量卸载所有活跃虚拟显示器并三级保底恢复物理显示拓扑基线。
    fn restore_all(&self) -> Result<(), AppError> {
        drain_all_virtual_displays_on_port(self)
    }
}
