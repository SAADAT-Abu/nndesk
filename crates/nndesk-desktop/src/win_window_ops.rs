//! 原生会话窗口属性操作（精确绑定会话窗口句柄的置顶、100%/80%/60%/40% 不透明度、紧凑迷你窗模式）：
//! - 在 GPUI 打开会话窗口（含独立副屏窗口）时直接提取精确原生句柄（Win32 `HWND`），彻底废除易误判的 `GetForegroundWindow()` 依赖；
//! - 每次调用仍校验 `IsWindow` 与本进程 PID 归属，防止过期句柄越权修改其他窗口；
//! - 按 `(SessionId, Option<u16>)` 独立记忆进入小窗模式前的屏幕矩形，主窗与拆出副屏互不串台。
//!
//! @author kongweiguang

#[path = "win_window_ops_chrome.rs"]
mod chrome;

use nndesk_domain::SessionId;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

pub(crate) use chrome::focus_session;
#[cfg(windows)]
pub use chrome::{
    TaggedConsumptionSnapshot, active_host_controlled_banner_local_press_generation,
    configure_host_controlled_banner_native_window, host_controlled_banner_tagged_consumed_count,
    host_controlled_banner_tagged_consumption_snapshot, is_host_controlled_banner_input_installed,
    position_host_controlled_banner_initial, show_host_controlled_banner_no_activate,
    take_host_controlled_banner_action_authorization,
    take_host_controlled_banner_action_authorization_for_generation,
};
pub use chrome::{
    configure_host_controlled_banner_window, hide_console_window_to_tray,
    restore_console_window_from_tray,
};
#[cfg(windows)]
pub(crate) use chrome::{
    controlled_banner_window_hwnd, position_host_controlled_banner_window_initial,
    show_host_controlled_banner_window_no_activate,
};

#[cfg(windows)]
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

/// 迷你窗逻辑尺寸（96 DPI 基准，与 `windowing` 中 `SESSION_MIN_WIDTH` / `SESSION_MIN_HEIGHT` 对齐）。
const MINI_WINDOW_WIDTH: i32 = 520;
const MINI_WINDOW_HEIGHT: i32 = 340;
/// Windows 100% 缩放标准基准 DPI。
const STANDARD_DPI: f32 = 96.0;

/// 精确绑定的单个远程会话原生窗口目标标识（区分主会话窗与拆出的独立副屏窗口）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct SessionWindowTarget {
    pub session_id: SessionId,
    pub secondary_display_id: Option<u16>,
    pub win32_hwnd: Option<isize>,
    pub x11_window: Option<u64>,
    pub appkit_ns_view: Option<usize>,
}

impl SessionWindowTarget {
    /// 构造尚未关联原生窗口句柄的纯会话逻辑目标（用于无窗口集成测试）。
    pub fn headless(session_id: SessionId) -> Self {
        Self {
            session_id,
            secondary_display_id: None,
            win32_hwnd: None,
            x11_window: None,
            appkit_ns_view: None,
        }
    }

    /// 从 GPUI `Window` 提取真实平台窗口句柄（Win32 `HWND` / AppKit `NSView` / X11 `Window`）并绑定会话与副屏标识。
    pub fn from_gpui_window(
        session_id: SessionId,
        secondary_display_id: Option<u16>,
        window: &gpui_kit::Window,
    ) -> Self {
        let mut win32_hwnd = None;
        let mut x11_window = None;
        let mut appkit_ns_view = None;
        if let Ok(handle) = HasWindowHandle::window_handle(window) {
            match handle.as_raw() {
                RawWindowHandle::Win32(h) => {
                    win32_hwnd = Some(h.hwnd.get());
                }
                RawWindowHandle::AppKit(h) => {
                    appkit_ns_view = Some(h.ns_view.as_ptr() as usize);
                }
                RawWindowHandle::Xlib(h) => {
                    #[cfg(all(target_pointer_width = "64", not(windows)))]
                    let win_id = h.window;
                    #[cfg(any(windows, not(target_pointer_width = "64")))]
                    let win_id = u64::from(h.window);
                    x11_window = Some(win_id);
                }
                RawWindowHandle::Xcb(h) => {
                    x11_window = Some(u64::from(h.window.get()));
                }
                _ => {}
            }
        }
        Self {
            session_id,
            secondary_display_id,
            win32_hwnd,
            x11_window,
            appkit_ns_view,
        }
    }
}

/// 按窗口实际 DPI 计算迷你窗物理像素尺寸（`dpi == 0` 时回退 `1.0` 倍率），
/// 保证 100%/125%/150%/200% 缩放下迷你窗视觉尺寸一致且不被 `WM_GETMINMAXINFO` 夹死。
pub fn scale_mini_window_size_for_dpi(dpi: u32) -> (i32, i32) {
    let scale = if dpi > 0 {
        dpi as f32 / STANDARD_DPI
    } else {
        1.0
    };
    let width = ((MINI_WINDOW_WIDTH as f32) * scale).round() as i32;
    let height = ((MINI_WINDOW_HEIGHT as f32) * scale).round() as i32;
    (width.max(1), height.max(1))
}

/// 读取指定窗口当前 DPI 并换算迷你窗物理宽高（查询失败返回 0 时自动回退 `1.0` 倍率）。
#[cfg(windows)]
fn mini_window_physical_size(hwnd: windows_sys::Win32::Foundation::HWND) -> (i32, i32) {
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    // SAFETY: `hwnd` 已校验有效且归属本进程，`GetDpiForWindow` 为只读 DPI 查询 API。
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    scale_mini_window_size_for_dpi(dpi)
}

/// 窗口屏幕坐标矩形四元组 `(left, top, right, bottom)`。
#[cfg(windows)]
type SavedWindowRect = (i32, i32, i32, i32);

/// 迷你窗保存键：同时携带 `SessionId` 与可选副屏 `display_id`，防止同会话多屏分窗互相覆盖矩形。
#[cfg(windows)]
type WindowRectKey = (SessionId, Option<u16>);

/// 按窗口键保存进入迷你窗前的原始窗口屏幕矩形 `(left, top, right, bottom)`，便于退出时无损恢复。
#[cfg(windows)]
static SAVED_MINI_RECTS: OnceLock<Mutex<HashMap<WindowRectKey, SavedWindowRect>>> = OnceLock::new();

#[cfg(windows)]
fn saved_mini_rects() -> &'static Mutex<HashMap<WindowRectKey, SavedWindowRect>> {
    SAVED_MINI_RECTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 设置精确绑定的远程会话窗口是否置顶（`HWND_TOPMOST` / `HWND_NOTOPMOST`）。
#[cfg(windows)]
pub fn set_session_window_always_on_top(
    target: &SessionWindowTarget,
    enabled: bool,
) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };

    let hwnd = resolve_verified_own_hwnd(target)?;
    let insert_after = if enabled {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    // SAFETY: `hwnd` 为当前会话窗口的真实有效句柄且已核验归属本进程；仅更新 Z-Order。
    let ok = unsafe {
        SetWindowPos(
            hwnd,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    };
    if ok == 0 {
        return Err(
            "Failed to set the session window always on top state (SetWindowPos returned 0)"
                .to_owned(),
        );
    }
    Ok(())
}

/// 设置精确绑定的远程会话窗口整体不透明度（安全夹紧至 `0.4..=1.0`，支持 100%/80%/60%/40%），
/// 并在恢复 `1.0` 时自动卸载 `WS_EX_LAYERED` 消除额外合成开销。
#[cfg(windows)]
pub fn set_session_window_opacity(
    target: &SessionWindowTarget,
    opacity: f32,
) -> Result<(), String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongW, LWA_ALPHA, SetLayeredWindowAttributes, SetWindowLongW,
        WS_EX_LAYERED,
    };

    let hwnd = resolve_verified_own_hwnd(target)?;
    let clamped = if opacity.is_finite() {
        opacity.clamp(0.4, 1.0)
    } else {
        1.0
    };
    let alpha = (clamped * 255.0).round().clamp(0.0, 255.0) as u8;

    // SAFETY: `hwnd` 已校验有效且归属本进程；按 Win32 分层窗口规范原子切换 `WS_EX_LAYERED` 与 Alpha。
    unsafe {
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        let layered_bit = WS_EX_LAYERED as i32;
        if alpha < 255 {
            if (ex_style & layered_bit) == 0 {
                SetWindowLongW(hwnd, GWL_EXSTYLE, ex_style | layered_bit);
            }
            if SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA) == 0 {
                return Err(
                    "Failed to apply the session window opacity (SetLayeredWindowAttributes returned 0)".to_owned(),
                );
            }
        } else if (ex_style & layered_bit) != 0 {
            let _ = SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
            SetWindowLongW(hwnd, GWL_EXSTYLE, ex_style & !layered_bit);
        }
    }
    Ok(())
}

/// 切换精确绑定的远程会话窗口紧凑迷你窗模式（按窗口实际 DPI 缩放的 `520×340` + 自动置顶），
/// 退出时精确还原该窗口进入小窗前的屏幕坐标与宽高。
///
/// 若当前位于 GPUI 主线程输入回调（如 `on_click` / 快捷键）栈内，则将 `SetWindowPos` 投递至后台短线程执行，
/// 避免同步重入 `WndProc(WM_SIZE)` 时因 GPUI `AppCell` 正处于可变借用而静默丢弃 `viewport_size` 更新。
#[cfg(windows)]
pub fn set_session_window_mini_mode(
    target: &SessionWindowTarget,
    enabled: bool,
) -> Result<(), String> {
    use windows_sys::Win32::{
        Foundation::RECT,
        UI::WindowsAndMessaging::{
            GetWindowRect, HWND_NOTOPMOST, HWND_TOPMOST, IsWindow, IsZoomed, SW_RESTORE,
            SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
            ShowWindowAsync,
        },
    };

    let hwnd = resolve_verified_own_hwnd(target)?;
    let (mini_width, mini_height) = mini_window_physical_size(hwnd);
    let key = (target.session_id, target.secondary_display_id);

    let (insert_after, x, y, width, height, flags) = if enabled {
        // SAFETY: `hwnd` 已校验有效且归属本进程，读取当前外框矩形用于退出小窗时还原。
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return Err(
                "Failed to read the session window position (GetWindowRect returned 0)".to_owned(),
            );
        }
        if let Ok(mut guard) = saved_mini_rects().lock() {
            guard
                .entry(key)
                .or_insert((rect.left, rect.top, rect.right, rect.bottom));
        }
        (
            HWND_TOPMOST,
            rect.left,
            rect.top,
            mini_width,
            mini_height,
            SWP_NOACTIVATE,
        )
    } else {
        let saved = saved_mini_rects()
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&key));
        if let Some((left, top, right, bottom)) = saved {
            (
                HWND_NOTOPMOST,
                left,
                top,
                (right - left).max(mini_width),
                (bottom - top).max(mini_height),
                SWP_NOACTIVATE,
            )
        } else {
            (
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        }
    };

    if crate::session_bridge::is_real_gui_thread() {
        let raw_hwnd = hwnd as isize;
        let raw_after = insert_after as isize;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(8));
            let h = raw_hwnd as windows_sys::Win32::Foundation::HWND;
            let after = raw_after as windows_sys::Win32::Foundation::HWND;
            // SAFETY: 先校验窗口存活；从非拥有线程配 `SWP_ASYNCWINDOWPOS` 投递尺寸变更，确保在 GPUI 输入回调退出后处理 `WM_SIZE`。
            unsafe {
                if IsWindow(h) == 0 {
                    return;
                }
                if enabled && IsZoomed(h) != 0 {
                    let _ = ShowWindowAsync(h, SW_RESTORE);
                }
                let _ = SetWindowPos(h, after, x, y, width, height, flags | SWP_ASYNCWINDOWPOS);
            }
        });
        return Ok(());
    }

    // SAFETY: 非 GUI 线程直接同步调整窗口尺寸与置顶层级。
    let ok = unsafe {
        if enabled && IsZoomed(hwnd) != 0 {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        SetWindowPos(hwnd, insert_after, x, y, width, height, flags)
    };
    if ok == 0 {
        return Err(if enabled {
            "Failed to switch the session mini window mode (SetWindowPos returned 0)".to_owned()
        } else {
            "Failed to exit the session mini window mode (SetWindowPos returned 0)".to_owned()
        });
    }
    Ok(())
}

/// 窗口销毁时清理对应会话窗口缓存的迷你窗矩形，防止长生命周期进程残留无用条目。
pub fn clear_saved_mini_window_rect(target: &SessionWindowTarget) {
    #[cfg(windows)]
    if let Ok(mut guard) = saved_mini_rects().lock() {
        guard.remove(&(target.session_id, target.secondary_display_id));
    }
    #[cfg(not(windows))]
    let _ = target;
}

/// 优先校验并返回会话绑定的精确 `HWND`；仅当未注入显式句柄时返回明确未绑定错误（杜绝误改主控台或其他会话窗）。
#[cfg(windows)]
pub(crate) fn resolve_verified_own_hwnd(
    target: &SessionWindowTarget,
) -> Result<windows_sys::Win32::Foundation::HWND, String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};

    let raw = target.win32_hwnd.filter(|val| *val != 0).ok_or_else(|| {
        "The current session is not bound to a valid native window handle yet".to_owned()
    })?;
    let hwnd = raw as windows_sys::Win32::Foundation::HWND;

    // SAFETY: `IsWindow` 与 `GetWindowThreadProcessId` 均为无副作用只读校验，确认句柄存活且属于本进程。
    unsafe {
        if IsWindow(hwnd) == 0 {
            return Err(
                "The target remote session window is closed or its handle is invalid".to_owned(),
            );
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid != std::process::id() {
            return Err("The target window handle does not belong to the current NNDesk process; refused to modify window properties".to_owned());
        }
    }
    Ok(hwnd)
}

/// 兼容旧签名的置顶入口：要求调用方迁移至精确句柄版 `set_session_window_always_on_top`。
pub fn set_foreground_window_always_on_top(enabled: bool) -> Result<(), String> {
    let _ = enabled;
    Err("Change the always on top state through set_session_window_always_on_top bound to the exact session window handle".to_owned())
}

/// 兼容旧签名的透明度入口：要求调用方迁移至精确句柄版 `set_session_window_opacity`。
pub fn set_foreground_window_opacity(opacity: f32) -> Result<(), String> {
    let _ = opacity;
    Err("Change the window opacity through set_session_window_opacity bound to the exact session window handle".to_owned())
}

/// 兼容旧签名的小窗入口：要求调用方迁移至精确句柄版 `set_session_window_mini_mode`。
pub fn set_foreground_window_mini_mode(enabled: bool, session_id: SessionId) -> Result<(), String> {
    set_session_window_mini_mode(&SessionWindowTarget::headless(session_id), enabled)
}

/// macOS 原生窗口置顶操作：直接委托 `mac_window_ops` 调整 `NSWindow.level`。
#[cfg(target_os = "macos")]
pub fn set_session_window_always_on_top(
    target: &SessionWindowTarget,
    enabled: bool,
) -> Result<(), String> {
    crate::mac_window_ops::set_always_on_top(target.appkit_ns_view, enabled)
}

/// macOS 原生窗口不透明度调节：直接委托 `mac_window_ops` 调整 `NSWindow.alphaValue`。
#[cfg(target_os = "macos")]
pub fn set_session_window_opacity(
    target: &SessionWindowTarget,
    opacity: f32,
) -> Result<(), String> {
    crate::mac_window_ops::set_opacity(target.appkit_ns_view, opacity)
}

/// macOS 原生紧凑小窗模式：保存/恢复 `NSWindow.frame` 并自动切换浮动层级。
#[cfg(target_os = "macos")]
pub fn set_session_window_mini_mode(
    target: &SessionWindowTarget,
    enabled: bool,
) -> Result<(), String> {
    crate::mac_window_ops::set_mini_mode(
        target.session_id,
        target.secondary_display_id,
        target.appkit_ns_view,
        enabled,
    )
}

/// 非 Windows/macOS 平台：明确返回不支持说明，绝不静默伪造成功态。
#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_session_window_always_on_top(
    _target: &SessionWindowTarget,
    _enabled: bool,
) -> Result<(), String> {
    Err("This platform does not support native always on top yet".to_owned())
}

/// 非 Windows/macOS 平台：明确返回不支持说明，绝不静默伪造成功态。
#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_session_window_opacity(
    _target: &SessionWindowTarget,
    _opacity: f32,
) -> Result<(), String> {
    Err("This platform does not support native window opacity adjustment yet".to_owned())
}

/// 非 Windows/macOS 平台：明确返回不支持说明，绝不静默伪造成功态。
#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_session_window_mini_mode(
    _target: &SessionWindowTarget,
    _enabled: bool,
) -> Result<(), String> {
    Err("This platform does not support the native compact mini window mode yet".to_owned())
}
