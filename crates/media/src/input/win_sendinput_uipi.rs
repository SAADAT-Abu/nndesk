//! Windows UIPI (User Interface Privilege Isolation) silent drop detector:
//! solves the root blind spot where, on the default desktop (`winsta0\default`), a low/medium
//! integrity host calling `SendInput` toward a high integrity level window (such as an admin Task
//! Manager)
//! or a `uiAccess=true` window still gets `sent > 0` while the kernel silently drops the input.
//!
//! Performance and robustness constraints:
//! - the current process's own integrity level and `uiAccess` flag are cached once process-wide in
//!   a `OnceLock`; if this process already runs at `SYSTEM` level,
//!   the probe path passes straight through with zero Win32 system calls;
//! - target process PID verdicts are cached with a 5 second TTL and at most 64 entries, so the
//!   240Hz mouse move hot path only needs microsecond-level lookups;
//! - every kernel handle is closed in a pair through the `OwnedHandle` RAII guard, never leaking.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    ffi::c_void,
    mem::size_of,
    ptr,
    sync::OnceLock,
    time::{Duration, Instant},
};

use nndesk_application::AppError;
use windows::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, HWND, POINT},
    System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
        WindowFromPoint,
    },
};

use crate::input::win_sendinput_worker::UIPI_PERMISSION_DENIED_MSG;

/// Windows security integrity level RID constants (aligned with `winnt.h`).
pub const SECURITY_MANDATORY_UNTRUSTED_RID: u32 = 0x0000;
pub const SECURITY_MANDATORY_LOW_RID: u32 = 0x1000;
pub const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;
pub const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;
pub const SECURITY_MANDATORY_SYSTEM_RID: u32 = 0x4000;

const TOKEN_QUERY_ACCESS: u32 = 0x0008;
const TOKEN_INTEGRITY_LEVEL_CLASS: u32 = 25;
const TOKEN_UI_ACCESS_CLASS: u32 = 26;
const PID_PRIVILEGE_CACHE_TTL: Duration = Duration::from_secs(5);
const UNAVAILABLE_PRIVILEGE_CACHE_TTL: Duration = Duration::from_millis(500);
const MAX_PID_PRIVILEGE_CACHE_ENTRIES: usize = 64;

/// UIPI decision attributes of a single Windows process token (the integrity level RID and the
/// `uiAccess` flag).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WinProcessPrivilege {
    pub integrity_rid: u32,
    pub ui_access: bool,
}

/// Probe result of the token of the process owning the target window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetPrivilegeProbe {
    /// Successfully read the target process's integrity level and `uiAccess`.
    Resolved(WinProcessPrivilege),
    /// The system refused opening the target process or token with minimal read-only rights
    /// (`ERROR_ACCESS_DENIED`), meaning the target has higher privileges or PPL protection.
    AccessDenied,
    /// The target window is empty, has exited or the query is temporarily unavailable, so no UIPI
    /// block is falsely reported.
    Unavailable,
}

/// Pure function deciding whether injecting input from the current process into the target window
/// would be silently blocked by Windows UIPI:
/// - this process running at `SYSTEM` or higher integrity, or carrying a signed `uiAccess=true`, is
///   not blocked by default desktop UIPI;
/// - a target integrity level strictly higher than this process is always blocked;
/// - a target at the same integrity level carrying `uiAccess=true` while this process has no
///   `uiAccess` is also blocked;
/// - when this process is below `SYSTEM` (without `uiAccess`) and the minimal rights probe of the
///   target process returns `AccessDenied`, it is treated as blocked.
pub const fn is_uipi_target_blocked(
    self_priv: WinProcessPrivilege,
    target: TargetPrivilegeProbe,
) -> bool {
    if self_priv.integrity_rid >= SECURITY_MANDATORY_SYSTEM_RID || self_priv.ui_access {
        return false;
    }
    match target {
        TargetPrivilegeProbe::Unavailable => false,
        TargetPrivilegeProbe::AccessDenied => true,
        TargetPrivilegeProbe::Resolved(t) => {
            t.integrity_rid > self_priv.integrity_rid
                || (t.integrity_rid == self_priv.integrity_rid
                    && t.ui_access
                    && !self_priv.ui_access)
        }
    }
}

/// Pure function deciding whether either path (the window under the cursor + the current foreground
/// focus window) triggers a Windows UIPI block:
/// - when this process already has `SYSTEM` or higher integrity or carries `uiAccess=true`, neither
///   path is blocked (returns `false`);
/// - otherwise, if either the window under the cursor (`point_target`) or the current foreground
///   focus window (`foreground_target`) is blocked by UIPI,
///   it returns `true`, fully fixing the warning bar flicker when the foreground is still a high
///   privilege window (such as Task Manager) and the mouse slides 1px off it onto the desktop.
pub const fn is_dual_uipi_blocked(
    self_priv: WinProcessPrivilege,
    point_target: TargetPrivilegeProbe,
    foreground_target: TargetPrivilegeProbe,
) -> bool {
    is_uipi_target_blocked(self_priv, point_target)
        || is_uipi_target_blocked(self_priv, foreground_target)
}

/// Pure function wrapping the two-path (window under the cursor + foreground focus window) UIPI
/// check result: either path being blocked returns `AppError::PermissionDenied`.
pub fn check_dual_uipi_targets(
    self_priv: WinProcessPrivilege,
    point_target: TargetPrivilegeProbe,
    foreground_target: TargetPrivilegeProbe,
) -> Result<(), AppError> {
    if is_dual_uipi_blocked(self_priv, point_target, foreground_target) {
        Err(AppError::PermissionDenied(
            UIPI_PERMISSION_DENIED_MSG.to_owned(),
        ))
    } else {
        Ok(())
    }
}

/// Windows UIPI two-path detector for the target window and foreground focus, with a process-wide
/// own privilege cache and a bounded PID cache.
#[derive(Default)]
pub struct UipiTargetProbe {
    pid_cache: HashMap<u32, (bool, Instant)>,
}

impl UipiTargetProbe {
    /// Creates a blank UIPI detector.
    pub fn new() -> Self {
        Self::default()
    }

    /// Detects whether the window hit at the given virtual desktop pixel coordinate and the current
    /// foreground focus window trigger a UIPI block:
    /// after the hit window check returns `Ok(())` it goes on to check `self.check_foreground()`,
    /// returning `PermissionDenied` if either path is blocked;
    /// when this process is already `SYSTEM` or `uiAccess=true` it passes straight through to
    /// `Ok(())` with zero Win32 system calls.
    pub(crate) fn check_point(&mut self, screen_x: i32, screen_y: i32) -> Result<(), AppError> {
        let Some((self_pid, self_priv)) = current_process_privilege() else {
            return Ok(());
        };
        if self_priv.integrity_rid >= SECURITY_MANDATORY_SYSTEM_RID || self_priv.ui_access {
            return Ok(());
        }
        // SAFETY: `WindowFromPoint` and `GetAncestor` are both read-only user32 queries.
        let hwnd = unsafe {
            let raw = WindowFromPoint(POINT {
                x: screen_x,
                y: screen_y,
            });
            if raw.0.is_null() {
                HWND::default()
            } else {
                let root = GetAncestor(raw, GA_ROOT);
                if root.0.is_null() { raw } else { root }
            }
        };
        if !hwnd.0.is_null() {
            self.check_hwnd(hwnd, self_pid, self_priv)?;
        }
        self.check_foreground()
    }

    /// Detects whether the window hit at the current system physical cursor coordinate and the
    /// foreground focus window trigger a UIPI block (for scrolling and button events without
    /// explicit coordinates).
    pub(crate) fn check_cursor_point(&mut self) -> Result<(), AppError> {
        let Some((_, self_priv)) = current_process_privilege() else {
            return Ok(());
        };
        if self_priv.integrity_rid >= SECURITY_MANDATORY_SYSTEM_RID || self_priv.ui_access {
            return Ok(());
        }
        let mut pt = POINT::default();
        // SAFETY: `GetCursorPos` writes into a valid `POINT` on the stack.
        let ok = unsafe { GetCursorPos(&mut pt) }.is_ok();
        if !ok {
            return self.check_foreground();
        }
        self.check_point(pt.x, pt.y)
    }

    /// Detects whether the current foreground focus window triggers a UIPI block (for keyboard,
    /// Unicode text, relative mouse input and the second path check of `check_point`).
    pub(crate) fn check_foreground(&mut self) -> Result<(), AppError> {
        let Some((self_pid, self_priv)) = current_process_privilege() else {
            return Ok(());
        };
        if self_priv.integrity_rid >= SECURITY_MANDATORY_SYSTEM_RID || self_priv.ui_access {
            return Ok(());
        }
        // SAFETY: `GetForegroundWindow` is a read-only user32 query.
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.0.is_null() {
            return Ok(());
        }
        self.check_hwnd(hwnd, self_pid, self_priv)
    }

    /// Runs the two-path cached check on "hit window PID + foreground focus window PID" with an
    /// injectable PID privilege probe:
    /// shared by the production path and external regression tests to verify the two-path
    /// anti-flicker logic, PID TTL cache hits and the zero-probe passthrough for
    /// `SYSTEM`/`uiAccess`.
    pub fn check_dual_pids_with<F>(
        &mut self,
        self_pid: u32,
        self_priv: WinProcessPrivilege,
        point_pid: Option<u32>,
        foreground_pid: Option<u32>,
        mut probe_fn: F,
    ) -> Result<(), AppError>
    where
        F: FnMut(u32) -> TargetPrivilegeProbe,
    {
        if self_priv.integrity_rid >= SECURITY_MANDATORY_SYSTEM_RID || self_priv.ui_access {
            return Ok(());
        }
        if let Some(pid) = point_pid {
            self.check_pid_with(pid, self_pid, self_priv, &mut probe_fn)?;
        }
        if let Some(fg_pid) = foreground_pid {
            self.check_pid_with(fg_pid, self_pid, self_priv, &mut probe_fn)?;
        }
        Ok(())
    }

    fn check_hwnd(
        &mut self,
        hwnd: HWND,
        self_pid: u32,
        self_priv: WinProcessPrivilege,
    ) -> Result<(), AppError> {
        let mut target_pid = 0u32;
        // SAFETY: `hwnd` has been checked to be non-null, and `target_pid` points at a valid stack
        // variable.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
        }
        self.check_pid_with(target_pid, self_pid, self_priv, probe_process_privilege)
    }

    fn check_pid_with<F>(
        &mut self,
        target_pid: u32,
        self_pid: u32,
        self_priv: WinProcessPrivilege,
        mut probe_fn: F,
    ) -> Result<(), AppError>
    where
        F: FnMut(u32) -> TargetPrivilegeProbe,
    {
        if target_pid == 0 || target_pid == self_pid {
            return Ok(());
        }

        let now = Instant::now();
        if let Some(&(blocked, expires_at)) = self.pid_cache.get(&target_pid)
            && now < expires_at
        {
            return if blocked {
                Err(AppError::PermissionDenied(
                    UIPI_PERMISSION_DENIED_MSG.to_owned(),
                ))
            } else {
                Ok(())
            };
        }

        let probe = probe_fn(target_pid);
        let blocked = is_uipi_target_blocked(self_priv, probe);
        let ttl = if matches!(probe, TargetPrivilegeProbe::Unavailable) {
            UNAVAILABLE_PRIVILEGE_CACHE_TTL
        } else {
            PID_PRIVILEGE_CACHE_TTL
        };
        if self.pid_cache.len() >= MAX_PID_PRIVILEGE_CACHE_ENTRIES {
            self.pid_cache.retain(|_, (_, exp)| now < *exp);
            if self.pid_cache.len() >= MAX_PID_PRIVILEGE_CACHE_ENTRIES {
                self.pid_cache.clear();
            }
        }
        self.pid_cache.insert(target_pid, (blocked, now + ttl));
        if blocked {
            Err(AppError::PermissionDenied(
                UIPI_PERMISSION_DENIED_MSG.to_owned(),
            ))
        } else {
            Ok(())
        }
    }
}

/// Caches and reads the current host process's `(pid, WinProcessPrivilege)`; its own integrity
/// level does not change during the process lifetime.
pub fn current_process_privilege() -> Option<(u32, WinProcessPrivilege)> {
    static SELF_PRIV: OnceLock<Option<(u32, WinProcessPrivilege)>> = OnceLock::new();
    *SELF_PRIV.get_or_init(|| {
        // SAFETY: reads the current process pseudo handle and PID and queries its own token
        // read-only.
        let pid = unsafe { GetCurrentProcessId() };
        let proc_handle = unsafe { GetCurrentProcess() };
        match query_token_privilege(proc_handle) {
            TargetPrivilegeProbe::Resolved(priv_info) => Some((pid, priv_info)),
            _ => None,
        }
    })
}

/// Kernel handle RAII guard: `CloseHandle` runs automatically when leaving scope, guaranteeing zero
/// handle leaks.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: only closes exclusive valid handles obtained from `OpenProcess` /
            // `OpenProcessToken`.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

#[repr(C)]
struct TokenMandatoryLabel {
    sid: *mut c_void,
    attributes: u32,
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(
        process_handle: *mut c_void,
        desired_access: u32,
        token_handle: *mut *mut c_void,
    ) -> i32;
    fn GetTokenInformation(
        token_handle: *mut c_void,
        token_information_class: u32,
        token_information: *mut c_void,
        token_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
    fn GetSidSubAuthorityCount(p_sid: *mut c_void) -> *mut u8;
    fn GetSidSubAuthority(p_sid: *mut c_void, n_sub_authority: u32) -> *mut u32;
}

/// Probes the integrity level and `uiAccess` flag of the given `pid` with minimal read-only rights.
fn probe_process_privilege(pid: u32) -> TargetPrivilegeProbe {
    // SAFETY: only requests a read-only `PROCESS_QUERY_LIMITED_INFORMATION` handle, released
    // automatically by `OwnedHandle`.
    let proc_handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => OwnedHandle(h),
        Err(err) => {
            return if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                TargetPrivilegeProbe::AccessDenied
            } else {
                TargetPrivilegeProbe::Unavailable
            };
        }
    };
    query_token_privilege(proc_handle.0)
}

/// Queries `TokenIntegrityLevel` and `TokenUIAccess` from an opened process handle.
fn query_token_privilege(process_handle: HANDLE) -> TargetPrivilegeProbe {
    let mut raw_token: *mut c_void = ptr::null_mut();
    // SAFETY: `process_handle` is valid, and `raw_token` is taken over and released by
    // `OwnedHandle` after success.
    let opened = unsafe { OpenProcessToken(process_handle.0, TOKEN_QUERY_ACCESS, &mut raw_token) };
    if opened == 0 {
        // SAFETY: `GetLastError` is only read when `OpenProcessToken` explicitly returns failure.
        let last_err = unsafe { GetLastError() };
        return if last_err == ERROR_ACCESS_DENIED {
            TargetPrivilegeProbe::AccessDenied
        } else {
            TargetPrivilegeProbe::Unavailable
        };
    }
    if raw_token.is_null() {
        return TargetPrivilegeProbe::Unavailable;
    }
    let token = OwnedHandle(HANDLE(raw_token));

    // A 256-byte `[u64; 32]` zero heap allocation fast path on the stack, meeting the 8-byte
    // alignment requirement of `TOKEN_MANDATORY_LABEL`;
    // it only falls back to growing a `Vec<u64>` and retrying in rare cases of very long SIDs.
    let mut stack_buf = [0u64; 32];
    let mut heap_buf: Vec<u64> = Vec::new();
    let mut ret_len = 0u32;
    // SAFETY: the byte length of `stack_buf` strictly matches its actual capacity.
    let mut ok = unsafe {
        GetTokenInformation(
            token.0.0,
            TOKEN_INTEGRITY_LEVEL_CLASS,
            stack_buf.as_mut_ptr().cast::<c_void>(),
            (stack_buf.len() * size_of::<u64>()) as u32,
            &mut ret_len,
        )
    };
    let label_ptr = if ok != 0 {
        stack_buf.as_ptr()
    } else if ret_len as usize > stack_buf.len() * size_of::<u64>() {
        heap_buf.resize((ret_len as usize).div_ceil(size_of::<u64>()), 0);
        ok = unsafe {
            GetTokenInformation(
                token.0.0,
                TOKEN_INTEGRITY_LEVEL_CLASS,
                heap_buf.as_mut_ptr().cast::<c_void>(),
                (heap_buf.len() * size_of::<u64>()) as u32,
                &mut ret_len,
            )
        };
        heap_buf.as_ptr()
    } else {
        stack_buf.as_ptr()
    };
    if ok == 0 {
        return TargetPrivilegeProbe::Unavailable;
    }

    // SAFETY: after `GetTokenInformation(TokenIntegrityLevel)` succeeds the header is a valid
    // `TokenMandatoryLabel`.
    let integrity_rid = unsafe {
        let label = &*label_ptr.cast::<TokenMandatoryLabel>();
        if label.sid.is_null() {
            return TargetPrivilegeProbe::Unavailable;
        }
        let count_ptr = GetSidSubAuthorityCount(label.sid);
        if count_ptr.is_null() || *count_ptr == 0 {
            return TargetPrivilegeProbe::Unavailable;
        }
        let rid_ptr = GetSidSubAuthority(label.sid, u32::from(*count_ptr - 1));
        if rid_ptr.is_null() {
            return TargetPrivilegeProbe::Unavailable;
        }
        *rid_ptr
    };

    let mut ui_access_raw = 0u32;
    let mut ui_ret_len = 0u32;
    // SAFETY: `TokenUIAccess` returns a single `DWORD (u32)`.
    let ui_ok = unsafe {
        GetTokenInformation(
            token.0.0,
            TOKEN_UI_ACCESS_CLASS,
            (&mut ui_access_raw as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
            &mut ui_ret_len,
        )
    };
    let ui_access = ui_ok != 0 && ui_access_raw != 0;

    TargetPrivilegeProbe::Resolved(WinProcessPrivilege {
        integrity_rid,
        ui_access,
    })
}
