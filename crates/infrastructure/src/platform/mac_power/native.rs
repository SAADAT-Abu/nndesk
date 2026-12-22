//! macOS native power bridge: IOKit `IOPMAssertion`, `login.framework` lock screen and AppleEvents
//! logout/reboot/shutdown.
//!
//! Design trade-off: compiled only for `target_os = "macos"`; every `unsafe` is limited to
//! RAII-wrapped CoreFoundation/IOKit
//! calls, with errors mapped uniformly to `InfraError::SystemControl`, leaving it to upper
//! submodules to decide whether to convert into `AppError`.
//!
//! @author kongweiguang

use std::{
    ffi::{CString, c_void},
    process::Command,
    ptr,
};

use crate::error::InfraError;

type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFTypeRef = *const c_void;
type CFStringEncoding = u32;

const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
/// `kIOPMUserActiveLocal` (IOKit `IOPMLib.h`): declares local user activity to light up a sleeping
/// macOS display immediately.
const K_IOPM_USER_ACTIVE_LOCAL: u32 = 0;

const LOGIN_FRAMEWORK_CANDIDATES: [&str; 2] = [
    "/System/Library/PrivateFrameworks/login.framework/Versions/Current/login",
    "/System/Library/PrivateFrameworks/login.framework/login",
];

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: CFStringEncoding,
        is_external_representation: u8,
    ) -> CFStringRef;
    fn CFRelease(cf: CFTypeRef);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        assertion_type: CFStringRef,
        assertion_level: u32,
        assertion_name: CFStringRef,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionDeclareUserActivity(
        assertion_name: CFStringRef,
        user_type: u32,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

/// RAII wrapper of `CFStringRef`, guaranteeing `CFRelease` is called on leaving scope.
struct OwnedCfString(CFStringRef);

impl OwnedCfString {
    /// Creates a CFString from UTF-8 bytes; returns a structured error on length overflow or when
    /// the system returns a null pointer.
    fn from_str(text: &str) -> Result<Self, InfraError> {
        let num_bytes = isize::try_from(text.len()).map_err(|_| InfraError::SystemControl {
            action: "mac_cfstring",
            reason: "String length exceeds the CFIndex range".to_owned(),
        })?;
        // SAFETY: `text.as_ptr()` is a valid UTF-8 byte slice, and the returned non-null object is
        // released in a pair by `Drop`.
        let ptr_ref = unsafe {
            CFStringCreateWithBytes(
                ptr::null(),
                text.as_ptr(),
                num_bytes,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        if ptr_ref.is_null() {
            return Err(InfraError::SystemControl {
                action: "mac_cfstring",
                reason: "Failed to create the CoreFoundation CFString".to_owned(),
            });
        }
        Ok(Self(ptr_ref))
    }
}

impl Drop for OwnedCfString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is owned by `CFStringCreateWithBytes` and released only once.
            unsafe { CFRelease(self.0) };
        }
    }
}

/// RAII guard of the `dlopen` library handle, guaranteeing the handle is closed on leaving scope.
struct OwnedDlHandle(*mut c_void);

impl Drop for OwnedDlHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned successfully by `libc::dlopen` and is closed only once.
            unsafe {
                libc::dlclose(self.0);
            }
        }
    }
}

/// Declares one local user activity to actively wake a screen-off/sleeping macOS display, returning
/// an assertion ID the caller is responsible for releasing.
pub(super) fn declare_user_activity(reason: &str) -> Result<u32, InfraError> {
    let cf_reason = OwnedCfString::from_str(reason)?;
    let mut assertion_id: u32 = 0;
    // SAFETY: `cf_reason` is valid during the call, and `assertion_id` is a valid writable stack
    // variable.
    let status = unsafe {
        IOPMAssertionDeclareUserActivity(cf_reason.0, K_IOPM_USER_ACTIVE_LOCAL, &mut assertion_id)
    };
    if status == 0 {
        Ok(assertion_id)
    } else {
        Err(InfraError::SystemControl {
            action: "mac_display_wake",
            reason: format!("IOKit IOPMAssertionDeclareUserActivity failed (IOReturn={status})"),
        })
    }
}

/// Creates an IOKit power assertion of the given type and returns the assertion ID.
pub(super) fn create_pm_assertion(assertion_type: &str, reason: &str) -> Result<u32, InfraError> {
    let cf_type = OwnedCfString::from_str(assertion_type)?;
    let cf_reason = OwnedCfString::from_str(reason)?;
    let mut assertion_id: u32 = 0;
    // SAFETY: both `CFStringRef`s are valid during the call, and `assertion_id` is a valid writable
    // stack variable.
    let status = unsafe {
        IOPMAssertionCreateWithName(
            cf_type.0,
            K_IOPM_ASSERTION_LEVEL_ON,
            cf_reason.0,
            &mut assertion_id,
        )
    };
    if status == 0 {
        Ok(assertion_id)
    } else {
        Err(InfraError::SystemControl {
            action: "mac_sleep_inhibit",
            reason: format!(
                "IOKit IOPMAssertionCreateWithName({assertion_type}) failed (IOReturn={status})"
            ),
        })
    }
}

/// Releases the IOKit power assertion with the given ID.
pub(super) fn release_pm_assertion(assertion_id: u32) -> Result<(), InfraError> {
    // SAFETY: `assertion_id` is a valid assertion handle previously returned by
    // `IOPMAssertionCreateWithName`.
    let status = unsafe { IOPMAssertionRelease(assertion_id) };
    if status == 0 {
        Ok(())
    } else {
        Err(InfraError::SystemControl {
            action: "mac_sleep_inhibit",
            reason: format!(
                "IOKit IOPMAssertionRelease({assertion_id}) failed (IOReturn={status})"
            ),
        })
    }
}

/// Prefers calling `SACLockScreenImmediate` through `dlopen(login.framework)` for a real lock
/// screen; falls back to `pmset displaysleepnow` on failure.
pub(super) fn lock_screen() -> Result<(), InfraError> {
    if try_sac_lock_screen_immediate().is_ok() {
        return Ok(());
    }
    run_command_checked("lock_screen", "pmset", &["displaysleepnow"]).or_else(|_| {
        run_command_checked(
            "lock_screen",
            "osascript",
            &[
                "-e",
                r#"tell application "System Events" to keystroke "q" using {control down, command down}"#,
            ],
        )
    })
}

/// Dynamically loads `login.framework` and calls `SACLockScreenImmediate()` to lock the current
/// login session immediately.
fn try_sac_lock_screen_immediate() -> Result<(), InfraError> {
    let symbol_name =
        CString::new("SACLockScreenImmediate").map_err(|_| InfraError::SystemControl {
            action: "lock_screen",
            reason: "Failed to build the SACLockScreenImmediate symbol name".to_owned(),
        })?;
    for candidate in LOGIN_FRAMEWORK_CANDIDATES {
        let Ok(c_path) = CString::new(candidate) else {
            continue;
        };
        // SAFETY: `c_path` is NUL-terminated, loading the system framework with `RTLD_LAZY`.
        let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_LAZY) };
        if handle.is_null() {
            continue;
        }
        let _guard = OwnedDlHandle(handle);
        // SAFETY: `handle` is valid, and `symbol_name` is NUL-terminated.
        let symbol = unsafe { libc::dlsym(handle, symbol_name.as_ptr()) };
        if symbol.is_null() {
            continue;
        }
        // SAFETY: the signature of `SACLockScreenImmediate` in Apple's `login.framework` is
        // `void SACLockScreenImmediate(void)`.
        let lock_fn =
            unsafe { std::mem::transmute::<*const c_void, unsafe extern "C" fn()>(symbol) };
        // SAFETY: as above, `_guard` keeps the library handle alive during the call.
        unsafe { lock_fn() };
        return Ok(());
    }
    Err(InfraError::SystemControl {
        action: "lock_screen",
        reason: "Failed to load login.framework::SACLockScreenImmediate".to_owned(),
    })
}

/// Gracefully logs out the current macOS GUI session through AppleEvents.
pub(super) fn sign_out() -> Result<(), InfraError> {
    run_command_checked(
        "sign_out",
        "osascript",
        &["-e", r#"tell application "System Events" to log out"#],
    )
}

/// Prefers a graceful reboot through AppleEvents, falling back to `shutdown -r now` when needed.
pub(super) fn restart() -> Result<(), InfraError> {
    run_command_checked(
        "restart",
        "osascript",
        &["-e", r#"tell application "System Events" to restart"#],
    )
    .or_else(|_| run_command_checked("restart", "/sbin/shutdown", &["-r", "now"]))
}

/// Prefers a graceful shutdown through AppleEvents, falling back to `shutdown -h now` when needed.
pub(super) fn shutdown() -> Result<(), InfraError> {
    run_command_checked(
        "shutdown",
        "osascript",
        &["-e", r#"tell application "System Events" to shut down"#],
    )
    .or_else(|_| run_command_checked("shutdown", "/sbin/shutdown", &["-h", "now"]))
}

/// Runs an external system command and checks the exit code, attaching an stderr summary on
/// failure.
fn run_command_checked(
    action: &'static str,
    program: &str,
    args: &[&str],
) -> Result<(), InfraError> {
    let output =
        Command::new(program)
            .args(args)
            .output()
            .map_err(|err| InfraError::SystemControl {
                action,
                reason: format!("Running {program} failed: {err}"),
            })?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(InfraError::SystemControl {
            action,
            reason: format!(
                "{program} returned a non-zero exit code ({}): {}",
                output.status,
                stderr.trim()
            ),
        })
    }
}
