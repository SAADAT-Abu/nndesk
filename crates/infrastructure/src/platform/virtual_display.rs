//! 虚拟显示器核心领域适配模型、`VirtualDisplayDriverBackend` 抽象与 `WindowsDisplayBackend` 生产实现。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::media::{VirtualDisplayHandle, VirtualDisplaySpec};
use nndesk_domain::VirtualDisplayMode;
pub use nndesk_domain::{VirtualDisplayDriverKind, classify_virtual_driver};
use serde::{Deserialize, Serialize};

pub use crate::platform::{
    virtual_display_ccd_restore::*,
    virtual_display_manager::{HEADLESS_RECLAIM_GRACE, SystemVirtualDisplayPort},
    virtual_display_state::*,
    virtual_display_win::{
        OnlineIddInterfaces, evaluate_virtual_display_capability, probe_online_idd_interfaces,
    },
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display_ccd::*,
        virtual_display_win::{
            capture_host_topology_snapshot, enumerate_host_display_adapters,
            is_windows_virtual_adapter_usable, wait_for_plugged_virtual_adapter,
        },
        win_idd_driver::*,
    },
};

const IDD_ARRIVAL_TIMEOUT: Duration = Duration::from_millis(1200);

/// 操作系统枚举出的单个显示适配器元数据。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayAdapterInfo {
    pub device_name: String,
    pub device_string: String,
    pub device_id: String,
    pub active: bool,
    pub primary: bool,
    pub mirroring_driver: bool,
    pub detected_virtual_driver: Option<VirtualDisplayDriverKind>,
}

/// 单个显示器在拓扑快照中的完整几何与模式记录。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayTopologyEntry {
    pub device_name: String,
    pub device_string: String,
    pub device_id: String,
    pub active: bool,
    pub primary: bool,
    pub position_x: i32,
    pub position_y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub bits_per_pel: u32,
    pub detected_virtual_driver: Option<VirtualDisplayDriverKind>,
}

/// 激活虚拟显示器前采集的完整物理显示拓扑基线快照。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayTopologySnapshot {
    pub entries: Vec<DisplayTopologyEntry>,
}

impl DisplayTopologySnapshot {
    /// 计算现有活跃显示器的最右边界 X 坐标。
    pub fn right_most_active_edge(&self) -> i32 {
        self.entries
            .iter()
            .filter(|entry| entry.active && entry.width > 0)
            .map(|entry| entry.position_x.saturating_add(entry.width as i32))
            .max()
            .unwrap_or(1920)
    }

    /// 计算排除指定设备 `excluded_device` 后其余活跃显示器的最右边缘 `(right_x, top_y)`。
    pub fn right_most_active_edge_excluding(&self, excluded_device: &str) -> (i32, i32) {
        let right_x = |e: &DisplayTopologyEntry| {
            e.position_x
                .saturating_add(i32::try_from(e.width).unwrap_or(i32::MAX))
        };
        self.entries
            .iter()
            .filter(|e| {
                e.active && e.width > 0 && !e.device_name.eq_ignore_ascii_case(excluded_device)
            })
            .max_by(|a, b| {
                right_x(a)
                    .cmp(&right_x(b))
                    .then_with(|| b.position_y.cmp(&a.position_y))
            })
            .map(|e| (right_x(e), e.position_y))
            .unwrap_or((0, 0))
    }

    /// 返回快照中活跃的物理主屏设备名（若存在）。
    pub fn primary_physical_device(&self) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.active && entry.primary && !is_virtual_topology_entry(entry))
            .map(|entry| entry.device_name.as_str())
    }

    /// 统计快照中当前活跃的物理显示器数量。
    pub fn active_physical_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.active && entry.width > 0 && !is_virtual_topology_entry(entry))
            .count()
    }
}

/// 虚拟显示器支持的候选显示模式（分辨率、刷新率与色深）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayModeCandidate {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub bits_per_pel: u32,
}

/// 本机显示适配器与虚拟显示器驱动探测结果摘要。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualDisplayProbeReport {
    pub adapters: Vec<DisplayAdapterInfo>,
    pub virtual_drivers: Vec<VirtualDisplayDriverKind>,
}

impl VirtualDisplayProbeReport {
    /// 判断当前系统是否至少识别到一个虚拟显示器驱动。
    pub fn has_virtual_driver(&self) -> bool {
        !self.virtual_drivers.is_empty()
    }
}

/// 超级屏驱动控制与拓扑快照后端抽象。
pub trait VirtualDisplayDriverBackend: Send + Sync {
    /// 核对全局计数并返回是否可批量清理，逐屏驱动不受全局屏数影响。
    fn observe_idd_slots(
        &self,
        _records: &[PluggedIddSlot],
        _live: &DisplayTopologySnapshot,
    ) -> Result<bool, InfraError> {
        Ok(true)
    }

    /// 枚举当前主机显示适配器列表。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError>;

    /// 采集当前主机显示拓扑基线快照。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let entries = self
            .enumerate_adapters()?
            .into_iter()
            .map(|a| DisplayTopologyEntry {
                device_name: a.device_name,
                device_string: a.device_string,
                device_id: a.device_id,
                active: a.active,
                primary: a.primary,
                detected_virtual_driver: a.detected_virtual_driver,
                ..DisplayTopologyEntry::default()
            })
            .collect();
        Ok(DisplayTopologySnapshot { entries })
    }

    /// 采集会前 `QDC_ONLY_ACTIVE_PATHS` 的原始活跃 CCD 路由与 `(paths, modes)` 缓冲快照（默认返回 `Ok(None)`）。
    fn capture_ccd_topology_snapshot(
        &self,
    ) -> Result<Option<CcdActiveTopologySnapshot>, InfraError> {
        Ok(None)
    }

    /// 恢复此前保存的物理显示拓扑快照。
    fn restore_topology_snapshot(
        &self,
        _snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        Ok(())
    }

    /// 结合原始 CCD 缓冲快照执行三级保底物理屏恢复，并保留 `preserved_virtual_devices` 中的活跃虚拟屏。
    fn restore_topology_preserving_virtuals(
        &self,
        snapshot: &DisplayTopologySnapshot,
        _ccd_snapshot: Option<&CcdActiveTopologySnapshot>,
        _preserved_virtual_devices: &[String],
    ) -> Result<(), InfraError> {
        self.restore_topology_snapshot(snapshot)
    }

    /// 专供 `MonitorPowerOff` 真熄屏：将指定虚拟屏置为 `(0, 0)` 主屏、关断所有物理屏信号并保留用户扩展虚拟屏在线。
    fn blank_physical_displays_for_privacy(
        &self,
        _primary_virtual_device: &str,
        _virtual_width: u32,
        _preserved_virtual_devices: &[String],
    ) -> Result<(), InfraError> {
        Ok(())
    }

    /// 调用虚拟显示驱动创建或激活指定规格的虚拟显示器。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError>;

    /// 按显式槽位与挂载模式握手挂载虚拟屏，默认委托 `create_virtual_display`。
    fn create_virtual_display_in_slot(
        &self,
        _slot: u8,
        spec: VirtualDisplaySpec,
        _mode: VirtualDisplayMountMode,
        _claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        let handle = self.create_virtual_display(spec)?;
        Ok((handle, None))
    }

    /// 通过驱动卸载或分离指定虚拟显示器。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError>;

    /// 冷启动或全量清理时按持久化槽位表通知 IddCx 驱动彻底拔屏。
    fn unplug_persisted_idd_slots(&self, _slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        Ok(())
    }

    /// 崩溃恢复的受保护屏被单独关闭后同步释放其驱动屏数；无驱动状态的后端无需处理。
    fn release_protected_idd_slot(&self, _record: &PluggedIddSlot) -> Result<(), InfraError> {
        Ok(())
    }

    /// 实时拓扑是否保证包含刚创建或正在借用的虚拟屏。真实平台后端默认由端口的平台后端判定为权威；
    /// 仅注入的轻量/模拟后端需要显式返回 `true` 才会走严格核验，未声明时允许专属屏暂未出现，
    /// 但实时出现的同名物理屏/歧义仍会被拒绝。
    fn topology_reports_virtual_displays(&self) -> bool {
        false
    }

    /// 设置用户首选虚拟显示器驱动标识（`None` 或 `"auto"` 表示自动选择，默认无操作）。
    fn set_preferred_driver(&self, _preferred: Option<String>) {}

    /// 读取当前首选驱动；不支持该能力的轻量后端返回 `None`（自动选择）。
    fn preferred_driver(&self) -> Option<String> {
        None
    }

    /// 探测其它进程是否持有 MttVDD 跨进程占用锁（启动自愈必须先于任何拆屏/XML/PnP 操作检查）。
    fn mtt_reclamation_busy(&self) -> Result<bool, InfraError> {
        Ok(false)
    }

    /// 启动自愈时尝试恢复上次失败/崩溃遗留的 MttVDD 事务恢复日志。
    fn recover_pending_mtt_transaction(&self) -> Result<bool, InfraError> {
        Ok(false)
    }

    /// 仅无任何托管槽位时回收空闲 MttVDD（有物理输出时停用，无头时保留 count=1）。
    fn reset_idle_managed_mtt(&self) -> Result<(), InfraError> {
        Ok(())
    }

    /// 取出最近一次 PnP 重启产生的旧 `\.\DISPLAY#` 到新名称映射，供端口同步句柄/记录；状态锁中毒显式报错。
    fn take_device_rebindings(&self) -> Result<Vec<(String, String)>, InfraError> {
        Ok(Vec::new())
    }
}

/// 判断显示适配器设备 ID 是否严格属于 `Root\MttVDD` 硬件 ID（支持实例后缀，拒绝 `Root\MttVDD2` 等近似名）。
pub fn is_mtt_vdd_adapter_device_id(device_id: &str) -> bool {
    let lower = device_id.trim().to_ascii_lowercase();
    lower == r"root\mttvdd" || lower.starts_with(r"root\mttvdd\")
}

/// 组装携带槽位号、显示模式与设备令牌的 `VirtualDisplayHandle`。
fn make_slot_handle(
    id: u16,
    slot: u8,
    mode: VirtualDisplayMode,
    dev: &str,
) -> VirtualDisplayHandle {
    VirtualDisplayHandle::with_slot_mode(id, slot, mode, format!("slot={slot};device={dev}"))
}

/// 首次插屏和冷启动重试共用设备令牌，编号仅供展示，避免因系统重排而拔错槽位。
pub(super) fn idd_slot_handle(entry: &PluggedIddSlot) -> VirtualDisplayHandle {
    let mode = if entry.mode == VirtualDisplayMountMode::SuperScreenExclusive {
        VirtualDisplayMode::SuperScreenExclusive
    } else {
        VirtualDisplayMode::Extend
    };
    make_slot_handle(
        u16::from(entry.slot) + 1,
        entry.slot,
        mode,
        &entry.device_name,
    )
}

/// 基于真实 Windows IddCx 管道/IOCTL 握手 + 内存态 CCD/GDI (`dwFlags = 0`) 的生产后端。
#[derive(Clone)]
pub struct WindowsDisplayBackend {
    idd_controller: Arc<IddDriverController>,
}

impl std::fmt::Debug for WindowsDisplayBackend {
    /// 格式化 `WindowsDisplayBackend` 调试摘要。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsDisplayBackend").finish()
    }
}

impl Default for WindowsDisplayBackend {
    /// 构造默认 Windows 虚拟显示器驱动后端。
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsDisplayBackend {
    /// 构造默认生产 Windows 虚拟显示器后端。
    pub fn new() -> Self {
        Self::with_idd_controller(Arc::new(IddDriverController::system()))
    }

    /// 注入自定义 `IddDriverController`。
    pub fn with_idd_controller(idd_controller: Arc<IddDriverController>) -> Self {
        Self { idd_controller }
    }

    /// 根据当前显示适配器元数据解析孤儿虚拟屏所属的 IddCx 控制协议，并统计同协议下其余所有适配器数（含非活跃）。
    ///
    /// 设计约束：
    /// - 统计包含同协议下的**非活跃与未登记**适配器，确保存在任何其他同协议屏时都不触发 MttVDD 全局 `count=0` 误删；
    /// - Amyuni 未登记孤儿屏无法确定真实槽位号（不一定在 slot 0），因此仅做 CCD 路径分离而不盲关 slot 0。
    fn resolve_untracked_driver_protocol(
        &self,
        device_name: &str,
    ) -> Option<(IddDriverProtocol, usize)> {
        let adapters = self.enumerate_adapters().ok()?;
        let protocol_of = |adapter: &DisplayAdapterInfo| -> Option<IddDriverProtocol> {
            match adapter.detected_virtual_driver {
                Some(VirtualDisplayDriverKind::IddSampleOrMttVdd) => {
                    Some(IddDriverProtocol::MttVdd)
                }
                _ => None,
            }
        };
        let target = adapters
            .iter()
            .find(|item| item.device_name.eq_ignore_ascii_case(device_name))?;
        let protocol = protocol_of(target)?;
        let other_same_protocol_adapters = adapters
            .iter()
            .filter(|item| {
                !item.device_name.eq_ignore_ascii_case(device_name)
                    && protocol_of(item) == Some(protocol)
            })
            .count();
        Some((protocol, other_same_protocol_adapters))
    }
}

impl VirtualDisplayDriverBackend for WindowsDisplayBackend {
    /// 全量恢复与挂载共用核对结果，避免用挂载时的旧快照决定清理范围。
    fn observe_idd_slots(
        &self,
        records: &[PluggedIddSlot],
        live: &DisplayTopologySnapshot,
    ) -> Result<bool, InfraError> {
        self.idd_controller.observe_idd_slots(records, live)
    }

    /// 枚举当前 Windows 宿主在线显示适配器。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        enumerate_host_display_adapters()
    }
    /// 采集当前 Windows GDI 显示拓扑基线快照。
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        capture_host_topology_snapshot()
    }
    /// 采集当前 Windows `QDC_ONLY_ACTIVE_PATHS` 原始活跃 CCD 缓冲快照。
    fn capture_ccd_topology_snapshot(
        &self,
    ) -> Result<Option<CcdActiveTopologySnapshot>, InfraError> {
        #[cfg(windows)]
        return capture_active_ccd_topology_snapshot().map(Some);
        #[cfg(not(windows))]
        Ok(None)
    }
    /// 还原此前保存的宿主显示拓扑快照。
    fn restore_topology_snapshot(
        &self,
        snapshot: &DisplayTopologySnapshot,
    ) -> Result<(), InfraError> {
        restore_host_topology_snapshot(snapshot)
    }
    /// 结合原始 CCD 快照三级保底还原物理屏并保留用户扩展虚拟屏在线。
    fn restore_topology_preserving_virtuals(
        &self,
        snap: &DisplayTopologySnapshot,
        ccd: Option<&CcdActiveTopologySnapshot>,
        keep: &[String],
    ) -> Result<(), InfraError> {
        restore_host_topology_with_ccd(snap, ccd, keep)
    }
    /// 将防窥虚拟屏切为主屏并用 CCD 关断全部物理屏信号（保留用户扩展虚拟屏）。
    fn blank_physical_displays_for_privacy(
        &self,
        vdev: &str,
        vw: u32,
        keep: &[String],
    ) -> Result<(), InfraError> {
        blank_physical_displays_keep_virtual_ccd(vdev, vw, keep)
    }
    /// 按规格创建或激活默认槽位 Windows 虚拟显示器。
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let mode = if spec.make_primary || spec.mode == VirtualDisplayMode::SuperScreenExclusive {
            VirtualDisplayMountMode::SuperScreenExclusive
        } else {
            VirtualDisplayMountMode::Extended
        };
        self.create_virtual_display_in_slot(spec.slot, spec, mode, &[])
            .map(|(h, _)| h)
    }
    /// 主动插屏的到达、快照与激活共用回滚路径，只撤销本次尚未绑定的申请，保留后来的设备绑定。
    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        let (w, h, hz) = (spec.width, spec.height, spec.refresh_hz);
        let domain_mode = if mode == VirtualDisplayMountMode::SuperScreenExclusive {
            VirtualDisplayMode::SuperScreenExclusive
        } else {
            VirtualDisplayMode::Extend
        };
        let is_unclaimed = |dev: &str| !claimed_devices.iter().any(|c| c.eq_ignore_ascii_case(dev));
        let try_activate = |a: &DisplayAdapterInfo, snap: &DisplayTopologySnapshot| {
            activate_windows_virtual_adapter(a, snap, w, h, hz, mode)
        };
        let preferred_driver = self.idd_controller.preferred_driver();
        if should_try_preattached_preferred_first(preferred_driver.as_deref())
            && let Some(pref) = preferred_driver.as_deref()
            && let Ok(adapters) = self.enumerate_adapters()
        {
            let matching: Vec<_> = rank_usable_virtual_adapters_with_preference(
                &adapters,
                is_windows_virtual_adapter_usable,
                Some(pref),
            )
            .into_iter()
            .filter(|(_, item)| {
                item.detected_virtual_driver
                    .is_some_and(|k| k.matches_selector(pref))
                    && is_unclaimed(&item.device_name)
            })
            .collect();
            if !matching.is_empty()
                && let Ok(snapshot) = self.capture_topology_snapshot()
            {
                for (idx, adapter) in matching {
                    if try_activate(&adapter, &snapshot).is_ok() {
                        let id = u16::try_from(idx.saturating_add(1)).unwrap_or(1);
                        return Ok((
                            make_slot_handle(id, slot, domain_mode, &adapter.device_name),
                            None,
                        ));
                    }
                }
            }
        }

        let (protocol, driver_index, plugged_outcome) = match self
            .idd_controller
            .plug_in_slot_with_outcome(slot, w, h, hz, mode)
        {
            Ok(done) => done,
            Err(diag) => {
                if should_fallback_after_plug_diagnostic(diag.kind) {
                    return plug_in_fallback_or_error(
                        self,
                        slot,
                        spec,
                        mode,
                        claimed_devices,
                        preferred_driver,
                        Some(diag),
                    );
                }
                return Err(diag.into_infra_error());
            }
        };
        if let Some(outcome) = plugged_outcome
            && let Some(activated_device) = outcome.activated_device
        {
            let record = self.idd_controller.finish_plug(
                slot,
                protocol,
                driver_index,
                mode,
                Ok(activated_device),
            )?;
            return Ok((idd_slot_handle(&record), Some(record)));
        }
        let activated = wait_for_plugged_virtual_adapter(
            claimed_devices,
            Some(protocol.stable_id()),
            IDD_ARRIVAL_TIMEOUT,
        )
        .and_then(|adapter| {
            try_activate(&adapter, &self.capture_topology_snapshot()?)?;
            Ok(adapter.device_name)
        });
        let record =
            self.idd_controller
                .finish_plug(slot, protocol, driver_index, mode, activated)?;
        Ok((idd_slot_handle(&record), Some(record)))
    }

    /// 分离 Windows 虚拟显示路径并通知 IddCx 控制器拔除对应槽位；
    /// 若句柄不含 `slot=`（孤儿/预存在虚拟屏兜底卸载），则按适配器驱动家族同步通知底层 IddCx 下调屏数/拔槽位。
    /// CCD 查询或分离失败时禁止继续写驱动，避免绕过系统的拓扑保护。
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        let device_name = device_name_from_token(&handle.token);
        let untracked_protocol = if slot_from_token(&handle.token).is_none() {
            device_name.and_then(|dev| self.resolve_untracked_driver_protocol(dev))
        } else {
            None
        };
        execute_windows_virtual_display_destroy(
            handle,
            untracked_protocol,
            &self.idd_controller,
            detach_windows_virtual_adapter,
        )
    }
    /// 批量拔除跨进程持久化的遗留 IddCx 虚拟屏槽位。
    fn unplug_persisted_idd_slots(&self, slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        self.idd_controller.unplug_persisted_slots(slots)
    }
    /// 冷启动恢复屏逐个关闭时通知控制器收起保护并下调全局屏数，避免驱动保留已关闭槽位。
    fn release_protected_idd_slot(&self, record: &PluggedIddSlot) -> Result<(), InfraError> {
        self.idd_controller.release_protected_mtt(record)
    }
    /// 真实 Windows 后端会等待新屏到达并激活，实时拓扑必须能确认防窥目标，不能靠缺失放行。
    fn topology_reports_virtual_displays(&self) -> bool {
        true
    }
    /// 更新 IddCx 控制器首选虚拟屏驱动选择器。
    fn set_preferred_driver(&self, preferred: Option<String>) {
        self.idd_controller.set_preferred_driver(preferred);
    }
    /// 读取 IddCx 控制器当前首选，`None` 表示恢复自动选择。
    fn preferred_driver(&self) -> Option<String> {
        self.idd_controller.preferred_driver()
    }
    /// 真实 MttVDD 跨进程占用探测。
    fn mtt_reclamation_busy(&self) -> Result<bool, InfraError> {
        self.idd_controller.mtt_other_process_active()
    }
    /// 启动自愈时恢复遗留 MttVDD 事务日志。
    fn recover_pending_mtt_transaction(&self) -> Result<bool, InfraError> {
        self.idd_controller.recover_pending_mtt_transaction()
    }
    /// 空闲回收无记录的托管 MttVDD。
    fn reset_idle_managed_mtt(&self) -> Result<(), InfraError> {
        self.idd_controller.reset_idle_managed_mtt()
    }
    /// 消费控制器收集的设备名重排映射以同步端口句柄。
    fn take_device_rebindings(&self) -> Result<Vec<(String, String)>, InfraError> {
        self.idd_controller.take_device_rebindings()
    }
}

/// 分离前核对驱动绑定，分离后按原快照复核，防止 CCD 等待期间复用的槽位被旧请求拔除。
/// 只有明确设备名且 CCD 分离成功后才能写驱动，两个分支都向调用者说明路径已分离的部分失败。
pub fn execute_windows_virtual_display_destroy<F>(
    handle: &VirtualDisplayHandle,
    untracked_protocol: Option<(IddDriverProtocol, usize)>,
    idd_controller: &IddDriverController,
    detach_adapter: F,
) -> Result<(), InfraError>
where
    F: FnOnce(&str) -> Result<(), InfraError>,
{
    let device_name =
        device_name_from_token(&handle.token).ok_or_else(|| InfraError::VirtualDisplay {
            reason:
                "Cannot determine which display to remove. Refresh the display list and try again"
                    .to_owned(),
        })?;
    let slot = slot_from_token(&handle.token);
    let (bindings, _) = idd_controller.active_slots_and_heartbeat()?;
    if bindings.iter().any(|entry| {
        !entry.device_name.is_empty()
            && (Some(entry.slot) == slot) != entry.device_name.eq_ignore_ascii_case(device_name)
    }) {
        return Err(InfraError::VirtualDisplay {
            reason: "The virtual display has changed. Refresh the display list and try again"
                .to_owned(),
        });
    }
    // 真实 MttVDD 池事务会先验证独占租约与防黑屏守卫，再在内部执行唯一一次 CCD 分离。
    let pool_owns_ccd_detach = idd_controller.mtt_pool_owns_ccd_detach(slot, device_name)?;
    let untracked_mtt_pool_owns = slot.is_none()
        && untracked_protocol.is_some_and(|(protocol, other_same_protocol_adapters)| {
            protocol == IddDriverProtocol::MttVdd && other_same_protocol_adapters == 0
        });
    let pool_handles_ccd = pool_owns_ccd_detach || untracked_mtt_pool_owns;
    if !pool_handles_ccd {
        detach_adapter(device_name)?;
    }
    let result = if let Some(slot) = slot {
        idd_controller.unplug_slot_if(slot, |entry| bindings.contains(entry))
    } else if let Some((protocol, other_same_protocol_adapters)) = untracked_protocol {
        if untracked_mtt_pool_owns {
            idd_controller.unplug_untracked_protocol_with_device(
                protocol,
                other_same_protocol_adapters,
                Some(device_name),
            )
        } else {
            idd_controller.unplug_untracked_protocol(protocol, other_same_protocol_adapters)
        }
    } else {
        Ok(())
    };
    match result {
        Ok(()) => Ok(()),
        Err(InfraError::WouldBlackout { reason }) => Err(InfraError::WouldBlackout { reason }),
        Err(err @ (InfraError::Conflict { .. } | InfraError::PermissionDenied { .. }))
            if pool_handles_ccd =>
        {
            Err(err)
        }
        Err(driver_err) => {
            let reason = if pool_handles_ccd {
                format!(
                    "Cannot remove the virtual display safely. Try again later or restart the system service (details: {driver_err})"
                )
            } else {
                format!(
                    "The display path was detached, but updating the virtual display driver failed. Restart the system service and try again (details: {driver_err})"
                )
            };
            Err(InfraError::VirtualDisplay { reason })
        }
    }
}

/// 插屏握手失败或无完整事务结果时的回退路径：尝试激活已存在的可用虚拟适配器。
fn plug_in_fallback_or_error(
    backend: &WindowsDisplayBackend,
    slot: u8,
    spec: VirtualDisplaySpec,
    mode: VirtualDisplayMountMode,
    claimed_devices: &[String],
    preferred_driver: Option<String>,
    plugged_diag: Option<VirtualDisplayDiagnostic>,
) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
    let domain_mode = if mode == VirtualDisplayMountMode::SuperScreenExclusive {
        VirtualDisplayMode::SuperScreenExclusive
    } else {
        VirtualDisplayMode::Extend
    };
    let is_unclaimed = |dev: &str| !claimed_devices.iter().any(|c| c.eq_ignore_ascii_case(dev));
    let try_activate = |a: &DisplayAdapterInfo, snap: &DisplayTopologySnapshot| {
        activate_windows_virtual_adapter(a, snap, spec.width, spec.height, spec.refresh_hz, mode)
    };
    let adapters = backend.enumerate_adapters()?;
    let usable: Vec<_> = rank_usable_virtual_adapters_with_preference(
        &adapters,
        is_windows_virtual_adapter_usable,
        preferred_driver.as_deref(),
    )
    .into_iter()
    .filter(|(_, item)| is_unclaimed(&item.device_name))
    .collect();
    if usable.is_empty() {
        if let Some(diag) = plugged_diag {
            return Err(diag.into_infra_error());
        }
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "No usable signed IddCx driver found ({}x{}@{}Hz)",
                spec.width, spec.height, spec.refresh_hz
            ),
        });
    }

    let snapshot = backend.capture_topology_snapshot()?;
    let mut errors = Vec::new();
    for (idx, adapter) in usable {
        match try_activate(&adapter, &snapshot) {
            Ok(()) => {
                let id = u16::try_from(idx.saturating_add(1)).unwrap_or(1);
                return Ok((
                    make_slot_handle(id, slot, domain_mode, &adapter.device_name),
                    None,
                ));
            }
            Err(err) => errors.push(format!("{}: {err}", adapter.device_name)),
        }
    }
    Err(InfraError::VirtualDisplay {
        reason: format!(
            "Cannot enable the virtual display. Check the virtual display driver state and try again (details: {})",
            errors.join("; ")
        ),
    })
}

/// 判断给定用户首选虚拟屏驱动选择器是否属于非主动插屏协议的已挂载第三方适配器。
pub fn should_try_preattached_preferred_first(preferred: Option<&str>) -> bool {
    let Some(sel) = preferred
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    else {
        return false;
    };
    IddDriverProtocol::from_selector(sel).is_none()
}

/// 兼容旧名称的宿主显示探测后端别名。
pub type OsProbeOnlyDisplayBackend = WindowsDisplayBackend;
