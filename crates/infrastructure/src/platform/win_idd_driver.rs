//! Windows IddCx 虚拟显示器生产级驱动握手状态机：MttVDD 管道、Parsec VDD（100ms 心跳）与 Amyuni `usbmmidd_v2` 编排。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

use serde::{Deserialize, Serialize};

#[path = "win_idd_counts.rs"]
mod counts;

pub use crate::platform::win_idd_ioctl::{
    WindowsIddDriverTransport, encode_amyuni_plug_packet, encode_parsec_remove_buffer,
};
use crate::{
    error::InfraError,
    platform::win_idd_mtt::{HardwareEncodeGpuBinding, MttVddOpError},
};

/// 手动扩展虚拟显示器槽位上限（0..3，最多动态挂载 3 块扩展虚拟屏）。
pub const MAX_EXTENDED_VIRTUAL_DISPLAYS: usize = 3;
/// 宿主机活跃物理屏 + 虚拟屏总数量硬上限（5 块）。
pub const MAX_TOTAL_ACTIVE_DISPLAYS: usize = 5;
/// Amyuni `usbmmidd_v2`设备接口类 GUID：`{b5ffd75f-da40-4353-8ff8-b6daf6f1d8ca}`。
pub const AMYUNI_USBMMIDD_GUID_U128: u128 = 0xb5ffd75f_da40_4353_8ff8_b6daf6f1d8ca;
/// Amyuni `usbmmidd_v2` 插拔虚拟屏 `DeviceIoControl` 控制码（`0x00234004`）。
pub const AMYUNI_IOCTL_PLUG: u32 = 0x0023_4004;
/// SudoVDA（SudoMaker Virtual Display Adapter）设备接口 GUID：`{e5bcc234-1e0c-418a-a0d4-ef8b7501414d}`。
pub const SUDO_VDA_INTERFACE_GUID_U128: u128 = 0xe5bcc234_1e0c_418a_a0d4_ef8b7501414d;
/// Parsec Virtual Display Adapter 设备接口 GUID：`{00b41627-04c4-429e-a26e-0265cf50c8fa}`。
pub const PARSEC_VDD_ADAPTER_GUID_U128: u128 = 0x00b41627_04c4_429e_a26e_0265cf50c8fa;
/// Parsec VDD 新增虚拟显示器槽位 IOCTL。
pub const PARSEC_VDD_IOCTL_ADD: u32 = 0x0022_e004;
/// Parsec VDD 按大端 `u16` 槽位索引移除虚拟显示器 IOCTL。
pub const PARSEC_VDD_IOCTL_REMOVE: u32 = 0x0022_a008;
/// Parsec VDD 心跳保活 IOCTL。
pub const PARSEC_VDD_IOCTL_UPDATE: u32 = 0x0022_a00c;
/// Parsec VDD 查询驱动次版本号 IOCTL。
pub const PARSEC_VDD_IOCTL_VERSION: u32 = 0x0022_e010;
/// Parsec VDD 保活心跳发送间隔（100ms）。
pub const PARSEC_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(100);

/// 虚拟显示器挂载运行模式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayMountMode {
    #[default]
    Extended,
    HeadlessPrimary,
    SuperScreenExclusive,
}

/// 实际执行插拔屏握手的底层 IddCx 驱动协议家族。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum IddDriverProtocol {
    MttVdd,
    ParsecVdd,
    AmyuniUsbmmiddV2,
    PreAttachedIdd,
}

impl IddDriverProtocol {
    /// 返回跨配置持久化与 UI 下拉选择器通用的稳定协议标识。
    pub const fn stable_id(self) -> &'static str {
        match self {
            Self::MttVdd => "mtt_vdd",
            Self::ParsecVdd => "parsec_vdd",
            Self::AmyuniUsbmmiddV2 => "amyuni_usbmmidd_v2",
            Self::PreAttachedIdd => "pre_attached_idd",
        }
    }

    /// 将用户选择的驱动标识或展示名解析为对应的主动 IddCx 协议（不匹配则返回 `None`）。
    pub fn from_selector(selector: &str) -> Option<Self> {
        let lower = selector.trim().to_ascii_lowercase();
        if lower.is_empty() || lower == "auto" {
            return None;
        }
        if lower == "mtt_vdd"
            || lower.contains("mttvdd")
            || lower.contains("iddsample")
            || lower.contains("mikethetech")
        {
            return Some(Self::MttVdd);
        }
        if lower == "parsec_vdd" || lower.contains("parsec") {
            return Some(Self::ParsecVdd);
        }
        if lower == "amyuni_usbmmidd_v2" || lower.contains("amyuni") || lower.contains("usbmmidd") {
            return Some(Self::AmyuniUsbmmiddV2);
        }
        None
    }
}

/// 结构化虚拟显示器故障诊断分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayDiagKind {
    ElevationRequired,
    DriverNotInstalled,
    SlotLimitExceeded,
    DriverHandshakeTimeout,
    DisplayModeRejected,
}

/// 面向应用层与 UI 引导弹窗的结构化诊断详情。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualDisplayDiagnostic {
    pub kind: VirtualDisplayDiagKind,
    pub message: String,
    pub user_action_hint: String,
}

impl VirtualDisplayDiagnostic {
    /// 转换为基础设施层强类型错误。
    pub fn into_infra_error(self) -> InfraError {
        let full = format!("{}（建议操作：{}）", self.message, self.user_action_hint);
        match self.kind {
            VirtualDisplayDiagKind::ElevationRequired => InfraError::PermissionDenied {
                action: "virtual_display_idd",
                reason: full,
            },
            VirtualDisplayDiagKind::SlotLimitExceeded => {
                InfraError::invalid_input("virtual_display.slot", full)
            }
            _ => InfraError::VirtualDisplay { reason: full },
        }
    }
}

/// 校验扩展虚拟屏（最多 3 块）与活跃总屏数（物理 + 虚拟最多 5 块）配额红线。
pub fn validate_virtual_slot_quota(
    slot: u8,
    current_virtual_count: usize,
    active_physical_count: usize,
    mode: VirtualDisplayMountMode,
) -> Result<(), VirtualDisplayDiagnostic> {
    if usize::from(slot) >= MAX_EXTENDED_VIRTUAL_DISPLAYS {
        return Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::SlotLimitExceeded,
            message: format!(
                "虚拟显示器槽位编号 {slot} 超出允许范围（最多挂载 {MAX_EXTENDED_VIRTUAL_DISPLAYS} 块虚拟屏）"
            ),
            user_action_hint: "请复用空闲槽位或先拔除不再使用的扩展虚拟屏".to_owned(),
        });
    }
    if mode == VirtualDisplayMountMode::Extended {
        if current_virtual_count >= MAX_EXTENDED_VIRTUAL_DISPLAYS {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::SlotLimitExceeded,
                message: format!(
                    "已挂载 {current_virtual_count} 块扩展虚拟屏，达到 {MAX_EXTENDED_VIRTUAL_DISPLAYS} 块上限"
                ),
                user_action_hint: "请关闭一块现有扩展虚拟屏后再添加新屏幕".to_owned(),
            });
        }
        if active_physical_count.saturating_add(current_virtual_count) >= MAX_TOTAL_ACTIVE_DISPLAYS
        {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::SlotLimitExceeded,
                message: format!(
                    "物理屏（{active_physical_count} 块）与虚拟屏（{current_virtual_count} 块）已达 {MAX_TOTAL_ACTIVE_DISPLAYS} 块总上限"
                ),
                user_action_hint: "请切换至超级屏独占模式或移除多余扩展屏".to_owned(),
            });
        }
    }
    Ok(())
}

/// 底层 IddCx 驱动 I/O 传输抽象。
pub trait IddDriverTransport: Send + Sync {
    /// 探测被控端主硬件编码独显及其 LUID。
    fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding>;

    /// 通过 MttVDD 同步设置活跃虚拟屏总数并绑定目标 GPU。
    fn mtt_set_display_count(
        &self,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        requested_mode: Option<(u32, u32, u16)>,
    ) -> Result<(), MttVddOpError>;

    /// 通过 Parsec VDD `VDD_IOCTL_ADD` 新增一块虚拟屏并返回 0-based `driver_index`。
    fn parsec_add_display(&self) -> Result<u16, VirtualDisplayDiagnostic>;

    /// 通过 Parsec VDD `VDD_IOCTL_REMOVE` 移除指定 `driver_index` 虚拟屏。
    fn parsec_remove_display(&self, driver_index: u16) -> Result<(), VirtualDisplayDiagnostic>;

    /// 发送一次 Parsec VDD `VDD_IOCTL_UPDATE` 保活心跳。
    fn parsec_ping_keepalive(&self) -> Result<(), VirtualDisplayDiagnostic>;

    /// 通过 Amyuni `usbmmidd_v2` 按槽位插屏或拔屏。
    fn amyuni_set_slot(&self, slot: u8, plug_in: bool) -> Result<(), VirtualDisplayDiagnostic>;
}

struct ParsecKeepaliveHandle {
    stop_pair: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl ParsecKeepaliveHandle {
    fn spawn(transport: Arc<dyn IddDriverTransport>) -> Result<Self, InfraError> {
        let stop_pair = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_pair = Arc::clone(&stop_pair);
        let join = thread::Builder::new()
            .name("nndesk-parsec-vdd-keepalive".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*worker_pair;
                let _ = transport.parsec_ping_keepalive();
                loop {
                    let Ok(guard) = lock.lock() else { break };
                    if *guard {
                        break;
                    }
                    match cvar.wait_timeout(guard, PARSEC_KEEPALIVE_INTERVAL) {
                        Ok((g, _)) if *g => break,
                        Ok((g, _)) => {
                            drop(g);
                            let _ = transport.parsec_ping_keepalive();
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|err| InfraError::VirtualDisplay {
                reason: format!("启动 Parsec VDD 100ms 保活心跳线程失败：{err}"),
            })?;
        Ok(Self {
            stop_pair,
            join: Some(join),
        })
    }

    fn stop(&mut self) {
        let (lock, cvar) = &*self.stop_pair;
        if let Ok(mut stop) = lock.lock() {
            *stop = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ParsecKeepaliveHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 单个已通过 IddCx 驱动握手插入的虚拟屏槽位记录。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PluggedIddSlot {
    pub slot: u8,
    pub protocol: IddDriverProtocol,
    pub driver_index: u16,
    pub device_name: String,
    pub mode: VirtualDisplayMountMode,
}

/// 生产级 IddCx 多驱动插拔屏协调器。
pub struct IddDriverController {
    transport: Arc<dyn IddDriverTransport>,
    state: Mutex<ControllerInner>,
}

#[derive(Default)]
struct ControllerInner {
    active_slots: Vec<PluggedIddSlot>,
    protected_mtt: Vec<PluggedIddSlot>,
    mtt_inventory: counts::MttInventory,
    /// 上次核对时确认在线的冷启动旧屏槽位，卸载与逐个释放只按这份实时数据递减。
    mtt_live_protected: Vec<u8>,
    /// 最近一次归零已覆盖的旧屏集合，批量清记录时用于跳过重复的全局写入。
    mtt_zero_covered: Option<Vec<PluggedIddSlot>>,
    parsec_keepalive: Option<ParsecKeepaliveHandle>,
    preferred_driver: Option<String>,
}

impl Default for IddDriverController {
    fn default() -> Self {
        Self::system()
    }
}

impl IddDriverController {
    /// 构造绑定真实 Windows 管道与 `DeviceIoControl` 的生产控制器。
    pub fn system() -> Self {
        Self::with_transport(Arc::new(WindowsIddDriverTransport::new()))
    }

    /// 注入自定义底层驱动传输。
    pub fn with_transport(transport: Arc<dyn IddDriverTransport>) -> Self {
        Self {
            transport,
            state: Mutex::new(ControllerInner::default()),
        }
    }

    /// 设置用户首选的虚拟显示器驱动标识（`None` 或 `"auto"` 表示按默认优先级自动选择）。
    pub fn set_preferred_driver(&self, preferred: Option<String>) {
        let normalized = preferred
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
        if let Ok(mut guard) = self.state.lock() {
            guard.preferred_driver = normalized;
        }
    }

    /// 读取当前生效的用户首选虚拟显示器驱动标识（`None` 表示自动选择）。
    pub fn preferred_driver(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.preferred_driver.clone())
    }

    /// 首选协议优先；MttVDD 全局计数无法确认时只跳过该协议，逐屏协议仍按原顺序尝试。
    pub fn plug_in_slot(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u16,
        mode: VirtualDisplayMountMode,
    ) -> Result<(IddDriverProtocol, u16), VirtualDisplayDiagnostic> {
        let mut guard = self.state.lock().map_err(|_| VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "IddCx 驱动控制器状态锁已中毒".to_owned(),
            user_action_hint: "请重启被控端服务后重试".to_owned(),
        })?;
        if let Some(existing) = guard.active_slots.iter().find(|item| item.slot == slot) {
            return Ok((existing.protocol, existing.driver_index));
        }

        if guard.protected_mtt.iter().any(|entry| entry.slot == slot) {
            return Err(counts::unsafe_count());
        }
        let target_mtt_count = guard.mtt_count_after(None);
        let encode_gpu = self.transport.probe_encode_gpu();
        let mut elevation_denied: Option<String> = None;

        let mut protocol_order = vec![
            IddDriverProtocol::MttVdd,
            IddDriverProtocol::ParsecVdd,
            IddDriverProtocol::AmyuniUsbmmiddV2,
        ];
        if let Some(preferred) = guard
            .preferred_driver
            .as_deref()
            .and_then(IddDriverProtocol::from_selector)
            && let Some(pos) = protocol_order.iter().position(|p| *p == preferred)
        {
            let chosen = protocol_order.remove(pos);
            protocol_order.insert(0, chosen);
        }

        for protocol in protocol_order {
            match protocol {
                IddDriverProtocol::MttVdd => {
                    let Some(target_mtt_count) = target_mtt_count else {
                        continue;
                    };
                    match self.transport.mtt_set_display_count(
                        target_mtt_count,
                        encode_gpu.as_ref(),
                        Some((width, height, refresh_hz)),
                    ) {
                        Ok(()) => {
                            let idx = u16::from(slot);
                            // 屏数重新非零，之前那次归零已不再覆盖当前驱动状态。
                            guard.mtt_zero_covered = None;
                            guard.active_slots.push(PluggedIddSlot {
                                slot,
                                protocol: IddDriverProtocol::MttVdd,
                                driver_index: idx,
                                device_name: String::new(),
                                mode,
                            });
                            return Ok((IddDriverProtocol::MttVdd, idx));
                        }
                        Err(MttVddOpError::ElevationRequired(reason)) => {
                            elevation_denied.get_or_insert(reason);
                        }
                        Err(_) => {}
                    }
                }
                IddDriverProtocol::ParsecVdd => match self.transport.parsec_add_display() {
                    Ok(driver_index) => {
                        if guard.parsec_keepalive.is_none() {
                            match ParsecKeepaliveHandle::spawn(Arc::clone(&self.transport)) {
                                Ok(hb) => guard.parsec_keepalive = Some(hb),
                                Err(err) => {
                                    let _ = self.transport.parsec_remove_display(driver_index);
                                    return Err(VirtualDisplayDiagnostic {
                                        kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                                        message: format!(
                                            "Parsec VDD 100ms 保活线程启动失败：{err}"
                                        ),
                                        user_action_hint:
                                            "请检查系统线程资源或改用 WHQL MttVDD 驱动".to_owned(),
                                    });
                                }
                            }
                        }
                        guard.active_slots.push(PluggedIddSlot {
                            slot,
                            protocol: IddDriverProtocol::ParsecVdd,
                            driver_index,
                            device_name: String::new(),
                            mode,
                        });
                        return Ok((IddDriverProtocol::ParsecVdd, driver_index));
                    }
                    Err(diag) if diag.kind == VirtualDisplayDiagKind::ElevationRequired => {
                        elevation_denied.get_or_insert(diag.message);
                    }
                    Err(_) => {}
                },
                IddDriverProtocol::AmyuniUsbmmiddV2 => {
                    match self.transport.amyuni_set_slot(slot, true) {
                        Ok(()) => {
                            let idx = u16::from(slot);
                            guard.active_slots.push(PluggedIddSlot {
                                slot,
                                protocol: IddDriverProtocol::AmyuniUsbmmiddV2,
                                driver_index: idx,
                                device_name: String::new(),
                                mode,
                            });
                            return Ok((IddDriverProtocol::AmyuniUsbmmiddV2, idx));
                        }
                        Err(diag) if diag.kind == VirtualDisplayDiagKind::ElevationRequired => {
                            elevation_denied.get_or_insert(diag.message);
                        }
                        Err(_) => {}
                    }
                }
                IddDriverProtocol::PreAttachedIdd => {}
            }
        }

        if target_mtt_count.is_none() {
            return Err(counts::unsafe_count());
        }
        if let Some(reason) = elevation_denied {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: reason,
                user_action_hint: "请以管理员提权运行或启动 NNDesk Windows 系统服务".to_owned(),
            });
        }
        Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "未检测到可握手的签名 IddCx 虚拟显示器驱动（MttVDD / Parsec VDD / Amyuni）"
                .to_owned(),
            user_action_hint: "请安装 WHQL 签名开源 Virtual-Display-Driver (MttVDD) 后重试"
                .to_owned(),
        })
    }

    /// 激活前的失败只允许回滚同一协议、索引和模式的未绑定申请；绑定变化时不覆盖也不拔除。
    pub fn finish_plug(
        &self,
        slot: u8,
        protocol: IddDriverProtocol,
        driver_index: u16,
        mode: VirtualDisplayMountMode,
        activated: Result<String, InfraError>,
    ) -> Result<PluggedIddSlot, InfraError> {
        let pending = |entry: &PluggedIddSlot| {
            entry.protocol == protocol
                && entry.driver_index == driver_index
                && entry.mode == mode
                && entry.device_name.is_empty()
        };
        let name = match activated {
            Ok(name) => name,
            Err(error) => {
                self.unplug_slot_if(slot, pending).map_err(|rollback| {
                    InfraError::VirtualDisplay {
                        reason: format!("{error}，回滚虚拟屏失败：{rollback}"),
                    }
                })?;
                return Err(error);
            }
        };
        let mut state = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        let entry = state
            .active_slots
            .iter_mut()
            .find(|entry| entry.slot == slot && pending(entry))
            .ok_or_else(|| InfraError::Conflict {
                reason: "虚拟屏绑定已变化，请刷新后重试".to_owned(),
            })?;
        entry.device_name = name;
        Ok(entry.clone())
    }

    /// 插屏失败回滚时可能尚无设备名，直接按本次申请的槽位清理。
    pub fn unplug_slot(&self, slot: u8) -> Result<(), InfraError> {
        self.unplug_slot_if(slot, |_| true)
    }

    /// 崩溃恢复的受保护屏被单独关闭时同步移除保护并按下调后的在线屏数写驱动。
    /// 端口恢复记录与控制器保护台账必须同时收敛，否则驱动会保留已关闭槽位，
    /// 下次插屏会把它当成未知屏或重复占位；仍在本进程绑定的槽位交回 `unplug_slot_if`，不得重复扣减。
    pub fn release_protected_mtt(&self, record: &PluggedIddSlot) -> Result<(), InfraError> {
        if record.protocol != IddDriverProtocol::MttVdd {
            return Ok(());
        }
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        if guard
            .active_slots
            .iter()
            .any(|entry| entry.slot == record.slot)
        {
            return Ok(());
        }
        let Some(pos) = guard
            .protected_mtt
            .iter()
            .position(|entry| counts::same_mtt(entry, record))
        else {
            return Ok(());
        };
        if guard.mtt_inventory == counts::MttInventory::Unidentified {
            return Err(counts::unsafe_count().into_infra_error());
        }
        let was_live = guard.mtt_live_protected.contains(&record.slot);
        let owned = guard
            .active_slots
            .iter()
            .filter(|entry| entry.protocol == IddDriverProtocol::MttVdd)
            .count();
        let live_after = guard
            .mtt_live_protected
            .len()
            .saturating_sub(usize::from(was_live));
        let remaining = live_after + owned;
        if remaining > MAX_EXTENDED_VIRTUAL_DISPLAYS {
            return Err(counts::unsafe_count().into_infra_error());
        }
        let remaining = remaining as u8;
        self.unplug_driver_entry(record, remaining)?;
        guard.protected_mtt.remove(pos);
        guard.mtt_live_protected.retain(|slot| *slot != record.slot);
        guard.mtt_zero_covered = if remaining == 0 {
            Some(guard.protected_mtt.clone())
        } else {
            None
        };
        Ok(())
    }

    /// CCD 查询期间不占用控制器锁，回滚和正常拔屏共用冷启动保护下限，避免连带关闭旧屏。
    /// 写入成功后才移除绑定，末个 Parsec 心跳在锁外停止，失败时保留原索引与心跳供重试。
    pub(super) fn unplug_slot_if(
        &self,
        slot: u8,
        still_bound: impl FnOnce(&PluggedIddSlot) -> bool,
    ) -> Result<(), InfraError> {
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        let Some(pos) = guard.active_slots.iter().position(|item| item.slot == slot) else {
            return Ok(());
        };
        if !still_bound(&guard.active_slots[pos]) {
            return Err(InfraError::VirtualDisplay {
                reason: "虚拟屏槽位已重新绑定，已保留新设备，请刷新显示器列表".to_owned(),
            });
        }
        let is_mtt = guard.active_slots[pos].protocol == IddDriverProtocol::MttVdd;
        let remaining_mtt = if is_mtt {
            guard
                .mtt_count_after(Some(slot))
                .ok_or_else(|| counts::unsafe_count().into_infra_error())?
        } else {
            0
        };
        self.unplug_driver_entry(&guard.active_slots[pos], remaining_mtt)?;
        if is_mtt && remaining_mtt == 0 {
            // 归零同时释放了离线旧屏的驱动占用，记下已覆盖的集合供随后的批量清记录去重。
            guard.mtt_zero_covered = Some(guard.protected_mtt.clone());
        }
        guard.active_slots.remove(pos);
        let has_remaining_parsec = guard
            .active_slots
            .iter()
            .any(|s| s.protocol == IddDriverProtocol::ParsecVdd);
        if !has_remaining_parsec && let Some(heartbeat) = guard.parsec_keepalive.take() {
            drop(guard);
            drop(heartbeat);
        }
        Ok(())
    }

    /// 冷启动记录不能覆盖进程内新挂载或待重试的绑定。批量写入可能将整组屏数归零，
    /// 仅当显式清理覆盖全部受保护设备，且无进程内绑定和未知在线屏时才允许归零。
    pub fn unplug_persisted_slots(&self, slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        if slots.is_empty() {
            return Ok(());
        }
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        if !guard.active_slots.is_empty() {
            return Err(InfraError::VirtualDisplay {
                reason: "仍有受管虚拟屏，已暂停批量清理，请在释放后重试".to_owned(),
            });
        }
        if slots
            .iter()
            .any(|item| item.protocol == IddDriverProtocol::MttVdd)
            && (guard.mtt_inventory == counts::MttInventory::Unidentified
                || !guard
                    .protected_mtt
                    .iter()
                    .all(|old| slots.iter().any(|item| counts::same_mtt(old, item))))
        {
            return Err(counts::unsafe_count().into_infra_error());
        }
        let mut errors = Vec::new();
        let mut mtt_done = false;
        for item in slots {
            if item.protocol == IddDriverProtocol::MttVdd {
                if !mtt_done {
                    mtt_done = true;
                    // 同一批屏已由单屏卸载写到 0 时不再重复下发，否则清完记录还须补一次真实归零。
                    let already_clear = guard.mtt_zero_covered.as_ref().is_some_and(|covered| {
                        slots
                            .iter()
                            .filter(|item| item.protocol == IddDriverProtocol::MttVdd)
                            .all(|item| covered.iter().any(|done| counts::same_mtt(done, item)))
                    });
                    if already_clear {
                        guard.protected_mtt.clear();
                        guard.mtt_inventory = counts::MttInventory::Matched;
                        guard.mtt_live_protected.clear();
                        guard.mtt_zero_covered = Some(Vec::new());
                    } else if let Err(err) = self.unplug_driver_entry(item, 0) {
                        errors.push(err.to_string());
                    } else {
                        guard.mtt_zero_covered = Some(
                            slots
                                .iter()
                                .filter(|item| item.protocol == IddDriverProtocol::MttVdd)
                                .cloned()
                                .collect(),
                        );
                        guard.protected_mtt.clear();
                        guard.mtt_inventory = counts::MttInventory::Matched;
                        guard.mtt_live_protected.clear();
                    }
                }
            } else if let Err(err) = self.unplug_driver_entry(item, 0) {
                errors.push(err.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(InfraError::VirtualDisplay {
                reason: format!(
                    "冷启动回收虚拟显示器驱动槽位部分失败：{}",
                    errors.join("；")
                ),
            })
        }
    }

    /// 在 PnP 到达并激活虚拟显示适配器后，将实际 `\\.\DISPLAY#` 设备名回填到对应活跃槽位。
    ///
    /// 设计原因：插屏握手瞬间操作系统尚未分配 GDI 设备名，原实现将槽位 `device_name` 滞空；
    /// 激活成功后立即回填，保证控制器内存态与 `virtual_display_state.json` 持久化状态单一数据源一致。
    pub fn bind_slot_device_name(&self, slot: u8, device_name: impl Into<String>) -> bool {
        let name = device_name.into();
        if let Ok(mut guard) = self.state.lock()
            && let Some(entry) = guard.active_slots.iter_mut().find(|item| item.slot == slot)
        {
            entry.device_name = name;
            return true;
        }
        false
    }

    /// 返回当前活跃的驱动槽位列表与 Parsec 心跳运行状态。
    pub fn active_slots_and_heartbeat(&self) -> (Vec<PluggedIddSlot>, bool) {
        self.state
            .lock()
            .map(|g| (g.active_slots.clone(), g.parsec_keepalive.is_some()))
            .unwrap_or_default()
    }

    /// 孤儿屏路径无权清除冷启动保护，枚举缺失或存在未知在线屏时禁止归零。
    /// 写入成功后记录已覆盖范围，供随后同一批恢复记录的批量清理避免重复下发。
    /// GPU 探测放在锁外，之后与插屏共用同一临界区核验绑定并写入，保护探测期间新挂载的屏。
    pub fn unplug_untracked_protocol(
        &self,
        protocol: IddDriverProtocol,
        other_same_protocol_adapters: usize,
    ) -> Result<(), InfraError> {
        if protocol != IddDriverProtocol::MttVdd || other_same_protocol_adapters > 0 {
            return Ok(());
        }
        let gpu = self.transport.probe_encode_gpu();
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        if guard.mtt_inventory != counts::MttInventory::Matched
            || !guard.protected_mtt.is_empty()
            || guard
                .active_slots
                .iter()
                .any(|entry| entry.protocol == protocol)
        {
            return Ok(());
        }
        self.transport
            .mtt_set_display_count(0, gpu.as_ref(), None)
            .map_err(MttVddOpError::into_infra_error)?;
        guard.mtt_zero_covered = Some(guard.protected_mtt.clone());
        Ok(())
    }

    fn unplug_driver_entry(
        &self,
        entry: &PluggedIddSlot,
        remaining_mtt: u8,
    ) -> Result<(), InfraError> {
        match entry.protocol {
            IddDriverProtocol::MttVdd => {
                let gpu = self.transport.probe_encode_gpu();
                self.transport
                    .mtt_set_display_count(remaining_mtt, gpu.as_ref(), None)
                    .map_err(MttVddOpError::into_infra_error)
            }
            IddDriverProtocol::ParsecVdd => self
                .transport
                .parsec_remove_display(entry.driver_index)
                .map_err(VirtualDisplayDiagnostic::into_infra_error),
            IddDriverProtocol::AmyuniUsbmmiddV2 => self
                .transport
                .amyuni_set_slot(entry.slot, false)
                .map_err(VirtualDisplayDiagnostic::into_infra_error),
            IddDriverProtocol::PreAttachedIdd => Ok(()),
        }
    }
}

impl Drop for IddDriverController {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.lock()
            && let Some(mut hb) = guard.parsec_keepalive.take()
        {
            hb.stop();
        }
    }
}
