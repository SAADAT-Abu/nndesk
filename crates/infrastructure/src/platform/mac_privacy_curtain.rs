//! macOS 两阶段零泄密防窥幕布（先排除 `CGWindowID` 后置 `alpha = 1`）、`SetsCursorInBackground` 物理藏光标、
//! `⌃⌥P` 本地紧急退出与 `CGSetDisplayTransferByTable` 全黑 Gamma 真熄屏安全封装。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::ffi::c_void;
use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use nndesk_domain::PrivacyScreenMode;

use crate::error::InfraError;
pub use crate::platform::privacy_lifecycle::{
    DisplayCoverageBounds, LayoutSyncFailureAction, MAC_PRIVACY_LAYOUT_RESYNC_MAX_ATTEMPTS,
    MacLayoutResyncStateMachine, current_screens_covered_by, decide_layout_sync_failure_action,
};
#[cfg(target_os = "macos")]
use crate::platform::{
    mac_virtual_display::MAC_VIRTUAL_DISPLAY_VENDOR_ID,
    privacy_curtain_artwork::{BRAND_ICON_PNG, CURTAIN_ARTWORK_PNG},
    state_watchdog::{
        WatchdogGuardReason, arm_global_state_watchdog, disarm_global_state_watchdog,
        is_global_state_watchdog_armed,
    },
};

/// macOS 物理键盘 `P` 键的 Carbon/CGEvent 虚拟键码（`kVK_ANSI_P`）。
pub const MAC_VK_ANSI_P: i64 = 0x23;

/// AppKit 主线程显影前取消检查返回 false 时桥接层的专用取消码（无任何 OS 副作用）。
pub const MAC_PRIVACY_REVEAL_CANCELLED: i32 = -5;

/// macOS 防窥遮罩窗排除同步器：接收阶段一创建的透明窗口 `CGWindowID` 切片，待 `SCContentFilter` 更新生效后返回 `Ok(())`。
pub type MacWindowExclusionSyncFn =
    Arc<dyn Fn(&[u32]) -> Result<(), InfraError> + Send + Sync + 'static>;

/// macOS 物理键盘 `⌃⌥P` 紧急退出回调类型。
pub type MacPrivacyEmergencyExitCallback = Arc<dyn Fn() + Send + Sync + 'static>;

/// macOS 屏幕插拔重排导致重建透明防窥窗时的布局变更通知回调（携带 layout_epoch 与新一代透明窗口 ID 并集）。
pub type MacPrivacyLayoutChangedCallback = Arc<dyn Fn(u64, Vec<u32>) + Send + Sync + 'static>;

/// macOS 屏幕拓扑回滚决策结果：区分安全回退旧窗口、覆盖守卫保留全屏遮罩与代次过期。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutRollbackOutcome {
    RolledBackToPrevious,
    PreservedFullCoverage,
    StaleEpoch,
}

/// 跨平台确定性测试观测到的模拟 macOS 防窥幕布布局与显影状态快照。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SimulatedMacLayoutSnapshot {
    pub active_displays: Vec<DisplayCoverageBounds>,
    pub active_window_ids: Vec<u32>,
    pub retiring_displays: Vec<DisplayCoverageBounds>,
    pub retiring_window_ids: Vec<u32>,
    pub curtain_revealed: bool,
    pub rollback_shrunk_blocked_count: u64,
    pub rollback_performed_count: u64,
}

static MAC_ACTIVE_PRIVACY_MODE: AtomicU8 = AtomicU8::new(0);
static MAC_LAYOUT_EPOCH: AtomicU64 = AtomicU64::new(1);
/// 测试注入的模拟布局代次开关：即使运行在 macOS 上也使用可推进的非零模拟代次，
/// 避免原生 AppKit 未进入事件循环时 epoch==0 使热插拔回归测试被错误丢弃。
static MAC_SIMULATED_LAYOUT_EPOCH: AtomicBool = AtomicBool::new(false);
static MAC_EMERGENCY_CB: OnceLock<Mutex<Option<MacPrivacyEmergencyExitCallback>>> = OnceLock::new();
static MAC_LAYOUT_CB: OnceLock<Mutex<Option<MacPrivacyLayoutChangedCallback>>> = OnceLock::new();
static MAC_BOUND_MODE_SLOTS: OnceLock<Mutex<Vec<BoundMacPrivacyState>>> = OnceLock::new();
static MAC_SIMULATED_LAYOUT: OnceLock<Mutex<SimulatedMacLayoutSnapshot>> = OnceLock::new();

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn nndesk_mac_privacy_is_supported() -> bool;
    fn nndesk_mac_privacy_set_callbacks(
        on_hotkey: Option<unsafe extern "C" fn(i32)>,
        on_layout: Option<unsafe extern "C" fn(u64, *const u32, usize)>,
        on_gamma_downgraded: Option<unsafe extern "C" fn()>,
    );
    fn nndesk_mac_privacy_prepare_hidden(
        show_notice: bool,
        our_virtual_vendor: u32,
        artwork_bytes: *const u8,
        artwork_len: usize,
        brand_bytes: *const u8,
        brand_len: usize,
        out_window_ids: *mut u32,
        max_window_ids: usize,
        out_count: *mut usize,
        out_layout_epoch: *mut u64,
    ) -> i32;
    fn nndesk_mac_privacy_reveal(
        layout_epoch: u64,
        hide_cursor: bool,
        enable_black_gamma: bool,
        should_proceed: Option<unsafe extern "C" fn(*mut c_void) -> bool>,
        context: *mut c_void,
        out_gamma_dark: *mut bool,
        out_cursor_hidden: *mut bool,
    ) -> i32;
    fn nndesk_mac_privacy_hide_checked() -> i32;
    fn nndesk_mac_restore_gamma_and_cursor();
    fn nndesk_mac_privacy_commit_layout(layout_epoch: u64) -> i32;
    fn nndesk_mac_privacy_rollback_layout_guarded(layout_epoch: u64) -> i32;
    fn nndesk_mac_privacy_current_window_ids(
        out_window_ids: *mut u32,
        max_window_ids: usize,
    ) -> usize;
    fn nndesk_mac_privacy_layout_epoch() -> u64;
}

/// 将 `PrivacyScreenMode` 编码为原子字节标签。
const fn encode_mac_mode(mode: PrivacyScreenMode) -> u8 {
    match mode {
        PrivacyScreenMode::Off => 0,
        PrivacyScreenMode::BlackoutCurtain => 1,
        PrivacyScreenMode::MonitorPowerOff => 2,
    }
}

/// 读取当前全局原子记录的 macOS 防窥激活模式。
pub fn current_mac_privacy_mode() -> PrivacyScreenMode {
    match MAC_ACTIVE_PRIVACY_MODE.load(Ordering::Acquire) {
        1 => PrivacyScreenMode::BlackoutCurtain,
        2 => PrivacyScreenMode::MonitorPowerOff,
        _ => PrivacyScreenMode::Off,
    }
}

/// 更新全局原子防窥模式标签（供 `MacPowerControl` 与紧急退出回调同步状态）。
pub(crate) fn set_global_mac_privacy_mode_tag(mode: PrivacyScreenMode) {
    MAC_ACTIVE_PRIVACY_MODE.store(encode_mac_mode(mode), Ordering::Release);
}

/// 绑定到 `MacPowerControl` 实例的共享运行态弱引用：热键紧急退出时同步撤销模式、生命周期、真实资源标记并唤醒重试线程。
/// macOS 拓扑排除重试取消接口：用于在 `⌃⌥P` 物理紧急退出时立即取消退避状态并唤醒后台线程。
pub(crate) trait MacLayoutResyncCanceller: Send + Sync {
    fn cancel_resync(&self);
}

struct BoundMacPrivacyState {
    mode: Weak<Mutex<PrivacyScreenMode>>,
    lifecycle: Weak<Mutex<crate::platform::privacy_lifecycle::PrivacyLifecycleController>>,
    gamma_dark: Weak<std::sync::atomic::AtomicBool>,
    cursor_hidden: Weak<std::sync::atomic::AtomicBool>,
    resync_canceller: Weak<dyn MacLayoutResyncCanceller>,
}

/// 将 `MacPowerControl` 实例的共享状态弱引用注册到 `⌃⌥P` 自动归零列表，并按 `mode` 弱指针去重防止重复触发。
pub(crate) fn bind_mac_power_mode_slot(
    slot: &Arc<Mutex<PrivacyScreenMode>>,
    lifecycle: &Arc<Mutex<crate::platform::privacy_lifecycle::PrivacyLifecycleController>>,
    gamma_dark: &Arc<std::sync::atomic::AtomicBool>,
    cursor_hidden: &Arc<std::sync::atomic::AtomicBool>,
    resync_canceller: &Arc<dyn MacLayoutResyncCanceller>,
) {
    let list = MAC_BOUND_MODE_SLOTS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut guard) = list.lock() {
        let mode_weak = Arc::downgrade(slot);
        guard.retain(|b| b.mode.strong_count() > 0);
        if guard.iter().any(|b| Weak::ptr_eq(&b.mode, &mode_weak)) {
            return;
        }
        guard.push(BoundMacPrivacyState {
            mode: mode_weak,
            lifecycle: Arc::downgrade(lifecycle),
            gamma_dark: Arc::downgrade(gamma_dark),
            cursor_hidden: Arc::downgrade(cursor_hidden),
            resync_canceller: Arc::downgrade(resync_canceller),
        });
    }
}

/// 处理物理键盘 `⌃⌥P` 紧急退出状态重置：清零全局原子态、同步撤销全部绑定的 `MacPowerControl` 生命周期并触发上层回调。
pub fn handle_mac_emergency_hotkey_reset() {
    handle_mac_emergency_hotkey_reset_with_cleanup_status(0);
}

/// 透传 Objective-C 原生清理真实结果：失败时保留光标恢复责任与 watchdog，绝不伪报紧急退出成功。
pub fn handle_mac_emergency_hotkey_reset_with_cleanup_status(cleanup_status: i32) {
    let cleanup_ok = cleanup_status == 0;
    MAC_ACTIVE_PRIVACY_MODE.store(0, Ordering::Release);
    #[cfg(target_os = "macos")]
    {
        if cleanup_ok {
            let _ = disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
        } else {
            let _ = arm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
        }
    }
    if let Some(list) = MAC_BOUND_MODE_SLOTS.get()
        && let Ok(mut guard) = list.lock()
    {
        guard.retain(|bound| {
            let Some(mode_arc) = bound.mode.upgrade() else {
                return false;
            };
            if let Ok(mut mode_guard) = mode_arc.lock() {
                *mode_guard = PrivacyScreenMode::Off;
            }
            if let Some(gamma) = bound.gamma_dark.upgrade() {
                gamma.store(false, Ordering::Release);
            }
            if cleanup_ok
                && let Some(cursor) = bound.cursor_hidden.upgrade()
            {
                cursor.store(false, Ordering::Release);
            }
            if let Some(lifecycle) = bound.lifecycle.upgrade()
                && let Ok(mut lc) = lifecycle.lock()
            {
                let now = std::time::Instant::now();
                lc.force_target_off("macOS 物理 ⌃⌥P 紧急退出防窥", now);
                if cleanup_ok {
                    for resource in [
                        crate::platform::privacy_lifecycle::PrivacyResource::CurtainWindows,
                        crate::platform::privacy_lifecycle::PrivacyResource::CursorHidden,
                        crate::platform::privacy_lifecycle::PrivacyResource::PhysicalDisplayTakeover,
                        crate::platform::privacy_lifecycle::PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.note_recovery_attempt(Ok(()), now);
                } else {
                    for resource in [
                        crate::platform::privacy_lifecycle::PrivacyResource::CurtainWindows,
                        crate::platform::privacy_lifecycle::PrivacyResource::PhysicalDisplayTakeover,
                        crate::platform::privacy_lifecycle::PrivacyResource::CcdWatchdog,
                    ] {
                        lc.confirm_resource_recovered(resource);
                    }
                    let _ = lc.note_recovery_attempt(
                        Err(format!(
                            "macOS 紧急退出清理未完成（状态码 {cleanup_status}），物理光标仍隐藏待恢复"
                        )),
                        now,
                    );
                }
            }
            if let Some(canceller) = bound.resync_canceller.upgrade() {
                canceller.cancel_resync();
            }
            true
        });
    }
    if cleanup_ok && MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
        let mut sim = simulated_layout_slot()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sim.curtain_revealed = false;
        sim.active_displays.clear();
        sim.active_window_ids.clear();
        sim.retiring_displays.clear();
        sim.retiring_window_ids.clear();
    }
    if cleanup_ok
        && let Some(cb) = MAC_EMERGENCY_CB
            .get()
            .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        cb();
    }
    crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
}

/// Objective-C 异步 Gamma 定时刷新/拓扑变化发现部分失败已恢复 ColorSync 时，通知 Rust 同步降级实际模式。
pub fn handle_mac_gamma_downgraded() {
    let mut changed = false;
    if let Some(list) = MAC_BOUND_MODE_SLOTS.get()
        && let Ok(mut guard) = list.lock()
    {
        guard.retain(|bound| {
            let Some(mode_arc) = bound.mode.upgrade() else {
                return false;
            };
            if let Some(gamma) = bound.gamma_dark.upgrade() {
                gamma.store(false, Ordering::Release);
            }
            let downgraded = {
                let mut mode_guard = mode_arc.lock().unwrap_or_else(|p| p.into_inner());
                if *mode_guard == PrivacyScreenMode::MonitorPowerOff {
                    *mode_guard = PrivacyScreenMode::BlackoutCurtain;
                    true
                } else {
                    false
                }
            };
            if downgraded {
                changed = true;
                if let Some(lifecycle) = bound.lifecycle.upgrade()
                    && let Ok(mut lc) = lifecycle.lock()
                {
                    lc.note_mode_downgraded(
                        PrivacyScreenMode::BlackoutCurtain,
                        std::time::Instant::now(),
                    );
                }
            }
            true
        });
    }
    if current_mac_privacy_mode() == PrivacyScreenMode::MonitorPowerOff {
        set_global_mac_privacy_mode_tag(PrivacyScreenMode::BlackoutCurtain);
        changed = true;
    }
    let _ = changed;
    crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
}

/// 纯函数判定一次 macOS `CGEvent` 键盘事件是否属于本机真实物理按键 `⌃⌥P`（严格过滤本进程远端注入的 `source_pid == self_pid`）。
pub const fn is_mac_physical_emergency_hotkey(
    keycode: i64,
    ctrl_held: bool,
    alt_held: bool,
    cmd_held: bool,
    autorepeat: i64,
    event_source_pid: i64,
    current_process_pid: i64,
) -> bool {
    if event_source_pid == current_process_pid {
        return false;
    }
    keycode == MAC_VK_ANSI_P && ctrl_held && alt_held && !cmd_held && autorepeat == 0
}

/// 探测当前宿主环境是否支持创建 macOS AppKit `CGShieldingWindowLevel` 防窥保护幕。
pub fn is_mac_privacy_curtain_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: 只读检测 AppKit `NSApp` 运行时初始化状态。
        unsafe { nndesk_mac_privacy_is_supported() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 注册或替换 macOS 物理 `⌃⌥P` 紧急退出后的上层锁屏/状态同步回调。
pub fn register_mac_privacy_emergency_exit_callback(cb: Option<MacPrivacyEmergencyExitCallback>) {
    let slot = MAC_EMERGENCY_CB.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = cb;
    }
    #[cfg(target_os = "macos")]
    ensure_objc_callbacks_installed();
}

/// 注册或替换 macOS 显示器插拔重排后的新透明遮罩窗 `CGWindowID` 回调。
pub fn register_mac_privacy_layout_change_callback(cb: Option<MacPrivacyLayoutChangedCallback>) {
    let slot = MAC_LAYOUT_CB.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = cb;
    }
    #[cfg(target_os = "macos")]
    ensure_objc_callbacks_installed();
}

/// 返回 macOS 当前单调布局代次（供回调校验过期事件与确定性测试构造）。
pub(crate) fn current_mac_privacy_layout_epoch() -> u64 {
    #[cfg(target_os = "macos")]
    {
        if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            return MAC_LAYOUT_EPOCH.load(Ordering::Acquire);
        }
        let epoch = unsafe { nndesk_mac_privacy_layout_epoch() };
        MAC_LAYOUT_EPOCH.fetch_max(epoch, Ordering::AcqRel);
        epoch
    }
    #[cfg(not(target_os = "macos"))]
    {
        MAC_LAYOUT_EPOCH.load(Ordering::Acquire)
    }
}

/// 测试注入非零模拟布局代次并进入可推进模拟模式，返回当前生效代次。
pub fn inject_mac_privacy_layout_epoch_for_test(initial_epoch: u64) -> u64 {
    let epoch = initial_epoch.max(1);
    MAC_LAYOUT_EPOCH.store(epoch, Ordering::Release);
    MAC_SIMULATED_LAYOUT_EPOCH.store(true, Ordering::Release);
    epoch
}

/// 获取模拟 macOS 布局状态槽（供跨平台确定性热插拔回归测试读写）。
fn simulated_layout_slot() -> &'static Mutex<SimulatedMacLayoutSnapshot> {
    MAC_SIMULATED_LAYOUT.get_or_init(|| Mutex::new(SimulatedMacLayoutSnapshot::default()))
}

/// 读取当前模拟 macOS 防窥幕布布局与覆盖状态快照。
pub fn simulated_mac_layout_snapshot() -> SimulatedMacLayoutSnapshot {
    simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// 初始化或重置测试模拟 macOS 防窥幕布的当前覆盖屏幕、窗口 ID 与显影状态。
pub fn set_simulated_mac_layout_screens_for_test(
    displays: Vec<DisplayCoverageBounds>,
    window_ids: Vec<u32>,
    revealed: bool,
) {
    MAC_SIMULATED_LAYOUT_EPOCH.store(true, Ordering::Release);
    MAC_LAYOUT_EPOCH.fetch_max(1, Ordering::AcqRel);
    let mut sim = simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    *sim = SimulatedMacLayoutSnapshot {
        active_displays: displays,
        active_window_ids: window_ids,
        retiring_displays: Vec::new(),
        retiring_window_ids: Vec::new(),
        curtain_revealed: revealed,
        rollback_shrunk_blocked_count: 0,
        rollback_performed_count: 0,
    };
}

/// 供跨平台确定性单测模拟触发带真实物理屏集合变化的 macOS 显示器热插拔透明窗重建事件。
///
/// 设计意图：复现「已有屏幕 A 幕布 -> 热插拔接入扩展屏 B 后重建 `alpha=0` 新窗 [A', B'] 并将 [A] 设为待退役」
/// 的完整换代拓扑上下文，使测试能够在 Windows/Linux 上严格验证覆盖守卫禁止缩回单屏覆盖。
pub fn notify_mac_layout_topology_changed_for_test(
    new_displays: Vec<DisplayCoverageBounds>,
    new_window_ids: Vec<u32>,
) {
    let combined_ids = {
        let mut sim = simulated_layout_slot()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sim.retiring_displays = std::mem::take(&mut sim.active_displays);
        sim.retiring_window_ids = std::mem::take(&mut sim.active_window_ids);
        sim.active_displays = new_displays;
        sim.active_window_ids = new_window_ids;
        sim.curtain_revealed = false;
        let mut combined = sim.active_window_ids.clone();
        combined.extend(sim.retiring_window_ids.iter().copied());
        combined
    };
    notify_mac_layout_changed_for_test(combined_ids);
}

/// 供跨平台确定性单测模拟触发 macOS 显示器热插拔透明窗重建事件。
pub fn notify_mac_layout_changed_for_test(window_ids: Vec<u32>) {
    if let Some(cb) = MAC_LAYOUT_CB
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        let current = current_mac_privacy_layout_epoch();
        MAC_SIMULATED_LAYOUT_EPOCH.store(true, Ordering::Release);
        MAC_LAYOUT_EPOCH.fetch_max(current.max(1), Ordering::AcqRel);
        // 每次模拟热插拔都推进到新的非零代次，真实覆盖回调过期判定与生命周期换代隔离。
        let epoch = MAC_LAYOUT_EPOCH
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        cb(epoch, window_ids);
    }
}

/// 第一阶段（零泄密准备）：以 `alphaValue = 0.0` 完全透明态创建遮罩窗并返回 `(CGWindowID 列表, layout_epoch)`。
pub fn prepare_mac_privacy_curtain_hidden(
    mode: PrivacyScreenMode,
) -> Result<(Vec<u32>, u64), InfraError> {
    if mode == PrivacyScreenMode::Off {
        hide_mac_privacy_curtain()?;
        return Ok((Vec::new(), current_mac_privacy_layout_epoch()));
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(InfraError::Unsupported {
            feature: "mac_privacy_screen",
            reason: "当前非 macOS 平台，不支持 macOS CGShieldingWindowLevel 防窥幕布".to_owned(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        ensure_objc_callbacks_installed();
        let show_notice = mode == PrivacyScreenMode::BlackoutCurtain;
        let mut raw_ids = [0u32; 32];
        let mut count = 0usize;
        let mut layout_epoch = 0u64;
        // SAFETY: `raw_ids` 容量为 32，桥接层严格限制写入不超过 `max_window_ids`。
        let rc = unsafe {
            nndesk_mac_privacy_prepare_hidden(
                show_notice,
                MAC_VIRTUAL_DISPLAY_VENDOR_ID,
                CURTAIN_ARTWORK_PNG.as_ptr(),
                CURTAIN_ARTWORK_PNG.len(),
                BRAND_ICON_PNG.as_ptr(),
                BRAND_ICON_PNG.len(),
                raw_ids.as_mut_ptr(),
                raw_ids.len(),
                &mut count,
                &mut layout_epoch,
            )
        };
        if rc != 0 {
            return Err(InfraError::Unsupported {
                feature: "mac_privacy_screen",
                reason: format!("当前 macOS 进程未激活 AppKit GUI 主循环（错误码 {rc}）"),
            });
        }
        if layout_epoch == 0 {
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "macOS 防窥布局未获得有效代次".to_owned(),
            });
        }
        MAC_LAYOUT_EPOCH.fetch_max(layout_epoch, Ordering::AcqRel);
        Ok((raw_ids[..count.min(raw_ids.len())].to_vec(), layout_epoch))
    }
}

/// 第二阶段（显影与真熄屏）：确认 `SCContentFilter` 代数生效后拉起看门狗、置 `alpha = 1.0`、隐藏本地光标并按需应用全黑 Gamma LUT。
/// 返回实际生效模式（例如零真实显示器时全黑 Gamma 未生效，降级为 `BlackoutCurtain`）。
pub fn reveal_mac_privacy_curtain_effective(
    layout_epoch: u64,
    mode: PrivacyScreenMode,
    hide_cursor: bool,
) -> Result<PrivacyScreenMode, InfraError> {
    reveal_mac_privacy_curtain_effective_with_ticket(layout_epoch, mode, hide_cursor, None)
}

#[cfg(target_os = "macos")]
struct MacRevealCancelContext<'a> {
    ticket: &'a nndesk_application::SecurityCommandTicket,
}

/// AppKit 主线程真正显影/藏光标/改 Gamma 前的取消回调：显式参数原子复核票据/归属。
#[cfg(target_os = "macos")]
unsafe extern "C" fn mac_reveal_should_proceed(context: *mut c_void) -> bool {
    if context.is_null() {
        return false;
    }
    // SAFETY: 调用方在 `nndesk_mac_privacy_reveal` 同步返回前保持上下文栈帧存活。
    let context = unsafe { &*(context as *const MacRevealCancelContext<'_>) };
    context.ticket.check().is_ok()
}

/// 带显式票据的显影入口：AppKit 主线程在产生任何显影/藏光标/Gamma 副作用前回调复核票据。
pub fn reveal_mac_privacy_curtain_effective_with_ticket(
    layout_epoch: u64,
    mode: PrivacyScreenMode,
    hide_cursor: bool,
    ticket: Option<&nndesk_application::SecurityCommandTicket>,
) -> Result<PrivacyScreenMode, InfraError> {
    if let Some(ticket) = ticket
        && let Err(err) = ticket.check()
    {
        return Err(InfraError::SystemControl {
            action: "mac_privacy_ticket",
            reason: err.to_string(),
        });
    }
    if mode == PrivacyScreenMode::Off {
        hide_mac_privacy_curtain()?;
        return Ok(PrivacyScreenMode::Off);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (layout_epoch, hide_cursor, ticket);
        Err(InfraError::Unsupported {
            feature: "mac_privacy_screen",
            reason: "当前非 macOS 平台，不支持显影 macOS 防窥保护幕".to_owned(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        let enable_black_gamma = mode == PrivacyScreenMode::MonitorPowerOff;
        let cancel_context = ticket.map(|ticket| MacRevealCancelContext { ticket });
        let (should_proceed, context_ptr) = match &cancel_context {
            Some(context) => (
                Some(mac_reveal_should_proceed as unsafe extern "C" fn(*mut c_void) -> bool),
                (context as *const MacRevealCancelContext<'_>) as *mut c_void,
            ),
            None => (None, std::ptr::null_mut()),
        };
        let mut gamma_dark = false;
        let mut cursor_hidden = false;
        let had_prior_watchdog_resources =
            is_global_state_watchdog_armed(WatchdogGuardReason::MacGammaOrCursorHidden)
                || current_mac_privacy_mode() != PrivacyScreenMode::Off;
        // 必须在真正进入 AppKit 显影/藏光标/改 Gamma 前布防：即使 FFI 返回后进程立即崩溃也有外部自愈。
        arm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden)?;
        // SAFETY: 仅在 `prepare_hidden` 建窗完成后在主线程切换窗口 alpha、光标与 Gamma 表；
        // 取消上下文在同步 FFI 返回前保持栈帧有效。
        let rc = unsafe {
            nndesk_mac_privacy_reveal(
                layout_epoch,
                hide_cursor,
                enable_black_gamma,
                should_proceed,
                context_ptr,
                &mut gamma_dark,
                &mut cursor_hidden,
            )
        };
        if !had_prior_watchdog_resources && !cursor_hidden && !gamma_dark {
            disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden)?;
        }
        if rc == MAC_PRIVACY_REVEAL_CANCELLED {
            return Err(InfraError::SystemControl {
                action: "mac_privacy_reveal_cancelled",
                reason: "显影前票据已撤销或被替代，AppKit 主线程零副作用取消".to_owned(),
            });
        }
        if rc != 0 {
            return Err(InfraError::SystemControl {
                action: "mac_privacy_reveal",
                reason: format!("显影 macOS 防窥保护幕失败（状态码 {rc}）"),
            });
        }
        if hide_cursor && !cursor_hidden {
            return Err(InfraError::SystemControl {
                action: "mac_privacy_reveal",
                reason: "macOS 防窥隐藏物理光标失败，保留看门狗与恢复责任".to_owned(),
            });
        }
        let actual = if enable_black_gamma && gamma_dark {
            PrivacyScreenMode::MonitorPowerOff
        } else {
            PrivacyScreenMode::BlackoutCurtain
        };
        set_global_mac_privacy_mode_tag(actual);
        Ok(actual)
    }
}

/// 兼容旧入口：显影防窥幕并忽略实际模式回传。
pub fn reveal_mac_privacy_curtain(
    layout_epoch: u64,
    mode: PrivacyScreenMode,
    hide_cursor: bool,
) -> Result<(), InfraError> {
    reveal_mac_privacy_curtain_effective(layout_epoch, mode, hide_cursor).map(|_| ())
}

/// 提交 macOS 屏幕拓扑换代事务（必须匹配当前 layout_epoch 且确认 SCK 排除并集同步成功）。
pub(crate) fn commit_mac_privacy_layout(layout_epoch: u64) -> Result<(), InfraError> {
    #[cfg(target_os = "macos")]
    {
        if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            if layout_epoch != 0 && layout_epoch == MAC_LAYOUT_EPOCH.load(Ordering::Acquire) {
                let mut sim = simulated_layout_slot()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if !sim.active_displays.is_empty() || !sim.active_window_ids.is_empty() {
                    sim.curtain_revealed = true;
                    sim.retiring_displays.clear();
                    sim.retiring_window_ids.clear();
                }
                return Ok(());
            }
            return Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: "macOS 防窥模拟布局代次已过期".to_owned(),
            });
        }
        let rc = unsafe { nndesk_mac_privacy_commit_layout(layout_epoch) };
        if rc == 0 {
            Ok(())
        } else {
            Err(InfraError::SystemControl {
                action: "privacy_screen",
                reason: format!("macOS 防窥幕布换代提交失败（状态码 {rc}）"),
            })
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            if layout_epoch == 0 || layout_epoch != MAC_LAYOUT_EPOCH.load(Ordering::Acquire) {
                return Err(InfraError::SystemControl {
                    action: "privacy_screen",
                    reason: "macOS 防窥模拟布局代次已过期".to_owned(),
                });
            }
            let mut sim = simulated_layout_slot()
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !sim.active_displays.is_empty() || !sim.active_window_ids.is_empty() {
                sim.curtain_revealed = true;
                sim.retiring_displays.clear();
                sim.retiring_window_ids.clear();
            }
        }
        Ok(())
    }
}

/// 在模拟布局状态中执行与 Objective-C 覆盖守卫等价的回滚决策。
fn rollback_simulated_mac_privacy_layout(layout_epoch: u64) -> LayoutRollbackOutcome {
    let advanced = MAC_LAYOUT_EPOCH
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            (layout_epoch != 0 && layout_epoch == cur).then_some(cur.saturating_add(1))
        })
        .is_ok();
    if !advanced {
        return LayoutRollbackOutcome::StaleEpoch;
    }
    let mut sim = simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if sim.retiring_displays.is_empty() && sim.retiring_window_ids.is_empty() {
        return LayoutRollbackOutcome::RolledBackToPrevious;
    }
    match decide_layout_sync_failure_action(&sim.retiring_displays, &sim.active_displays) {
        LayoutSyncFailureAction::RollbackToPreviousWindows => {
            sim.active_displays = std::mem::take(&mut sim.retiring_displays);
            sim.active_window_ids = std::mem::take(&mut sim.retiring_window_ids);
            sim.curtain_revealed = true;
            sim.rollback_performed_count = sim.rollback_performed_count.saturating_add(1);
            LayoutRollbackOutcome::RolledBackToPrevious
        }
        LayoutSyncFailureAction::PreserveFullCoverageAndResync => {
            // 禁止回滚缩回覆盖范围更小的旧集合：保留当前覆盖全屏的新窗口与屏幕集合，
            // 立即置为已显影（alpha=1.0）防止旁人窥视新增屏幕，并清理旧窗口记录。
            sim.retiring_displays.clear();
            sim.retiring_window_ids.clear();
            sim.curtain_revealed = true;
            sim.rollback_shrunk_blocked_count = sim.rollback_shrunk_blocked_count.saturating_add(1);
            LayoutRollbackOutcome::PreservedFullCoverage
        }
    }
}

/// 带屏幕覆盖守卫的 macOS 拓扑回滚：若旧幕布无法覆盖当前全部物理屏则禁止缩回旧集合，
/// 改为保留全屏遮罩并显影，返回结果供上层安排有界重试同步 SCK 排除。
pub(crate) fn rollback_mac_privacy_layout_guarded(layout_epoch: u64) -> LayoutRollbackOutcome {
    #[cfg(target_os = "macos")]
    {
        if !MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            let rc = unsafe { nndesk_mac_privacy_rollback_layout_guarded(layout_epoch) };
            let latest_epoch = unsafe { nndesk_mac_privacy_layout_epoch() };
            MAC_LAYOUT_EPOCH.fetch_max(latest_epoch, Ordering::AcqRel);
            return match rc {
                0 => LayoutRollbackOutcome::RolledBackToPrevious,
                -3 => LayoutRollbackOutcome::StaleEpoch,
                _ => LayoutRollbackOutcome::PreservedFullCoverage,
            };
        }
        rollback_simulated_mac_privacy_layout(layout_epoch)
    }
    #[cfg(not(target_os = "macos"))]
    {
        rollback_simulated_mac_privacy_layout(layout_epoch)
    }
}

/// 回滚 macOS 屏幕拓扑换代事务（仅匹配当前 layout_epoch 时生效，内部同样受覆盖守卫约束）。
pub(crate) fn rollback_mac_privacy_layout(layout_epoch: u64) {
    let _ = rollback_mac_privacy_layout_guarded(layout_epoch);
}

/// 读取当前活跃防窥窗口 `CGWindowID` 列表；若当前处于跨平台模拟或尚未建立窗口则回退给定切片。
pub(crate) fn current_mac_privacy_window_ids(fallback: &[u32]) -> Vec<u32> {
    #[cfg(target_os = "macos")]
    {
        if !MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
            let mut buf = [0u32; 32];
            let count =
                unsafe { nndesk_mac_privacy_current_window_ids(buf.as_mut_ptr(), buf.len()) };
            if count > 0 {
                return buf[..count.min(buf.len())].to_vec();
            }
            return fallback.to_vec();
        }
    }
    let sim = simulated_layout_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if !sim.active_window_ids.is_empty() {
        sim.active_window_ids.clone()
    } else {
        fallback.to_vec()
    }
}

/// 幂等关闭 macOS 防窥保护幕、还原全黑 Gamma LUT 与物理光标，并只在确认关闭成功后解除 `--state-watchdog` 保护位。
pub fn hide_mac_privacy_curtain() -> Result<(), InfraError> {
    #[cfg(target_os = "macos")]
    {
        let rc = unsafe { nndesk_mac_privacy_hide_checked() };
        if rc != 0 {
            restore_mac_cursor_and_gamma_idempotent();
            return Err(InfraError::SystemControl {
                action: "mac_privacy_hide",
                reason: format!("关闭 macOS 防窥保护幕失败（状态码 {rc}），保留恢复责任重试"),
            });
        }
        set_global_mac_privacy_mode_tag(PrivacyScreenMode::Off);
        disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden)?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        set_global_mac_privacy_mode_tag(PrivacyScreenMode::Off);
    }
    if MAC_SIMULATED_LAYOUT_EPOCH.load(Ordering::Acquire) {
        let mut sim = simulated_layout_slot()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        sim.curtain_revealed = false;
        sim.active_displays.clear();
        sim.active_window_ids.clear();
        sim.retiring_displays.clear();
        sim.retiring_window_ids.clear();
    }
    Ok(())
}

/// 供 `--state-watchdog` 强杀自愈与冷启动无条件幂等恢复 macOS ColorSync Gamma 与系统鼠标光标。
pub fn restore_mac_cursor_and_gamma_idempotent() {
    #[cfg(target_os = "macos")]
    unsafe {
        nndesk_mac_restore_gamma_and_cursor();
    }
}

/// 确保 Objective-C 桥接层的热键与屏幕重排函数指针仅初始化注册一次。
#[cfg(target_os = "macos")]
fn ensure_objc_callbacks_installed() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| unsafe {
        nndesk_mac_privacy_set_callbacks(
            Some(on_objc_emergency_hotkey),
            Some(on_objc_layout_changed),
            Some(on_objc_gamma_downgraded),
        );
    });
}

/// Objective-C `CGEventTap` 捕获到物理 `⌃⌥P` 后的 C ABI 回调桥接入口（透传真实清理状态码）。
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_emergency_hotkey(cleanup_status: i32) {
    handle_mac_emergency_hotkey_reset_with_cleanup_status(cleanup_status);
}

/// Objective-C 异步 Gamma 部分失败恢复 ColorSync 后的 C ABI 回调桥接入口。
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_gamma_downgraded() {
    handle_mac_gamma_downgraded();
}

/// Objective-C `NSApplicationDidChangeScreenParametersNotification` 重建透明窗后的 C ABI 回调桥接入口。
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_layout_changed(layout_epoch: u64, ptr: *const u32, count: usize) {
    if ptr.is_null() || count == 0 {
        return;
    }
    MAC_LAYOUT_EPOCH.fetch_max(layout_epoch, Ordering::AcqRel);
    // SAFETY: `ptr` 指向堆缓冲内长度为 `count` 的有效 `uint32_t` 数组，立即拷贝为自有 `Vec<u32>`。
    let ids = unsafe { std::slice::from_raw_parts(ptr, count) }.to_vec();
    if let Some(cb) = MAC_LAYOUT_CB
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        cb(layout_epoch, ids);
    }
}
