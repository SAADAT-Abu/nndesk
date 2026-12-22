//! Windows IddCx 虚拟显示器生产级驱动握手状态机：MttVDD 管道、Parsec VDD（100ms 心跳）与 Amyuni `usbmmidd_v2` 编排。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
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
    DriverBusy,
    WouldBlackout,
    /// 驱动已存在但事务失败（PnP/I/O/回滚未完成），必须直接向上抛出，绝不降级抢占其它驱动。
    DriverFailed,
}

/// 仅当诊断明确表示驱动缺失/不可用时才允许回退探测已挂载的第三方虚拟适配器。
pub const fn should_fallback_after_plug_diagnostic(kind: VirtualDisplayDiagKind) -> bool {
    matches!(kind, VirtualDisplayDiagKind::DriverNotInstalled)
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
        let full = format!(
            "{} (suggested action: {})",
            self.message, self.user_action_hint
        );
        match self.kind {
            VirtualDisplayDiagKind::ElevationRequired => InfraError::PermissionDenied {
                action: "virtual_display_idd",
                reason: full,
            },
            VirtualDisplayDiagKind::SlotLimitExceeded => {
                InfraError::invalid_input("virtual_display.slot", full)
            }
            VirtualDisplayDiagKind::DriverBusy => InfraError::Conflict { reason: full },
            VirtualDisplayDiagKind::WouldBlackout => InfraError::WouldBlackout { reason: full },
            VirtualDisplayDiagKind::DriverFailed => InfraError::VirtualDisplay { reason: full },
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
                "Virtual display slot number {slot} is out of the allowed range (at most {MAX_EXTENDED_VIRTUAL_DISPLAYS} virtual displays can be mounted)"
            ),
            user_action_hint:
                "Reuse an idle slot or unplug extended virtual displays you no longer use first"
                    .to_owned(),
        });
    }
    if mode == VirtualDisplayMountMode::Extended {
        if current_virtual_count >= MAX_EXTENDED_VIRTUAL_DISPLAYS {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::SlotLimitExceeded,
                message: format!(
                    "{current_virtual_count} extended virtual displays are mounted, reaching the limit of {MAX_EXTENDED_VIRTUAL_DISPLAYS}"
                ),
                user_action_hint:
                    "Close an existing extended virtual display before adding a new one".to_owned(),
            });
        }
        if active_physical_count.saturating_add(current_virtual_count) >= MAX_TOTAL_ACTIVE_DISPLAYS
        {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::SlotLimitExceeded,
                message: format!(
                    "Physical displays ({active_physical_count}) and virtual displays ({current_virtual_count}) have reached the total limit of {MAX_TOTAL_ACTIVE_DISPLAYS}"
                ),
                user_action_hint:
                    "Switch to dedicated super display mode or remove extra extended displays"
                        .to_owned(),
            });
        }
    }
    Ok(())
}

/// 底层 IddCx 驱动 I/O 传输抽象。
pub trait IddDriverTransport: Send + Sync {
    /// 附加单块 MttVDD 虚拟屏的唯一完整事务入口：完成 XML/PnP 事务、零闪屏复用、
    /// 有界等待与 CCD 激活；池事务是 MttVDD 数量与配置变更的单一真值源。
    fn mtt_attach_display(
        &self,
        slot: u8,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        requested_mode: Option<(u32, u32, u16)>,
        mode: VirtualDisplayMountMode,
        tracked_outputs: &[String],
    ) -> Result<crate::platform::mtt_vdd_pool::MttVddCountOutcome, MttVddOpError>;

    /// 分离单块 MttVDD 虚拟屏的唯一完整事务入口（`remaining_count` 可为 0 触发空闲停用）。
    fn mtt_release_display(
        &self,
        remaining_count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        tracked_outputs: &[String],
        target_device: Option<&str>,
    ) -> Result<crate::platform::mtt_vdd_pool::MttVddCountOutcome, MttVddOpError>;

    /// 取出最近一次事务产生的 `\.\DISPLAY#` 重排重绑映射，供控制器与端口句柄同步。
    fn take_mtt_rebindings(&self) -> Result<Vec<(String, String)>, MttVddOpError> {
        Ok(Vec::new())
    }

    /// 服务空闲回收无记录的托管 MttVDD，默认无操作。
    fn mtt_reclaim_idle(
        &self,
    ) -> Result<crate::platform::mtt_vdd_pool::MttVddIdleOutcome, MttVddOpError> {
        Ok(crate::platform::mtt_vdd_pool::MttVddIdleOutcome::AlreadyIdle)
    }

    /// 探测其它进程是否持有 MttVDD 跨进程活跃占用锁。
    fn mtt_other_process_active(&self) -> Result<bool, MttVddOpError> {
        Ok(false)
    }

    /// 启动自愈前尝试恢复上次失败/崩溃遗留的 MttVDD 事务恢复日志。
    fn mtt_recover_pending(&self) -> Result<bool, MttVddOpError> {
        Ok(false)
    }

    /// 探测被控端主硬件编码独显及其 LUID。
    fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding>;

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
                reason: format!(
                    "Failed to start the Parsec VDD 100ms keep-alive heartbeat thread: {err}"
                ),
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

/// 合并单条设备名重排映射：链式更新已有目标并折叠旧映射，保证不遗留过时目标。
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

/// 批量合并重排映射并保持链式去重。
fn merge_rebinding_pairs(
    list: &mut Vec<(String, String)>,
    pairs: impl IntoIterator<Item = (String, String)>,
) {
    for (old, new) in pairs {
        merge_rebinding_pair(list, &old, &new);
    }
}

/// 将 PnP 重启后旧的 `\.\DISPLAY#` 输出名重排映射同步到控制器台账与待回填队列。
fn apply_device_rebindings(inner: &mut ControllerInner, rebindings: &[(String, String)]) {
    if rebindings.is_empty() {
        return;
    }
    for (old, new) in rebindings {
        if old.eq_ignore_ascii_case(new) {
            continue;
        }
        for entry in inner
            .active_slots
            .iter_mut()
            .chain(inner.protected_mtt.iter_mut())
        {
            if entry.protocol == IddDriverProtocol::MttVdd
                && !entry.device_name.is_empty()
                && entry.device_name.eq_ignore_ascii_case(old)
            {
                entry.device_name = new.clone();
            }
        }
        if let Some(covered) = inner.mtt_zero_covered.as_mut() {
            for entry in covered.iter_mut() {
                if entry.protocol == IddDriverProtocol::MttVdd
                    && entry.device_name.eq_ignore_ascii_case(old)
                {
                    entry.device_name = new.clone();
                }
            }
        }
        merge_rebinding_pair(&mut inner.device_rebindings, old, new);
    }
}

/// 生产级 IddCx 多驱动插拔屏协调器。
pub struct IddDriverController {
    transport: Arc<dyn IddDriverTransport>,
    state: Mutex<ControllerInner>,
    /// 串行化控制器的写操作（跨 transport/CCD I/O），但状态互斥锁始终在 I/O 前释放，
    /// 保证 `active_slots_and_heartbeat` 等查询与 SetupAPI/PnP 长等待互不阻塞。
    mutation_gate: Mutex<()>,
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
    /// 最近一次 PnP 重启后旧输出名到新输出名的映射，等待端口句柄同步消费。
    device_rebindings: Vec<(String, String)>,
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
            mutation_gate: Mutex::new(()),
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

    /// 获取控制器状态互斥锁；锁中毒时返回明确诊断错误（不可伪装成驱动缺失触发回退）。
    fn lock_state_diag(&self) -> Result<MutexGuard<'_, ControllerInner>, VirtualDisplayDiagnostic> {
        self.state.lock().map_err(|_| VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverFailed,
            message: "The IddCx driver controller state lock is poisoned".to_owned(),
            user_action_hint: "Restart the host service and try again".to_owned(),
        })
    }

    /// 获取控制器写操作闸门（不持有状态锁，允许查询在 PnP/CCD 长等待期间正常返回）。
    fn lock_mutation_gate(&self) -> Result<MutexGuard<'_, ()>, VirtualDisplayDiagnostic> {
        self.mutation_gate
            .lock()
            .map_err(|_| VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverFailed,
                message: "The IddCx driver controller operation lock is poisoned".to_owned(),
                user_action_hint: "Restart the host service and try again".to_owned(),
            })
    }

    /// 取出并清空最近一次 PnP 重启产生的旧输出名重排映射，供端口同步持久化句柄。
    pub fn take_device_rebindings(&self) -> Result<Vec<(String, String)>, InfraError> {
        self.state
            .lock()
            .map(|mut guard| std::mem::take(&mut guard.device_rebindings))
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller state lock is poisoned".to_owned(),
            })
    }

    /// 查询指定槽位/设备是否由 MttVDD 池事务接管 CCD 分离（避免调用方重复分离）。
    pub fn mtt_pool_owns_ccd_detach(
        &self,
        slot: Option<u8>,
        device_name: &str,
    ) -> Result<bool, InfraError> {
        let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "The IddCx driver controller state lock is poisoned".to_owned(),
        })?;
        Ok(guard
            .active_slots
            .iter()
            .chain(guard.protected_mtt.iter())
            .any(|entry| {
                entry.protocol == IddDriverProtocol::MttVdd
                    && (entry.device_name.is_empty()
                        || entry.device_name.eq_ignore_ascii_case(device_name))
                    && slot.is_none_or(|slot| entry.slot == slot)
            }))
    }

    /// 把 MttVdd 结构化错误转换为统一诊断，保留并发占用/防黑屏/提权/超时语义。
    fn mtt_error_diag(err: MttVddOpError) -> VirtualDisplayDiagnostic {
        match err {
            MttVddOpError::ElevationRequired(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: reason,
                user_action_hint: "Run elevated as administrator or start the NNDesk Windows system service".to_owned(),
            },
            MttVddOpError::Busy(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverBusy,
                message: reason,
                user_action_hint: "Another process is using the virtual display. Try again later".to_owned(),
            },
            MttVddOpError::WouldBlackout(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::WouldBlackout,
                message: reason,
                user_action_hint: "This is the only active display; it was kept to prevent a black screen".to_owned(),
            },
            MttVddOpError::Timeout(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: reason,
                user_action_hint: "Check the MttVDD device state and try again".to_owned(),
            },
            MttVddOpError::RollbackPending(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverFailed,
                message: reason,
                user_action_hint: "Restart the NNDesk service and try again".to_owned(),
            },
            MttVddOpError::PipeUnavailable(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: reason,
                user_action_hint: "Install the WHQL-signed open-source Virtual-Display-Driver (MttVDD) and try again"
                    .to_owned(),
            },
            MttVddOpError::PnpFailed(reason) | MttVddOpError::IoFailure(reason) => {
                VirtualDisplayDiagnostic {
                    kind: VirtualDisplayDiagKind::DriverFailed,
                    message: reason,
                    user_action_hint: "Check the WHQL-signed MttVDD driver and config directory permissions".to_owned(),
                }
            }
        }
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
        self.plug_in_slot_with_outcome(slot, width, height, refresh_hz, mode)
            .map(|(protocol, index, _)| (protocol, index))
    }

    /// 完整插屏入口：返回真实 MttVDD 传输已完成的事务结果（含激活设备与重排映射），
    /// 测试替身未实现完整事务时返回 `None` 并保持原有 USB/IOCTL 握手语义。
    pub fn plug_in_slot_with_outcome(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u16,
        mode: VirtualDisplayMountMode,
    ) -> Result<
        (
            IddDriverProtocol,
            u16,
            Option<crate::platform::mtt_vdd_pool::MttVddCountOutcome>,
        ),
        VirtualDisplayDiagnostic,
    > {
        // GPU 探测不属于状态临界区，放在闸门之前避免阻塞查询。
        let encode_gpu = self.transport.probe_encode_gpu();
        let _gate = self.lock_mutation_gate()?;
        let protocol_order = {
            let guard = self.lock_state_diag()?;
            if let Some(existing) = guard.active_slots.iter().find(|item| item.slot == slot) {
                return Ok((existing.protocol, existing.driver_index, None));
            }
            if guard.protected_mtt.iter().any(|entry| entry.slot == slot) {
                return Err(counts::unsafe_count());
            }
            let mut order = vec![
                IddDriverProtocol::MttVdd,
                IddDriverProtocol::ParsecVdd,
                IddDriverProtocol::AmyuniUsbmmiddV2,
            ];
            if let Some(preferred) = guard
                .preferred_driver
                .as_deref()
                .and_then(IddDriverProtocol::from_selector)
                && let Some(pos) = order.iter().position(|p| *p == preferred)
            {
                let chosen = order.remove(pos);
                order.insert(0, chosen);
            }
            order
        };
        let mut elevation_denied: Option<String> = None;
        let mut mtt_unavailable: Option<String> = None;

        for protocol in protocol_order {
            match protocol {
                IddDriverProtocol::MttVdd => {
                    let (target_mtt_count, tracked_outputs) = {
                        let guard = self.lock_state_diag()?;
                        (guard.mtt_count_after(None), guard.tracked_mtt_outputs(None))
                    };
                    let Some(target_mtt_count) = target_mtt_count else {
                        continue;
                    };
                    match self.transport.mtt_attach_display(
                        slot,
                        target_mtt_count,
                        encode_gpu.as_ref(),
                        Some((width, height, refresh_hz)),
                        mode,
                        &tracked_outputs,
                    ) {
                        Ok(outcome) => {
                            let mut rebindings = self
                                .transport
                                .take_mtt_rebindings()
                                .map_err(Self::mtt_error_diag)?;
                            merge_rebinding_pairs(&mut rebindings, outcome.rebound.clone());
                            let idx = u16::from(slot);
                            let mut guard = self.lock_state_diag()?;
                            apply_device_rebindings(&mut guard, &rebindings);
                            // 屏数重新非零，之前那次归零已不再覆盖当前驱动状态。
                            guard.mtt_zero_covered = None;
                            guard.active_slots.push(PluggedIddSlot {
                                slot,
                                protocol: IddDriverProtocol::MttVdd,
                                driver_index: idx,
                                device_name: String::new(),
                                mode,
                            });
                            return Ok((IddDriverProtocol::MttVdd, idx, Some(outcome)));
                        }
                        Err(MttVddOpError::PipeUnavailable(reason)) => {
                            mtt_unavailable.get_or_insert(reason);
                        }
                        Err(err) => {
                            // Busy/WouldBlackout/RollbackPending/ElevationRequired/Timeout/PnpFailed/IoFailure
                            // 必须直接终止当前插屏，禁止降级去抢占其它虚拟屏驱动。
                            return Err(Self::mtt_error_diag(err));
                        }
                    }
                }
                IddDriverProtocol::ParsecVdd => match self.transport.parsec_add_display() {
                    Ok(driver_index) => {
                        let need_heartbeat = self.lock_state_diag()?.parsec_keepalive.is_none();
                        let spawned = if need_heartbeat {
                            match ParsecKeepaliveHandle::spawn(Arc::clone(&self.transport)) {
                                Ok(hb) => Some(hb),
                                Err(err) => {
                                    let remove = self
                                        .transport
                                        .parsec_remove_display(driver_index)
                                        .err()
                                        .map(|remove_err| {
                                            format!(
                                                "; rollback removal failed: {}",
                                                remove_err.message
                                            )
                                        })
                                        .unwrap_or_default();
                                    return Err(VirtualDisplayDiagnostic {
                                        kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                                        message: format!(
                                            "Failed to start the Parsec VDD 100ms keep-alive thread: {err}{remove}"
                                        ),
                                        user_action_hint:
                                            "Check the system thread resources or switch to the WHQL MttVDD driver".to_owned(),
                                    });
                                }
                            }
                        } else {
                            None
                        };
                        let mut guard = self.lock_state_diag()?;
                        if let Some(hb) = spawned {
                            guard.parsec_keepalive = Some(hb);
                        }
                        guard.active_slots.push(PluggedIddSlot {
                            slot,
                            protocol: IddDriverProtocol::ParsecVdd,
                            driver_index,
                            device_name: String::new(),
                            mode,
                        });
                        return Ok((IddDriverProtocol::ParsecVdd, driver_index, None));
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
                            let mut guard = self.lock_state_diag()?;
                            guard.active_slots.push(PluggedIddSlot {
                                slot,
                                protocol: IddDriverProtocol::AmyuniUsbmmiddV2,
                                driver_index: idx,
                                device_name: String::new(),
                                mode,
                            });
                            return Ok((IddDriverProtocol::AmyuniUsbmmiddV2, idx, None));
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

        if self.lock_state_diag()?.mtt_count_after(None).is_none() {
            return Err(counts::unsafe_count());
        }
        if let Some(reason) = elevation_denied {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: reason,
                user_action_hint:
                    "Run elevated as administrator or start the NNDesk Windows system service"
                        .to_owned(),
            });
        }
        if let Some(reason) = mtt_unavailable {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: reason,
                user_action_hint: "Install the WHQL-signed open-source Virtual-Display-Driver (MttVDD) and try again"
                    .to_owned(),
            });
        }
        Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "No signed IddCx virtual display driver that can handshake was detected (MttVDD / Parsec VDD / Amyuni)"
                .to_owned(),
            user_action_hint: "Install the WHQL-signed open-source Virtual-Display-Driver (MttVDD) and try again"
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
                        reason: format!(
                            "{error}, rolling back the virtual display failed: {rollback}"
                        ),
                    }
                })?;
                return Err(error);
            }
        };
        let mut state = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "The IddCx driver controller state lock is poisoned".to_owned(),
        })?;
        let entry = state
            .active_slots
            .iter_mut()
            .find(|entry| entry.slot == slot && pending(entry))
            .ok_or_else(|| InfraError::Conflict {
                reason: "The virtual display binding has changed. Refresh and try again".to_owned(),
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
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller operation lock is poisoned".to_owned(),
            })?;
        let (remaining, tracked_outputs) = {
            let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller state lock is poisoned".to_owned(),
            })?;
            if guard
                .active_slots
                .iter()
                .any(|entry| entry.slot == record.slot)
            {
                return Ok(());
            }
            if !guard
                .protected_mtt
                .iter()
                .any(|entry| counts::same_mtt(entry, record))
            {
                return Ok(());
            }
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
            (
                remaining as u8,
                guard.tracked_mtt_outputs(Some(record.slot)),
            )
        };
        let rebindings = self.unplug_driver_entry(
            record,
            remaining,
            &tracked_outputs,
            Some(record.device_name.as_str()),
        )?;
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "The IddCx driver controller state lock is poisoned".to_owned(),
        })?;
        if let Some(pos) = guard
            .protected_mtt
            .iter()
            .position(|entry| counts::same_mtt(entry, record))
        {
            guard.protected_mtt.remove(pos);
        }
        apply_device_rebindings(&mut guard, &rebindings);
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
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller operation lock is poisoned".to_owned(),
            })?;
        let (entry, remaining_mtt, tracked_outputs) = {
            let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller state lock is poisoned".to_owned(),
            })?;
            let Some(entry) = guard.active_slots.iter().find(|item| item.slot == slot) else {
                return Ok(());
            };
            if !still_bound(entry) {
                return Err(InfraError::VirtualDisplay {
                    reason: "The virtual display slot was rebound; the new device was kept. Refresh the display list".to_owned(),
                });
            }
            let is_mtt = entry.protocol == IddDriverProtocol::MttVdd;
            let remaining_mtt = if is_mtt {
                guard
                    .mtt_count_after(Some(slot))
                    .ok_or_else(|| counts::unsafe_count().into_infra_error())?
            } else {
                0
            };
            let tracked = if is_mtt {
                guard.tracked_mtt_outputs(Some(slot))
            } else {
                Vec::new()
            };
            (entry.clone(), remaining_mtt, tracked)
        };
        let target_device = (entry.protocol == IddDriverProtocol::MttVdd
            && !entry.device_name.trim().is_empty())
        .then_some(entry.device_name.as_str());
        let rebindings =
            self.unplug_driver_entry(&entry, remaining_mtt, &tracked_outputs, target_device)?;
        let heartbeat_to_stop = {
            let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller state lock is poisoned".to_owned(),
            })?;
            let Some(pos) = guard.active_slots.iter().position(|item| item.slot == slot) else {
                return Err(InfraError::Conflict {
                    reason: "The virtual display slot was removed during the driver transaction. Refresh the display list".to_owned(),
                });
            };
            guard.active_slots.remove(pos);
            apply_device_rebindings(&mut guard, &rebindings);
            if entry.protocol == IddDriverProtocol::MttVdd && remaining_mtt == 0 {
                // 归零同时释放了离线旧屏的驱动占用，记下已覆盖的集合供随后的批量清记录去重。
                guard.mtt_zero_covered = Some(guard.protected_mtt.clone());
            }
            let has_remaining_parsec = guard
                .active_slots
                .iter()
                .any(|s| s.protocol == IddDriverProtocol::ParsecVdd);
            if !has_remaining_parsec {
                guard.parsec_keepalive.take()
            } else {
                None
            }
        };
        drop(heartbeat_to_stop);
        Ok(())
    }

    /// 冷启动记录不能覆盖进程内新挂载或待重试的绑定。批量写入可能将整组屏数归零，
    /// 仅当显式清理覆盖全部受保护设备，且无进程内绑定和未知在线屏时才允许归零。
    pub fn unplug_persisted_slots(&self, slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        if slots.is_empty() {
            return Ok(());
        }
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller operation lock is poisoned".to_owned(),
            })?;
        {
            let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller state lock is poisoned".to_owned(),
            })?;
            if !guard.active_slots.is_empty() {
                return Err(InfraError::VirtualDisplay {
                    reason: "Managed virtual displays still exist; batch cleanup was paused. Try again after releasing them".to_owned(),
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
        }
        let mut errors = Vec::new();
        let mut mtt_done = false;
        for item in slots {
            if item.protocol == IddDriverProtocol::MttVdd {
                if mtt_done {
                    continue;
                }
                mtt_done = true;
                // 同一批屏已由单屏卸载写到 0 时不再重复下发，否则清完记录还须补一次真实归零。
                let already_clear = {
                    let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                        reason: "The IddCx driver controller state lock is poisoned".to_owned(),
                    })?;
                    guard.mtt_zero_covered.as_ref().is_some_and(|covered| {
                        slots
                            .iter()
                            .filter(|item| item.protocol == IddDriverProtocol::MttVdd)
                            .all(|item| covered.iter().any(|done| counts::same_mtt(done, item)))
                    })
                };
                if already_clear {
                    let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                        reason: "The IddCx driver controller state lock is poisoned".to_owned(),
                    })?;
                    guard.protected_mtt.clear();
                    guard.mtt_inventory = counts::MttInventory::Matched;
                    guard.mtt_live_protected.clear();
                    guard.mtt_zero_covered = Some(Vec::new());
                } else {
                    let tracked_outputs = self
                        .state
                        .lock()
                        .map_err(|_| InfraError::VirtualDisplay {
                            reason: "The IddCx driver controller state lock is poisoned".to_owned(),
                        })?
                        .tracked_mtt_outputs(None);
                    match self.unplug_driver_entry(item, 0, &tracked_outputs, None) {
                        Ok(rebindings) => {
                            let mut guard =
                                self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                                    reason: "The IddCx driver controller state lock is poisoned"
                                        .to_owned(),
                                })?;
                            apply_device_rebindings(&mut guard, &rebindings);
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
                        Err(err) => errors.push(err.to_string()),
                    }
                }
            } else if let Err(err) = self.unplug_driver_entry(item, 0, &[], None) {
                errors.push(err.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(InfraError::VirtualDisplay {
                reason: format!(
                    "Cold-start reclaim of virtual display driver slots partly failed: {}",
                    errors.join("; ")
                ),
            })
        }
    }

    /// 在 PnP 到达并激活虚拟显示适配器后，将实际 `\\.\DISPLAY#` 设备名回填到对应活跃槽位。
    ///
    /// 设计原因：插屏握手瞬间操作系统尚未分配 GDI 设备名，原实现将槽位 `device_name` 滞空；
    /// 激活成功后立即回填，保证控制器内存态与 `virtual_display_state.json` 持久化状态单一数据源一致。
    pub fn bind_slot_device_name(
        &self,
        slot: u8,
        device_name: impl Into<String>,
    ) -> Result<bool, InfraError> {
        let name = device_name.into();
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller operation lock is poisoned".to_owned(),
            })?;
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "The IddCx driver controller state lock is poisoned".to_owned(),
        })?;
        if let Some(entry) = guard.active_slots.iter_mut().find(|item| item.slot == slot) {
            entry.device_name = name;
            return Ok(true);
        }
        Ok(false)
    }

    /// 返回当前活跃的驱动槽位列表与 Parsec 心跳运行状态；状态锁中毒显式报错。
    pub fn active_slots_and_heartbeat(&self) -> Result<(Vec<PluggedIddSlot>, bool), InfraError> {
        self.state
            .lock()
            .map(|g| (g.active_slots.clone(), g.parsec_keepalive.is_some()))
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller state lock is poisoned".to_owned(),
            })
    }

    /// 查询其它进程是否持有 MttVDD 跨进程活跃占用锁。
    pub fn mtt_other_process_active(&self) -> Result<bool, InfraError> {
        self.transport
            .mtt_other_process_active()
            .map_err(MttVddOpError::into_infra_error)
    }

    /// 启动自愈时尝试恢复上次失败/崩溃遗留的 MttVDD 事务日志。
    pub fn recover_pending_mtt_transaction(&self) -> Result<bool, InfraError> {
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller operation lock is poisoned".to_owned(),
            })?;
        self.transport
            .mtt_recover_pending()
            .map_err(MttVddOpError::into_infra_error)
    }

    /// 仅在无任何进程内绑定或保护记录时回收空闲的托管 MttVDD；保留无头唯一显示。
    pub fn reset_idle_managed_mtt(&self) -> Result<(), InfraError> {
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller operation lock is poisoned".to_owned(),
            })?;
        {
            let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller state lock is poisoned".to_owned(),
            })?;
            if !guard.active_slots.is_empty() || !guard.protected_mtt.is_empty() {
                return Ok(());
            }
        }
        self.transport
            .mtt_reclaim_idle()
            .map(|_| ())
            .map_err(MttVddOpError::into_infra_error)
    }

    /// 孤儿屏路径无权清除冷启动保护，枚举缺失或存在未知在线屏时禁止归零。
    /// 写入成功后记录已覆盖范围，供随后同一批恢复记录的批量清理避免重复下发。
    /// GPU 探测放在锁外，之后与插屏共用同一临界区核验绑定并写入，保护探测期间新挂载的屏。
    pub fn unplug_untracked_protocol(
        &self,
        protocol: IddDriverProtocol,
        other_same_protocol_adapters: usize,
    ) -> Result<(), InfraError> {
        self.unplug_untracked_protocol_with_device(protocol, other_same_protocol_adapters, None)
    }

    /// 孤儿屏卸载的完整入口：真实 MttVDD 池事务可携带目标设备名，由池在独占锁与防黑屏守卫后
    /// 统一执行唯一一次 CCD 分离。
    pub fn unplug_untracked_protocol_with_device(
        &self,
        protocol: IddDriverProtocol,
        other_same_protocol_adapters: usize,
        target_device: Option<&str>,
    ) -> Result<(), InfraError> {
        if protocol != IddDriverProtocol::MttVdd || other_same_protocol_adapters > 0 {
            return Ok(());
        }
        let gpu = self.transport.probe_encode_gpu();
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller operation lock is poisoned".to_owned(),
            })?;
        {
            let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
                reason: "The IddCx driver controller state lock is poisoned".to_owned(),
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
        }
        let rebindings = self.transport_release_mtt(0, gpu.as_ref(), &[], target_device)?;
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "The IddCx driver controller state lock is poisoned".to_owned(),
        })?;
        apply_device_rebindings(&mut guard, &rebindings);
        guard.mtt_zero_covered = Some(guard.protected_mtt.clone());
        Ok(())
    }

    /// 发送 MttVDD 释放事务并收集 PnP 重启重排映射；调用方不得持有状态互斥锁。
    fn transport_release_mtt(
        &self,
        remaining_count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        tracked_outputs: &[String],
        target_device: Option<&str>,
    ) -> Result<Vec<(String, String)>, InfraError> {
        let outcome = self
            .transport
            .mtt_release_display(remaining_count, gpu, tracked_outputs, target_device)
            .map_err(MttVddOpError::into_infra_error)?;
        let mut rebindings = outcome.rebound;
        merge_rebinding_pairs(
            &mut rebindings,
            self.transport
                .take_mtt_rebindings()
                .map_err(MttVddOpError::into_infra_error)?,
        );
        Ok(rebindings)
    }

    /// 执行单槽卸载的底层协议调用；调用方持有操作闸门但不持有状态互斥锁。
    fn unplug_driver_entry(
        &self,
        entry: &PluggedIddSlot,
        remaining_mtt: u8,
        tracked_outputs: &[String],
        target_device: Option<&str>,
    ) -> Result<Vec<(String, String)>, InfraError> {
        match entry.protocol {
            IddDriverProtocol::MttVdd => {
                let gpu = self.transport.probe_encode_gpu();
                self.transport_release_mtt(
                    remaining_mtt,
                    gpu.as_ref(),
                    tracked_outputs,
                    target_device,
                )
            }
            IddDriverProtocol::ParsecVdd => {
                self.transport
                    .parsec_remove_display(entry.driver_index)
                    .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
                Ok(Vec::new())
            }
            IddDriverProtocol::AmyuniUsbmmiddV2 => {
                self.transport
                    .amyuni_set_slot(entry.slot, false)
                    .map_err(VirtualDisplayDiagnostic::into_infra_error)?;
                Ok(Vec::new())
            }
            IddDriverProtocol::PreAttachedIdd => Ok(Vec::new()),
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
