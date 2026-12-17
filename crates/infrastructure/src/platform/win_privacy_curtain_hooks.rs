//! Windows 防窥保护幕钩子安装卸载（`SetWinEventHook` 防抢层 + `WH_KEYBOARD_LL` 物理紧急退出）与回调实现。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{
    cell::RefCell,
    ffi::c_void,
    sync::{Mutex, OnceLock, atomic::Ordering},
    time::Instant,
};

use nndesk_domain::PrivacyScreenMode;
use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::*,
    },
};

use crate::{
    error::InfraError,
    platform::{
        state_watchdog::{WatchdogGuardReason, disarm_global_state_watchdog},
        win_privacy_curtain::*,
        win_privacy_curtain_gui::{
            ACTIVE_MODE_TAG, HOOK_CMD_HWND, TOPMOST_PATROL_INTERVAL_MS, WM_APP_CURTAIN_EMERGENCY,
            active_mode,
        },
        win_privacy_curtain_render::clear_curtain_artwork_cache,
        win_privacy_curtain_wnd::*,
    },
};

static HOOK_TRACKER: OnceLock<Mutex<PhysicalEmergencyHotkeyTracker>> = OnceLock::new();

thread_local! {
    static TLS_CURTAIN_HWNDS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
    static TLS_RAISE_LIMITER: RefCell<TopmostRaiseLimiter> = const { RefCell::new(TopmostRaiseLimiter::new()) };
}

#[link(name = "user32")]
unsafe extern "system" {
    fn LockWorkStation() -> i32;
    fn BlockInput(f_block_it: i32) -> i32;
}

/// GUI 线程已安装的低级键盘钩子、`WinEvent` 抢层监听钩子与巡检定时器集合。
pub(super) struct GuiHooks {
    pub(super) kb: Option<HHOOK>,
    pub(super) win_ev: HWINEVENTHOOK,
    pub(super) timer: usize,
}

impl GuiHooks {
    /// 在防窥 GUI 线程安装 `WH_KEYBOARD_LL`、`SetWinEventHook` 及 500ms 兜底巡检定时器。
    pub(super) fn install(hinstance: HINSTANCE) -> Self {
        let kb = unsafe {
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_kb_proc), Some(hinstance), 0).ok()
        };
        let win_ev = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_SHOW,
                EVENT_OBJECT_LOCATIONCHANGE,
                None,
                Some(topmost_win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        let timer = unsafe { SetTimer(None, 0, TOPMOST_PATROL_INTERVAL_MS, None) };
        Self { kb, win_ev, timer }
    }

    /// 退出防窥 GUI 线程时安全卸载所有钩子与定时器，释放真熄屏/光标并销毁幕布与命令窗。
    pub(super) fn teardown(&mut self, cmd_hwnd: Option<HWND>, curtain_hwnds: &mut Vec<HWND>) {
        HOOK_CMD_HWND.store(0, Ordering::Release);
        if self.timer != 0 {
            let _ = unsafe { KillTimer(None, self.timer) };
        }
        if !self.win_ev.is_invalid() {
            let _ = unsafe { UnhookWinEvent(self.win_ev) };
        }
        if let Some(hook) = self.kb.take() {
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
        let _ = release_true_power_off_and_cursor();
        let _ = destroy_curtain_windows(curtain_hwnds);
        clear_curtain_artwork_cache();
        sync_tls_curtains(&[]);
        if let Some(ch) = cmd_hwnd {
            let _ = unsafe { DestroyWindow(ch) };
        }
    }
}

/// 响应物理 `Ctrl+Alt+P`：严格先同步恢复并确认物理屏点亮在线，再执行 `LockWorkStation()`，最后撤掉黑幕窗口。
pub(super) fn handle_physical_emergency_exit(curtain_hwnds: &mut Vec<HWND>) {
    if active_mode() == PrivacyScreenMode::Off {
        return;
    }
    let _ = execute_emergency_privacy_exit_sequence(
        || unsafe {
            let _ = BlockInput(0);
        },
        relight_and_confirm_physical_display_online,
        || {
            force_show_windows_system_cursor();
            let _ = disarm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden);
        },
        || {
            (unsafe { LockWorkStation() } != 0)
                .then_some(())
                .ok_or_else(|| InfraError::SystemControl {
                    action: "lock_screen",
                    reason: "紧急退出时 LockWorkStation 返回失败".to_owned(),
                })
        },
        || {
            ACTIVE_MODE_TAG.store(0, Ordering::Release);
            reset_hotkey_tracker();
            let _ = destroy_curtain_windows(curtain_hwnds);
            clear_curtain_artwork_cache();
            sync_tls_curtains(&[]);
            let _ = disarm_global_state_watchdog(WatchdogGuardReason::WindowsCcdDisplayOff);
            if let Some(cb) = current_emergency_callback() {
                cb();
            }
        },
    );
}

/// `SetWinEventHook` 抢层回调：外部顶层 `WS_EX_TOPMOST` 窗口压过防窥幕时，以 30 次/秒限频重夺置顶。
unsafe extern "system" fn topmost_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if !matches!(
        event,
        EVENT_OBJECT_SHOW | EVENT_OBJECT_REORDER | EVENT_OBJECT_LOCATIONCHANGE
    ) || ACTIVE_MODE_TAG.load(Ordering::Acquire) == 0
        || id_object != OBJID_WINDOW.0
        || id_child != 0
        || hwnd.is_invalid()
    {
        return;
    }
    if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd
        || (unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0) == 0
    {
        return;
    }
    TLS_CURTAIN_HWNDS.with(|cell| {
        let curtains = cell.borrow();
        if !curtains.is_empty()
            && !curtains.contains(&hwnd)
            && !are_all_curtains_above(&curtains, hwnd)
            && TLS_RAISE_LIMITER.with(|lim| lim.borrow_mut().allow_raise(Instant::now()))
        {
            raise_curtain_windows_topmost(&curtains);
        }
    });
}

/// 低级键盘钩子回调：仅当防窥开启且捕获到非注入（物理键盘）`Ctrl+Alt+P` 时异步投递紧急退出消息。
unsafe extern "system" fn low_level_kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && ACTIVE_MODE_TAG.load(Ordering::Acquire) != 0 && lparam.0 != 0 {
        let msg = wparam.0 as u32;
        let is_down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
        if is_down || matches!(msg, WM_KEYUP | WM_SYSKEYUP) {
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let lock =
                HOOK_TRACKER.get_or_init(|| Mutex::new(PhysicalEmergencyHotkeyTracker::new()));
            if let Ok(mut tracker) = lock.try_lock()
                && tracker.on_key_event(kb.vkCode, is_down, kb.flags.0)
            {
                let raw = HOOK_CMD_HWND.load(Ordering::Acquire);
                if raw != 0 {
                    let h = HWND(raw as *mut c_void);
                    let _ = unsafe {
                        PostMessageW(Some(h), WM_APP_CURTAIN_EMERGENCY, WPARAM(0), LPARAM(0))
                    };
                }
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 重置物理紧急热键跟踪锁存态与当前线程的防抢层置顶限频计数。
pub(super) fn reset_hotkey_tracker() {
    if let Some(Ok(mut t)) = HOOK_TRACKER.get().map(Mutex::lock) {
        t.reset();
    }
    TLS_RAISE_LIMITER.with(|lim| lim.borrow_mut().reset());
}

/// 将最新的防窥幕布窗口句柄切片同步至 GUI 线程 TLS，供 `SetWinEventHook` 零锁快速读取。
pub(super) fn sync_tls_curtains(hwnds: &[HWND]) {
    TLS_CURTAIN_HWNDS.with(|cell| {
        let mut g = cell.borrow_mut();
        g.clear();
        g.extend_from_slice(hwnds);
    });
}
