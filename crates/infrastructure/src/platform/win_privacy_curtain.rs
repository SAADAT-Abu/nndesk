//! Windows 零闪烁防窥保护幕、30 次/秒防抢层限频、`MonitorPowerOff` 真断信号熄屏与物理 `Ctrl+Alt+P` 紧急退出模块。
//! `MonitorPowerOff` 优先用 `PrivacyTakeover` 虚拟屏 + CCD 关断物理屏信号；`Ctrl+Alt+P` 严格先确认物理屏点亮后再 `LockWorkStation()`。
//!
//! @author kongweiguang

#[cfg(windows)]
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
            SystemVirtualDisplayPort, VirtualDisplayOwnerKind, device_name_from_token,
            virtual_display_state_path,
        },
        virtual_display_state::VirtualDisplayRuntimeState,
        win_idd_driver::{MAX_EXTENDED_VIRTUAL_DISPLAYS, VirtualDisplayMountMode},
    },
};

/// 隐私防窥屏保幕居中显示的主提示文案。
pub const PRIVACY_CURTAIN_NOTICE_TEXT: &str = "隐私防窥模式已开启 · 屏幕已被远程安全保护";

/// 隐私防窥屏保幕副标题：告知被控端现场用户紧急解除并安全锁屏的物理组合键。
pub const PRIVACY_EMERGENCY_EXIT_HINT_TEXT: &str =
    "本机物理键盘按 Ctrl + Alt + P 可紧急退出防窥并立即锁定屏幕";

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
            let lock_res = lock_workstation();
            teardown_curtain();
            lock_res?;
            Ok(EmergencyPrivacyExitOutcome {
                physical_display_confirmed_online: true,
                workstation_locked: true,
            })
        }
        Ok(false) => {
            teardown_curtain();
            Err(InfraError::VirtualDisplay {
                reason: "紧急退出时物理屏未确认点亮，已中止 LockWorkStation 防黑屏".to_owned(),
            })
        }
        Err(err) => {
            teardown_curtain();
            Err(err)
        }
    }
}

/// 物理紧急退出发生时的回调类型。
pub type EmergencyPrivacyExitCallback = Arc<dyn Fn() + Send + Sync + 'static>;

static EMERGENCY_CALLBACK: OnceLock<Mutex<Option<EmergencyPrivacyExitCallback>>> = OnceLock::new();
static PRIVACY_VDD_PORT: OnceLock<Mutex<Option<Arc<SystemVirtualDisplayPort>>>> = OnceLock::new();
#[cfg(windows)]
static PRIVACY_TAKEOVER_ACTIVE: AtomicBool = AtomicBool::new(false);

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

/// `MonitorPowerOff` 优先通过 `PrivacyTakeover` 真断信号熄屏（不调全局藏光标），无驱动/非提权时平滑回退看门狗保护下的物理光标隐藏。
#[cfg(windows)]
pub(crate) fn apply_true_power_off_or_cursor_fallback(target: PrivacyScreenMode) {
    use crate::platform::{
        state_watchdog::{
            WatchdogGuardReason, arm_global_state_watchdog, disarm_global_state_watchdog,
        },
        virtual_display_win::{capture_host_topology_snapshot, has_usable_windows_virtual_display},
        win_privacy_curtain_wnd::set_windows_system_cursor_hidden,
    };

    if target == PrivacyScreenMode::MonitorPowerOff && has_usable_windows_virtual_display() {
        if PRIVACY_TAKEOVER_ACTIVE.load(Ordering::Acquire) {
            return;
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
        let _ = arm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff);
        if resolve_privacy_virtual_display_port()
            .acquire_privacy_takeover(w, h, hz)
            .is_ok()
        {
            PRIVACY_TAKEOVER_ACTIVE.store(true, Ordering::Release);
            let _ = set_windows_system_cursor_hidden(false);
            let _ = disarm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden);
            return;
        }
        let _ = disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff);
    } else if PRIVACY_TAKEOVER_ACTIVE.swap(false, Ordering::AcqRel) {
        let _ = resolve_privacy_virtual_display_port().release_privacy_takeover();
        let _ = disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff);
    }

    let _ = arm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden);
    if !set_windows_system_cursor_hidden(true) {
        let _ = disarm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden);
    }
}

/// 幂等释放防窥真熄屏接管虚拟屏并恢复物理光标与看门狗标记。
#[cfg(windows)]
pub(crate) fn release_true_power_off_and_cursor() {
    use crate::platform::{
        state_watchdog::{WatchdogGuardReason, disarm_global_state_watchdog},
        win_privacy_curtain_wnd::set_windows_system_cursor_hidden,
    };
    if PRIVACY_TAKEOVER_ACTIVE.swap(false, Ordering::AcqRel) {
        let _ = resolve_privacy_virtual_display_port().release_privacy_takeover();
    }
    let _ = disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff);
    let _ = set_windows_system_cursor_hidden(false);
    let _ = disarm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden);
}

/// 同步释放 `PrivacyTakeover` 真熄屏并有界等待确认物理显示器已重新点亮在线（最长 3 秒）。
#[cfg(windows)]
pub(crate) fn relight_and_confirm_physical_display_online() -> Result<bool, InfraError> {
    use crate::platform::{
        virtual_display_ccd_restore::restore_windows_ccd_with_three_tier_fallback,
        virtual_display_win::capture_host_topology_snapshot,
    };

    let was_takeover = PRIVACY_TAKEOVER_ACTIVE.swap(false, Ordering::AcqRel);
    if was_takeover {
        if resolve_privacy_virtual_display_port()
            .release_privacy_takeover()
            .is_err()
        {
            let _ = restore_windows_ccd_with_three_tier_fallback(None, &[]);
        }
    } else if capture_host_topology_snapshot()
        .map(|s| s.active_physical_count() > 0)
        .unwrap_or(true)
    {
        return Ok(true);
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut retried_three_tier = false;
    loop {
        if let Ok(snap) = capture_host_topology_snapshot()
            && snap.active_physical_count() > 0
        {
            return Ok(true);
        }
        if !retried_three_tier {
            retried_three_tier = true;
            let _ = restore_windows_ccd_with_three_tier_fallback(None, &[]);
        }
        if Instant::now() >= deadline {
            return Ok(false);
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
            reason: "当前非 Windows 平台".to_owned(),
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

/// 为 `SystemVirtualDisplayPort` 编排 `MonitorPowerOff` 防窥真熄屏接管（保留用户自建扩展虚拟屏与无头屏）。
pub(crate) fn acquire_privacy_takeover_on_port(
    port: &SystemVirtualDisplayPort,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<VirtualDisplayHandle, AppError> {
    port.merge_persisted()?;
    {
        let mut g = port.lock_state()?;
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
            g.privacy_takeover_refs = g.privacy_takeover_refs.saturating_add(1);
            return Ok(h);
        }
    }
    let live_snap = port.backend().capture_topology_snapshot()?;
    let live_ccd = port.backend().capture_ccd_topology_snapshot()?;
    let (free_slot, first_existing, preserved) = {
        let mut g = port.lock_state()?;
        g.baseline_snapshot.get_or_insert(live_snap);
        if g.baseline_ccd_snapshot.is_none() {
            g.baseline_ccd_snapshot = live_ccd;
        }
        let free = (0..(MAX_EXTENDED_VIRTUAL_DISPLAYS as u8))
            .rev()
            .find(|&c| !g.is_slot_occupied(c));
        (
            free,
            g.active_handles.first().cloned(),
            g.collect_non_privacy_virtual_devices(),
        )
    };
    let dev_of = |h: &VirtualDisplayHandle| {
        device_name_from_token(&h.token)
            .unwrap_or(&h.token)
            .to_owned()
    };
    let handle = if let Some(slot) = free_slot {
        let mut spec = VirtualDisplaySpec::extend(slot, width, height, refresh_hz);
        spec.make_primary = true;
        let attached = port.attach_slot_with_owner(
            slot,
            spec,
            VirtualDisplayMountMode::Extended,
            VirtualDisplayOwnerKind::PrivacyTakeover,
        )?;
        if let Err(err) = port.backend().blank_physical_displays_for_privacy(
            &dev_of(&attached),
            width,
            &preserved,
        ) {
            let _ = nndesk_application::ports::media::VirtualDisplayPort::restore_physical_topology(
                port, &attached,
            );
            return Err(AppError::from(err));
        }
        attached
    } else if let Some(reused) = first_existing {
        let vdev = dev_of(&reused);
        let others: Vec<String> = preserved
            .into_iter()
            .filter(|d| !d.eq_ignore_ascii_case(&vdev))
            .collect();
        port.backend()
            .blank_physical_displays_for_privacy(&vdev, width, &others)?;
        port.lock_state()?.privacy_reused_slot =
            Some(VirtualDisplayRuntimeState::effective_slot(&reused));
        reused
    } else {
        return Err(AppError::InvalidState(
            "无可用虚拟屏槽位用于防窥接管".to_owned(),
        ));
    };
    port.lock_state()?.privacy_takeover_refs = 1;
    port.sync_persisted()?;
    Ok(handle)
}

/// 为 `SystemVirtualDisplayPort` 编排退出 `MonitorPowerOff` 真熄屏（先点亮物理屏保留用户扩展屏，再仅拆防窥专属槽位）。
pub(crate) fn release_privacy_takeover_on_port(
    port: &SystemVirtualDisplayPort,
) -> Result<(), AppError> {
    port.merge_persisted()?;
    let (dedicated, was_reused, baseline, ccd_base, preserved) = {
        let mut g = port.lock_state()?;
        let ded = g.find_handle_by_owner(VirtualDisplayOwnerKind::PrivacyTakeover);
        if g.privacy_takeover_refs == 0 && ded.is_none() && g.privacy_reused_slot.is_none() {
            return Ok(());
        }
        g.privacy_takeover_refs = g.privacy_takeover_refs.saturating_sub(1);
        if g.privacy_takeover_refs > 0 {
            return Ok(());
        }
        (
            ded,
            g.privacy_reused_slot.take().is_some(),
            g.baseline_snapshot.clone(),
            g.baseline_ccd_snapshot.clone(),
            g.collect_non_privacy_virtual_devices(),
        )
    };
    if (dedicated.is_some() || was_reused)
        && let Some(ref snap) = baseline
    {
        port.backend()
            .restore_topology_preserving_virtuals(snap, ccd_base.as_ref(), &preserved)?;
    }
    if let Some(ref handle) = dedicated {
        port.backend().destroy_virtual_display(handle)?;
        let slot = VirtualDisplayRuntimeState::effective_slot(handle);
        port.lock_state()?.remove_slot_records(handle, slot);
    }
    port.sync_persisted()?;
    Ok(())
}
