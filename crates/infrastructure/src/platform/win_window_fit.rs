//! Windows 原物理屏活动窗口就地自适应后端（Win32 `HWND` 实现）。
//!
//! 非 Windows 平台仍暴露同名类型与纯编码辅助函数，但后端方法返回 `Unsupported`，
//! 以便上层跨平台代码无需散布 `#[cfg(windows)]`。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::{ffi::c_void, mem::size_of};

#[cfg(windows)]
use windows::Win32::{
    Foundation::{HWND, LPARAM, RECT, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::{
        Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC,
            MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_OEM_MINUS, VK_OEM_PLUS,
        },
        WindowsAndMessaging::{
            BringWindowToTop, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
            IsIconic, IsWindow, IsZoomed, SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_ERRORONEXIT,
            SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SWP_NOACTIVATE, SWP_NOZORDER,
            SendMessageTimeoutW, SetForegroundWindow, SetWindowPos, ShowWindow, WM_NULL,
        },
    },
};

use crate::{
    error::InfraError,
    platform::viewport_ledger::{WindowFitBackend, WindowRect, WindowState},
};

/// 单次字号调整允许发送的最大快捷键步数，避免异常参数触发长时间输入风暴。
#[cfg(windows)]
const MAX_ZOOM_KEY_REPEAT: u32 = 12;

/// 同步窗口操作前只等待短暂的跨线程响应，避免长期持有账本锁。
#[cfg(windows)]
const WINDOW_RESPONSE_TIMEOUT_MS: u32 = 300;

/// 探测前后核对线程及进程，防止销毁后复用的句柄通过旧探测。
#[cfg(windows)]
fn guarded_window_operation(
    action: &'static str,
    current_thread: u32,
    mut identity: impl FnMut() -> (u32, u32),
    probe: impl FnOnce() -> bool,
    operation: impl FnOnce() -> Result<(), InfraError>,
) -> Result<(), InfraError> {
    let before = identity();
    if before.0 == 0 || before.1 == 0 || before.0 == current_thread {
        return Err(InfraError::SystemControl {
            action,
            reason: "The target window does not exist or is on the current thread, so it cannot be probed safely with a time limit".into(),
        });
    }
    if !probe() {
        return Err(InfraError::SystemControl {
            action,
            reason: format!(
                "The target window did not respond within {WINDOW_RESPONSE_TIMEOUT_MS} ms or has exited"
            ),
        });
    }
    if identity() != before {
        return Err(InfraError::SystemControl {
            action,
            reason: "The target window's thread or process changed during the probe".into(),
        });
    }
    operation()
}

/// 将 Win32 的 `(left, top, right, bottom)` 矩形转换为左上角 + 宽高表示。
///
/// 使用饱和减法防御异常窗口返回的倒置或极端坐标，不在此处钳制负宽高，交给写路径统一处理。
pub const fn rect_from_ltrb(left: i32, top: i32, right: i32, bottom: i32) -> WindowRect {
    WindowRect::new(
        left,
        top,
        right.saturating_sub(left),
        bottom.saturating_sub(top),
    )
}

/// 校验非零的 `window_id` 是否可合法映射为当前指针宽度的 Win32 句柄值。
///
/// 零句柄在 Win32 中代表无窗口，拒绝转换以避免误把空句柄传给 `SetWindowPos` 等 API。
pub fn validate_hwnd_id(window_id: u64) -> Result<usize, InfraError> {
    if window_id == 0 {
        return Err(InfraError::invalid_input(
            "window_id",
            "The Windows window handle cannot be 0",
        ));
    }
    usize::try_from(window_id).map_err(|_| {
        InfraError::invalid_input(
            "window_id",
            "The Windows window handle exceeds this platform's pointer width",
        )
    })
}

/// Windows Win32 窗口就地自适应后端。
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsWindowFitBackend;

impl WindowsWindowFitBackend {
    /// 构造 Windows 窗口后端实例（无状态零开销）。
    pub const fn new() -> Self {
        Self
    }

    /// 将 `window_id` 还原为 `HWND` 并校验窗口当前仍然存活。
    #[cfg(windows)]
    fn resolve_live_hwnd(window_id: u64, action: &'static str) -> Result<HWND, InfraError> {
        let raw = validate_hwnd_id(window_id)?;
        let hwnd = HWND(raw as *mut c_void);
        // SAFETY: `IsWindow` 是 Win32 专用于探测任意句柄值是否对应存活窗口的安全探针，
        // 即使句柄已销毁或失效也会返回 FALSE 而不会解引用非法内存。
        let alive = unsafe { IsWindow(Some(hwnd)).as_bool() };
        if !alive {
            return Err(InfraError::SystemControl {
                action,
                reason: format!(
                    "Target window handle 0x{window_id:x} no longer exists or is closed"
                ),
            });
        }
        Ok(hwnd)
    }

    /// 在同一 HWND 的消息线程响应后才执行同步操作，保持调用方的落位回读语义。
    #[cfg(windows)]
    fn with_responsive_hwnd(
        window_id: u64,
        action: &'static str,
        operation: impl FnOnce(HWND) -> Result<(), InfraError>,
    ) -> Result<(), InfraError> {
        let hwnd = Self::resolve_live_hwnd(window_id, action)?;
        let identity = || {
            let mut pid = 0;
            let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            (thread, pid)
        };
        guarded_window_operation(
            action,
            unsafe { GetCurrentThreadId() },
            identity,
            || unsafe {
                SendMessageTimeoutW(
                    hwnd,
                    WM_NULL,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                    WINDOW_RESPONSE_TIMEOUT_MS,
                    None,
                )
                .0 != 0
            },
            || operation(hwnd),
        )
    }

    /// 构造单个键盘事件的 `INPUT` 结构（按下或抬起），附带扫描码以兼容依赖扫描码的终端与编辑器。
    #[cfg(windows)]
    /// 与输入适配器共享标识，避免缩放组合键经全局钩子再次回传。
    fn make_key_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
        // SAFETY: `MapVirtualKeyW` 为纯查表 API，不涉及指针或外部资源。
        let scan = unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) } as u16;
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: if key_up {
                        KEYEVENTF_KEYUP
                    } else {
                        Default::default()
                    },
                    time: 0,
                    dwExtraInfo: nndesk_application::ports::media::NNDESK_INJECTED_EXTRA_INFO,
                },
            },
        }
    }

    /// 非 Windows 平台统一的不可用错误。
    #[cfg(not(windows))]
    fn unsupported() -> InfraError {
        InfraError::Unsupported {
            feature: "win_window_fit",
            reason: "WindowsWindowFitBackend is only available on Windows".to_owned(),
        }
    }
}

#[cfg(windows)]
impl WindowFitBackend for WindowsWindowFitBackend {
    /// 读取当前前台窗口句柄；桌面锁屏或无前台窗口时返回 `Ok(None)`。
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        // SAFETY: `GetForegroundWindow` 无前置参数，无前台窗口时返回空指针。
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.0.is_null() {
            return Ok(None);
        }
        // SAFETY: `IsWindow` 用于验证刚获取的前台句柄尚未在并发中销毁。
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return Ok(None);
        }
        Ok(Some(hwnd.0 as usize as u64))
    }

    /// 读取窗口所属 PID、物理像素矩形及最大化/最小化态；窗口已销毁时返回 `Ok(None)`。
    /// 还原之前即取得正常态边界，保证首次预写不会持久化最大化外框。
    fn window_state(&self, window_id: u64) -> Result<Option<WindowState>, InfraError> {
        if window_id == 0 {
            return Ok(None);
        }
        let Ok(raw) = usize::try_from(window_id) else {
            return Ok(None);
        };
        let hwnd = HWND(raw as *mut c_void);
        // SAFETY: `IsWindow` 安全探针，校验句柄有效后才继续读取属性。
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return Ok(None);
        }

        let mut pid = 0u32;
        // SAFETY: `pid` 为栈上有效可变引用，`hwnd` 已通过存活校验。
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        let mut rect = RECT::default();
        // SAFETY: `rect` 为栈上有效 `RECT` 结构体，`GetWindowRect` 仅写入四个 `i32` 字段。
        if let Err(err) = unsafe { GetWindowRect(hwnd, &mut rect) } {
            // SAFETY: 窗口可能在两次调用间隙关闭，再次探测避免把正常关窗误报为系统错误。
            if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
                return Ok(None);
            }
            return Err(InfraError::SystemControl {
                action: "win_window_state",
                reason: format!("Failed to read the window rectangle: {err}"),
            });
        }
        // SAFETY: `IsZoomed`/`IsIconic` 对已校验句柄只读查询窗口样式位。
        let maximized = unsafe { IsZoomed(hwnd).as_bool() };
        // SAFETY: 同上。
        let minimized = unsafe { IsIconic(hwnd).as_bool() };
        let bounds = if maximized || minimized {
            normal_bounds(hwnd)?
        } else {
            rect_from_ltrb(rect.left, rect.top, rect.right, rect.bottom)
        };

        Ok(Some(WindowState {
            pid,
            rect: bounds,
            maximized,
            minimized,
        }))
    }

    /// 移动并调整窗口尺寸，保持 Z 序且不抢占前台焦点。
    fn set_rect(&self, window_id: u64, rect: WindowRect) -> Result<(), InfraError> {
        let width = rect.width.max(1);
        let height = rect.height.max(1);
        // SAFETY: `hwnd` 已校验为存活窗口，使用 `SWP_NOZORDER | SWP_NOACTIVATE` 不改 Z 序不抢焦点。
        Self::with_responsive_hwnd(window_id, "win_set_rect", |hwnd| {
            unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    rect.x,
                    rect.y,
                    width,
                    height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            }
            .map_err(|err| InfraError::SystemControl {
                action: "win_set_rect",
                reason: format!("SetWindowPos failed: {err}"),
            })
        })
    }

    /// 取消窗口的最大化或最小化状态。
    ///
    /// 注意：`ShowWindow` 的布尔返回值表示调用前窗口是否可见而非成败，故仅前置校验窗口存活。
    fn restore_normal(&self, window_id: u64) -> Result<(), InfraError> {
        Self::with_responsive_hwnd(window_id, "win_restore_normal", |hwnd| {
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
            Ok(())
        })
    }

    /// 将窗口恢复为最大化态。
    fn set_maximized(&self, window_id: u64) -> Result<(), InfraError> {
        Self::with_responsive_hwnd(window_id, "win_set_maximized", |hwnd| {
            let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
            Ok(())
        })
    }

    /// 将窗口恢复为最小化态。
    fn set_minimized(&self, window_id: u64) -> Result<(), InfraError> {
        Self::with_responsive_hwnd(window_id, "win_set_minimized", |hwnd| {
            let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
            Ok(())
        })
    }

    /// 向目标窗口发送 `Ctrl++` / `Ctrl+-` 字号调节按键序列。
    ///
    /// 设计取舍：Win32 下注入快捷键必须先将窗口置前，且受 UIPI 隔离限制，若向更高完整性窗口发送
    /// `SendInput` 返回注入数不足则显式报错，交由账本回滚步数记录。
    fn send_zoom_steps(&self, window_id: u64, steps: i32) -> Result<(), InfraError> {
        if steps == 0 {
            return Ok(());
        }
        let hwnd = Self::resolve_live_hwnd(window_id, "win_send_zoom_steps")?;
        let vk = if steps > 0 { VK_OEM_PLUS } else { VK_OEM_MINUS };
        let count = steps.unsigned_abs().min(MAX_ZOOM_KEY_REPEAT);

        // SAFETY: `hwnd` 已校验存活；前置窗口仅用于确保键盘焦点落在该窗口，调用失败不引发 UB。
        unsafe {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }

        let inputs = [
            Self::make_key_input(VK_CONTROL, false),
            Self::make_key_input(vk, false),
            Self::make_key_input(vk, true),
            Self::make_key_input(VK_CONTROL, true),
        ];
        let stride = i32::try_from(size_of::<INPUT>()).map_err(|_| {
            InfraError::invalid_input("INPUT", "The INPUT struct size exceeds the Win32 i32 range")
        })?;

        for _ in 0..count {
            // SAFETY: `inputs` 为合法初始化的定长 `INPUT` 数组，`stride == size_of::<INPUT>()`。
            dispatch_zoom(&inputs, |batch| unsafe { SendInput(batch, stride) })?;
        }
        Ok(())
    }
}

/// 按正常态所在屏幕修正工作区偏移；工具窗的正常态本来就是屏幕坐标。
#[cfg(windows)]
fn normal_bounds(hwnd: HWND) -> Result<WindowRect, InfraError> {
    use windows::Win32::{
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect},
        UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongW, GetWindowPlacement, WINDOWPLACEMENT, WS_EX_TOOLWINDOW,
        },
    };
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowPlacement(hwnd, &mut placement) }.map_err(|err| {
        InfraError::SystemControl {
            action: "win_window_state",
            reason: format!("Failed to read the normal window placement: {err}"),
        }
    })?;
    let rect = placement.rcNormalPosition;
    let mut bounds = rect_from_ltrb(rect.left, rect.top, rect.right, rect.bottom);
    if unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOOLWINDOW.0 == 0 {
        let monitor = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return Err(InfraError::SystemControl {
                action: "win_window_state",
                reason: "Cannot read the target screen work area".into(),
            });
        }
        bounds.x += info.rcWork.left - info.rcMonitor.left;
        bounds.y += info.rcWork.top - info.rcMonitor.top;
    }
    Ok(bounds)
}

/// 部分写入只补发已按下键的释放事件，单独发送 Ctrl 抬起以免再次受前一事件失败影响。
#[cfg(windows)]
fn dispatch_zoom(
    inputs: &[INPUT; 4],
    mut send: impl FnMut(&[INPUT]) -> u32,
) -> Result<(), InfraError> {
    let sent = send(inputs);
    if sent == 4 {
        return Ok(());
    }
    let key_up = sent != 2 || send(&inputs[2..3]) == 1;
    let ctrl_up = sent == 0 || send(&inputs[3..]) == 1;
    Err(InfraError::SystemControl {
        action: "win_send_zoom_steps",
        reason: format!(
            "SendInput only injected {sent}/4 events, zoom key released={key_up}, Ctrl released={ctrl_up}"
        ),
    })
}

#[cfg(all(test, windows))]
#[path = "../../tests/unit/zoom_dispatch.rs"]
mod zoom_tests;

#[cfg(all(test, windows))]
#[path = "../../tests/unit/window_response.rs"]
mod response_tests;

#[cfg(not(windows))]
impl WindowFitBackend for WindowsWindowFitBackend {
    /// 非 Windows 平台无 Win32 前台窗口，返回 `Ok(None)`。
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        Ok(None)
    }

    /// 非 Windows 平台无 Win32 窗口状态，返回 `Ok(None)`。
    fn window_state(&self, _window_id: u64) -> Result<Option<WindowState>, InfraError> {
        Ok(None)
    }

    /// 非 Windows 平台拒绝执行 Win32 改窗。
    fn set_rect(&self, _window_id: u64, _rect: WindowRect) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// 非 Windows 平台拒绝执行 Win32 还原。
    fn restore_normal(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// 非 Windows 平台拒绝执行 Win32 最大化。
    fn set_maximized(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// 非 Windows 平台拒绝执行 Win32 最小化。
    fn set_minimized(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// 非 Windows 平台拒绝执行 Win32 字号注入。
    fn send_zoom_steps(&self, _window_id: u64, _steps: i32) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }
}
