//! Zero-leak RAII attach guard for the Win32 thread input desktop, shared by the dedicated
//! `SendInput` thread and the DXGI capture thread.
//!
//! Root-cause notes:
//! - Microsoft Win32 `CloseDesktop` states explicitly: if any thread in the calling process is
//!   still attached to that desktop handle,
//!   `CloseDesktop` always returns `FALSE` (`ERROR_BUSY / 170`), leaking 1 kernel `HDESK` handle
//!   every 200ms;
//! - this guard compares the current thread's desktop with the active input desktop name through
//!   `GetUserObjectInformationW(UOI_NAME)`:
//!   on the same desktop it calls `CloseDesktop(new_desk)` directly and skips the redundant
//!   `SetThreadDesktop`;
//!   only on a real desktop switch (such as `Default` <-> `Winlogon`) does it run
//!   `SetThreadDesktop(new_desk)` and release the previous handle no longer used;
//!   on thread exit drop it switches back to `original_desktop` first and then releases
//!   `owned_desktop`, achieving strictly zero handle leaks.
//!
//! @author kongweiguang

use std::{cell::RefCell, mem::size_of_val};

/// Win32 `DF_ALLOWOTHERACCOUNTHOOK` (`0x0001`), matching the input desktop open flag of Sunshine
/// `syncThreadDesktop`.
pub const DF_ALLOWOTHERACCOUNTHOOK_FLAG: u32 = 0x0001;
/// Win32 `GENERIC_ALL` (`0x1000_0000`) desktop access mask.
pub const GENERIC_ALL_DESKTOP_ACCESS: u32 = 0x1000_0000;

/// Win32 thread input desktop RAII attach guard.
pub(crate) struct ThreadDesktopAttachment {
    /// The thread's initial desktop handle (from `GetThreadDesktop(GetCurrentThreadId())`, managed
    /// by the system; `CloseDesktop` must never be called on it).
    original_desktop: isize,
    /// The desktop handle this guard opened through `OpenInputDesktop` and holds for the current
    /// thread through `SetThreadDesktop`.
    owned_desktop: Option<isize>,
}

impl ThreadDesktopAttachment {
    /// Captures the current OS thread's initial desktop handle, establishing a zero-leak baseline.
    pub(crate) fn capture_current() -> Self {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetThreadDesktop(dw_thread_id: u32) -> isize;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThreadId() -> u32;
        }
        // SAFETY: a read-only query of the current thread's associated desktop handle, without
        // transferring ownership.
        let original_desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        Self {
            original_desktop,
            owned_desktop: None,
        }
    }

    /// Syncs the current thread to the active input desktop and returns
    /// `(attached_ok, desktop_name)`.
    pub(crate) fn sync_with_flags(&mut self, open_flags: u32) -> (bool, Option<String>) {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> isize;
            fn SetThreadDesktop(h_desktop: isize) -> i32;
            fn CloseDesktop(h_desktop: isize) -> i32;
            fn GetThreadDesktop(dw_thread_id: u32) -> isize;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThreadId() -> u32;
        }

        // SAFETY: `CloseDesktop` is only called on `OpenInputDesktop` handles that are not attached
        // or have been replaced by a new desktop, preventing `ERROR_BUSY (170)` leaks.
        unsafe {
            let current_desktop = GetThreadDesktop(GetCurrentThreadId());
            let current_name = query_desktop_name(current_desktop);
            let new_desk = OpenInputDesktop(open_flags, 0, GENERIC_ALL_DESKTOP_ACCESS);
            if new_desk == 0 {
                return (false, current_name);
            }
            let new_name = query_desktop_name(new_desk);
            if current_desktop != 0 && new_name.is_some() && new_name == current_name {
                let _ = CloseDesktop(new_desk);
                return (true, new_name);
            }
            let attached = SetThreadDesktop(new_desk) != 0;
            if attached {
                if let Some(old_desk) = self.owned_desktop.replace(new_desk) {
                    let _ = CloseDesktop(old_desk);
                }
                (true, new_name)
            } else {
                let _ = CloseDesktop(new_desk);
                (false, new_name)
            }
        }
    }
}

impl Drop for ThreadDesktopAttachment {
    /// Before the thread exits it restores the initial desktop first and then releases the held
    /// `OpenInputDesktop` handle, so `CloseDesktop` never fails due to being in use.
    fn drop(&mut self) {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SetThreadDesktop(h_desktop: isize) -> i32;
            fn CloseDesktop(h_desktop: isize) -> i32;
        }
        if let Some(old_desk) = self.owned_desktop.take() {
            // SAFETY: switches back to the initial system desktop handle first to detach the thread
            // from `old_desk`, then closes `old_desk` in a pair.
            unsafe {
                if self.original_desktop != 0 {
                    let _ = SetThreadDesktop(self.original_desktop);
                }
                let _ = CloseDesktop(old_desk);
            }
        }
    }
}

/// Reads the `UOI_NAME` of the given Win32 desktop handle (such as `"Default"` / `"Winlogon"`).
unsafe fn query_desktop_name(hdesk: isize) -> Option<String> {
    const UOI_NAME: i32 = 2;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetUserObjectInformationW(
            h_obj: isize,
            n_index: i32,
            pv_info: *mut core::ffi::c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
    }

    if hdesk == 0 {
        return None;
    }
    let mut name_buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            hdesk,
            UOI_NAME,
            name_buf.as_mut_ptr().cast(),
            size_of_val(&name_buf) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = name_buf
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(name_buf.len());
    let name = String::from_utf16_lossy(&name_buf[..end]);
    (!name.trim().is_empty()).then_some(name)
}

thread_local! {
    static THREAD_DESKTOP_ATTACHMENT: RefCell<ThreadDesktopAttachment> =
        RefCell::new(ThreadDesktopAttachment::capture_current());
}

/// Attaches the current clean windowless OS thread safely to the active input desktop and returns
/// `(attached_ok, desktop_name)`.
pub(crate) fn sync_current_thread_to_input_desktop_with_name(
    open_flags: u32,
) -> (bool, Option<String>) {
    THREAD_DESKTOP_ATTACHMENT.with(|cell| cell.borrow_mut().sync_with_flags(open_flags))
}

/// Attaches the current clean windowless OS thread safely to the active input desktop
/// (`DF_ALLOWOTHERACCOUNTHOOK` + `GENERIC_ALL`, with zero `HDESK` handle leaks).
pub fn sync_current_thread_to_input_desktop() -> bool {
    sync_current_thread_to_input_desktop_with_name(DF_ALLOWOTHERACCOUNTHOOK_FLAG).0
}
