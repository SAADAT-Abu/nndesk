//! macOS 两阶段零泄密防窥幕布（先排除 `CGWindowID` 后置 `alpha = 1`）、`SetsCursorInBackground` 物理藏光标、
//! `⌃⌥P` 本地紧急退出与 `CGSetDisplayTransferByTable` 全黑 Gamma 真熄屏安全封装。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicU8, Ordering},
};

use nndesk_domain::PrivacyScreenMode;

use crate::error::InfraError;
#[cfg(target_os = "macos")]
use crate::platform::{
    mac_virtual_display::MAC_VIRTUAL_DISPLAY_VENDOR_ID,
    privacy_curtain_artwork::{BRAND_ICON_PNG, CURTAIN_ARTWORK_PNG},
    state_watchdog::{
        WatchdogGuardReason, arm_global_state_watchdog, disarm_global_state_watchdog,
    },
};

/// macOS 物理键盘 `P` 键的 Carbon/CGEvent 虚拟键码（`kVK_ANSI_P`）。
pub const MAC_VK_ANSI_P: i64 = 0x23;

/// macOS 防窥遮罩窗排除同步器：接收阶段一创建的透明窗口 `CGWindowID` 切片，待 `SCContentFilter` 更新生效后返回 `Ok(())`。
pub type MacWindowExclusionSyncFn =
    Arc<dyn Fn(&[u32]) -> Result<(), InfraError> + Send + Sync + 'static>;

/// macOS 物理键盘 `⌃⌥P` 紧急退出回调类型。
pub type MacPrivacyEmergencyExitCallback = Arc<dyn Fn() + Send + Sync + 'static>;

/// macOS 屏幕插拔重排导致重建透明防窥窗时的布局变更通知回调（携带新一代透明窗口 `CGWindowID` 列表）。
pub type MacPrivacyLayoutChangedCallback = Arc<dyn Fn(Vec<u32>) + Send + Sync + 'static>;

static MAC_ACTIVE_PRIVACY_MODE: AtomicU8 = AtomicU8::new(0);
static MAC_EMERGENCY_CB: OnceLock<Mutex<Option<MacPrivacyEmergencyExitCallback>>> = OnceLock::new();
static MAC_LAYOUT_CB: OnceLock<Mutex<Option<MacPrivacyLayoutChangedCallback>>> = OnceLock::new();
static MAC_BOUND_MODE_SLOTS: OnceLock<Mutex<Vec<Weak<Mutex<PrivacyScreenMode>>>>> = OnceLock::new();

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn nndesk_mac_privacy_is_supported() -> bool;
    fn nndesk_mac_privacy_set_callbacks(
        on_hotkey: Option<unsafe extern "C" fn()>,
        on_layout: Option<unsafe extern "C" fn(*const u32, usize)>,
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
    ) -> i32;
    fn nndesk_mac_privacy_reveal(hide_cursor: bool, enable_black_gamma: bool) -> i32;
    fn nndesk_mac_privacy_hide();
    fn nndesk_mac_restore_gamma_and_cursor();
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

/// 将 `MacPowerControl` 实例内部的模式槽位弱引用注册到 `⌃⌥P` 自动归零列表，防止单槽上层回调覆盖后状态失步。
pub(crate) fn bind_mac_power_mode_slot(slot: &Arc<Mutex<PrivacyScreenMode>>) {
    let list = MAC_BOUND_MODE_SLOTS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut guard) = list.lock() {
        guard.retain(|w| w.strong_count() > 0);
        guard.push(Arc::downgrade(slot));
    }
}

/// 处理物理键盘 `⌃⌥P` 紧急退出状态重置：清零全局原子态、将所有绑定的 `MacPowerControl` 模式归为 `Off` 并触发上层回调。
pub fn handle_mac_emergency_hotkey_reset() {
    MAC_ACTIVE_PRIVACY_MODE.store(0, Ordering::Release);
    #[cfg(target_os = "macos")]
    {
        let _ = disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
    }
    if let Some(list) = MAC_BOUND_MODE_SLOTS.get()
        && let Ok(mut guard) = list.lock()
    {
        guard.retain(|weak| {
            let Some(arc) = weak.upgrade() else {
                return false;
            };
            if let Ok(mut mode_guard) = arc.lock() {
                *mode_guard = PrivacyScreenMode::Off;
            }
            true
        });
    }
    if let Some(cb) = MAC_EMERGENCY_CB
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        cb();
    }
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

/// 供跨平台确定性单测模拟触发 macOS 显示器热插拔透明窗重建事件。
pub fn notify_mac_layout_changed_for_test(window_ids: Vec<u32>) {
    if let Some(cb) = MAC_LAYOUT_CB
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        cb(window_ids);
    }
}

/// 第一阶段（零泄密准备）：以 `alphaValue = 0.0` 完全透明态创建覆盖所有屏幕的 `CGShieldingWindowLevel` 遮罩窗并返回 `CGWindowID`。
pub fn prepare_mac_privacy_curtain_hidden(mode: PrivacyScreenMode) -> Result<Vec<u32>, InfraError> {
    if mode == PrivacyScreenMode::Off {
        hide_mac_privacy_curtain()?;
        return Ok(Vec::new());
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
            )
        };
        if rc != 0 {
            return Err(InfraError::Unsupported {
                feature: "mac_privacy_screen",
                reason: format!("当前 macOS 进程未激活 AppKit GUI 主循环（错误码 {rc}）"),
            });
        }
        Ok(raw_ids[..count.min(raw_ids.len())].to_vec())
    }
}

/// 第二阶段（显影与真熄屏）：确认 `SCContentFilter` 代数生效后拉起看门狗、置 `alpha = 1.0`、隐藏本地光标并按需应用全黑 Gamma LUT。
pub fn reveal_mac_privacy_curtain(
    mode: PrivacyScreenMode,
    hide_cursor: bool,
) -> Result<(), InfraError> {
    if mode == PrivacyScreenMode::Off {
        return hide_mac_privacy_curtain();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = hide_cursor;
        Err(InfraError::Unsupported {
            feature: "mac_privacy_screen",
            reason: "当前非 macOS 平台，不支持显影 macOS 防窥保护幕".to_owned(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        let enable_black_gamma = mode == PrivacyScreenMode::MonitorPowerOff;
        if hide_cursor || enable_black_gamma {
            let _ = arm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
        } else {
            let _ = disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
        }
        // SAFETY: 仅在 `prepare_hidden` 建窗完成后在主线程切换窗口 alpha、光标与 Gamma 表。
        let rc = unsafe { nndesk_mac_privacy_reveal(hide_cursor, enable_black_gamma) };
        if rc != 0 {
            let _ = disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
            return Err(InfraError::SystemControl {
                action: "mac_privacy_reveal",
                reason: format!("显影 macOS 防窥保护幕失败（状态码 {rc}）"),
            });
        }
        set_global_mac_privacy_mode_tag(mode);
        Ok(())
    }
}

/// 幂等关闭 macOS 防窥保护幕、还原全黑 Gamma LUT 与物理光标，并解除 `--state-watchdog` 保护位。
pub fn hide_mac_privacy_curtain() -> Result<(), InfraError> {
    set_global_mac_privacy_mode_tag(PrivacyScreenMode::Off);
    #[cfg(target_os = "macos")]
    {
        // SAFETY: 幂等清理窗口、1s 定时器、Gamma LUT 与光标状态。
        unsafe { nndesk_mac_privacy_hide() };
        let _ = disarm_global_state_watchdog(WatchdogGuardReason::MacGammaOrCursorHidden);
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
        );
    });
}

/// Objective-C `CGEventTap` 捕获到物理 `⌃⌥P` 后的 C ABI 回调桥接入口。
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_emergency_hotkey() {
    handle_mac_emergency_hotkey_reset();
}

/// Objective-C `NSApplicationDidChangeScreenParametersNotification` 重建透明窗后的 C ABI 回调桥接入口。
#[cfg(target_os = "macos")]
unsafe extern "C" fn on_objc_layout_changed(ptr: *const u32, count: usize) {
    if ptr.is_null() || count == 0 {
        return;
    }
    // SAFETY: `ptr` 指向堆缓冲内长度为 `count` 的有效 `uint32_t` 数组，立即拷贝为自有 `Vec<u32>`。
    let ids = unsafe { std::slice::from_raw_parts(ptr, count) }.to_vec();
    if let Some(cb) = MAC_LAYOUT_CB
        .get()
        .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    {
        cb(ids);
    }
}
