//! Windows `Magnification.dll` 进程全局互斥与 RAII 光标显隐控制器。
//!
//! 根因设计（根治并发 `0xC0000374 STATUS_HEAP_CORRUPTION` 堆损坏）：
//! - `Magnification.dll` 内部维护非线程安全的进程级全局状态；并发调用 `MagInitialize` /
//!   `MagUninitialize` 会触发 `Magnification!MagUninitialize -> msvcrt!free -> RtlFreeHeap` 双重释放崩溃；
//! - 本模块以进程全局互斥锁 `MAG_CURSOR_SESSION` 串行化全部 `LoadLibraryW` / `MagInitialize` /
//!   `MagShowSystemCursor` / `MagUninitialize` / `FreeLibrary` 调用，并用 RAII `MagSession` 保证
//!   `MagInitialize`/`MagUninitialize` 与 `LoadLibraryW`/`FreeLibrary` 严格 1:1 配对、零句柄泄漏。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{
    ffi::c_void,
    sync::{Mutex, OnceLock},
};

use windows::Win32::UI::WindowsAndMessaging::{
    SPI_SETCURSORS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};

type MagInitFn = unsafe extern "system" fn() -> i32;
type MagShowFn = unsafe extern "system" fn(i32) -> i32;
type MagUninitFn = unsafe extern "system" fn() -> i32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
}

/// 进程全局串行化的 `Magnification.dll` 活跃会话槽位（持有期间表示系统物理光标已被隐藏）。
static MAG_CURSOR_SESSION: OnceLock<Mutex<Option<MagSession>>> = OnceLock::new();

/// RAII 封装单次成功的 `LoadLibraryW("Magnification.dll")` + `MagInitialize()` 生命周期。
struct MagSession {
    module: *mut c_void,
    mag_show: MagShowFn,
    mag_uninit: MagUninitFn,
}

// SAFETY: `MagSession` 仅驻留于进程全局 `MAG_CURSOR_SESSION` 互斥锁内部，全生命周期严格串行访问，绝不并发解引用。
unsafe impl Send for MagSession {}

impl MagSession {
    /// 动态加载 `Magnification.dll` 并执行 `MagInitialize()`；任意步骤失败立即释放 `HMODULE` 零泄漏。
    fn open() -> Option<Self> {
        let dll: Vec<u16> = "Magnification.dll"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: 动态加载系统 `Magnification.dll`，兼容无放大镜组件的精简 Windows 环境。
        let module = unsafe { LoadLibraryW(dll.as_ptr()) };
        if module.is_null() {
            return None;
        }
        // SAFETY: `module` 为有效库句柄，解析标准导出符号后调用 `MagInitialize()`；失败路径立即 `FreeLibrary`。
        unsafe {
            let init_sym = GetProcAddress(module, c"MagInitialize".as_ptr().cast::<u8>());
            let show_sym = GetProcAddress(module, c"MagShowSystemCursor".as_ptr().cast::<u8>());
            let uninit_sym = GetProcAddress(module, c"MagUninitialize".as_ptr().cast::<u8>());
            if !init_sym.is_null() && !show_sym.is_null() && !uninit_sym.is_null() {
                let mag_init: MagInitFn = std::mem::transmute(init_sym);
                let mag_show: MagShowFn = std::mem::transmute(show_sym);
                let mag_uninit: MagUninitFn = std::mem::transmute(uninit_sym);
                if mag_init() != 0 {
                    return Some(Self {
                        module,
                        mag_show,
                        mag_uninit,
                    });
                }
            }
            let _ = FreeLibrary(module);
        }
        None
    }

    /// 在当前已初始化的 Magnification 会话内切换物理光标可见性。
    fn show_cursor(&self, show: bool) -> bool {
        // SAFETY: 调用方已持有进程全局互斥锁且 `MagInitialize` 已成功，安全执行 `MagShowSystemCursor`。
        unsafe { (self.mag_show)(i32::from(show)) != 0 }
    }
}

impl Drop for MagSession {
    /// 析构时严格 1:1 配对执行 `MagUninitialize()` 与 `FreeLibrary()`，彻底杜绝并发双释放与库句柄泄漏。
    fn drop(&mut self) {
        // SAFETY: 仅在 `MagInitialize` 成功后构造本实例，且在进程全局互斥锁下唯一释放一次。
        unsafe {
            let _ = (self.mag_uninit)();
            let _ = FreeLibrary(self.module);
        }
    }
}

/// 进程全局串行调用 `Magnification.dll` 隐藏或恢复物理屏幕系统鼠标光标（`GetCursorInfo` 仍可供远端采屏读取）。
///
/// 设计约束：恢复时只有在 `MagShowSystemCursor(TRUE)` 真正成功后才释放 `MagSession` 句柄；
/// 失败必须保留会话句柄供下一次重试，绝不可提前 `take()` 导致重试入口丢失。
pub(crate) fn set_windows_system_cursor_hidden(hide: bool) -> bool {
    let mut slot = MAG_CURSOR_SESSION
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if hide {
        if slot.is_some() {
            return true;
        }
        let Some(session) = MagSession::open() else {
            return false;
        };
        if session.show_cursor(false) {
            *slot = Some(session);
            true
        } else {
            false
        }
    } else if let Some(session) = slot.as_ref() {
        if session.show_cursor(true) {
            slot.take();
            true
        } else {
            false
        }
    } else {
        true
    }
}

/// 无条件幂等恢复系统鼠标光标可见性（专供紧急退出、`--state-watchdog` 强杀自愈与冷启动调用）。
pub(crate) fn force_show_windows_system_cursor() {
    {
        let mut slot = MAG_CURSOR_SESSION
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(session) = slot.as_ref() {
            if session.show_cursor(true) {
                slot.take();
            }
        } else if let Some(session) = MagSession::open() {
            let _ = session.show_cursor(true);
        }
    }
    // SAFETY: 通知桌面刷新标准系统光标集作为二次兜底。
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_SETCURSORS,
            0,
            None,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
}
