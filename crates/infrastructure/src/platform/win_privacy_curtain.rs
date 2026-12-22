//! Windows 零闪烁防窥保护幕、30 次/秒防抢层限频、`MonitorPowerOff` 真断信号熄屏与物理 `Ctrl+Alt+P` 紧急退出模块。
//! `MonitorPowerOff` 优先用 `PrivacyTakeover` 虚拟屏 + CCD 关断物理屏信号；`Ctrl+Alt+P` 严格先确认物理屏点亮后再 `LockWorkStation()`。
//!
//! @author kongweiguang

use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplaySpec},
};
use nndesk_domain::PrivacyScreenMode;

use crate::{
    error::InfraError,
    paths::DataDirLayout,
    platform::{
        virtual_display::{
            DisplayTopologySnapshot, SystemVirtualDisplayPort, VirtualDisplayOwnerKind,
            device_name_from_token, virtual_display_state_path,
        },
        virtual_display_state::{
            VirtualDisplayRuntimeState, is_virtual_topology_entry, recovered_index_unconfirmed,
            recovery_error, unconfirmed_recovered_index_error, verify_idd_recovery,
        },
        win_idd_driver::{MAX_EXTENDED_VIRTUAL_DISPLAYS, VirtualDisplayMountMode},
    },
};

/// 隐私防窥屏保幕居中显示的主提示文案。
pub const PRIVACY_CURTAIN_NOTICE_TEXT: &str =
    "Privacy mode is on · the screen is under remote security protection";

/// 隐私防窥屏保幕副标题：告知被控端现场用户紧急解除并安全锁屏的物理组合键。
pub const PRIVACY_EMERGENCY_EXIT_HINT_TEXT: &str = "Press Ctrl + Alt + P on this computer's physical keyboard to exit privacy mode and lock the screen immediately";

/// Win32 `KBDLLHOOKSTRUCT::flags` 中标识合成输入（`SendInput` / `keybd_event`）的标志位。
pub const LLKHF_INJECTED_FLAG: u32 = 0x0000_0010;

/// `SetWinEventHook` 抢层防护每秒最大重夺 `HWND_TOPMOST` 次数上限。
pub const MAX_TOPMOST_RAISES_PER_SECOND: u32 = 30;

/// Win32 键盘虚拟键码常量。
pub const VK_P_CODE: u32 = 0x50;
pub const VK_CONTROL_CODE: u32 = 0x11;
pub const VK_LCONTROL_CODE: u32 = 0xA2;
pub const VK_RCONTROL_CODE: u32 = 0xA3;
pub const VK_MENU_CODE: u32 = 0x12;
pub const VK_LMENU_CODE: u32 = 0xA4;
pub const VK_RMENU_CODE: u32 = 0xA5;

/// 纯逻辑物理键盘 `Ctrl+Alt+P` 检测状态机：严格过滤 `LLKHF_INJECTED` 远端合成按键。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PhysicalEmergencyHotkeyTracker {
    ctrl_down: bool,
    alt_down: bool,
    armed_latch: bool,
}

impl PhysicalEmergencyHotkeyTracker {
    /// 构造初始空闲的物理紧急退出热键状态机。
    pub const fn new() -> Self {
        Self {
            ctrl_down: false,
            alt_down: false,
            armed_latch: false,
        }
    }

    /// 输入一次低级键盘事件 `(vk_code, is_key_down, flags)`，若刚达成物理 `Ctrl+Alt+P` 按下边沿则返回 `true`。
    pub fn on_key_event(&mut self, vk_code: u32, is_key_down: bool, flags: u32) -> bool {
        if (flags & LLKHF_INJECTED_FLAG) != 0 {
            return false;
        }
        match vk_code {
            VK_CONTROL_CODE | VK_LCONTROL_CODE | VK_RCONTROL_CODE => {
                self.ctrl_down = is_key_down;
                self.armed_latch &= is_key_down;
                false
            }
            VK_MENU_CODE | VK_LMENU_CODE | VK_RMENU_CODE => {
                self.alt_down = is_key_down;
                self.armed_latch &= is_key_down;
                false
            }
            VK_P_CODE if is_key_down && self.ctrl_down && self.alt_down && !self.armed_latch => {
                self.armed_latch = true;
                true
            }
            VK_P_CODE => {
                self.armed_latch &= is_key_down;
                false
            }
            _ => false,
        }
    }

    /// 重置内部修饰键状态。
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

/// 防窥幕布 `HWND_TOPMOST` 抢层防护限频器：1 秒滑动窗口内最多允许 30 次即时重夺置顶。
#[derive(Clone, Debug, Default)]
pub struct TopmostRaiseLimiter {
    window_start: Option<Instant>,
    count_in_window: u32,
}

impl TopmostRaiseLimiter {
    /// 构造初始未限频的置顶限频器。
    pub const fn new() -> Self {
        Self {
            window_start: None,
            count_in_window: 0,
        }
    }

    /// 记录一次外部置顶窗口抢层事件并判定本次是否允许立即抬升。
    pub fn allow_raise(&mut self, now: Instant) -> bool {
        let within_sec = self
            .window_start
            .is_some_and(|start| now.saturating_duration_since(start) < Duration::from_secs(1));
        if !within_sec {
            self.window_start = Some(now);
            self.count_in_window = 0;
        }
        if self.count_in_window < MAX_TOPMOST_RAISES_PER_SECOND {
            self.count_in_window += 1;
            true
        } else {
            false
        }
    }

    /// 重置限频计数窗口。
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

/// 物理 `Ctrl+Alt+P` 本地紧急退出的执行结果回执。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EmergencyPrivacyExitOutcome {
    pub physical_display_confirmed_online: bool,
    pub workstation_locked: bool,
}

/// 执行物理 `Ctrl+Alt+P` 本地紧急退出的严格因果顺序状态机：
/// 1. 解除输入锁；2. 同步恢复并确认物理屏点亮成功；3. 恢复系统光标；4. `LockWorkStation()`；5. 撤除黑幕。
pub fn execute_emergency_privacy_exit_sequence(
    mut unblock_input: impl FnMut(),
    mut relight_and_confirm_physical: impl FnMut() -> Result<bool, InfraError>,
    mut restore_cursor: impl FnMut(),
    mut lock_workstation: impl FnMut() -> Result<(), InfraError>,
    mut teardown_curtain: impl FnMut(),
) -> Result<EmergencyPrivacyExitOutcome, InfraError> {
    unblock_input();
    let relight_res = relight_and_confirm_physical();
    restore_cursor();

    match relight_res {
        Ok(true) => {
            lock_workstation()?;
            teardown_curtain();
            Ok(EmergencyPrivacyExitOutcome {
                physical_display_confirmed_online: true,
                workstation_locked: true,
            })
        }
        Ok(false) => Err(InfraError::VirtualDisplay {
            reason: "The physical display was not confirmed as lit during the emergency exit; LockWorkStation was aborted and restore responsibility kept".to_owned(),
        }),
        Err(err) => Err(err),
    }
}

/// 物理紧急退出发生时的回调类型。
pub type EmergencyPrivacyExitCallback = Arc<dyn Fn() + Send + Sync + 'static>;

static EMERGENCY_CALLBACK: OnceLock<Mutex<Option<EmergencyPrivacyExitCallback>>> = OnceLock::new();
static PRIVACY_VDD_PORT: OnceLock<Mutex<Option<Arc<SystemVirtualDisplayPort>>>> = OnceLock::new();
#[cfg(windows)]
static PRIVACY_TAKEOVER_ACTIVE: AtomicBool = AtomicBool::new(false);
/// 独立于用户态接管句柄的持久标记：接管已释放但尚未经实时拓扑确认物理屏在线。
#[cfg(windows)]
static PHYSICAL_DISPLAY_RELEASE_PENDING: AtomicBool = AtomicBool::new(false);

/// 返回真熄屏虚拟屏接管当前是否仍登记为活跃（含部分失败待恢复）。
#[cfg(windows)]
pub(crate) fn is_privacy_takeover_active() -> bool {
    PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire)
}

/// 注册或替换物理 `Ctrl+Alt+P` 紧急退出后的上层同步回调。
pub fn register_privacy_emergency_exit_callback(cb: Option<EmergencyPrivacyExitCallback>) {
    if let Ok(mut guard) = EMERGENCY_CALLBACK.get_or_init(|| Mutex::new(None)).lock() {
        *guard = cb;
    }
}

/// 绑定共享的 `SystemVirtualDisplayPort` 实例供 `MonitorPowerOff` 真熄屏协同管理槽位所有权。
pub fn bind_privacy_virtual_display_port(port: Option<Arc<SystemVirtualDisplayPort>>) {
    if let Ok(mut guard) = PRIVACY_VDD_PORT.get_or_init(|| Mutex::new(None)).lock() {
        *guard = port;
    }
}

/// 获取或按默认数据目录懒初始化供防窥真熄屏共享的 `SystemVirtualDisplayPort`。
pub(crate) fn resolve_privacy_virtual_display_port() -> Arc<SystemVirtualDisplayPort> {
    let slot = PRIVACY_VDD_PORT.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        if let Some(ref existing) = *guard {
            return Arc::clone(existing);
        }
        let created = match DataDirLayout::resolve_default() {
            Ok(layout) => Arc::new(SystemVirtualDisplayPort::with_state_file(
                virtual_display_state_path(layout.root()),
            )),
            Err(_) => Arc::new(SystemVirtualDisplayPort::new()),
        };
        *guard = Some(Arc::clone(&created));
        return created;
    }
    Arc::new(SystemVirtualDisplayPort::new())
}

/// 读取当前已注册的物理 `Ctrl+Alt+P` 紧急退出上层回调副本。
#[cfg(windows)]
pub(crate) fn current_emergency_callback() -> Option<EmergencyPrivacyExitCallback> {
    EMERGENCY_CALLBACK
        .get()
        .and_then(|s| s.lock().ok().and_then(|g| g.clone()))
}

/// 仅当底层释放动作成功后才清除防窥接管标志；失败时保留 `true` 供下一次 `Off` 重试。
///
/// 设计原因：若提前清旗标，后续 `Off` 会误判为未接管而跳过释放，导致虚拟屏与物理熄屏状态
/// 永久残留；抽取为纯状态转移便于外置测试确定性覆盖失败保留与重试成功路径。
pub fn release_takeover_with(
    takeover_active: &AtomicBool,
    release: impl FnOnce() -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    if !takeover_active.load(Ordering::Acquire) {
        return Ok(());
    }
    release()?;
    takeover_active.store(false, Ordering::Release);
    Ok(())
}

/// Windows 物理屏恢复确认结果：未确认在线绝不允许解除 CCD 看门狗或宣称已恢复。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PhysicalDisplayRecovery {
    /// 已从实时拓扑确认至少一块物理显示器在线。
    ConfirmedOnline,
    /// 尚未确认（拓扑读取失败或返回零物理屏），必须保持待确认并继续重试。
    PendingConfirmation(String),
    /// 明确恢复动作失败，仍保持待恢复责任。
    Failed(String),
}

impl PhysicalDisplayRecovery {
    /// 只有确认在线才允许视为安全恢复。
    pub const fn is_confirmed(&self) -> bool {
        matches!(self, Self::ConfirmedOnline)
    }
}

/// 持久“接管已释放、物理屏待确认在线”状态的纯推进：只有真实拓扑确认在线才清除待确认标记。
pub fn advance_physical_display_release_state(
    release_pending: &mut bool,
    snapshot: Result<&DisplayTopologySnapshot, &str>,
) -> PhysicalDisplayRecovery {
    let recovery = classify_physical_display_recovery(snapshot);
    if recovery.is_confirmed() {
        *release_pending = false;
    }
    recovery
}

/// 只有物理屏确认在线且已无待确认释放记录时才允许解除 CCD watchdog。
pub const fn can_disarm_ccd_watchdog(
    release_pending: bool,
    recovery: &PhysicalDisplayRecovery,
) -> bool {
    !release_pending && recovery.is_confirmed()
}

/// 根据拓扑读取结果分类物理屏恢复状态，供真实执行器与确定性回归共用。
pub fn classify_physical_display_recovery(
    snapshot: Result<&DisplayTopologySnapshot, &str>,
) -> PhysicalDisplayRecovery {
    match snapshot {
        Ok(topology) if topology.active_physical_count() > 0 => {
            PhysicalDisplayRecovery::ConfirmedOnline
        }
        Ok(_) => PhysicalDisplayRecovery::PendingConfirmation(
            "The live topology has no active physical display yet".to_owned(),
        ),
        Err(reason) => PhysicalDisplayRecovery::PendingConfirmation(format!(
            "Failed to read the live display topology: {reason}"
        )),
    }
}

/// `MonitorPowerOff` 优先通过 `PrivacyTakeover` 真断信号熄屏，无驱动/非提权时回退黑幕并隐藏物理光标。
///
/// 返回本次真实生效模式（回退时明确返回 `BlackoutCurtain`）；离开真熄屏时若确认恢复失败则保留接管与看门狗。
#[cfg(windows)]
pub(crate) fn apply_true_power_off_or_cursor_fallback(
    target: PrivacyScreenMode,
) -> Result<PrivacyScreenMode, InfraError> {
    use crate::platform::{
        state_watchdog::{
            WatchdogGuardReason, arm_global_state_watchdog, disarm_global_state_watchdog,
        },
        virtual_display_win::{capture_host_topology_snapshot, has_usable_windows_virtual_display},
        win_privacy_curtain_wnd::set_windows_system_cursor_hidden,
    };

    if target == PrivacyScreenMode::Off {
        release_true_power_off_and_cursor()?;
        return Ok(PrivacyScreenMode::Off);
    }
    if target == PrivacyScreenMode::MonitorPowerOff && has_usable_windows_virtual_display() {
        if PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire) {
            return Ok(PrivacyScreenMode::MonitorPowerOff);
        }
        let (w, h, hz) = capture_host_topology_snapshot()
            .ok()
            .and_then(|s| {
                let valid = |e: &crate::platform::virtual_display::DisplayTopologyEntry| {
                    e.active && e.width >= 640 && e.height >= 480
                };
                s.entries
                    .iter()
                    .find(|e| e.primary && valid(e))
                    .or_else(|| s.entries.iter().find(|e| valid(e)))
                    .map(|p| (p.width, p.height, p.refresh_hz.clamp(30, 240)))
            })
            .unwrap_or((1920, 1080, 60));
        arm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff)?;
        let port = resolve_privacy_virtual_display_port();
        match port.acquire_privacy_takeover(w, h, hz) {
            Ok(_) => {
                PRIVACY_TAKEOVER_ACTIVE.store(true, Ordering::Release);
                if !set_windows_system_cursor_hidden(false) {
                    return Err(InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: "Restoring the physical cursor after enabling true screen-off failed; restore responsibility is kept waiting to retry".to_owned(),
                    });
                }
                disarm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden)?;
                return Ok(PrivacyScreenMode::MonitorPowerOff);
            }
            Err(err) => {
                let residue = port.privacy_takeover_residue().unwrap_or(true);
                if residue {
                    PRIVACY_TAKEOVER_ACTIVE.store(true, Ordering::Release);
                    return Err(InfraError::SystemControl {
                        action: "privacy_screen",
                        reason: format!(
                            "The privacy true screen-off takeover partly failed; restore responsibility was kept: {err}"
                        ),
                    });
                }
                disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff)?;
            }
        }
    } else if PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire)
        || PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire)
    {
        release_true_power_off_and_cursor()?;
    }

    arm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden)?;
    if !set_windows_system_cursor_hidden(true) {
        let reason = match disarm_global_state_watchdog(
            WatchdogGuardReason::WindowsSystemCursorHidden,
        ) {
            Ok(()) => "Hiding the system physical cursor failed; fell back to watchdog protection"
                .to_owned(),
            Err(err) => format!(
                "Hiding the system physical cursor failed, and releasing the watchdog protection failed: {err}"
            ),
        };
        return Err(InfraError::SystemControl {
            action: "privacy_screen",
            reason,
        });
    }
    Ok(PrivacyScreenMode::BlackoutCurtain)
}

/// 分项资源恢复结果：供统一生命周期账本逐项确认，绝不允许部分失败时整包误清。
#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct PrivacyReleaseReport {
    pub takeover_released: Result<(), InfraError>,
    pub physical_display: PhysicalDisplayRecovery,
    pub cursor_restored: Result<(), InfraError>,
    pub ccd_watchdog_disarmed: bool,
    pub cursor_watchdog_disarmed: bool,
}

#[cfg(windows)]
impl PrivacyReleaseReport {
    /// 聚合成单个调用结果，同时保留分项状态供账本确认。
    pub(crate) fn combined(&self) -> Result<(), InfraError> {
        let mut failures = Vec::new();
        if let Err(err) = &self.takeover_released {
            failures.push(err.to_string());
        }
        if !self.physical_display.is_confirmed() {
            match &self.physical_display {
                PhysicalDisplayRecovery::PendingConfirmation(reason)
                | PhysicalDisplayRecovery::Failed(reason) => failures.push(reason.clone()),
                PhysicalDisplayRecovery::ConfirmedOnline => {}
            }
        }
        if let Err(err) = &self.cursor_restored {
            failures.push(err.to_string());
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: failures.join("; "),
            })
        }
    }
}

/// 幂等释放防窥真熄屏接管与物理光标，并返回逐项可验证恢复结果。
///
/// 设计约束：只有确认解除成功的资源才允许清除对应看门狗；失败保留恢复句柄/会话供重试。
#[cfg(windows)]
pub(crate) fn release_true_power_off_and_cursor_detailed() -> PrivacyReleaseReport {
    use crate::platform::{
        state_watchdog::{WatchdogGuardReason, disarm_global_state_watchdog},
        win_privacy_curtain_wnd::set_windows_system_cursor_hidden,
    };
    let was_takeover_active = PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire);
    let was_release_pending = PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire);
    let takeover_failed = release_takeover_with(&PRIVACY_TAKEOVER_ACTIVE, || {
        resolve_privacy_virtual_display_port()
            .release_privacy_takeover()
            .map_err(|err| InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!("Releasing the privacy true screen-off takeover failed: {err}"),
            })
    });
    let (takeover_released, physical_display, ccd_watchdog_disarmed) = match takeover_failed {
        Ok(()) if !was_takeover_active && !was_release_pending => {
            match disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff) {
                Ok(()) => (Ok(()), PhysicalDisplayRecovery::ConfirmedOnline, true),
                Err(err) => (Err(err), PhysicalDisplayRecovery::ConfirmedOnline, false),
            }
        }
        Ok(()) => {
            // 只要本轮或历史轮次真正释放过接管，就必须先持久标记待确认再读真实拓扑：
            // 连续两轮释放成功但拓扑尚未确认时，第二轮也绝不允许直接撤 CCD watchdog。
            if was_takeover_active {
                PHYSICAL_DISPLAY_RELEASE_PENDING.store(true, Ordering::Release);
            }
            let recovery = confirm_physical_display_recovery_now();
            let pending = PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire);
            if can_disarm_ccd_watchdog(pending, &recovery) {
                match disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff) {
                    Ok(()) => (Ok(()), recovery, true),
                    Err(err) => (Err(err), recovery, false),
                }
            } else {
                (Ok(()), recovery, false)
            }
        }
        Err(err) => {
            let reason = format!(
                "Releasing the privacy true screen-off takeover failed, and the physical display could not be confirmed online: {err}"
            );
            (Err(err), PhysicalDisplayRecovery::Failed(reason), false)
        }
    };
    let cursor_restored = if set_windows_system_cursor_hidden(false) {
        match disarm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden) {
            Ok(()) => (Ok(()), true),
            Err(err) => (Err(err), false),
        }
    } else {
        (
            Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "Restoring the system physical cursor failed (the Magnification session and watchdog are kept waiting to retry)"
                    .to_owned(),
            }),
            false,
        )
    };
    PrivacyReleaseReport {
        takeover_released,
        physical_display,
        cursor_restored: cursor_restored.0,
        ccd_watchdog_disarmed,
        cursor_watchdog_disarmed: cursor_restored.1,
    }
}

/// 幂等释放防窥真熄屏接管虚拟屏并恢复物理光标与看门狗标记。
#[cfg(windows)]
pub(crate) fn release_true_power_off_and_cursor() -> Result<(), InfraError> {
    release_true_power_off_and_cursor_detailed().combined()
}

/// 读取实时拓扑并确认物理屏恢复状态；读取失败归为待确认，绝不误判在线。
#[cfg(windows)]
fn confirm_physical_display_recovery_now() -> PhysicalDisplayRecovery {
    let mut pending = PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire);
    let recovery = match crate::platform::virtual_display_win::capture_host_topology_snapshot() {
        Ok(snapshot) => advance_physical_display_release_state(&mut pending, Ok(&snapshot)),
        Err(err) => {
            let reason = err.to_string();
            advance_physical_display_release_state(&mut pending, Err(reason.as_str()))
        }
    };
    if !pending {
        PHYSICAL_DISPLAY_RELEASE_PENDING.store(false, Ordering::Release);
    }
    recovery
}

/// 同步释放 `PrivacyTakeover` 真熄屏并有界等待确认物理显示器已重新点亮在线（最长 3 秒）。
/// 只有确认在线才解除 `WindowsCcdDisplayOff` watchdog；零物理屏或读取失败一律保持待确认。
#[cfg(windows)]
pub(crate) fn relight_and_confirm_physical_display_online() -> PhysicalDisplayRecovery {
    use crate::platform::{
        state_watchdog::{WatchdogGuardReason, disarm_global_state_watchdog},
        virtual_display_ccd_restore::restore_windows_ccd_with_three_tier_fallback,
    };

    let was_takeover = PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire);
    let mut release_failure = None;
    if was_takeover {
        PHYSICAL_DISPLAY_RELEASE_PENDING.store(true, Ordering::Release);
        if let Err(err) = release_takeover_with(&PRIVACY_TAKEOVER_ACTIVE, || {
            resolve_privacy_virtual_display_port()
                .release_privacy_takeover()
                .map_err(|err| InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: format!("Releasing the privacy true screen-off takeover during the emergency exit failed: {err}"),
                })
        }) {
            release_failure = Some(err.to_string());
            let _ = restore_windows_ccd_with_three_tier_fallback(None, &[]);
        }
    } else if PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire) {
        PHYSICAL_DISPLAY_RELEASE_PENDING.store(true, Ordering::Release);
    }

    if let Some(reason) = release_failure {
        let _ = restore_windows_ccd_with_three_tier_fallback(None, &[]);
        return PhysicalDisplayRecovery::Failed(reason);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut retried_three_tier = !was_takeover;
    loop {
        let recovery = confirm_physical_display_recovery_now();
        let pending = PHYSICAL_DISPLAY_RELEASE_PENDING.load(Ordering::Acquire);
        if can_disarm_ccd_watchdog(pending, &recovery) {
            if let Err(err) =
                disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff)
            {
                return PhysicalDisplayRecovery::PendingConfirmation(format!(
                    "The physical display is online but releasing the CCD watchdog failed: {err}"
                ));
            }
            return PhysicalDisplayRecovery::ConfirmedOnline;
        }
        if !retried_three_tier {
            retried_three_tier = true;
            let _ = restore_windows_ccd_with_three_tier_fallback(None, &[]);
        }
        if Instant::now() >= deadline {
            return recovery;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 应用指定的 Windows 隐私防窥模式（`Off` / `BlackoutCurtain` / `MonitorPowerOff`）。
pub fn set_windows_privacy_mode(mode: PrivacyScreenMode) -> Result<(), InfraError> {
    #[cfg(windows)]
    return crate::platform::win_privacy_curtain_gui::set_mode(mode);
    #[cfg(not(windows))]
    {
        let _ = (mode, resolve_privacy_virtual_display_port);
        Err(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "This is not Windows".to_owned(),
        })
    }
}

/// 带显式安全命令票据的 Windows 隐私模式入口，票据随 GUI 队列传递并在 OS 副作用前复核。
pub fn set_windows_privacy_mode_with_ticket(
    mode: PrivacyScreenMode,
    ticket: &nndesk_application::SecurityCommandTicket,
) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        crate::platform::win_privacy_curtain_gui::set_mode_with_ticket(mode, ticket.clone())
    }
    #[cfg(not(windows))]
    {
        let _ = (mode, ticket);
        Err(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "This is not Windows".to_owned(),
        })
    }
}

/// 查询底层防窥幕布运行时当前实际生效的模式。
pub fn current_windows_privacy_mode() -> PrivacyScreenMode {
    #[cfg(windows)]
    return crate::platform::win_privacy_curtain_gui::active_mode();
    #[cfg(not(windows))]
    PrivacyScreenMode::Off
}

/// 主动关闭并回收隐私防窥后台 GUI 线程及任何防窥接管虚拟屏。
pub fn shutdown_windows_privacy_curtain() {
    #[cfg(windows)]
    crate::platform::win_privacy_curtain_gui::shutdown();
}

/// 按真实资源账本兜底清理 Windows 隐私屏与物理输入锁（忽略任何会话布尔标记）。
pub fn reconcile_windows_privacy_resources_for_exit() -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        let mut result =
            crate::platform::win_privacy_curtain_gui::reconcile_privacy_resources_for_exit();
        if let Err(err) = crate::platform::physical_input_lock::retry_global_physical_input_unlock()
            && result.is_ok()
        {
            result = Err(err);
        }
        result
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

/// 查询 Windows 隐私屏是否仍处于待恢复/失败状态。
pub fn windows_privacy_recovery_pending() -> bool {
    #[cfg(windows)]
    {
        crate::platform::win_privacy_curtain_gui::privacy_recovery_pending()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 与手动挂载共用操作锁直到熄屏完成。恢复中保留的引用只用于清理，不能证明物理屏仍处于熄屏状态。
pub(crate) fn acquire_privacy_takeover_on_port(
    port: &SystemVirtualDisplayPort,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<VirtualDisplayHandle, AppError> {
    let mount = port.lock_mount()?;
    port.merge_persisted()?;
    let (free_slot, first_existing, preserved) = {
        let mut g = port.lock_state()?;
        if g.privacy_recovery_pending {
            return Err(AppError::Conflict(
                "The displays are not fully restored yet. Retry restoring the displays first, then enable privacy mode".to_owned(),
            ));
        }
        let existing = g
            .find_handle_by_owner(VirtualDisplayOwnerKind::PrivacyTakeover)
            .or_else(|| {
                let rs = g.privacy_reused_slot?;
                g.active_handles
                    .iter()
                    .find(|x| VirtualDisplayRuntimeState::effective_slot(x) == rs)
                    .cloned()
            });
        if let Some(h) = existing {
            if g.privacy_takeover_refs == 0 {
                return Err(AppError::Conflict(
                    "The previous privacy takeover has not been cleaned up yet. Exit privacy mode first and try again".to_owned(),
                ));
            }
            g.privacy_takeover_refs = g.privacy_takeover_refs.saturating_add(1);
            return Ok(h);
        }
        // 新接管前清掉上一次失败留下的借用身份；它只用于 CCD 保留，不得继承到新屏上。
        g.privacy_reused_slot = None;
        g.privacy_reused_devices.clear();
        let free = (0..(MAX_EXTENDED_VIRTUAL_DISPLAYS as u8))
            .rev()
            .find(|&c| !g.is_slot_occupied(c));
        (
            free,
            g.active_handles.first().cloned(),
            // 冷启动只有 IDD 记录、尚无句柄的屏幕也必须写进保留名单，否则熄屏会把它们一并拆掉。
            g.claimed_devices(None),
        )
    };
    let dev_of = |h: &VirtualDisplayHandle| {
        device_name_from_token(&h.token)
            .unwrap_or(&h.token)
            .to_owned()
    };
    let authoritative = port.privacy_topology_is_authoritative();
    // 有空槽时先在挂新屏前核验历史保留名单：旧 IDD 名称可能已被物理屏复用，
    // 这类冲突必须先拒绝，避免先挂后拆，更不能把物理屏写进保留名单。
    // 预检结果只用于提前拒绝；最终保留名单必须由挂载后的最新快照重新过滤，
    // 这样预检后新上线的合法虚拟屏仍能被保留。
    if free_slot.is_some() && !preserved.is_empty() {
        let live = port.backend().capture_topology_snapshot()?;
        verify_privacy_preserved(&live, &preserved, authoritative)?;
    }
    let (handle, preserved) = if let Some(slot) = free_slot {
        let mut spec = VirtualDisplaySpec::extend(slot, width, height, refresh_hz);
        spec.make_primary = true;
        let attached = port.attach_slot_with_owner_locked(
            &mount,
            slot,
            spec,
            VirtualDisplayMountMode::Extended,
            VirtualDisplayOwnerKind::PrivacyTakeover,
        )?;
        // 新屏到达后必须用同一份最新快照重验目标与全部保留名；快照失败或目标无法确认时
        // 保留登记供显式恢复，绝不因一次读取失败把句柄静默留成“上次接管未清理”。
        let live = match port.backend().capture_topology_snapshot() {
            Ok(live) => live,
            Err(error) => {
                mark_privacy_recovery_pending(port);
                return Err(privacy_pending_error(error.into()));
            }
        };
        if let Err(error) = verify_privacy_target(&live, &dev_of(&attached), !authoritative) {
            mark_privacy_recovery_pending(port);
            return Err(privacy_pending_error(error));
        }
        match verify_privacy_preserved(&live, &preserved, authoritative) {
            Ok(filtered) => (attached, filtered),
            Err(error) => {
                // 保留名单冲突时只有 Mtt 归属可确认才允许定向撤销；否则保留记录并提示显式恢复，
                // 禁止借机重放基线或跳过归属核验去误拆未登记屏。
                let records = port.lock_state()?.active_idd_slots.clone();
                let ownership_confirmed = port
                    .backend()
                    .observe_idd_slots(&records, &live)
                    .unwrap_or(false);
                if !ownership_confirmed {
                    mark_privacy_recovery_pending(port);
                    return Err(privacy_pending_error(error));
                }
                if let Err(rollback) = rollback_privacy_attach(port, &attached) {
                    mark_privacy_recovery_pending(port);
                    return Err(privacy_pending_error(AppError::Internal(format!(
                        "{error}, the privacy rollback failed: {rollback}"
                    ))));
                }
                return Err(error);
            }
        }
    } else if let Some(reused) = first_existing {
        let live_snap = port.backend().capture_topology_snapshot()?;
        let live_ccd = port.backend().capture_ccd_topology_snapshot()?;
        // 借用屏路径用同一份最新快照重验保留名与目标；未写基线/未占用槽位，失败即无副作用。
        let preserved = verify_privacy_preserved(&live_snap, &preserved, authoritative)?;
        verify_privacy_target(&live_snap, &dev_of(&reused), false)?;
        {
            let mut state = port.lock_state()?;
            state.baseline_snapshot.get_or_insert(live_snap);
            if state.baseline_ccd_snapshot.is_none() {
                state.baseline_ccd_snapshot = live_ccd;
            }
        }
        let vdev = dev_of(&reused);
        let others: Vec<String> = preserved
            .into_iter()
            .filter(|d| !d.eq_ignore_ascii_case(&vdev))
            .collect();
        port.sync_persisted()?;
        {
            let mut state = port.lock_state()?;
            state.privacy_reused_slot = Some(VirtualDisplayRuntimeState::effective_slot(&reused));
            state.privacy_reused_devices = vec![vdev];
        }
        (reused, others)
    } else {
        return Err(AppError::InvalidState(
            "No usable virtual display slot for the privacy takeover".to_owned(),
        ));
    };
    if let Err(error) =
        port.backend()
            .blank_physical_displays_for_privacy(&dev_of(&handle), width, &preserved)
    {
        if let Err(rollback) = release_privacy_locked(port, &mount) {
            mark_privacy_recovery_pending(port);
            return Err(AppError::Internal(format!(
                "{error}, the privacy rollback failed: {rollback}"
            )));
        }
        return Err(error.into());
    }
    port.lock_state()?.privacy_takeover_refs = 1;
    Ok(handle)
}

/// 标记防窥接管存在未确认恢复残留，阻止静默开启新接管。
fn mark_privacy_recovery_pending(port: &SystemVirtualDisplayPort) {
    if let Ok(mut state) = port.lock_state() {
        state.privacy_recovery_pending = true;
    }
    let _ = port.sync_persisted();
}

/// 核验失败但已保留待恢复屏时的统一错误：告诉用户下一步，而不是留下难以解释的“上次接管未清理”。
fn privacy_pending_error(error: AppError) -> AppError {
    AppError::InvalidState(format!(
        "{error}; the privacy takeover did not finish and the pending virtual display was kept. Exit privacy mode or run “Restore physical displays” first, then retry"
    ))
}

/// 按实时拓扑核验保留名单并返回可交给 CCD 的名单：在线同名项必须唯一且是虚拟屏；
/// 权威后端会丢弃已不存在的旧屏名，物理屏复用或歧义一律拒绝；轻量后端保留未枚举的旧名兼容。
fn verify_privacy_preserved(
    live: &DisplayTopologySnapshot,
    preserved: &[String],
    authoritative: bool,
) -> Result<Vec<String>, AppError> {
    let mut confirmed = Vec::new();
    for device in preserved {
        let mut entries = live
            .entries
            .iter()
            .filter(|entry| entry.device_name.eq_ignore_ascii_case(device));
        match (entries.next(), entries.next()) {
            (None, None) => {
                if !authoritative {
                    confirmed.push(device.clone());
                }
            }
            (Some(entry), None) if is_virtual_topology_entry(entry) => {
                // 离线虚拟屏不进入 CCD 保留名单；未激活的路径保留也无意义。
                if entry.active && entry.width > 0 && entry.height > 0 {
                    confirmed.push(device.clone());
                }
            }
            _ => {
                return Err(AppError::Conflict(format!(
                    "The restore record of display device {device} conflicts with the live topology (it may have been reused by a physical display); this privacy request was cancelled"
                )));
            }
        }
    }
    Ok(confirmed)
}

/// 核验接管目标：实时拓扑里一旦出现同名条目就必须唯一、在线且是虚拟屏；
/// `allow_unlisted` 只允许不枚举虚拟屏的轻量后端暂时缺失，真实平台后端必须能确认目标。
fn verify_privacy_target(
    live: &DisplayTopologySnapshot,
    target: &str,
    allow_unlisted: bool,
) -> Result<(), AppError> {
    let mut targets = live
        .entries
        .iter()
        .filter(|entry| entry.device_name.eq_ignore_ascii_case(target));
    match (targets.next(), targets.next()) {
        (Some(entry), None)
            if is_virtual_topology_entry(entry)
                && entry.active
                && entry.width > 0
                && entry.height > 0 =>
        {
            Ok(())
        }
        (None, None) if allow_unlisted => Ok(()),
        _ => Err(AppError::Conflict(format!(
            "Cannot confirm the privacy virtual display {target} in the live topology; this privacy request was cancelled and the original state kept"
        ))),
    }
}

/// 定向撤销本次刚挂载的专属屏：只拆自己的绑定并清理记录，禁止重放基线；
/// 拆屏失败时保留记录，由上层包装成可恢复错误供用户显式处理。
fn rollback_privacy_attach(
    port: &SystemVirtualDisplayPort,
    handle: &VirtualDisplayHandle,
) -> Result<(), AppError> {
    let slot = VirtualDisplayRuntimeState::effective_slot(handle);
    port.backend()
        .destroy_virtual_display(handle)
        .map_err(|error| {
            AppError::Internal(format!("Removing the privacy display failed: {error}"))
        })?;
    let mut state = port.lock_state()?;
    state.remove_slot_records(handle, slot);
    state.privacy_takeover_refs = 0;
    state.privacy_reused_slot = None;
    state.privacy_reused_devices.clear();
    drop(state);
    port.sync_persisted()?;
    Ok(())
}

/// 等待在途熄屏完成再消费引用，避免提前释放导致最后一次成功申请无人回收。
pub(crate) fn release_privacy_takeover_on_port(
    port: &SystemVirtualDisplayPort,
) -> Result<(), AppError> {
    let mount = port.lock_mount()?;
    port.merge_persisted()?;
    release_privacy_locked(port, &mount)
}

/// 仅末个引用触发恢复，先在状态锁外复核名单，避免发现冲突前已消耗引用或分离显示路径。
fn release_privacy_locked(
    port: &SystemVirtualDisplayPort,
    _mount: &std::sync::MutexGuard<'_, ()>,
) -> Result<(), AppError> {
    let (dedicated, was_reused, baseline, ccd_base, mut preserved, records, recovered, conflict) = {
        let mut g = port.lock_state()?;
        let ded = g.find_handle_by_owner(VirtualDisplayOwnerKind::PrivacyTakeover);
        if g.privacy_takeover_refs == 0 && ded.is_none() && g.privacy_reused_slot.is_none() {
            // 无接管句柄/借用屏时，仅确认无残留后清除历史失败标记，避免空转死锁后续开启。
            if g.privacy_recovery_pending {
                g.privacy_recovery_pending = false;
                drop(g);
                port.sync_persisted()?;
            }
            return Ok(());
        }
        if g.privacy_takeover_refs > 1 {
            g.privacy_takeover_refs -= 1;
            return Ok(());
        }
        let slot = ded.as_ref().map(VirtualDisplayRuntimeState::effective_slot);
        (
            ded.clone(),
            g.privacy_reused_slot.is_some(),
            g.baseline_snapshot.clone(),
            g.baseline_ccd_snapshot.clone(),
            g.claimed_devices(slot),
            g.active_idd_slots.clone(),
            ded.as_ref()
                .and_then(|handle| g.recovered_idd_record(handle)),
            g.conflicting_slot_device(),
        )
    };
    // 句柄与恢复记录对不上时，先拆分句柄会拆错设备、再删记录会删错槽位，必须在任何破坏性操作前拒绝。
    if let Some(slot) = conflict {
        let error = AppError::InvalidState(format!(
            "The device record of virtual display slot {slot} conflicts; the operation was stopped and the restore record kept. Refresh the display list and try again"
        ));
        return Err(recovery_error(port, error, None));
    }
    // 恢复的防窥 Parsec/Amyuni 屏同样无法确认旧索引；退出防窥属明确恢复，允许保底点亮后拒绝。
    if let Some(record) = &recovered
        && recovered_index_unconfirmed(record)
    {
        return Err(recovery_error(
            port,
            unconfirmed_recovered_index_error(&record.device_name),
            None,
        ));
    }
    verify_idd_recovery(port, &records)?;
    // 借用屏退出时，记录可能已随外部删除而不存在；此时只保留借用屏会让真实 Windows 的精确
    // CCD 恢复过滤掉其余仍在线的虚拟屏。这里把实时在线虚拟屏（含未登记设备）并入 CCD 保留名单，
    // 只用于本次恢复，不写入磁盘归属、不获得拔屏权限。快照失败则拒绝退出并保留状态供重试，
    // 绝不用不完整名单冒险分离未知屏。
    if was_reused {
        let live = port
            .backend()
            .capture_topology_snapshot()
            .map_err(|error| {
                AppError::InvalidState(format!(
                    "Cannot read the live display topology; privacy mode did not exit and the pending restore state was kept. Try again: {error}"
                ))
            })?;
        for entry in &live.entries {
            if entry.active
                && !entry.device_name.is_empty()
                && is_virtual_topology_entry(entry)
                && !preserved
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&entry.device_name))
            {
                preserved.push(entry.device_name.clone());
            }
        }
    }
    // 在产生破坏性恢复副作用前先登记待恢复责任，任一步失败都保留重试入口与看门狗。
    {
        let mut state = port.lock_state()?;
        state.privacy_takeover_refs = 0;
        state.privacy_recovery_pending = true;
    }
    if (dedicated.is_some() || was_reused)
        && let Some(ref snap) = baseline
    {
        port.backend()
            .restore_topology_preserving_virtuals(snap, ccd_base.as_ref(), &preserved)?;
    }
    if let Some(ref handle) = dedicated {
        port.backend().destroy_virtual_display(handle)?;
        if let Some(record) = recovered {
            port.backend().release_protected_idd_slot(&record)?;
        }
        let slot = VirtualDisplayRuntimeState::effective_slot(handle);
        port.lock_state()?.remove_slot_records(handle, slot);
    }
    {
        let mut state = port.lock_state()?;
        state.privacy_reused_slot = None;
        state.privacy_reused_devices.clear();
        state.privacy_recovery_pending = false;
        // 借用屏可能已随恢复文件被撤销；无任何句柄/记录时连同基线一起收尾，
        // 避免留下只有基线的毒丸文件，也绝不再把旧记录写回。
        state.clear_all_if_drained();
    }
    port.sync_persisted()?;
    Ok(())
}
