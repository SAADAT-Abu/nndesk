//! Windows `CF_HDROP` native clipboard file list read/write implementation (mounted as an internal
//! platform submodule of `clipboard_files`).
//!
//! @author kongweiguang

use std::{ffi::c_void, mem::size_of, path::PathBuf, ptr};

use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

use super::MAX_CLIPBOARD_FILES_COUNT;
use crate::error::InfraError;

const CF_HDROP_FORMAT: u32 = 15;
const GMEM_MOVEABLE_ZERO: u32 = 0x0002 | 0x0040;

/// Standard 20-byte Win32 `DROPFILES` header (`f_wide = 1` means a UTF-16LE double-NUL list
/// follows).
#[repr(C)]
struct RawDropFilesHeader {
    p_files: u32,
    pt_x: i32,
    pt_y: i32,
    f_nc: i32,
    f_wide: i32,
}

#[link(name = "user32")]
unsafe extern "system" {
    /// Opens the Windows system clipboard to read or write data.
    fn OpenClipboard(hwnd_new_owner: isize) -> i32;
    /// Closes the system clipboard previously opened by the current thread.
    fn CloseClipboard() -> i32;
    /// Empties the system clipboard and makes the current thread take ownership.
    fn EmptyClipboard() -> i32;
    /// Non-blocking check of whether the system clipboard contains data in the given format.
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    /// Gets the data handle of the given format in the system clipboard.
    fn GetClipboardData(format: u32) -> isize;
    /// Writes a global memory handle of the given format and hands it over to the system clipboard.
    fn SetClipboardData(format: u32, mem: isize) -> isize;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    /// Allocates a movable global memory block for passing through the clipboard.
    fn GlobalAlloc(flags: u32, bytes: usize) -> isize;
    /// Locks a global memory block and returns a read/write raw pointer.
    fn GlobalLock(mem: isize) -> *mut u8;
    /// Unlocks a global memory block.
    fn GlobalUnlock(mem: isize) -> i32;
    /// Frees the global memory block when handing it over to the system clipboard fails.
    fn GlobalFree(mem: isize) -> isize;
}

struct ClipboardOpenGuard;

impl Drop for ClipboardOpenGuard {
    /// Makes sure the clipboard lock is closed when leaving scope, paired with a successful
    /// `OpenClipboard`.
    fn drop(&mut self) {
        // SAFETY: closed in a pair with a successful `OpenClipboard`.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Reads the `CF_HDROP` local file path list in the Windows system clipboard (at most
/// `MAX_CLIPBOARD_FILES_COUNT` entries).
pub(super) fn read_cf_hdrop() -> Result<Vec<PathBuf>, InfraError> {
    // SAFETY: first checks non-blockingly whether the `CF_HDROP` format exists, avoiding needlessly
    // grabbing the clipboard lock.
    if unsafe { IsClipboardFormatAvailable(CF_HDROP_FORMAT) } == 0 {
        return Ok(Vec::new());
    }
    if unsafe { OpenClipboard(0) } == 0 {
        return Err(InfraError::Clipboard {
            reason: "Failed to open the Windows clipboard to read CF_HDROP".to_owned(),
        });
    }
    let _guard = ClipboardOpenGuard;

    let raw_handle = unsafe { GetClipboardData(CF_HDROP_FORMAT) };
    if raw_handle == 0 {
        return Ok(Vec::new());
    }
    let hdrop = HDROP(raw_handle as *mut c_void);
    // SAFETY: `0xFFFF_FFFF` queries the number of files in the `HDROP`.
    let count = unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, None) } as usize;
    let capped = count.min(MAX_CLIPBOARD_FILES_COUNT);
    let mut files = Vec::with_capacity(capped);
    for idx in 0..capped {
        let char_len = unsafe { DragQueryFileW(hdrop, idx as u32, None) } as usize;
        if char_len == 0 {
            continue;
        }
        let mut buf = vec![0u16; char_len + 1];
        let copied = unsafe { DragQueryFileW(hdrop, idx as u32, Some(&mut buf)) } as usize;
        if copied > 0 {
            files.push(PathBuf::from(String::from_utf16_lossy(&buf[..copied])));
        }
    }
    Ok(files)
}

/// Writes a local file path list into the Windows system clipboard `CF_HDROP` as a UTF-16LE
/// `DROPFILES` struct.
pub(super) fn write_cf_hdrop(paths: &[PathBuf]) -> Result<(), InfraError> {
    let mut wide_list: Vec<u16> = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        if s.contains('\0') {
            return Err(InfraError::Clipboard {
                reason: "Clipboard file paths cannot contain embedded NUL characters".to_owned(),
            });
        }
        wide_list.extend(s.encode_utf16());
        wide_list.push(0);
    }
    wide_list.push(0);

    let header_size = size_of::<RawDropFilesHeader>();
    let payload_bytes = wide_list.len() * size_of::<u16>();
    let total_bytes = header_size + payload_bytes;

    // SAFETY: allocates movable global memory for `SetClipboardData` to hand over to the system.
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE_ZERO, total_bytes) };
    if hmem == 0 {
        return Err(InfraError::Clipboard {
            reason: "Failed to allocate CF_HDROP global memory".to_owned(),
        });
    }
    let ptr_mem = unsafe { GlobalLock(hmem) };
    if ptr_mem.is_null() {
        let _ = unsafe { GlobalFree(hmem) };
        return Err(InfraError::Clipboard {
            reason: "Failed to lock CF_HDROP global memory".to_owned(),
        });
    }

    // SAFETY: `total_bytes` exactly holds the 20-byte `RawDropFilesHeader` and the double-NUL wide
    // character array.
    unsafe {
        let header = RawDropFilesHeader {
            p_files: header_size as u32,
            pt_x: 0,
            pt_y: 0,
            f_nc: 0,
            f_wide: 1,
        };
        ptr::write_unaligned(ptr_mem.cast::<RawDropFilesHeader>(), header);
        ptr::copy_nonoverlapping(
            wide_list.as_ptr().cast::<u8>(),
            ptr_mem.add(header_size),
            payload_bytes,
        );
        let _ = GlobalUnlock(hmem);
    }

    if unsafe { OpenClipboard(0) } == 0 {
        let _ = unsafe { GlobalFree(hmem) };
        return Err(InfraError::Clipboard {
            reason: "Failed to open the Windows clipboard to write CF_HDROP".to_owned(),
        });
    }
    let _guard = ClipboardOpenGuard;
    let _ = unsafe { EmptyClipboard() };
    // SAFETY: after `SetClipboardData` succeeds ownership of `hmem` belongs to the Windows
    // clipboard, and on failure this function calls `GlobalFree`.
    if unsafe { SetClipboardData(CF_HDROP_FORMAT, hmem) } == 0 {
        let _ = unsafe { GlobalFree(hmem) };
        return Err(InfraError::Clipboard {
            reason: "SetClipboardData(CF_HDROP) failed".to_owned(),
        });
    }
    Ok(())
}
