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
use tracing::warn;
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
        physical_input_lock::force_unlock_all,
        privacy_lifecycle::{PrivacyLifecyclePhase, PrivacyResource},
        state_watchdog::{WatchdogGuardReason, disarm_global_state_watchdog},
        win_privacy_curtain::*,
        win_privacy_curtain_gui::{
            ACTIVE_MODE_TAG, HOOK_CMD_HWND, TOPMOST_PATROL_INTERVAL_MS, WM_APP_CURTAIN_EMERGENCY,
            active_mode, publish_active_mode, with_lifecycle,
        },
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

    /// 退出防窥 GUI 线程时安全卸载所有钩子、定时器与隐藏命令窗口。
    /// 资源释放由调用方在退出前通过统一生命周期账本逐项确认。
    pub(super) fn teardown(&mut self, cmd_hwnd: Option<HWND>) {
        HOOK_CMD_HWND.store(0, Ordering::Release);
        if self.timer != 0 && unsafe { KillTimer(None, self.timer) }.is_err() {
            warn!("防窥 GUI 退出时关闭巡检定时器失败");
        }
        if !self.win_ev.is_invalid() && !unsafe { UnhookWinEvent(self.win_ev) }.as_bool() {
            warn!("防窥 GUI 退出时卸载 WinEvent 钩子失败");
        }
        if let Some(hook) = self.kb.take()
            && unsafe { UnhookWindowsHookEx(hook) }.is_err()
        {
            warn!("防窥 GUI 退出时卸载低级键盘钩子失败");
        }
        sync_tls_curtains(&[]);
        if let Some(ch) = cmd_hwnd
            && unsafe { DestroyWindow(ch) }.is_err()
        {
            warn!("防窥 GUI 退出时销毁隐藏命令窗口失败");
        }
    }
}

/// 响应物理 `Ctrl+Alt+P`：严格先同步恢复并确认物理屏点亮在线，再执行 `LockWorkStation()`，最后撤掉黑幕窗口。
///
/// 设计约束：解除输入锁与所有资源恢复均投递到专用 OS 线程/账本；任一资源恢复失败都保持
/// `RecoveryPending`，由巡检定时器与看门狗继续兜底，绝不提前清零状态或吞错。
pub(super) fn handle_physical_emergency_exit(
    curtain_hwnds: &mut Vec<HWND>,
    pending_reclaim: &mut Vec<HWND>,
) {
    if active_mode() == PrivacyScreenMode::Off && !with_lifecycle(|c| c.needs_cleanup_on_exit()) {
        return;
    }
    let now = Instant::now();
    let emergency_notes = std::cell::RefCell::new(Vec::<String>::new());
    let input_obligation_registered = with_lifecycle(|c| {
        let needed = crate::platform::physical_input_lock::global_physical_input_lock_ledger()
            .needs_cleanup_on_exit();
        if needed {
            c.activate_resource(PrivacyResource::InputLockReference);
            c.begin_resource_recovery(PrivacyResource::InputLockReference);
        }
        needed
    });
    let mut teardown_result: Option<Result<(), InfraError>> = None;
    let relight_failed = std::cell::RefCell::new(None::<String>);
    let relight_confirmed = std::cell::Cell::new(false);

    let sequence_result = execute_emergency_privacy_exit_sequence(
        || {
            let unlock_res = force_unlock_all();
            match &unlock_res {
                Ok(()) => {
                    if input_obligation_registered {
                        with_lifecycle(|c| {
                            c.confirm_resource_recovered(PrivacyResource::InputLockReference)
                        });
                    }
                }
                Err(err) => emergency_notes
                    .borrow_mut()
                    .push(format!("Releasing the physical input lock failed: {err}")),
            }
        },
        || {
            let recovery = relight_and_confirm_physical_display_online();
            match &recovery {
                crate::platform::win_privacy_curtain::PhysicalDisplayRecovery::ConfirmedOnline => {
                    relight_confirmed.set(true);
                    Ok(true)
                }
                crate::platform::win_privacy_curtain::PhysicalDisplayRecovery::PendingConfirmation(
                    reason,
                )
                | crate::platform::win_privacy_curtain::PhysicalDisplayRecovery::Failed(reason) => {
                    *relight_failed.borrow_mut() = Some(reason.clone());
                    Ok(false)
                }
            }
        },
        || {
            if set_windows_system_cursor_hidden(false) {
                match disarm_global_state_watchdog(WatchdogGuardReason::WindowsSystemCursorHidden) {
                    Ok(()) => with_lifecycle(|c| {
                        c.confirm_resource_recovered(PrivacyResource::CursorHidden);
                        c.confirm_resource_recovered(PrivacyResource::CursorWatchdog);
                    }),
                    Err(err) => emergency_notes
                        .borrow_mut()
                        .push(format!("Releasing the cursor watchdog failed: {err}")),
                }
            } else {
                emergency_notes.borrow_mut().push(
                    "Restoring the physical cursor during the emergency exit failed".to_owned(),
                );
            }
        },
        || {
            if unsafe { LockWorkStation() } != 0 {
                Ok(())
            } else {
                emergency_notes
                    .borrow_mut()
                    .push("LockWorkStation failed during the emergency exit".to_owned());
                Err(InfraError::SystemControl {
                    action: "lock_screen",
                    reason: "LockWorkStation failed during the emergency exit".to_owned(),
                })
            }
        },
        || {
            reset_hotkey_tracker();
            let token = with_lifecycle(|c| {
                c.force_target_off("Physical emergency exit from privacy mode", now);
                crate::platform::privacy_lifecycle::PrivacyTransitionToken {
                    generation: c.generation(),
                    requested: PrivacyScreenMode::Off,
                }
            });
            let result = super::teardown_and_confirm_on_gui_thread(
                curtain_hwnds,
                pending_reclaim,
                token,
                now,
            );
            teardown_result = Some(result);
        },
    );

    let now = Instant::now();
    let mut merged_errors = Vec::new();
    if let Some(reason) = relight_failed.borrow().clone() {
        merged_errors.push(reason);
    }
    if !relight_confirmed.get() && relight_failed.borrow().is_none() {
        merged_errors.push("The physical display has not been confirmed as lit yet".to_owned());
    }
    merged_errors.extend(emergency_notes.borrow().iter().cloned());
    if let Err(err) = &sequence_result {
        merged_errors.push(err.to_string());
    }
    if let Some(Err(err)) = &teardown_result {
        merged_errors.push(err.to_string());
    }
    if let Some(Ok(())) = teardown_result
        && !with_lifecycle(|c| c.ledger().needs_cleanup_on_exit())
        && relight_confirmed.get()
        && merged_errors.is_empty()
    {
        with_lifecycle(|c| {
            let phase = c.note_emergency_exit(Ok(()), now);
            publish_active_mode(c);
            if phase == PrivacyLifecyclePhase::Off
                && let Some(cb) = current_emergency_callback()
            {
                cb();
            }
        });
        crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
        return;
    }
    let merged = if merged_errors.is_empty() {
        "The physical emergency exit still has unconfirmed restore resources".to_owned()
    } else {
        merged_errors.join("; ")
    };
    warn!("物理紧急退出后仍有隐私资源未确认恢复：{merged}");
    with_lifecycle(|c| {
        c.note_emergency_exit(Err(merged), now);
        publish_active_mode(c);
    });
    crate::platform::privacy_lifecycle::notify_privacy_state_push_callbacks();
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
