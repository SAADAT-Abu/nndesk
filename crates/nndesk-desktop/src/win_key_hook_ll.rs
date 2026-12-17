//! Windows `WH_KEYBOARD_LL` 低级键盘钩子专用消息泵线程实现（`win_key_hook` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Once, atomic::Ordering};

use tracing::warn;
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU,
            VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
        },
        WindowsAndMessaging::{
            CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId,
            KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, MSG, SetWindowsHookExW,
            UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

use super::{ANY_ACTIVE_CAPTURE, HookPhysicalModifiers, PendingHookDispatch, registry};

static HOOK_THREAD_ONCE: Once = Once::new();

/// 懒启动单实例 Windows 低级键盘钩子专用消息泵线程（`WH_KEYBOARD_LL` 必须驻留在带 `GetMessageW` 循环的线程上）。
pub(super) fn ensure_windows_hook_thread() {
    HOOK_THREAD_ONCE.call_once(|| {
        if let Err(err) = std::thread::Builder::new()
            .name("nndesk-win-key-hook".to_string())
            .spawn(run_hook_message_loop)
        {
            warn!("启动 Windows 低级键盘钩子线程失败：{err}");
        }
    });
}

/// 钩子线程主循环：安装 `WH_KEYBOARD_LL` 并持续驱动 `GetMessageW` 消息泵。
fn run_hook_message_loop() {
    // SAFETY: `GetModuleHandleW(null)` 返回当前可执行模块句柄；`SetWindowsHookExW` 在当前线程安装全局低级键盘钩子并配对卸载。
    unsafe {
        let hmodule = GetModuleHandleW(std::ptr::null());
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hmodule, 0);
        if hook.is_null() {
            warn!("SetWindowsHookExW(WH_KEYBOARD_LL) 安装失败，键盘输入将显式降级为 GPUI 本地事件");
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
        UnhookWindowsHookEx(hook);
    }
}

/// 查询当前前台窗口句柄，并核验该窗口确实归属当前 NNDesk 进程，避免被外部窗口同名/句柄复用误导。
fn foreground_window_in_current_process() -> Option<isize> {
    // SAFETY: 调用标准 Win32 API 查询当前前台窗口及其所属进程 PID。
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        (pid != 0 && pid == std::process::id()).then_some(hwnd as isize)
    }
}

/// 读取指定虚拟键当前的物理按下状态（最高位为 1 表示按下）。
fn is_vk_down(vk: u16) -> bool {
    // SAFETY: `GetAsyncKeyState` 为只读查询 Win32 API。
    unsafe { (GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0 }
}

/// 采样左右物理修饰键的瞬时按下状态，供纯路由状态机判定组合键与 AltGr 伪 Ctrl。
fn sample_physical_modifiers() -> HookPhysicalModifiers {
    HookPhysicalModifiers {
        ctrl: is_vk_down(VK_CONTROL),
        alt: is_vk_down(VK_MENU),
        shift: is_vk_down(VK_SHIFT),
        lwin: is_vk_down(VK_LWIN),
        rwin: is_vk_down(VK_RWIN),
        lctrl: is_vk_down(VK_LCONTROL),
        rctrl: is_vk_down(VK_RCONTROL),
        lalt: is_vk_down(VK_LMENU),
        ralt: is_vk_down(VK_RMENU),
        lshift: is_vk_down(VK_LSHIFT),
        rshift: is_vk_down(VK_RSHIFT),
    }
}

/// 注册表锁内执行统一捕获路由，锁外派发远端事件与本地保留动作；返回是否应抑制本地投递。
fn try_route_hook_event(
    vk_code: u32,
    scan_code: u32,
    extended: bool,
    is_key_down: bool,
) -> Option<bool> {
    let phys = sample_physical_modifiers();
    let foreground = foreground_window_in_current_process();
    let (suppress_local, dispatch) = {
        let mut reg = registry().try_lock().ok()?;
        let target = foreground.and_then(|hwnd| {
            reg.sessions
                .values()
                .find(|entry| entry.target.matches_foreground(hwnd))
                .map(|entry| entry.target)
        });
        let route = reg.capture.route(
            target.as_ref(),
            vk_code,
            scan_code,
            extended,
            is_key_down,
            phys,
        );
        if !route.suppress_local && route.deliveries.is_empty() && route.local_action.is_none() {
            return None;
        }
        let dispatch = PendingHookDispatch::from_deliveries(
            &reg,
            &route.deliveries,
            route.local_action_owner,
            route.local_action,
        );
        (route.suppress_local, dispatch)
    };
    dispatch.dispatch();
    Some(suppress_local)
}

/// Windows `WH_KEYBOARD_LL` 低级键盘钩子回调：
/// - 必须极速无阻塞返回，跳过 `nCode < 0`、非活跃捕获状态与自注入按键；
/// - 双重防自环回过滤：同时拦截系统 `LLKHF_INJECTED` 标志与 NNDesk 自注入标记 `dwExtraInfo == 0x4E4E_4453`（`"NNDS"`）；
/// - 仅在精确匹配已注册查看器前台 HWND 时捕获普通组合键，其余本地窗口交互全部透传。
unsafe extern "system" fn low_level_keyboard_proc(
    ncode: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if ncode < 0 || !ANY_ACTIVE_CAPTURE.load(Ordering::Acquire) {
        // SAFETY: 未拦截时必须透传给下一个钩子链节点。
        return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
    }

    let is_key_down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
    let is_key_up = matches!(wparam as u32, WM_KEYUP | WM_SYSKEYUP);
    if (!is_key_down && !is_key_up) || lparam == 0 {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
    }

    // SAFETY: 当 `ncode >= 0` 且 `lparam != 0` 时，Windows 保证 `lparam` 指向有效的 `KBDLLHOOKSTRUCT`。
    let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
    // 双重防自环回：既检查 Win32 `LLKHF_INJECTED` 亦核对 NNDesk 注入特征码，避免远端回注事件二次捕获。
    if (kb.flags & LLKHF_INJECTED) != 0
        || kb.dwExtraInfo == nndesk_media::input::NNDESK_INJECTED_EXTRA_INFO
    {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) };
    }

    let extended = (kb.flags & LLKHF_EXTENDED) != 0;
    match try_route_hook_event(kb.vkCode, kb.scanCode, extended, is_key_down) {
        Some(true) => 1,
        Some(false) | None => {
            // SAFETY: 未命中或被判定透传的按键按标准链路交回系统。
            unsafe { CallNextHookEx(std::ptr::null_mut(), ncode, wparam, lparam) }
        }
    }
}
