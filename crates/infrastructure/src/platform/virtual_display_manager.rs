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

/// 只接受平台生成的正十进制后缀，避免将合成名或带符号的伪设备名判为已离线。
fn valid_device_number(number: &str) -> bool {
    !number.starts_with(['+', '0']) && number.parse::<u32>().is_ok()
}

/// macOS 句柄与枚举分别使用短名和带 virtual 的长名，比较时保留完整 CG 设备号，避免截断为会话编号。
fn cg_virtual_device(name: &str) -> Option<&str> {
    let suffix = name.strip_prefix("cgdisplay:")?;
    let number = suffix.strip_prefix("virtual:").unwrap_or(suffix);
    valid_device_number(number).then_some(number)
}

/// Windows 设备名不区分大小写，macOS 仅允许同一虚拟设备的两种官方后端表示互认。
fn same_device_name(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
        || cg_virtual_device(left).is_some_and(|id| cg_virtual_device(right) == Some(id))
}

/// 实现 `VirtualDisplayPort` 的多槽位虚拟屏与超级屏拓扑安全管理器。
#[derive(Clone)]
pub struct SystemVirtualDisplayPort {
    backend: Arc<dyn VirtualDisplayDriverBackend>,
    state: Arc<Mutex<VirtualDisplayRuntimeState>>,
    mount_lock: Arc<Mutex<()>>,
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
    /// 同一驱动的挂载串行执行，避免等待设备到达期间阻塞状态查询。
    pub fn new() -> Self {
        Self {
            backend: Self::default_platform_backend(),
            state: Arc::new(Mutex::new(VirtualDisplayRuntimeState::default())),
            mount_lock: Arc::default(),
            state_path: None,
            uses_os_backend: true,
        }
    }

    /// 落盘仅改变恢复路径，沿用生产后端及同一套挂载互斥约束。
    pub fn with_state_file(state_path: PathBuf) -> Self {
        Self {
            state_path: Some(state_path),
            ..Self::new()
        }
    }

    /// 按编译目标平台选择默认虚拟屏驱动后端（macOS 选 `MacVirtualDisplayBackend`，其余选 `WindowsDisplayBackend`）。
    fn default_platform_backend() -> Arc<dyn VirtualDisplayDriverBackend> {
        #[cfg(target_os = "macos")]
        return Arc::new(crate::platform::mac_virtual_display::MacVirtualDisplayBackend::new());
        #[cfg(not(target_os = "macos"))]
        Arc::new(crate::platform::virtual_display::WindowsDisplayBackend::new())
    }

    /// 注入后端仍需共享挂载锁，保证克隆端口不会同时认领一个槽位。
    pub fn with_backend(backend: Arc<dyn VirtualDisplayDriverBackend>) -> Self {
        Self {
            backend,
            state: Arc::new(Mutex::new(VirtualDisplayRuntimeState::default())),
            mount_lock: Arc::default(),
            state_path: None,
            uses_os_backend: false,
        }
    }

    /// 保留注入后端的挂载约束，仅额外打开持久化恢复。
    pub fn with_backend_and_state_file(
        backend: Arc<dyn VirtualDisplayDriverBackend>,
        state_path: PathBuf,
    ) -> Self {
        Self {
            state_path: Some(state_path),
            ..Self::with_backend(backend)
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

    /// 在驱动调用前拒绝复用已登记的槽位，串行覆盖检查到登记，避免新请求覆盖旧屏所有权。
    pub fn attach_slot_with_owner(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        owner: VirtualDisplayOwnerKind,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        let mount = self
            .mount_lock
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "虚拟显示器挂载锁已中毒".to_owned(),
            })?;
        self.attach_slot_with_owner_locked(&mount, slot, spec, mode, owner)
    }

    /// 已持有 `mount_lock` 时执行合并恢复状态、防覆写校验、驱动插屏与状态落盘，消除选槽与挂载间的 TOCTOU 竞态。
    fn attach_slot_with_owner_locked(
        &self,
        _mount: &std::sync::MutexGuard<'_, ()>,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        owner: VirtualDisplayOwnerKind,
    ) -> Result<VirtualDisplayHandle, AppError> {
        self.merge_persisted()?;
        let live_snapshot = self.backend.capture_topology_snapshot()?;
        let (virt_count, claimed, need_base) = {
            let g = self.lock_state()?;
            if g.is_slot_occupied(slot) {
                return Err(AppError::Conflict(format!(
                    "虚拟屏槽位 {slot} 已被占用，请选择其他槽位"
                )));
            }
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

    /// 两条卸载路径共用离线判据，只有唯一在线虚拟设备可继续操作，歧义和查询失败都须保留状态。
    fn require_online_virtual_device(&self, device: &str) -> Result<(), AppError> {
        let adapters = self
            .backend
            .enumerate_adapters()
            .map_err(|err| AppError::InvalidState(format!("无法核验虚拟屏 {device}：{err}")))?;
        let mut matches = adapters
            .iter()
            .filter(|item| same_device_name(&item.device_name, device));
        let offline = match (matches.next(), matches.next()) {
            (Some(adapter), None) if adapter.detected_virtual_driver.is_some() => {
                if adapter.active {
                    return Ok(());
                }
                true
            }
            (Some(_), _) => false,
            (None, _) => {
                device
                    .to_ascii_uppercase()
                    .strip_prefix(r"\\.\DISPLAY")
                    .is_some_and(valid_device_number)
                    || cg_virtual_device(device).is_some()
            }
        };
        if offline {
            return Err(AppError::NotFound(format!(
                "虚拟显示设备 {device} 已确认离线"
            )));
        }
        Err(AppError::InvalidState(format!(
            "无法确认虚拟屏 {device} 的设备身份，请刷新显示器列表后重试"
        )))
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
    /// 手动请求在 `mount_lock` 临界区内先合并恢复记录再按统一占槽口径（活跃句柄 + 底层 IddCx 槽位）选空槽，
    /// 避免默认槽 0 与已持久化的底层槽位记录或并发挂载的无头主屏发生冲突。
    fn create_or_activate(
        &self,
        mut spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        let mount = self
            .mount_lock
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "虚拟显示器挂载锁已中毒".to_owned(),
            })?;
        self.merge_persisted()?;
        let slot = {
            let g = self.lock_state()?;
            let free = usize::from(spec.slot) < MAX_EXTENDED_VIRTUAL_DISPLAYS
                && !g.is_slot_occupied(spec.slot);
            if free { spec.slot } else { g.next_free_slot()? }
        };
        let mode = if spec.make_primary || spec.mode == VirtualDisplayMode::SuperScreenExclusive {
            VirtualDisplayMountMode::SuperScreenExclusive
        } else {
            VirtualDisplayMountMode::Extended
        };
        spec.slot = slot;
        self.attach_slot_with_owner_locked(
            &mount,
            slot,
            spec,
            mode,
            VirtualDisplayOwnerKind::UserManual,
        )
    }

    /// 受管和孤儿入口都在选定目标时核验实时占用，保留无引用时的回收与防窥初始化失败回滚路径。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.merge_persisted()?;
        let (matched, restore_base, restore_ccd) = {
            let g = self.lock_state()?;
            let found = g
                .active_handles
                .iter()
                .find(|item| !handle.token.trim().is_empty() && item.token == handle.token)
                .cloned();
            if let Some(target) = &found {
                let slot = VirtualDisplayRuntimeState::effective_slot(target);
                let owner = g.slot_owners.get(&slot);
                if owner == Some(&VirtualDisplayOwnerKind::HeadlessPrimary)
                    && g.headless_session_refs > 0
                {
                    return Err(AppError::InvalidState(
                        "无头会话正在使用此屏，最后一个会话断开后将自动回收".to_owned(),
                    ));
                }
                if g.privacy_reused_slot == Some(slot)
                    || (owner == Some(&VirtualDisplayOwnerKind::PrivacyTakeover)
                        && g.privacy_takeover_refs > 0)
                {
                    return Err(AppError::InvalidState(
                        "防窥模式正在使用此屏，请先退出防窥模式".to_owned(),
                    ));
                }
            }
            let last = g.active_handles.len() == 1 && found.is_some();
            (
                found,
                last.then(|| g.baseline_snapshot.clone()).flatten(),
                last.then(|| g.baseline_ccd_snapshot.clone()).flatten(),
            )
        };
        let Some(target) = matched else {
            let device = handle.device_name().ok_or_else(|| {
                AppError::InvalidState("虚拟屏令牌缺少设备身份，请刷新显示器列表后重试".to_owned())
            })?;
            self.require_online_virtual_device(device)?;
            return Err(AppError::InvalidState(format!(
                "设备 {device} 仍在线，但句柄已失效，请刷新显示器列表后重试"
            )));
        };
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

    /// 受管屏统一走句柄保护检查，避免孤儿卸载绕过占用约束或将会话编号作为 macOS 托管键。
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
            let mut matches = g.active_handles.iter().filter(|item| {
                item.device_name()
                    .is_some_and(|dev| same_device_name(dev, trimmed_dev))
            });
            let matched = matches.next();
            if let Some(handle) = matched {
                let slot = VirtualDisplayRuntimeState::effective_slot(handle);
                if matches.next().is_some() {
                    return Err(AppError::InvalidState(format!(
                        "多个槽位对应设备 {trimmed_dev}，请刷新显示器列表后重试"
                    )));
                }
                if g.slot_owners.get(&slot) == Some(&VirtualDisplayOwnerKind::PrivacyTakeover) {
                    return Err(AppError::InvalidState(
                        "防窥专用屏将由防窥模式自动释放".to_owned(),
                    ));
                }
            }
            matched.cloned()
        };
        if let Some(found) = matched {
            return self.restore_physical_topology(&found);
        }
        self.require_online_virtual_device(trimmed_dev)?;
        if cg_virtual_device(&trimmed_dev.to_ascii_lowercase()).is_some() {
            return Err(AppError::InvalidState(
                "未找到此 macOS 虚拟屏的托管句柄，请刷新显示器列表后重试".to_owned(),
            ));
        }
        let fallback = VirtualDisplayHandle::new(display_id, format!("device={trimmed_dev}"));
        self.backend.destroy_virtual_display(&fallback)?;
        Ok(())
    }

    /// 全量卸载所有活跃虚拟显示器并三级保底恢复物理显示拓扑基线。
    fn restore_all(&self) -> Result<(), AppError> {
        drain_all_virtual_displays_on_port(self)
    }
}
