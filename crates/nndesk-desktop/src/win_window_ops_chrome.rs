//! 主控制台托盘显隐与「本机被控中」悬浮胶囊窗的 GPUI 句柄解析、原生窗口属性辅助
//! （`win_window_ops` 子模块）；胶囊定位/生命周期细节见 `win_controlled_banner_layout`。
//!
//! @author kongweiguang

#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[cfg(windows)]
#[path = "win_controlled_banner_input.rs"]
mod controlled_banner_input;
#[cfg(windows)]
#[path = "win_controlled_banner_subclass.rs"]
mod controlled_banner_subclass;
#[cfg(windows)]
#[path = "win_controlled_banner_layout.rs"]
mod layout;

#[cfg(windows)]
pub use layout::{
    TaggedConsumptionSnapshot, active_host_controlled_banner_local_press_generation,
    configure_host_controlled_banner_native_window, host_controlled_banner_tagged_consumed_count,
    host_controlled_banner_tagged_consumption_snapshot, is_host_controlled_banner_input_installed,
    position_host_controlled_banner_initial, show_host_controlled_banner_no_activate,
    take_host_controlled_banner_action_authorization,
    take_host_controlled_banner_action_authorization_for_generation,
};

/// 会话窗口与调用方同属 GPUI 主线程，必须同步还原后再激活，不能排队异步显示。
pub(crate) fn focus_session(window: &mut gpui_kit::Window) {
    #[cfg(windows)]
    if let Some(hwnd) = resolve_verified_gpui_hwnd(window) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SW_RESTORE, ShowWindow};
        focus_in_order(
            unsafe { IsIconic(hwnd) != 0 },
            || unsafe {
                ShowWindow(hwnd, SW_RESTORE);
            },
            || window.activate_window(),
        );
        return;
    }
    window.activate_window();
}

/// 仅最小化时恢复，避免普通聚焦破坏已最大化的布局。
#[cfg(windows)]
fn focus_in_order(iconic: bool, restore: impl FnOnce(), activate: impl FnOnce()) {
    if iconic {
        restore();
    }
    activate();
}

#[cfg(all(test, windows))]
#[path = "../tests/suites/focus_session.rs"]
mod focus_tests;

#[cfg(all(test, windows))]
#[path = "../tests/suites/controlled_banner_input_gesture.rs"]
mod controlled_banner_input_gesture_tests;
#[cfg(all(test, windows))]
#[path = "../tests/suites/controlled_banner_input_layout.rs"]
mod controlled_banner_input_layout_tests;
#[cfg(all(test, windows))]
#[path = "../tests/suites/controlled_banner_input.rs"]
mod controlled_banner_input_tests;

/// 从 GPUI `Window` 提取并核验归属当前进程的 Win32 `HWND`（无效或跨进程句柄一律返回 `None`）。
#[cfg(windows)]
fn resolve_verified_gpui_hwnd(
    window: &gpui_kit::Window,
) -> Option<windows_sys::Win32::Foundation::HWND> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    resolve_verified_own_raw_hwnd(win32.hwnd.get())
}

/// 核验裸句柄存活且归属当前进程；失败一律失败关闭，防止误操作其他进程窗口。
#[cfg(windows)]
fn resolve_verified_own_raw_hwnd(raw_hwnd: isize) -> Option<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};

    if raw_hwnd == 0 {
        return None;
    }
    let hwnd = raw_hwnd as windows_sys::Win32::Foundation::HWND;
    // SAFETY: 只读校验句柄存活且归属当前进程。
    unsafe {
        if IsWindow(hwnd) == 0 {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid != std::process::id() {
            return None;
        }
    }
    Some(hwnd)
}

/// 将主控制台窗口隐藏到系统托盘（Windows 下异步执行 `SW_HIDE` 从任务栏移除但保持进程与被控服务常驻）；
/// 非 Windows 或句柄不可用时返回 `false`，由调用方回退至常规最小化。
pub fn hide_console_window_to_tray(window: &gpui_kit::Window) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindowAsync};

        let Some(hwnd) = resolve_verified_gpui_hwnd(window) else {
            return false;
        };
        // SAFETY: hwnd 已核验；使用 ShowWindowAsync 避免在 WM_CLOSE 回调栈内同步重入 WndProc。
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_HIDE);
        }
        true
    }
    #[cfg(target_os = "macos")]
    {
        crate::mac_window_ops::hide_console_window(window)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = window;
        false
    }
}

/// 将已隐藏至托盘或最小化的主控制台窗口恢复可见（保持隐藏前的最大化/常规尺寸状态）；
/// 返回 `true` 表示本次确实触发了异步恢复显示。
pub fn restore_console_window_from_tray(window: &gpui_kit::Window) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, IsWindowVisible, SW_RESTORE, SW_SHOW, ShowWindowAsync,
        };

        let Some(hwnd) = resolve_verified_gpui_hwnd(window) else {
            return false;
        };
        // SAFETY: hwnd 已核验；仅在最小化或隐藏态投递异步显示消息，避免将最大化窗口误还原为小窗。
        unsafe {
            if IsIconic(hwnd) != 0 {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                return true;
            }
            if IsWindowVisible(hwnd) == 0 {
                let _ = ShowWindowAsync(hwnd, SW_SHOW);
                return true;
            }
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        crate::mac_window_ops::restore_console_window(window)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = window;
        false
    }
}

/// 从 GPUI Window 提取被控胶囊裸句柄；无法提取时返回 None 以便调用方失败关闭授权。
#[cfg(windows)]
pub(crate) fn controlled_banner_window_hwnd(window: &gpui_kit::Window) -> Option<isize> {
    resolve_verified_gpui_hwnd(window).map(|hwnd| hwnd as isize)
}

/// 对 GPUI 被控胶囊窗口执行首次主屏工作区底部居中定位。
#[cfg(windows)]
pub(crate) fn position_host_controlled_banner_window_initial(window: &gpui_kit::Window) -> bool {
    resolve_verified_gpui_hwnd(window)
        .is_some_and(|hwnd| position_host_controlled_banner_initial(hwnd as isize))
}

/// 对 GPUI 被控胶囊窗口执行无焦点延迟显示。
#[cfg(windows)]
pub(crate) fn show_host_controlled_banner_window_no_activate(window: &gpui_kit::Window) -> bool {
    resolve_verified_gpui_hwnd(window)
        .is_some_and(|hwnd| show_host_controlled_banner_no_activate(hwnd as isize))
}

/// 将桌面「本机被控中」悬浮胶囊窗配置为置顶安全提示窗：
/// Windows 保持 HWND_TOPMOST、取消 WDA_EXCLUDEFROMCAPTURE（WDA_NONE）让主控端可见，并安装本地输入保护 subclass；
/// macOS 保持 NSFloatingWindowLevel + NSWindowSharingNone 防采集；Linux 保持现有行为。
pub fn configure_host_controlled_banner_window(window: &gpui_kit::Window) -> bool {
    #[cfg(windows)]
    {
        match resolve_verified_gpui_hwnd(window) {
            Some(hwnd) => configure_host_controlled_banner_native_window(hwnd as isize),
            None => false,
        }
    }
    #[cfg(target_os = "macos")]
    {
        crate::mac_window_ops::configure_controlled_banner(window);
        true
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = window;
        true
    }
}
