//! Windows OLE 虚拟文件剪贴板格式注册与 `FILEGROUPDESCRIPTORW` / 自回环标记 `HGLOBAL` 媒介构造辅助。
//!
//! 设计约束：
//! - `FILEDESCRIPTORW` 在 Win32 ABI 中为 `packed(1)`，写入 `HGLOBAL` 一律使用 `ptr::write_unaligned` 避免未对齐 UB；
//! - 目录节点（`desc.is_directory()`）设置 `FILE_ATTRIBUTE_DIRECTORY` 且省略 `FD_FILESIZE`，使 Explorer 原生创建空目录；
//! - 剪贴板挂载同步注册并暴露 `NNDeskVirtualClipboardOrigin` 私有标记格式，供本机剪贴板轮询无锁识别并跳过回环。
//!
//! @author kongweiguang

use std::{
    mem::{ManuallyDrop, size_of},
    ptr,
    sync::OnceLock,
};

use windows::{
    Win32::{
        Foundation::{E_OUTOFMEMORY, FILETIME, GlobalFree},
        Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
        System::{
            Com::{STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL},
            DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW},
            Memory::{GHND, GlobalAlloc, GlobalLock, GlobalUnlock},
        },
        UI::Shell::{
            CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI,
            FD_UNICODE, FD_WRITESTIME, FILEDESCRIPTORW,
        },
    },
    core::{PCWSTR, Result as WinResult},
};

use super::{encode_file_descriptor_utf16, unix_secs_to_win32_filetime};
use crate::{
    error::InfraError,
    platform::virtual_file_source::{VirtualFileDescriptor, WIN_VIRTUAL_CLIPBOARD_ORIGIN_FORMAT},
};

const ORIGIN_MARKER_MAGIC: &[u8; 8] = b"NNDKVCLP";

static CF_FILE_DESCRIPTOR_W: OnceLock<u16> = OnceLock::new();
static CF_FILE_CONTENTS: OnceLock<u16> = OnceLock::new();
static CF_VIRTUAL_ORIGIN: OnceLock<u16> = OnceLock::new();

/// 注册并获取 `CFSTR_FILEDESCRIPTORW` 的 Win32 剪贴板格式编号。
pub(crate) fn clipboard_format_file_descriptor_w() -> Result<u16, InfraError> {
    if let Some(&cached) = CF_FILE_DESCRIPTOR_W.get() {
        return Ok(cached);
    }
    // SAFETY: `CFSTR_FILEDESCRIPTORW` 为静态 NUL 结尾 UTF-16 常量字符串指针。
    let id = unsafe { RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) };
    cache_registered_format(id, &CF_FILE_DESCRIPTOR_W, "CFSTR_FILEDESCRIPTORW")
}

/// 注册并获取 `CFSTR_FILECONTENTS` 的 Win32 剪贴板格式编号。
pub(crate) fn clipboard_format_file_contents() -> Result<u16, InfraError> {
    if let Some(&cached) = CF_FILE_CONTENTS.get() {
        return Ok(cached);
    }
    // SAFETY: `CFSTR_FILECONTENTS` 为静态 NUL 结尾 UTF-16 常量字符串指针。
    let id = unsafe { RegisterClipboardFormatW(CFSTR_FILECONTENTS) };
    cache_registered_format(id, &CF_FILE_CONTENTS, "CFSTR_FILECONTENTS")
}

/// 注册并获取 `NNDeskVirtualClipboardOrigin` 私有自回环标记剪贴板格式编号。
pub fn clipboard_format_virtual_origin() -> Result<u16, InfraError> {
    if let Some(&cached) = CF_VIRTUAL_ORIGIN.get() {
        return Ok(cached);
    }
    let wide: Vec<u16> = WIN_VIRTUAL_CLIPBOARD_ORIGIN_FORMAT
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` 为合法的 NUL 结尾 UTF-16 字符串切片。
    let id = unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) };
    cache_registered_format(id, &CF_VIRTUAL_ORIGIN, WIN_VIRTUAL_CLIPBOARD_ORIGIN_FORMAT)
}

/// 非阻塞探测当前 Windows 系统剪贴板是否携带 `NNDeskVirtualClipboardOrigin` 标记（无需 `OpenClipboard`）。
pub fn system_clipboard_has_win_virtual_origin() -> bool {
    let Ok(cf) = clipboard_format_virtual_origin() else {
        return false;
    };
    // SAFETY: `IsClipboardFormatAvailable` 为只读无锁系统查询。
    unsafe { IsClipboardFormatAvailable(u32::from(cf)).is_ok() }
}

/// 校验 Win32 `RegisterClipboardFormatW` 返回值并缓存至进程全局 `OnceLock`。
fn cache_registered_format(
    id: u32,
    slot: &'static OnceLock<u16>,
    label: &str,
) -> Result<u16, InfraError> {
    if id == 0 || id > u32::from(u16::MAX) {
        return Err(InfraError::Clipboard {
            reason: format!("Failed to register the {label} clipboard format (returned {id})"),
        });
    }
    let fmt = id as u16;
    let _ = slot.set(fmt);
    Ok(fmt)
}

/// 构造携带 8 字节 `NNDKVCLP` 魔数的 `NNDeskVirtualClipboardOrigin` `HGLOBAL` 媒介。
pub(crate) fn build_origin_marker_medium() -> WinResult<STGMEDIUM> {
    // SAFETY: 分配 8 字节零初始化全局内存块并写入魔数供自回环校验。
    let hglobal = unsafe { GlobalAlloc(GHND, ORIGIN_MARKER_MAGIC.len()) }
        .map_err(|_| windows::core::Error::from(E_OUTOFMEMORY))?;
    // SAFETY: 锁定刚分配的 `hglobal` 并拷贝 8 字节常量。
    let locked = unsafe { GlobalLock(hglobal) }.cast::<u8>();
    if locked.is_null() {
        // SAFETY: 锁定失败时释放 `hglobal`。
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(E_OUTOFMEMORY.into());
    }
    // SAFETY: 目标缓冲精确为 8 字节且不与静态常量重叠。
    unsafe {
        ptr::copy_nonoverlapping(
            ORIGIN_MARKER_MAGIC.as_ptr(),
            locked,
            ORIGIN_MARKER_MAGIC.len(),
        );
        let _ = GlobalUnlock(hglobal);
    }
    Ok(STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: hglobal },
        pUnkForRelease: ManuallyDrop::new(None),
    })
}

/// 将一批虚拟文件/目录描述符序列化为紧凑 `FILEGROUPDESCRIPTORW`（`cItems + N * FILEDESCRIPTORW`）`HGLOBAL` 媒介。
pub(crate) fn build_file_group_descriptor_medium(
    files: &[VirtualFileDescriptor],
) -> WinResult<STGMEDIUM> {
    let header_size = size_of::<u32>();
    let item_size = size_of::<FILEDESCRIPTORW>();
    let total_bytes = files
        .len()
        .checked_mul(item_size)
        .and_then(|bytes| bytes.checked_add(header_size))
        .ok_or_else(|| windows::core::Error::from(E_OUTOFMEMORY))?;

    // SAFETY: `GHND` 分配零初始化可移动全局内存块。
    let hglobal = unsafe { GlobalAlloc(GHND, total_bytes) }
        .map_err(|_| windows::core::Error::from(E_OUTOFMEMORY))?;
    // SAFETY: `hglobal` 刚刚成功分配，锁定后写入 `FILEGROUPDESCRIPTORW`。
    let locked = unsafe { GlobalLock(hglobal) }.cast::<u8>();
    if locked.is_null() {
        // SAFETY: 锁定失败时释放 `hglobal`。
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(E_OUTOFMEMORY.into());
    }

    // SAFETY: `locked` 至少含 `header_size + files.len() * item_size` 字节，按 packed(1) 非对齐写入。
    unsafe {
        ptr::write_unaligned(locked.cast::<u32>(), files.len() as u32);
        let mut cursor = locked.add(header_size);
        for desc in files.iter() {
            let entry = build_win32_file_descriptor(desc);
            ptr::write_unaligned(cursor.cast::<FILEDESCRIPTORW>(), entry);
            cursor = cursor.add(item_size);
        }
        let _ = GlobalUnlock(hglobal);
    }

    Ok(STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: hglobal },
        pUnkForRelease: ManuallyDrop::new(None),
    })
}

/// 构造单条 Win32 `FILEDESCRIPTORW`：普通文件携带 `FD_FILESIZE` + `FILE_ATTRIBUTE_NORMAL`，
/// 文件夹（含空目录）携带 `FILE_ATTRIBUTE_DIRECTORY` 且省略 `FD_FILESIZE` 令 Explorer 原生建目录。
fn build_win32_file_descriptor(desc: &VirtualFileDescriptor) -> FILEDESCRIPTORW {
    let is_dir = desc.is_directory();
    let mut flags = (FD_PROGRESSUI.0 | FD_ATTRIBUTES.0 | FD_UNICODE.0) as u32;
    if !is_dir {
        flags |= FD_FILESIZE.0 as u32;
    }
    let mut write_time = FILETIME::default();
    if let Some(secs) = desc.modified_unix_secs {
        let (low, high) = unix_secs_to_win32_filetime(secs);
        write_time = FILETIME {
            dwLowDateTime: low,
            dwHighDateTime: high,
        };
        flags |= FD_WRITESTIME.0 as u32;
    }

    FILEDESCRIPTORW {
        dwFlags: flags,
        dwFileAttributes: if is_dir {
            FILE_ATTRIBUTE_DIRECTORY.0
        } else {
            FILE_ATTRIBUTE_NORMAL.0
        },
        ftLastWriteTime: write_time,
        nFileSizeHigh: if is_dir { 0 } else { (desc.size >> 32) as u32 },
        nFileSizeLow: if is_dir { 0 } else { desc.size as u32 },
        cFileName: encode_file_descriptor_utf16(&desc.name),
        ..FILEDESCRIPTORW::default()
    }
}
