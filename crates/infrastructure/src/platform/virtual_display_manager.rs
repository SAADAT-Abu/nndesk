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
            VirtualDisplayProbeReport, probe_from_adapters,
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

/// 合并一条链式设备名重排映射，避免 `A -> B`、`B -> C` 因消费顺序不同丢失最终目标。
fn merge_rebinding_pair(list: &mut Vec<(String, String)>, old: &str, new: &str) {
    if old.eq_ignore_ascii_case(new) {
        return;
    }
    for (_, target) in list.iter_mut() {
        if target.eq_ignore_ascii_case(old) {
            *target = new.to_owned();
        }
    }
    if let Some((_, target)) = list
        .iter_mut()
        .find(|(source, _)| source.eq_ignore_ascii_case(old))
    {
        *target = new.to_owned();
    } else {
        list.push((old.to_owned(), new.to_owned()));
    }
    list.retain(|(source, target)| !source.eq_ignore_ascii_case(target));
}

/// 把最近一次 PnP 重启产生的输出名映射登记到待上游消费队列。
fn queue_device_rebindings(queue: &Mutex<Vec<(String, String)>>, rebindings: &[(String, String)]) {
    if rebindings.is_empty() {
        return;
    }
    let mut guard = queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for (old, new) in rebindings {
        merge_rebinding_pair(&mut guard, old, new);
    }
}

/// 将 PnP 重启后的 `\.\DISPLAY#` 输出名重排映射同步到端口活跃句柄、槽位记录与防窥借用记录。
fn apply_handle_device_rebindings(
    state: &mut VirtualDisplayRuntimeState,
    rebindings: &[(String, String)],
) {
    if rebindings.is_empty() {
        return;
    }
    for (old, new) in rebindings {
        if old.eq_ignore_ascii_case(new) {
            continue;
        }
        for handle in &mut state.active_handles {
            if let Some(device) = device_name_from_token(&handle.token)
                && device.eq_ignore_ascii_case(old)
            {
                handle.token = match slot_from_token(&handle.token) {
                    Some(slot) => format!("slot={slot};device={new}"),
                    None => new.clone(),
                };
            }
        }
        for record in &mut state.active_idd_slots {
            if record.device_name.eq_ignore_ascii_case(old) {
                record.device_name = new.clone();
            }
        }
        for device in &mut state.privacy_reused_devices {
            if device.eq_ignore_ascii_case(old) {
                *device = new.clone();
            }
        }
    }
}

/// 单屏恢复内部错误：保留类型化防黑屏拒绝，供无头空闲回收识别为预期保留。
enum RestorePhysicalError {
    WouldBlackout(String),
    App(AppError),
}

impl RestorePhysicalError {
    fn into_app_error(self) -> AppError {
        match self {
            Self::WouldBlackout(reason) => AppError::Conflict(reason),
            Self::App(err) => err,
        }
    }
}

impl From<AppError> for RestorePhysicalError {
    fn from(err: AppError) -> Self {
        Self::App(err)
    }
}

impl From<InfraError> for RestorePhysicalError {
    fn from(err: InfraError) -> Self {
        match err {
            InfraError::WouldBlackout { reason } => Self::WouldBlackout(reason),
            other => Self::App(other.into()),
        }
    }
}

/// 统一首选驱动的空白与 `auto` 归一化，避免不同平台后端对自动选择产生不同理解。
fn normalize_preferred_driver(preferred: Option<String>) -> Option<String> {
    preferred
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
}

/// 实现 `VirtualDisplayPort` 的多槽位虚拟屏与超级屏拓扑安全管理器。
#[derive(Clone)]
pub struct SystemVirtualDisplayPort {
    backend: Arc<dyn VirtualDisplayDriverBackend>,
    /// 端口层保存同一份首选状态，轻量及 macOS 后端即使没有原生偏好存储也不会静默丢失配置。
    preferred_driver: Arc<Mutex<Option<String>>>,
    state: Arc<Mutex<VirtualDisplayRuntimeState>>,
    mount_lock: Arc<Mutex<()>>,
    pending_device_rebindings: Arc<Mutex<Vec<(String, String)>>>,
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
            preferred_driver: Arc::new(Mutex::new(None)),
            state: Arc::new(Mutex::new(VirtualDisplayRuntimeState::default())),
            mount_lock: Arc::default(),
            pending_device_rebindings: Arc::default(),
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
        // 保留注入后端已有的首选值；若旧实现保存了未经归一化的字面值，同步写回，避免端口与后端读出不同状态。
        let existing = backend.preferred_driver();
        let preferred_driver = normalize_preferred_driver(existing.clone());
        if existing != preferred_driver {
            backend.set_preferred_driver(preferred_driver.clone());
        }
        Self {
            backend,
            preferred_driver: Arc::new(Mutex::new(preferred_driver)),
            state: Arc::new(Mutex::new(VirtualDisplayRuntimeState::default())),
            mount_lock: Arc::default(),
            pending_device_rebindings: Arc::default(),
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
    ///
    /// 端口与原生后端同步更新：前者保证跨平台读回一致，后者保留 Windows 实际选驱所需的控制器状态。
    pub fn set_preferred_driver(&self, preferred: Option<String>) {
        let normalized = normalize_preferred_driver(preferred);
        let mut stored = self
            .preferred_driver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 同一把锁覆盖后端与端口更新，避免并发设置让实际选驱状态和读回状态交错成不同值。
        self.backend.set_preferred_driver(normalized.clone());
        *stored = normalized;
    }
    /// 读取当前首选虚拟显示驱动；`None` 表示自动选择。
    pub fn preferred_driver(&self) -> Option<String> {
        self.preferred_driver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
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

    /// 判断是否仍存在任何防窥接管残留（专属句柄、借用屏或待恢复标记），
    /// 供外层在申请/释放部分失败时登记真实恢复责任而非误以为无副作用。
    pub fn privacy_takeover_residue(&self) -> Result<bool, AppError> {
        let state = self.lock_state()?;
        Ok(state.privacy_takeover_refs > 0
            || state.privacy_reused_slot.is_some()
            || !state.privacy_reused_devices.is_empty()
            || state.privacy_recovery_pending
            || state
                .find_handle_by_owner(VirtualDisplayOwnerKind::PrivacyTakeover)
                .is_some())
    }

    /// 进程冷启动自检入口：防重入幂等还原强杀遗留看门狗状态、虚拟屏槽位、物理屏 DPI 缩放及活动窗口账本。
    pub fn startup_self_heal(&self) -> Result<(), AppError> {
        // 跨进程占用锁必须在任何拆屏/XML/PnP 操作之前检查：其它进程仍持有 MttVDD 活跃屏时
        // 保留其显示与持久化恢复记录，绝不把本地空表误当系统空闲。
        let has_live = {
            let state = self.lock_state()?;
            !state.active_handles.is_empty() || !state.active_idd_slots.is_empty()
        };
        if !has_live && self.backend.mtt_reclamation_busy()? {
            return Err(AppError::from(InfraError::Conflict {
                reason: "MttVDD is in use by another process; the fast startup restore was skipped and the existing displays and restore records were kept"
                    .to_owned(),
            }));
        }
        if !has_live {
            let _ = self.backend.recover_pending_mtt_transaction()?;
        }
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
                reason: dpi.failures.join("; "),
            }));
        }
        Ok(())
    }

    /// 仅面向服务的交互式 Worker 冷启动：先按跨进程锁判定空闲，再恢复遗留槽位，
    /// 无任何 MttVDD 记录时回收空闲驱动（有物理屏则停用，无头唯一显示保持 count=1）。
    pub fn service_worker_startup_self_heal(&self) -> Result<(), AppError> {
        let has_live = {
            let state = self.lock_state()?;
            !state.active_handles.is_empty() || !state.active_idd_slots.is_empty()
        };
        if !has_live && self.backend.mtt_reclamation_busy()? {
            return Err(AppError::from(InfraError::Conflict {
                reason: "MttVDD is in use by another process; the fast startup reclaim was skipped and the existing displays and restore records were kept"
                    .to_owned(),
            }));
        }
        if has_live {
            return Ok(());
        }
        let persisted = self
            .state_path
            .as_deref()
            .map(load_persisted_state)
            .transpose();
        self.startup_self_heal()?;
        let tracked_mtt = persisted?.flatten().is_some_and(|disk| {
            disk.active_idd_slots
                .iter()
                .any(|slot| slot.protocol == IddDriverProtocol::MttVdd)
        });
        if !tracked_mtt {
            self.backend.reset_idle_managed_mtt()?;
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
        target.map_or(Ok(false), |h| match restore_physical_topology_impl(self, &h) {
            Ok(()) => Ok(true),
            Err(RestorePhysicalError::WouldBlackout(reason)) => {
                tracing::debug!(epoch, %reason, "无头主虚拟屏是唯一活跃显示，空闲回收按防黑屏保护保留");
                Ok(false)
            }
            Err(RestorePhysicalError::App(err)) => Err(err),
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

    /// 挂载与防窥均先取操作锁再短暂访问状态簿，禁止持有状态锁等待操作锁或调用后端。
    pub(super) fn lock_mount(&self) -> Result<MutexGuard<'_, ()>, InfraError> {
        self.mount_lock
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "The virtual display mount lock is poisoned".to_owned(),
            })
    }

    /// 显式槽位与自动分配共同使用加锁后的校验入口，避免防窥选槽后递归加锁。
    pub fn attach_slot_with_owner(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        owner: VirtualDisplayOwnerKind,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let mount = self.lock_mount()?;
        self.attach_slot_with_owner_locked(&mount, slot, spec, mode, owner)
    }

    /// 在挂载锁内从同一份合并状态计算配额和设备排除名单，防止选槽时已避开的旧屏在驱动枚举时被重用。
    pub(super) fn attach_slot_with_owner_locked(
        &self,
        _mount: &std::sync::MutexGuard<'_, ()>,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        owner: VirtualDisplayOwnerKind,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        self.merge_persisted()?;
        let live_snapshot = self.backend.capture_topology_snapshot()?;
        let (virt_count, claimed, need_base, records) = {
            let g = self.lock_state()?;
            if g.is_slot_occupied(slot) {
                return Err(AppError::Conflict(format!(
                    "Virtual display slot {slot} is already in use. Choose another slot"
                )));
            }
            (
                g.active_slot_count(&live_snapshot),
                g.claimed_devices(None),
                g.baseline_snapshot.is_none(),
                g.active_idd_slots.clone(),
            )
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

        self.backend.observe_idd_slots(&records, &live_snapshot)?;
        let (mut handle, maybe_idd) = self
            .backend
            .create_virtual_display_in_slot(slot, spec, mode, &claimed)?;
        let rebindings = self.backend.take_device_rebindings()?;
        queue_device_rebindings(&self.pending_device_rebindings, &rebindings);
        handle.slot = slot;
        handle.mode = if qmode == VirtualDisplayMountMode::SuperScreenExclusive {
            VirtualDisplayMode::SuperScreenExclusive
        } else {
            VirtualDisplayMode::Extend
        };
        {
            let mut g = self.lock_state()?;
            apply_handle_device_rebindings(&mut g, &rebindings);
            if need_base && g.baseline_snapshot.is_none() {
                (g.baseline_snapshot, g.baseline_ccd_snapshot) = (Some(live_snapshot), live_ccd);
            }
            g.slot_owners.insert(slot, owner);
            if !g.active_handles.contains(&handle) {
                g.active_handles.push(handle.clone());
            }
            // 归属以句柄为准：预挂载等无驱动记录的屏同样是本进程绑定，不能因磁盘缺失被误判为恢复项。
            if !g.in_process_slots.contains(&slot) {
                g.in_process_slots.push(slot);
            }
            if let Some(idd) = maybe_idd
                && !g.active_idd_slots.iter().any(|s| s.slot == idd.slot)
            {
                g.active_idd_slots.push(idd);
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
            .ok_or_else(|| AppError::NotFound(format!("Slot slot={slot} not found")))?;
        self.restore_physical_topology(&target)
    }

    /// 两条卸载路径共用离线判据，只有唯一在线虚拟设备可继续操作，歧义和查询失败都须保留状态。
    fn require_online_virtual_device(&self, device: &str) -> Result<(), AppError> {
        let adapters = self.backend.enumerate_adapters().map_err(|err| {
            AppError::InvalidState(format!("Cannot verify virtual display {device}: {err}"))
        })?;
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
                "Virtual display device {device} is confirmed offline"
            )));
        }
        Err(AppError::InvalidState(format!(
            "Cannot confirm the device identity of virtual display {device}. Refresh the display list and try again"
        )))
    }

    /// 防窥拓扑核验是否以实时快照为权威：真实平台后端（含 macOS）必须严格；
    /// 只有注入的轻量/模拟后端才允许显式声明为兼容模式，未声明时不会影响真实平台路径。
    pub(super) fn privacy_topology_is_authoritative(&self) -> bool {
        self.uses_os_backend || self.backend.topology_reports_virtual_displays()
    }

    /// 获取虚拟显示器运行时状态互斥锁守卫。
    pub(crate) fn lock_state(
        &self,
    ) -> Result<MutexGuard<'_, VirtualDisplayRuntimeState>, InfraError> {
        self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "The virtual display state lock is poisoned".to_owned(),
        })
    }

    /// 合并跨进程持久化状态文件中的遗留句柄与基线快照。
    /// 合并前先按磁盘权威记录收敛内存态：另一个实例已清理的恢复项不能继续当作自有设备参与归零，
    /// 本进程绑定的槽位与尚未落盘的自有记录不受影响。
    pub(crate) fn merge_persisted(&self) -> Result<(), InfraError> {
        let Some(ref path) = self.state_path else {
            return Ok(());
        };
        let disk = load_persisted_state(path)?;
        let mut state = self.lock_state()?;
        match disk {
            Some(disk) if disk.active_handles.is_empty() && disk.active_idd_slots.is_empty() => {
                state.drop_recovered_entries();
                drop(state);
                let _ = remove_persisted_state(path);
            }
            Some(disk) => {
                state.drop_recovered_entries();
                state.merge_disk(disk);
            }
            None => {
                state.drop_recovered_entries();
            }
        }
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
    /// 与防窥共用挂载锁，自动选槽到驱动登记期间不允许另一申请取走候选槽位。
    fn create_or_activate(
        &self,
        mut spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        validate_virtual_display_spec(spec)?;
        let mount = self.lock_mount()?;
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

    /// 单屏恢复对外保持统一 `AppError` 语义；无头回收内部走类型化实现以识别 WouldBlackout。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        restore_physical_topology_impl(self, handle).map_err(RestorePhysicalError::into_app_error)
    }

    /// 取出最近一次 PnP 重启产生的输出名重排映射，供会话句柄在拓扑对齐前同步稳定设备名。
    fn take_device_rebindings(&self) -> Vec<(String, String)> {
        self.pending_device_rebindings
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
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
                "Cannot confirm the device identity of virtual display #{display_id} (empty device name); the current state was kept"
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
                        "Several slots map to device {trimmed_dev}. Refresh the display list and try again"
                    )));
                }
                if g.slot_owners.get(&slot) == Some(&VirtualDisplayOwnerKind::PrivacyTakeover) {
                    return Err(AppError::InvalidState(
                        "The dedicated privacy display will be released automatically by privacy mode".to_owned(),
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
                "The managed handle of this macOS virtual display was not found. Refresh the display list and try again".to_owned(),
            ));
        }
        let fallback = VirtualDisplayHandle::new(display_id, format!("device={trimmed_dev}"));
        self.backend.destroy_virtual_display(&fallback)?;
        Ok(())
    }

    /// 全量恢复与在途接管互斥，防止熄屏成功后引用的句柄已被拔除。
    fn restore_all(&self) -> Result<(), AppError> {
        let _mount = self.lock_mount()?;
        drain_all_virtual_displays_on_port(self)
    }
}

/// 等防窥选定借用屏并完成接管后再核验占用，恢复物理拓扑时仍保留其他 IDD 记录的屏幕。
fn restore_physical_topology_impl(
    port: &SystemVirtualDisplayPort,
    handle: &VirtualDisplayHandle,
) -> Result<(), RestorePhysicalError> {
    let _mount = port.lock_mount()?;
    port.merge_persisted()?;
    let (matched, restore, records, conflict, recovered) = {
        let g = port.lock_state()?;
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
                    "A headless session is using this display; it will be reclaimed automatically after the last session disconnects".to_owned(),
                )
                .into());
            }
            if g.privacy_reused_slot == Some(slot)
                || (owner == Some(&VirtualDisplayOwnerKind::PrivacyTakeover)
                    && g.privacy_takeover_refs > 0)
            {
                return Err(AppError::InvalidState(
                    "Privacy mode is using this display. Exit privacy mode first".to_owned(),
                )
                .into());
            }
        }
        let restore = match (&found, &g.baseline_snapshot) {
            (Some(target), Some(base)) if g.active_handles.len() == 1 => Some((
                base.clone(),
                g.baseline_ccd_snapshot.clone(),
                g.claimed_devices(Some(VirtualDisplayRuntimeState::effective_slot(target))),
            )),
            _ => None,
        };
        let recovered = found
            .as_ref()
            .and_then(|target| g.recovered_idd_record(target));
        (
            found,
            restore,
            g.active_idd_slots.clone(),
            g.conflicting_slot_device(),
            recovered,
        )
    };
    let Some(target) = matched else {
        let device = handle.device_name().ok_or_else(|| {
            AppError::InvalidState("The virtual display token has no device identity. Refresh the display list and try again".to_owned())
        })?;
        port.require_online_virtual_device(device)?;
        return Err(AppError::InvalidState(format!(
            "Device {device} is still online but its handle is no longer valid. Refresh the display list and try again"
        ))
        .into());
    };
    // 句柄与恢复记录对不上时，后续拆屏/删记录会拆错设备，必须在任何破坏性操作前拒绝。
    if let Some(slot) = conflict {
        return Err(AppError::InvalidState(format!(
            "The device record of virtual display slot {slot} conflicts; the operation was stopped and the restore record kept. Refresh the display list and try again"
        ))
        .into());
    }
    // 恢复的 Parsec/Amyuni 屏无法确认旧索引归属，逐个拔除会误伤复用槽位，只能交给全量恢复。
    if let Some(record) = &recovered
        && recovered_index_unconfirmed(record)
    {
        return Err(unconfirmed_recovered_index_error(&record.device_name).into());
    }
    // CCD 分离、拓扑恢复和全局屏数写入都会真正改动硬件，必须先按实时拓扑复核全部 MttVDD 归属；
    // 普通单屏卸载的失败必须零副作用，不能借机点亮或改写物理拓扑。
    verify_idd_recovery_without_relight(port, &records)?;
    if let Some((base, ccd, preserved)) = restore {
        port.backend
            .restore_topology_preserving_virtuals(&base, ccd.as_ref(), &preserved)?;
    }
    let slot = VirtualDisplayRuntimeState::effective_slot(&target);
    port.backend.destroy_virtual_display(&target)?;
    let rebindings = port.backend.take_device_rebindings()?;
    queue_device_rebindings(&port.pending_device_rebindings, &rebindings);
    if let Some(record) = recovered {
        port.backend.release_protected_idd_slot(&record)?;
    }
    let rebindings_after_protected = port.backend.take_device_rebindings()?;
    queue_device_rebindings(&port.pending_device_rebindings, &rebindings_after_protected);
    {
        let mut gate = port.lock_state()?;
        gate.remove_slot_records(&target, slot);
        apply_handle_device_rebindings(&mut gate, &rebindings);
        apply_handle_device_rebindings(&mut gate, &rebindings_after_protected);
    }
    port.sync_persisted()?;
    Ok(())
}
