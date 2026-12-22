//! Low-level FFI wrappers of macOS `ApplicationServices` (`AXUIElement`) and `CoreFoundation` /
//! `CoreGraphics`.
//!
//! Design constraints:
//! - before any external call, `AXIsProcessTrusted()` must be checked through
//!   [`ensure_accessibility_trusted`];
//! - every constructed or copied `AXUIElement` must have a `0.15s` timeout
//!   (`AXUIElementSetMessagingTimeout`) set immediately,
//!   so unresponsive target apps cannot hang the host thread;
//! - every CoreFoundation object with `+1` ownership is managed by the [`CfOwned`] RAII, ruling out
//!   leaks on error paths.
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

use std::{ffi::c_void, ptr, sync::OnceLock};

use super::MAC_AX_MESSAGING_TIMEOUT_SECS;
use crate::{error::InfraError, platform::viewport_ledger::WindowRect};

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type CFBooleanRef = *const c_void;
type AXUIElementRef = *const c_void;
type AXValueRef = *const c_void;
type CGEventSourceRef = *const c_void;
type CGEventRef = *const c_void;
type CFIndex = isize;
type CFTypeID = usize;
type AXError = i32;

const K_AX_ERROR_SUCCESS: AXError = 0;
const K_AX_VALUE_TYPE_CGPOINT: u32 = 1;
const K_AX_VALUE_TYPE_CGSIZE: u32 = 2;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;
const K_VK_ANSI_EQUAL: u16 = 0x18;
const K_VK_ANSI_MINUS: u16 = 0x1B;
const MAX_ZOOM_KEY_REPEAT: u32 = 12;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    fn CFBooleanGetTypeID() -> CFTypeID;
    fn CFBooleanGetValue(boolean: CFBooleanRef) -> u8;
    fn CFArrayGetTypeID() -> CFTypeID;
    fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> CFTypeRef;
    fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: u32,
        is_external_representation: u8,
    ) -> CFStringRef;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCreateApplication(pid: libc::pid_t) -> AXUIElementRef;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> AXError;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut libc::pid_t) -> AXError;
    fn AXValueGetTypeID() -> CFTypeID;
    fn AXValueCreate(the_type: u32, value_ptr: *const c_void) -> AXValueRef;
    fn AXValueGetValue(value: AXValueRef, the_type: u32, value_ptr: *mut c_void) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventPost(tap: u32, event: CGEventRef);
}

type GetWindowFn = unsafe extern "C" fn(AXUIElementRef, *mut u32) -> AXError;

/// RAII wrapper of CoreFoundation `+1` ownership, calling `CFRelease` automatically on leaving
/// scope.
pub(super) struct CfOwned(CFTypeRef);

impl CfOwned {
    /// Takes over a pointer allocated by a Create/Copy API that owns a `+1` reference count.
    fn from_owned(raw: CFTypeRef) -> Option<Self> {
        if raw.is_null() { None } else { Some(Self(raw)) }
    }

    /// Increments the reference count of a borrowed pointer once and turns it into exclusive
    /// management.
    fn retain(raw: CFTypeRef) -> Option<Self> {
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` is confirmed non-null and comes from a valid CoreFoundation container, and
        // calling `CFRetain` follows the CF reference counting rules.
        let retained = unsafe { CFRetain(raw) };
        Self::from_owned(retained)
    }

    /// Returns the underlying read-only pointer without transferring ownership.
    pub(super) fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        // SAFETY: `self.0` is always non-null and this instance exclusively owns one `+1`
        // CoreFoundation reference count.
        unsafe { CFRelease(self.0) };
    }
}

/// Checks the current process has been granted macOS Accessibility authorization; refuses every AX
/// operation directly when not.
pub(super) fn ensure_accessibility_trusted() -> Result<(), InfraError> {
    // SAFETY: `AXIsProcessTrusted` is a parameterless read-only system permission query.
    let trusted = unsafe { AXIsProcessTrusted() };
    if !trusted {
        return Err(InfraError::PermissionDenied {
            action: "mac_window_fit",
            reason: "The macOS Accessibility permission is missing; refusing to call AXUIElement"
                .to_owned(),
        });
    }
    Ok(())
}

/// Applies a unified 0.15s IPC message timeout to any `AXUIElement`, so a hung target process
/// cannot block the host.
fn apply_messaging_timeout(element: AXUIElementRef) {
    // SAFETY: `element` is a non-null valid `AXUIElementRef`, and the timeout value is the finite
    // positive float 0.15s.
    let _ = unsafe { AXUIElementSetMessagingTimeout(element, MAC_AX_MESSAGING_TIMEOUT_SECS) };
}

/// Builds a UTF-8 `CFStringRef` wrapper for passing AX attribute names and action names.
fn cf_string(text: &str) -> Result<CfOwned, InfraError> {
    let len = CFIndex::try_from(text.len())
        .map_err(|_| InfraError::invalid_input("ax_attr", "CFString length overflowed"))?;
    // SAFETY: `text.as_ptr()` is valid within `len` bytes, and passing null for `alloc` uses the
    // default allocator.
    let raw = unsafe {
        CFStringCreateWithBytes(
            ptr::null(),
            text.as_ptr(),
            len,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    CfOwned::from_owned(raw).ok_or_else(|| InfraError::SystemControl {
        action: "mac_cf_string",
        reason: format!("Failed to create CFString: {text}"),
    })
}

/// Dynamically resolves the private but long-stable `_AXUIElementGetWindow`, for an exact
/// one-to-one mapping between `AXUIElement` and `CGWindowID`.
fn get_window_id_of(element: AXUIElementRef) -> Option<u32> {
    static RESOLVER: OnceLock<Option<GetWindowFn>> = OnceLock::new();
    let func = (*RESOLVER.get_or_init(|| {
        // SAFETY: the `RTLD_DEFAULT` lookup only reads symbol addresses of the linked
        // `ApplicationServices`, running no code.
        let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"_AXUIElementGetWindow".as_ptr()) };
        if sym.is_null() {
            None
        } else {
            // SAFETY: `_AXUIElementGetWindow` in macOS ApplicationServices follows the
            // `AXError (*)(AXUIElementRef, CGWindowID *)` C ABI.
            Some(unsafe { std::mem::transmute::<*mut c_void, GetWindowFn>(sym) })
        }
    }))?;
    let mut wid = 0u32;
    // SAFETY: `element` is a valid `AXUIElementRef`, and `wid` is a writable `u32` on the stack.
    let status = unsafe { func(element, &mut wid) };
    (status == K_AX_ERROR_SUCCESS && wid != 0).then_some(wid)
}

/// Reads the given attribute of an `AXUIElement` and returns a managed `+1` object; returns `None`
/// when missing or timed out.
fn copy_attr(element: AXUIElementRef, attr: &str) -> Option<CfOwned> {
    let key = cf_string(attr).ok()?;
    let mut value: CFTypeRef = ptr::null();
    // SAFETY: `element` and `key` are valid, and `value` is a stack pointer receiving the output.
    let status = unsafe { AXUIElementCopyAttributeValue(element, key.as_ptr(), &mut value) };
    if status != K_AX_ERROR_SUCCESS {
        return None;
    }
    CfOwned::from_owned(value)
}

/// Checks that a `CfOwned` really is an `AXUIElement`, mounting the 0.15s message timeout
/// immediately after confirming.
fn into_ax_element(obj: CfOwned) -> Option<CfOwned> {
    // SAFETY: `obj.as_ptr()` is non-null, and calling the CF/AX type ID comparison functions has no
    // side effects.
    let is_ax = unsafe { CFGetTypeID(obj.as_ptr()) == AXUIElementGetTypeID() };
    if !is_ax {
        return None;
    }
    apply_messaging_timeout(obj.as_ptr());
    Some(obj)
}

/// Reads the focused window of the current foreground app, returning `(pid, cg_window_id)`.
pub(super) fn foreground_window_pid_and_id() -> Result<Option<(i32, u32)>, InfraError> {
    ensure_accessibility_trusted()?;
    // SAFETY: `AXUIElementCreateSystemWide` returns a `+1` system-wide AX handle.
    let Some(sys) = CfOwned::from_owned(unsafe { AXUIElementCreateSystemWide() }) else {
        return Ok(None);
    };
    apply_messaging_timeout(sys.as_ptr());

    let Some(app) = copy_attr(sys.as_ptr(), "AXFocusedApplication").and_then(into_ax_element)
    else {
        return Ok(None);
    };
    let mut pid: libc::pid_t = 0;
    // SAFETY: `app` is a valid `AXUIElementRef`, and `pid` is a writable stack pointer.
    if unsafe { AXUIElementGetPid(app.as_ptr(), &mut pid) } != K_AX_ERROR_SUCCESS || pid <= 0 {
        return Ok(None);
    }
    let window = copy_attr(app.as_ptr(), "AXFocusedWindow")
        .and_then(into_ax_element)
        .or_else(|| copy_attr(app.as_ptr(), "AXMainWindow").and_then(into_ax_element));
    let Some(window) = window else {
        return Ok(None);
    };
    Ok(get_window_id_of(window.as_ptr()).map(|wid| (pid, wid)))
}

/// Creates an app-level `AXUIElement` and sets the 0.15s timeout immediately.
fn create_app_element(pid: i32) -> Option<CfOwned> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: `pid > 0` is a legal POSIX process ID, returning an `AXUIElementRef` with `+1`
    // ownership.
    let app = CfOwned::from_owned(unsafe { AXUIElementCreateApplication(pid) })?;
    apply_messaging_timeout(app.as_ptr());
    Some(app)
}

/// Looks up the exact `CGWindowID` among all AX windows of the target process (`AXWindows` +
/// `AXFocusedWindow` + `AXMainWindow`).
///
/// Design trade-off: it never degrades to `windows[0]`, so the wrong window of a multi-window app
/// is not operated on by mistake.
pub(super) fn find_window_element(pid: i32, target_wid: u32) -> Option<(CfOwned, CfOwned)> {
    let app = create_app_element(pid)?;
    if let Some(array) = copy_attr(app.as_ptr(), "AXWindows") {
        // SAFETY: `array.as_ptr()` is non-null, and it is confirmed to really be a `CFArray` before
        // iterating elements.
        if unsafe { CFGetTypeID(array.as_ptr()) == CFArrayGetTypeID() } {
            // SAFETY: `array` has been confirmed to be a `CFArrayRef`.
            let count = unsafe { CFArrayGetCount(array.as_ptr()) };
            for idx in 0..count {
                // SAFETY: `0 <= idx < count`, returning a borrowed element pointer within the
                // array.
                let raw = unsafe { CFArrayGetValueAtIndex(array.as_ptr(), idx) };
                if let Some(elem) = CfOwned::retain(raw).and_then(into_ax_element)
                    && get_window_id_of(elem.as_ptr()) == Some(target_wid)
                {
                    return Some((app, elem));
                }
            }
        }
    }
    for attr in ["AXFocusedWindow", "AXMainWindow"] {
        if let Some(elem) = copy_attr(app.as_ptr(), attr).and_then(into_ax_element)
            && get_window_id_of(elem.as_ptr()) == Some(target_wid)
        {
            return Some((app, elem));
        }
    }
    None
}

/// Reads a window's global point coordinate rect (`AXPosition` + `AXSize`).
pub(super) fn read_window_rect(window: AXUIElementRef) -> Option<WindowRect> {
    let pos_val = copy_attr(window, "AXPosition")?;
    let size_val = copy_attr(window, "AXSize")?;
    // SAFETY: both returned values are checked to be `AXValueRef` before unpacking them into
    // `CGPoint`/`CGSize`.
    let types_ok = unsafe {
        CFGetTypeID(pos_val.as_ptr()) == AXValueGetTypeID()
            && CFGetTypeID(size_val.as_ptr()) == AXValueGetTypeID()
    };
    if !types_ok {
        return None;
    }
    let mut point = CGPoint::default();
    let mut size = CGSize::default();
    // SAFETY: the pointer types strictly match `K_AX_VALUE_TYPE_CGPOINT` /
    // `K_AX_VALUE_TYPE_CGSIZE`.
    let ok = unsafe {
        AXValueGetValue(
            pos_val.as_ptr(),
            K_AX_VALUE_TYPE_CGPOINT,
            (&raw mut point).cast::<c_void>(),
        ) != 0
            && AXValueGetValue(
                size_val.as_ptr(),
                K_AX_VALUE_TYPE_CGSIZE,
                (&raw mut size).cast::<c_void>(),
            ) != 0
    };
    if !ok {
        return None;
    }
    Some(WindowRect::new(
        point.x.round() as i32,
        point.y.round() as i32,
        size.width.round() as i32,
        size.height.round() as i32,
    ))
}

/// Reads boolean AX attributes (such as `AXMinimized`, `AXFullScreen`); returns `false` when the
/// attribute is missing.
pub(super) fn read_bool_attr(window: AXUIElementRef, attr: &str) -> bool {
    let Some(val) = copy_attr(window, attr) else {
        return false;
    };
    // SAFETY: `CFBooleanGetTypeID()` is checked before unpacking, so a non-boolean object is never
    // passed to `CFBooleanGetValue`.
    unsafe {
        CFGetTypeID(val.as_ptr()) == CFBooleanGetTypeID() && CFBooleanGetValue(val.as_ptr()) != 0
    }
}

/// Writes boolean AX attributes.
pub(super) fn set_bool_attr(
    element: AXUIElementRef,
    attr: &str,
    value: bool,
    action: &'static str,
) -> Result<(), InfraError> {
    let key = cf_string(attr)?;
    // SAFETY: `kCFBooleanTrue`/`kCFBooleanFalse` are process-wide read-only static CoreFoundation
    // constants.
    let cf_bool = unsafe {
        if value {
            kCFBooleanTrue
        } else {
            kCFBooleanFalse
        }
    };
    // SAFETY: `element`, `key` and `cf_bool` are all legal and valid.
    let status = unsafe { AXUIElementSetAttributeValue(element, key.as_ptr(), cf_bool) };
    if status != K_AX_ERROR_SUCCESS {
        return Err(InfraError::SystemControl {
            action,
            reason: format!("Failed to set AX attribute {attr} (AXError={status})"),
        });
    }
    Ok(())
}

/// Sets the window rect in three steps `AXSize` -> `AXPosition` -> `AXSize`, avoiding the macOS
/// problem of a single size set being clamped by the old screen across screens.
pub(super) fn set_window_rect(window: AXUIElementRef, rect: WindowRect) -> Result<(), InfraError> {
    let size = CGSize {
        width: f64::from(rect.width.max(1)),
        height: f64::from(rect.height.max(1)),
    };
    let point = CGPoint {
        x: f64::from(rect.x),
        y: f64::from(rect.y),
    };
    // SAFETY: passes valid pointers to `CGSize`/`CGPoint` on the stack, and `AXValueCreate` copies
    // the value and returns a `+1` object.
    let size_val = CfOwned::from_owned(unsafe {
        AXValueCreate(K_AX_VALUE_TYPE_CGSIZE, (&raw const size).cast::<c_void>())
    })
    .ok_or_else(|| InfraError::SystemControl {
        action: "mac_set_rect",
        reason: "Failed to create the AXSize AXValue".to_owned(),
    })?;
    // SAFETY: as above.
    let pos_val = CfOwned::from_owned(unsafe {
        AXValueCreate(K_AX_VALUE_TYPE_CGPOINT, (&raw const point).cast::<c_void>())
    })
    .ok_or_else(|| InfraError::SystemControl {
        action: "mac_set_rect",
        reason: "Failed to create the AXPosition AXValue".to_owned(),
    })?;

    let size_key = cf_string("AXSize")?;
    let pos_key = cf_string("AXPosition")?;
    // SAFETY: every pointer is valid and within this function's lifetime; the three-step order
    // (size->pos->size) matches the reference implementation.
    let s1 = unsafe { AXUIElementSetAttributeValue(window, size_key.as_ptr(), size_val.as_ptr()) };
    // SAFETY: as above.
    let s2 = unsafe { AXUIElementSetAttributeValue(window, pos_key.as_ptr(), pos_val.as_ptr()) };
    // SAFETY: as above.
    let s3 = unsafe { AXUIElementSetAttributeValue(window, size_key.as_ptr(), size_val.as_ptr()) };
    if s2 != K_AX_ERROR_SUCCESS || (s1 != K_AX_ERROR_SUCCESS && s3 != K_AX_ERROR_SUCCESS) {
        return Err(InfraError::SystemControl {
            action: "mac_set_rect",
            reason: format!(
                "Failed to set the AX window position/size (s1={s1}, s2={s2}, s3={s3})"
            ),
        });
    }
    Ok(())
}

/// Activates and raises the window, then sends `Cmd+=` / `Cmd+-` font size events.
pub(super) fn send_cmd_zoom_steps(
    app: AXUIElementRef,
    window: AXUIElementRef,
    steps: i32,
) -> Result<(), InfraError> {
    if steps == 0 {
        return Ok(());
    }
    let _ = set_bool_attr(app, "AXFrontmost", true, "mac_send_zoom_steps");
    let _ = set_bool_attr(window, "AXMinimized", false, "mac_send_zoom_steps");
    let _ = set_bool_attr(window, "AXMain", true, "mac_send_zoom_steps");
    let _ = set_bool_attr(window, "AXFocused", true, "mac_send_zoom_steps");
    if let Ok(raise) = cf_string("AXRaise") {
        // SAFETY: `window` and `raise` are both valid, and a failed `AXRaise` action causes no
        // memory issues.
        let _ = unsafe { AXUIElementPerformAction(window, raise.as_ptr()) };
    }

    // SAFETY: creates the system HID event source, returning a `+1` CoreFoundation object.
    let source = CfOwned::from_owned(unsafe {
        CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE)
    })
    .ok_or_else(|| InfraError::SystemControl {
        action: "mac_send_zoom_steps",
        reason: "Failed to create CGEventSource".to_owned(),
    })?;
    let keycode = if steps > 0 {
        K_VK_ANSI_EQUAL
    } else {
        K_VK_ANSI_MINUS
    };
    let count = steps.unsigned_abs().min(MAX_ZOOM_KEY_REPEAT);

    for _ in 0..count {
        // SAFETY: `source` is a valid `CGEventSourceRef`, and the returned keyboard event is
        // released by `CfOwned`.
        let down = CfOwned::from_owned(unsafe {
            CGEventCreateKeyboardEvent(source.as_ptr(), keycode, true)
        })
        .ok_or_else(|| InfraError::SystemControl {
            action: "mac_send_zoom_steps",
            reason: "Failed to create the CGEvent key-down event".to_owned(),
        })?;
        // SAFETY: as above.
        let up = CfOwned::from_owned(unsafe {
            CGEventCreateKeyboardEvent(source.as_ptr(), keycode, false)
        })
        .ok_or_else(|| InfraError::SystemControl {
            action: "mac_send_zoom_steps",
            reason: "Failed to create the CGEvent key-up event".to_owned(),
        })?;
        // SAFETY: `down`/`up` are valid `CGEventRef`s just created, posted to the HID event stream
        // after attaching the Command modifier.
        unsafe {
            CGEventSetFlags(down.as_ptr(), K_CG_EVENT_FLAG_MASK_COMMAND);
            CGEventSetFlags(up.as_ptr(), K_CG_EVENT_FLAG_MASK_COMMAND);
            CGEventPost(K_CG_HID_EVENT_TAP, down.as_ptr());
            CGEventPost(K_CG_HID_EVENT_TAP, up.as_ptr());
        }
    }
    Ok(())
}
