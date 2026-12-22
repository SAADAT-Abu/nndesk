//! Windows 被控悬浮胶囊真实 Win32 回归测试：
//! 1. 隐藏创建 → 置顶 + `WDA_NONE` + 同线程 subclass → 主屏 `rcWork` 底部居中定位 → 无焦点显示；
//! 2. 真实 `SendMessageW + SetMessageExtraInfo` 覆盖注入消息拦截、本地配对授权、拖动接管与
//!    `WM_NCDESTROY` 卸载清理；
//! 3. 真实 `SendInput` 在当前桌面临时无激活顶层测试窗（注入前严格命中校验、不点击其他窗口）验证 `dwExtraInfo` 传递。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{
    cell::{Cell, RefCell},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use nndesk_application::ports::media::NNDESK_INJECTED_EXTRA_INFO;
use nndesk_desktop::win_window_ops::{
    configure_host_controlled_banner_native_window, host_controlled_banner_tagged_consumed_count,
    host_controlled_banner_tagged_consumption_snapshot, is_host_controlled_banner_input_installed,
    position_host_controlled_banner_initial, show_host_controlled_banner_no_activate,
    take_host_controlled_banner_action_authorization,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture},
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE,
            GetCursorPos, GetForegroundWindow, GetMessageExtraInfo, GetMessageW,
            GetWindowDisplayAffinity, GetWindowLongPtrW, GetWindowRect, HTCAPTION, HTCLIENT,
            IsWindowVisible, MA_NOACTIVATE, MA_NOACTIVATEANDEAT, MSG, PM_NOREMOVE, PeekMessageW,
            RegisterClassExW, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetCursorPos,
            SetMessageExtraInfo, SetWindowDisplayAffinity, SetWindowPos, TranslateMessage,
            WA_INACTIVE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_ACTIVATE, WM_CANCELMODE,
            WM_CAPTURECHANGED, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
            WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEHWHEEL,
            WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCMBUTTONDOWN,
            WM_NCMBUTTONUP, WM_NCMOUSEMOVE, WM_NCRBUTTONDOWN, WM_NCRBUTTONUP, WM_NCXBUTTONDOWN,
            WM_NCXBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
            WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE, WindowFromPoint,
        },
    },
};

/// 串行化真实 Win32 测试，避免并行线程互相干扰或同时注入输入。
static WIN32_TEST_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    /// 当前测试线程基础窗口过程收到的消息与 `GetMessageExtraInfo()` 采样。
    static BASE_LOG: RefCell<Vec<(u32, usize)>> = const { RefCell::new(Vec::new()) };
    /// 模拟按钮回调是否在 WM_LBUTTONUP 同步消费一次性授权（false 表示点击空白区）。
    static CONSUME_AUTH_ON_UP: Cell<bool> = const { Cell::new(true) };
    /// 记录每次 WM_LBUTTONUP 模拟按钮回调的首次/二次授权消费结果。
    static UP_AUTH_CONSUMPTIONS: RefCell<Vec<(bool, bool)>> = const { RefCell::new(Vec::new()) };
}

/// 将 Rust 字符串转换为以 NUL 结尾的 UTF-16 序列。
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 返回进程内唯一注册的测试窗口类名（保持 UTF-16 字符串生命周期）。
fn test_class_name() -> &'static [u16] {
    static CLASS_NAME: OnceLock<Vec<u16>> = OnceLock::new();
    CLASS_NAME.get_or_init(|| wide("NndeskControlledBannerWin32Test"))
}

/// 注册测试窗口类并返回当前模块实例句柄；重复调用幂等。
fn ensure_test_class() -> *mut core::ffi::c_void {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        let wndclass = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(test_window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: unsafe { GetModuleHandleW(std::ptr::null()) },
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: test_class_name().as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        // SAFETY: wndclass 完整初始化，类名字符串由静态 OnceLock 持有。
        assert_ne!(
            unsafe { RegisterClassExW(&wndclass) },
            0,
            "注册测试窗口类失败"
        );
    });
    unsafe { GetModuleHandleW(std::ptr::null()) }
}

/// 基础窗口过程：记录到达的消息/extra info，并模拟 GPUI 在客户区左键按下/抬起时的捕获行为。
unsafe extern "system" fn test_window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: GetMessageExtraInfo 只读当前线程消息附加信息。
    let extra = unsafe { GetMessageExtraInfo() } as usize;
    BASE_LOG.with(|log| log.borrow_mut().push((msg, extra)));
    match msg {
        WM_LBUTTONDOWN => {
            // SAFETY: 测试窗口有效，模拟 GPUI 捕获以覆盖正常抬起同步 WM_CAPTURECHANGED 竞态。
            unsafe { SetCapture(hwnd) };
            0
        }
        WM_LBUTTONUP => {
            // SAFETY: 先释放测试窗口捕获，与 GPUI handle_mouse_up_msg 相同；随后同步模拟 on_click。
            unsafe {
                let _ = ReleaseCapture();
            }
            if CONSUME_AUTH_ON_UP.with(Cell::get) {
                let first = take_host_controlled_banner_action_authorization(hwnd as isize);
                let second = take_host_controlled_banner_action_authorization(hwnd as isize);
                UP_AUTH_CONSUMPTIONS.with(|log| log.borrow_mut().push((first, second)));
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 清空当前测试线程基础窗口过程日志与按钮授权消费记录。
fn clear_base_log() {
    BASE_LOG.with(|log| log.borrow_mut().clear());
    UP_AUTH_CONSUMPTIONS.with(|log| log.borrow_mut().clear());
}

/// 设置后续 WM_LBUTTONUP 是否模拟按钮回调消费授权。
fn set_click_consumes_authorization(enabled: bool) {
    CONSUME_AUTH_ON_UP.with(|flag| flag.set(enabled));
}

/// 取出并清空模拟按钮回调记录的首次/二次授权消费结果。
fn take_up_auth_consumptions() -> Vec<(bool, bool)> {
    UP_AUTH_CONSUMPTIONS.with(|log| std::mem::take(&mut *log.borrow_mut()))
}

/// 读取当前测试线程基础窗口过程日志快照。
fn base_log() -> Vec<(u32, usize)> {
    BASE_LOG.with(|log| log.borrow().clone())
}

/// 在窗口过程日志中是否收到指定消息。
fn base_log_contains(msg: u32) -> bool {
    base_log().iter().any(|(seen, _)| *seen == msg)
}

/// 真实测试窗口守卫：创建隐藏/可见顶层弹窗并在 Drop 时销毁以触发 `WM_NCDESTROY`。
struct TestWindow(HWND);

impl TestWindow {
    /// 创建指定位置/尺寸与扩展样式的测试窗口（默认隐藏，不抢占前台焦点）。
    fn create(visible: bool, exstyle: u32, x: i32, y: i32, width: i32, height: i32) -> Self {
        let hinstance = ensure_test_class();
        let title = wide("nndesk-controlled-banner-win32-test");
        let style = WS_POPUP | if visible { WS_VISIBLE } else { 0 };
        // SAFETY: 类已注册、字符串局部存活、父窗口/菜单为空，创建本进程测试窗口。
        let hwnd = unsafe {
            CreateWindowExW(
                exstyle,
                test_class_name().as_ptr(),
                title.as_ptr(),
                style,
                x,
                y,
                width,
                height,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "创建测试窗口失败");
        Self(hwnd)
    }

    /// 返回裸句柄供公共窗口辅助函数与断言使用。
    fn raw(&self) -> isize {
        self.0 as isize
    }

    /// 返回原始 HWND。
    fn hwnd(&self) -> HWND {
        self.0
    }
}

impl Drop for TestWindow {
    /// 测试结束或断言 panic 时销毁临时窗口，避免残留句柄并触发 subclass 清理路径。
    fn drop(&mut self) {
        // SAFETY: 仅销毁本测试拥有的窗口；同步触发 WM_NCDESTROY 供 subclass 清理。
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

/// 发送消息并在当前线程设置/恢复 Win32 extra info，精确模拟本地或 NNDesk 注入消息。
fn send_with_extra(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, extra: usize) -> LRESULT {
    // SAFETY: SetMessageExtraInfo 设置当前线程消息附加信息，SendMessageW 同步调用本进程窗口过程。
    unsafe {
        let previous = SetMessageExtraInfo(extra as LPARAM);
        let result = SendMessageW(hwnd, msg, wparam, lparam);
        SetMessageExtraInfo(previous);
        result
    }
}

/// 以本地未标记来源发送消息。
fn send_local(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    send_with_extra(hwnd, msg, wparam, lparam, 0)
}

/// 以 NNDesk 注入标识发送消息。
fn send_tagged(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    send_with_extra(hwnd, msg, wparam, lparam, NNDESK_INJECTED_EXTRA_INFO)
}

/// 取得当前窗口屏幕矩形。
fn window_rect(hwnd: HWND) -> RECT {
    let mut rect: RECT = unsafe { std::mem::zeroed() };
    // SAFETY: hwnd 有效，GetWindowRect 只读写入局部矩形。
    assert_ne!(unsafe { GetWindowRect(hwnd, &mut rect) }, 0);
    rect
}

/// 查询主屏物理工作区 `rcWork` 与预期底部居中矩形（独立于生产实现计算用于交叉验证）。
fn expected_initial_rect(hwnd: HWND) -> RECT {
    // SAFETY: 只读查询主屏工作区、窗口 DPI 与 DPI 缩放。
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        assert!(GetMonitorInfoW(monitor, &mut info) != 0);
        let dpi = GetDpiForWindow(hwnd).max(96);
        let scale = f64::from(dpi) / 96.0;
        let width = (388.0 * scale).round() as i32;
        let height = (44.0 * scale).round() as i32;
        let margin = (16.0 * scale).round() as i32;
        let work_width = info.rcWork.right - info.rcWork.left;
        let work_height = info.rcWork.bottom - info.rcWork.top;
        let width = width.min(work_width);
        let height = height.min(work_height);
        let left = info.rcWork.left + ((work_width - width) / 2).max(0);
        let top = (info.rcWork.bottom - margin - height).max(info.rcWork.top);
        RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }
}

/// 组合客户区坐标低/高字为 LPARAM。
fn client_lparam(x: i32, y: i32) -> LPARAM {
    ((y as isize) << 16) | ((x as isize) & 0xFFFF)
}

/// 处理当前线程消息队列中所有待处理消息，贴近真实事件循环并保留 extra info。
fn pump_once() -> bool {
    let mut processed = false;
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // SAFETY: 先用 PeekMessage 判断队列非空，再用 GetMessage 取出消息并派发到本进程窗口过程。
    unsafe {
        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) != 0 {
            if GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) <= 0 {
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
            processed = true;
        }
    }
    processed
}

/// 在给定时间窗口内持续泵消息，确保 SendInput 投递的队列消息被完整处理。
fn pump_for(duration: Duration) {
    let start = Instant::now();
    while start.elapsed() < duration {
        pump_once();
        std::thread::sleep(Duration::from_millis(4));
    }
    pump_once();
}

/// 泵消息直到条件满足或超时，返回条件最终是否满足。
fn pump_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        pump_once();
        if predicate() {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[path = "suites/controlled_banner_win32_cases.rs"]
mod cases;
#[path = "suites/controlled_banner_win32_sendinput.rs"]
mod sendinput_cases;
