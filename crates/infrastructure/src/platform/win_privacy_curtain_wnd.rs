//! Windows 防窥保护幕窗口类注册、`WDA_EXCLUDEFROMCAPTURE` 全屏幕布、Z-order 顶层巡检抬升与系统光标动态显隐。
//!
//! 设计说明：
//! - 先以隐藏态创建覆盖每块监视器的无焦点置顶弹出窗口，严格校验 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 后再显示；
//! - 提供 `are_all_curtains_above` 与 `raise_curtain_windows_topmost` 配合 `SetWinEventHook` 防任务管理器/输入法等置顶窗口抢层；
//! - 运行时动态加载 `Magnification.dll` 执行 `MagShowSystemCursor`，兼容无放大镜组件的 Windows Server Core 环境。
//!
//! @author kongweiguang

#![cfg(windows)]

#[path = "win_privacy_curtain_mag.rs"]
mod mag;

use std::mem::size_of;

use tracing::warn;

pub(crate) use mag::{force_show_windows_system_cursor, set_windows_system_cursor_hidden};

use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, InvalidateRect,
            MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, UpdateWindow,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GW_HWNDNEXT, GetSystemMetrics,
            GetTopWindow, GetWindow, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, PostMessageW,
            RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
            WINDOW_DISPLAY_AFFINITY, WM_APP, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND,
            WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
    core::PCWSTR,
};

use crate::{
    error::InfraError,
    platform::win_privacy_curtain_render::{
        invalidate_curtain_for_dpi_change, paint_curtain_window,
    },
};

pub(crate) const WM_APP_CURTAIN_DISPLAY_CHANGE: u32 = WM_APP + 0x42;
const WDA_EXCLUDE_FROM_CAPTURE: WINDOW_DISPLAY_AFFINITY = WINDOW_DISPLAY_AFFINITY(0x0000_0011);
const HTTRANSPARENT_RESULT: isize = -1;

/// 注册防窥幕布与隐藏控制窗口类并创建当前 GUI 线程专用的隐藏命令窗口。
pub(crate) fn init_window_classes_and_cmd_hwnd() -> Result<(HINSTANCE, HWND), InfraError> {
    // SAFETY: 获取当前进程模块句柄。
    let module = unsafe { GetModuleHandleW(None) }.map_err(|err| InfraError::SystemControl {
        action: "privacy_screen",
        reason: format!("Failed to get the current module handle: {err}"),
    })?;
    let hinstance = HINSTANCE::from(module);
    let curtain_class = to_wide_null("NNDeskPrivacyCurtainWnd");
    let cmd_class = to_wide_null("NNDeskPrivacyCmdWnd");

    let curtain_wc = WNDCLASSW {
        lpfnWndProc: Some(curtain_wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(curtain_class.as_ptr()),
        ..Default::default()
    };
    let cmd_wc = WNDCLASSW {
        lpfnWndProc: Some(cmd_wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(cmd_class.as_ptr()),
        ..Default::default()
    };
    // SAFETY: 注册私有窗口类（重复注册忽略已存在错误）。
    unsafe {
        let _ = RegisterClassW(&curtain_wc);
        let _ = RegisterClassW(&cmd_wc);
    }

    let title = to_wide_null("NNDesk Privacy Command");
    // SAFETY: 创建隐藏控制窗口接收跨线程命令与 `WM_DISPLAYCHANGE`。
    let cmd_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            PCWSTR(cmd_class.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|err| InfraError::SystemControl {
        action: "privacy_screen",
        reason: format!("Failed to create the hidden privacy command window: {err}"),
    })?;
    Ok((hinstance, cmd_hwnd))
}

/// 为当前所有活跃监视器逐一创建带 `WDA_EXCLUDEFROMCAPTURE` 亲和性的全屏置顶防窥幕窗口。
/// 创建中途失败时回收已创建窗口，回收失败的句柄追加到 `pending_reclaim` 保留重试。
pub(crate) fn spawn_curtain_windows_for_all_monitors(
    hinstance: HINSTANCE,
    pending_reclaim: &mut Vec<HWND>,
) -> Result<Vec<HWND>, InfraError> {
    let rects = enumerate_active_monitor_rects()?;
    let class_name = to_wide_null("NNDeskPrivacyCurtainWnd");
    let title = to_wide_null("NNDesk Privacy Curtain");
    let mut created = Vec::with_capacity(rects.len());
    let ex_style =
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;

    let cleanup = |created: &mut Vec<HWND>, pending: &mut Vec<HWND>, reason: &str| {
        if destroy_curtain_windows(created).is_err() {
            pending.append(created);
        }
        InfraError::SystemControl {
            action: "privacy_screen",
            reason: reason.to_owned(),
        }
    };

    for rect in rects {
        let width = rect.right.saturating_sub(rect.left).max(1);
        let height = rect.bottom.saturating_sub(rect.top).max(1);
        // SAFETY: 先以隐藏态创建窗口，完成 `WDA_EXCLUDEFROMCAPTURE` 校验后再显示。
        let hwnd = match unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                rect.left,
                rect.top,
                width,
                height,
                None,
                None,
                Some(hinstance),
                None,
            )
        } {
            Ok(h) => h,
            Err(err) => {
                return Err(cleanup(
                    &mut created,
                    pending_reclaim,
                    &format!("Failed to create the full-screen privacy window: {err}"),
                ));
            }
        };
        created.push(hwnd);

        // SAFETY: 设置不透明分层属性并严格校验 `WDA_EXCLUDEFROMCAPTURE`。
        if let Err(err) = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) } {
            return Err(cleanup(
                &mut created,
                pending_reclaim,
                &format!("Failed to set the privacy window opacity: {err}"),
            ));
        }
        if let Err(err) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDE_FROM_CAPTURE) } {
            return Err(cleanup(
                &mut created,
                pending_reclaim,
                &format!("Enabling WDA_EXCLUDEFROMCAPTURE failed (requires Win10 2004+): {err}"),
            ));
        }
        // SAFETY: 置顶无焦点呈现并立即同步绘制。
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                width,
                height,
                SWP_NOACTIVATE,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = InvalidateRect(Some(hwnd), None, true);
            let _ = UpdateWindow(hwnd);
        }
    }
    Ok(created)
}

/// 检查当前所有防窥幕布窗口在桌面 Z-order 中是否均严格位于外部窗口 `intruder` 之上。
pub(crate) fn are_all_curtains_above(curtains: &[HWND], intruder: HWND) -> bool {
    if curtains.is_empty() {
        return true;
    }
    let mut remaining = curtains.len();
    // SAFETY: 自桌面顶层窗口向下有界扫描 256 层 Z-order。
    let mut current = unsafe { GetTopWindow(None).unwrap_or_default() };
    for _ in 0..256 {
        if current.is_invalid() || current == intruder {
            return false;
        }
        if curtains.contains(&current) {
            remaining -= 1;
            if remaining == 0 {
                return true;
            }
        }
        current = unsafe { GetWindow(current, GW_HWNDNEXT).unwrap_or_default() };
    }
    false
}

/// 将全部防窥幕布窗口无焦点重夺 `HWND_TOPMOST` 最顶层位置。
pub(crate) fn raise_curtain_windows_topmost(curtains: &[HWND]) {
    for &hwnd in curtains {
        if !hwnd.is_invalid() {
            // SAFETY: 不抢占键盘焦点，仅刷新 Z-order 到 `HWND_TOPMOST` 顶部。
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )
            };
        }
    }
}

/// 销毁当前线程已创建的全部防窥幕窗口句柄；失败窗口保留在 `curtain_hwnds` 并返回错误供重试。
pub(crate) fn destroy_curtain_windows(curtain_hwnds: &mut Vec<HWND>) -> Result<(), InfraError> {
    let mut failed = Vec::new();
    for hwnd in curtain_hwnds.drain(..) {
        if hwnd.is_invalid() {
            continue;
        }
        // SAFETY: 仅销毁当前线程创建的幕布窗口。
        if unsafe { DestroyWindow(hwnd) }.is_err() {
            failed.push(hwnd);
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        let remaining = failed.len();
        *curtain_hwnds = failed;
        Err(InfraError::SystemControl {
            action: "privacy_screen",
            reason: format!(
                "Destroying the privacy curtain windows failed ({remaining} window handles kept for retry)"
            ),
        })
    }
}

struct MonitorEnumState {
    rects: Vec<RECT>,
    incomplete: bool,
}

/// 枚举当前桌面所有活跃监视器的像素矩形；任一监视器信息读取失败均标记不完整并报错，
/// 绝不静默跳过退化成单屏成功覆盖。
fn enumerate_active_monitor_rects() -> Result<Vec<RECT>, InfraError> {
    let mut state = MonitorEnumState {
        rects: Vec::new(),
        incomplete: false,
    };
    let ptr = (&mut state as *mut MonitorEnumState) as isize;
    // SAFETY: 同步枚举当前所有监视器矩形，状态对象在调用期间存活。
    let enumerated =
        unsafe { EnumDisplayMonitors(None, None, Some(monitor_enum_proc), LPARAM(ptr)).as_bool() };
    if !enumerated || state.incomplete {
        return Err(InfraError::SystemControl {
            action: "privacy_screen",
            reason: "The display monitor enumeration is incomplete; refused to cover only some of the screens".to_owned(),
        });
    }
    if state.rects.is_empty() {
        // SAFETY: 无监视器枚举结果时退回完整虚拟桌面边界覆盖。
        unsafe {
            let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            state.rects.push(RECT {
                left,
                top,
                right: left.saturating_add(width),
                bottom: top.saturating_add(height),
            });
        }
    }
    Ok(state.rects)
}

/// `EnumDisplayMonitors` 系统回调：收集每块在线监视器的 `rcMonitor` 屏幕矩形；
/// 任一 `GetMonitorInfoW` 失败都标记枚举不完整，不能静默跳过变成少屏成功。
unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> windows::core::BOOL {
    let state_ptr = lparam.0 as *mut MonitorEnumState;
    if state_ptr.is_null() {
        return windows::core::BOOL(0);
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmonitor, &mut info).as_bool() } {
        unsafe { (*state_ptr).rects.push(info.rcMonitor) };
    } else {
        unsafe { (*state_ptr).incomplete = true };
    }
    windows::core::BOOL(1)
}

/// 隐藏命令窗口过程：将系统 `WM_DISPLAYCHANGE` 合并转发为自定义 `WM_APP_CURTAIN_DISPLAY_CHANGE`。
unsafe extern "system" fn cmd_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DISPLAYCHANGE {
        let _ = unsafe {
            PostMessageW(
                Some(hwnd),
                WM_APP_CURTAIN_DISPLAY_CHANGE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 防窥幕布窗口过程：拦截点击激活与命中测试实现无焦点穿透，并在 `WM_PAINT` 自绘防窥画面。
unsafe extern "system" fn curtain_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT_RESULT),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            paint_curtain_window(hwnd);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            if let Err(err) = sync_curtain_rect_to_monitor(hwnd) {
                warn!("防窥幕布响应 DPI 变化同步几何失败，已请求重建：{err}");
                crate::platform::win_privacy_curtain_gui::request_curtain_rebuild_from_window();
            }
            invalidate_curtain_for_dpi_change(hwnd);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// `WM_DPICHANGED` 后重新查询所属监视器物理矩形并同步全屏覆盖几何；失败必须返回错误供重建。
fn sync_curtain_rect_to_monitor(hwnd: HWND) -> Result<(), InfraError> {
    // SAFETY: 查询最近显示器信息。
    let hmonitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmonitor, &mut info).as_bool() } {
        return Err(InfraError::SystemControl {
            action: "privacy_screen",
            reason: "Failed to read the monitor info after the DPI change".to_owned(),
        });
    }
    let rect = info.rcMonitor;
    let width = rect.right.saturating_sub(rect.left).max(1);
    let height = rect.bottom.saturating_sub(rect.top).max(1);
    // SAFETY: 使用同一线程创建的幕布窗口同步新物理矩形，不激活抢占焦点。
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.left,
            rect.top,
            width,
            height,
            SWP_NOACTIVATE,
        )
    }
    .map_err(|err| InfraError::SystemControl {
        action: "privacy_screen",
        reason: format!("Failed to sync the curtain window geometry after the DPI change: {err}"),
    })
}

/// 将 UTF-8 字符串编码为以 NUL 结尾的宽字符数组供 Win32 W 系列 API 使用。
fn to_wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
