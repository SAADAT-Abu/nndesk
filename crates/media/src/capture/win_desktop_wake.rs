//! Windows module for actively waking a dark screen, attaching to the active input desktop thread
//! and classifying recoverable DXGI capture errors.
//!
//! Design and constraints:
//! - **Thread-local desktop following**: Win32 `SetThreadDesktop` applies strictly to the calling
//!   thread and requires the thread to have created no windows or hooks;
//!   so the dedicated capture OS thread (`nndesk-host-vram` / `nndesk-host-media`) must call
//!   `sync_current_thread_to_input_desktop()` itself
//!   on initialization and rebuild, fully replacing the ineffective practice of switching desktops
//!   from a random Tokio thread pool thread;
//! - **Active wakeup without disturbing the user**: in the dark screen state it first notifies the
//!   power manager through `SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)`,
//!   then injects a zero-displacement relative mouse pulse `SendInput(MOUSEEVENTF_MOVE, 0, 0)` into
//!   the current input desktop to light the DPMS / Modern Standby
//!   display and DWM compositor, neither moving the cursor nor triggering keys;
//! - **Zero `Cargo.lock` drift**: reuses the same lightweight `extern "system"` declarations as
//!   `win_sendinput.rs`, adding no extra crate dependencies.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

/// Win32 `E_ACCESSDENIED` (`0x80070005`): common on the lock screen secure desktop, UAC, or when
/// DWM pauses compositing right after the display goes dark.
pub const HRESULT_E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
/// Win32 `DXGI_ERROR_ACCESS_LOST` (`0x887A0026`): the duplication handle becomes invalid due to a
/// desktop switch, mode change or lock/unlock.
pub const HRESULT_DXGI_ERROR_ACCESS_LOST: i32 = 0x887A_0026_u32 as i32;
/// Win32 `DXGI_ERROR_INVALID_CALL` (`0x887A0001`): a brief handle state mismatch at the moment of a
/// display or desktop switch.
pub const HRESULT_DXGI_ERROR_INVALID_CALL: i32 = 0x887A_0001_u32 as i32;
/// Win32 `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE` (`0x887A0022`): the output is in low power or the
/// duplication session is temporarily unavailable.
pub const HRESULT_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE: i32 = 0x887A_0022_u32 as i32;
/// Win32 `DXGI_ERROR_UNSUPPORTED` (`0x887A0004`): duplication is momentarily unsupported right
/// after the display wakes or during a transition desktop (such as a fullscreen switch/dark screen
/// recovery).
pub const HRESULT_DXGI_ERROR_UNSUPPORTED: i32 = 0x887A_0004_u32 as i32;
/// Win32 `DXGI_ERROR_SESSION_DISCONNECTED` (`0x887A0028`): a transitional state during a brief
/// console session reconnect or fast user switching.
pub const HRESULT_DXGI_ERROR_SESSION_DISCONNECTED: i32 = 0x887A_0028_u32 as i32;

/// DXGI startup wakeup and retry budget (tiered by whether the current process has `SYSTEM`
/// privileges, balancing patience when waking a system service with fast errors for normal users on
/// the lock screen).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureRetryBudget {
    /// Maximum attempts during startup (including the first attempt).
    pub max_attempts: u32,
    /// Fixed backoff interval between two retries.
    pub retry_interval: Duration,
    /// Minimum cooldown interval for triggering display wakeup pulses during consecutive retries,
    /// avoiding high-frequency repeated injection.
    pub wake_cooldown: Duration,
}

/// Pure function: returns whether a given Win32 `HRESULT` is a transient access state recoverable
/// from lock screen/secure desktop/display sleep/desktop switch.
///
/// Design and historical compatibility: `DXGI_ERROR_UNSUPPORTED` is explicitly excluded, so
/// deterministic lack of support on RDP/virtual machines/basic display drivers
/// is not mistaken for a lock screen transition and retried forever; this set is used only for
/// runtime recovery and delayed startup recovery decisions.
pub const fn is_transient_dxgi_capture_hresult(hresult: i32) -> bool {
    matches!(
        hresult,
        HRESULT_E_ACCESSDENIED
            | HRESULT_DXGI_ERROR_ACCESS_LOST
            | HRESULT_DXGI_ERROR_INVALID_CALL
            | HRESULT_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
            | HRESULT_DXGI_ERROR_SESSION_DISCONNECTED
    )
}

/// Pure function: returns whether a given `HRESULT` is a deterministic unsupported/adapter or
/// feature level incompatibility error;
/// such errors cannot heal by waiting for an unlock and must be returned promptly for the upper
/// layer to degrade transparently to GDI.
pub const fn is_deterministic_dxgi_unsupported_hresult(hresult: i32) -> bool {
    matches!(hresult, HRESULT_DXGI_ERROR_UNSUPPORTED)
}

/// Pure function: returns whether a given Win32 `HRESULT` belongs to the set of errors where "wake
/// the display + switch input desktop + rebuild duplication" may be tried.
///
/// Note: the compatibility check for `DXGI_ERROR_UNSUPPORTED` is kept for existing diagnostics and
/// tests;
/// whether entering the delayed recovery state is allowed must be further filtered by
/// `should_defer_dxgi_startup_recovery_for_hresult`.
pub const fn is_recoverable_dxgi_capture_hresult(hresult: i32) -> bool {
    is_transient_dxgi_capture_hresult(hresult) || is_deterministic_dxgi_unsupported_hresult(hresult)
}

/// Pure function: computes the DXGI startup wakeup retry budget by the current process's privilege
/// level.
///
/// Trade-offs:
/// - `SYSTEM` service mode has `Winlogon` access, so a lenient window of about 2.4 seconds (20 x
///   120ms) is given for recovering from dark screen wakeups or DP hot plugs;
/// - normal user mode gets about 600ms (6 x 100ms) to cover the lighting time of "screen dark but
///   not locked", and if it really is on the lock screen secure desktop it quickly surfaces clear
///   guidance instead of hanging for a long time.
pub const fn startup_capture_retry_budget(is_system_privilege: bool) -> CaptureRetryBudget {
    if is_system_privilege {
        CaptureRetryBudget {
            max_attempts: 20,
            retry_interval: Duration::from_millis(120),
            wake_cooldown: Duration::from_millis(800),
        }
    } else {
        CaptureRetryBudget {
            max_attempts: 6,
            retry_interval: Duration::from_millis(100),
            wake_cooldown: Duration::from_millis(500),
        }
    }
}

/// Pure function: decides whether a new round of display wakeup pulses should be started under the
/// cooldown window constraint.
pub fn should_trigger_wake_pulse(
    last_wake: Option<Instant>,
    now: Instant,
    cooldown: Duration,
) -> bool {
    match last_wake {
        None => true,
        Some(prev) => now.saturating_duration_since(prev) >= cooldown,
    }
}

/// Tries to attach the current OS thread safely to the active input desktop and returns the desktop
/// name (reusing the thread-local RAII guard to prevent `CloseDesktop` `ERROR_BUSY` leaks).
#[cfg(windows)]
pub fn sync_current_thread_to_input_desktop() -> Option<String> {
    let (attached, name) =
        crate::input::win_sendinput_worker::sync_current_thread_to_input_desktop_with_name(0);
    if !attached {
        tracing::debug!("当前线程 SetThreadDesktop 未切换（可能已附着目标桌面或存在窗口句柄）");
    }
    name
}

/// Non-Windows platforms need no Win32 thread desktop switching.
#[cfg(not(windows))]
pub fn sync_current_thread_to_input_desktop() -> Option<String> {
    None
}

/// Actively wakes a Windows display and DWM compositor in the dark/low power state:
/// 1. triggers a transient power wakeup request with
///    `SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)`;
/// 2. tries to attach the current thread to the active input desktop (including the `Winlogon` lock
///    screen desktop under `LocalSystem`);
/// 3. injects one zero-displacement relative mouse pulse `SendInput(MOUSEEVENTF_MOVE, dx=0, dy=0)`
///    to light the physical display without moving the cursor.
#[cfg(windows)]
pub fn wake_windows_display() -> bool {
    use std::mem::size_of;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
    };

    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    // SAFETY: a transient wakeup pulse (without `ES_CONTINUOUS`), which never locks the calling
    // thread's power state for long.
    let power_ok =
        unsafe { SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED) } != 0;
    let _ = sync_current_thread_to_input_desktop();

    let pulse = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: crate::input::NNDESK_INJECTED_EXTRA_INFO,
            },
        },
    }];
    // SAFETY: a single-element contiguous stack slice, with `cbSize` matching `size_of::<INPUT>()`
    // exactly.
    let input_ok = unsafe { SendInput(&pulse, size_of::<INPUT>() as i32) } > 0;
    power_ok || input_ok
}

/// Empty implementation on non-Windows platforms.
#[cfg(not(windows))]
pub fn wake_windows_display() -> bool {
    false
}

/// Returns whether the current process is running in a Windows RDP remote desktop session
/// (`SM_REMOTESESSION != 0`):
/// Microsoft's official documentation states DXGI Desktop Duplication is unsupported in RDP
/// sessions (always returning `0x887A0004`),
/// so recognizing it early allows switching to GDI capture in 0ms, avoiding seconds of handshake
/// time wasted on multi-level fallbacks.
pub fn is_windows_remote_session() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
        // SAFETY: `GetSystemMetrics(SM_REMOTESESSION)` is a pure read-only system metric query with
        // no side effects.
        unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Returns whether the current process runs at `LocalSystem` or a higher integrity level (used to
/// decide the startup retry leniency budget).
#[cfg(windows)]
pub(crate) fn is_current_process_system_privilege() -> bool {
    crate::input::win_sendinput::current_process_privilege().is_some_and(|(_, priv_info)| {
        priv_info.integrity_rid >= crate::input::win_sendinput::SECURITY_MANDATORY_SYSTEM_RID
    })
}
