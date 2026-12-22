//! Windows 被控悬浮胶囊真实 SendInput 验收用例（默认 ignored，需解锁交互桌面显式运行）。
//!
//! @author kongweiguang

use super::*;
use std::time::Duration;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT, SendInput,
};

/// 尽力发送鼠标按键输入；RAII 释放守卫在 panic 路径使用，避免断言 panic 造成二次 panic。
fn try_send_mouse_button(flags: u32, extra: usize) -> bool {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: extra,
            },
        },
    };
    // SAFETY: input 完整初始化，生命周期覆盖 SendInput 调用。
    unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) == 1 }
}

/// 真实 `SendInput` 点击收发守卫：恢复测试前光标位置，避免影响正在使用的桌面。
struct CursorRestore {
    original: POINT,
}

impl Drop for CursorRestore {
    /// 测试退出时将鼠标指针还原至原位置，避免真实桌面输入测试污染用户当前光标状态。
    fn drop(&mut self) {
        // SAFETY: 仅恢复测试前光标位置，不产生点击也不修改其他窗口。
        unsafe {
            let _ = SetCursorPos(self.original.x, self.original.y);
        }
    }
}

/// 左键释放 RAII 守卫：若按下后断言 panic，Drop 自动补发 `MOUSEEVENTF_LEFTUP`，避免左键卡死。
#[derive(Default)]
struct MouseButtonReleaseGuard {
    pressed: bool,
}

impl MouseButtonReleaseGuard {
    /// 标记左键已真实按下，等待后续抬起或 Drop 补偿。
    fn mark_pressed(&mut self) {
        self.pressed = true;
    }

    /// 正常抬起后解除补偿责任。
    fn released(&mut self) {
        self.pressed = false;
    }
}

impl Drop for MouseButtonReleaseGuard {
    /// 仅在左键仍处于模拟按下态时兜底补发抬起事件，防止测试中断后系统左键卡住。
    fn drop(&mut self) {
        if self.pressed {
            let _ = try_send_mouse_button(MOUSEEVENTF_LEFTUP, 0);
        }
    }
}

/// 发送真实鼠标输入，并在系统接受按下后立即登记 RAII 责任；抬起失败时保留守卫供 Drop 重试。
fn send_mouse_button(flags: u32, extra: usize, release_guard: &mut MouseButtonReleaseGuard) {
    let sent = try_send_mouse_button(flags, extra);
    if sent && flags == MOUSEEVENTF_LEFTDOWN {
        release_guard.mark_pressed();
    }
    assert!(
        sent,
        "SendInput 应真实注入 1 条鼠标按键输入 flags={flags} extra={extra}"
    );
    if sent && flags == MOUSEEVENTF_LEFTUP {
        release_guard.released();
    }
}

/// 在当前桌面用临时无激活顶层测试窗口验证真实 SendInput 的 `dwExtraInfo` 传递：
/// 每次注入前严格校验光标与 `WindowFromPoint` 均命中本测试窗口，杜绝点击落到用户窗口。
fn verify_sendinput_extra_info_distinction() {
    let mut original: POINT = unsafe { std::mem::zeroed() };
    assert_ne!(unsafe { GetCursorPos(&mut original) }, 0);
    let _cursor_restore = CursorRestore { original };
    // 与生产一致：先隐藏创建，配置完成后再无焦点显示，避免测试窗本身抢前台。
    let window = TestWindow::create(
        false,
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        original.x - 194,
        original.y - 22,
        388,
        44,
    );
    let hwnd = window.hwnd();
    assert_eq!(
        unsafe { IsWindowVisible(hwnd) },
        0,
        "真实 SendInput 测试窗必须先隐藏创建"
    );
    assert!(configure_host_controlled_banner_native_window(window.raw()));
    assert!(show_host_controlled_banner_no_activate(window.raw()));
    assert_ne!(
        unsafe { IsWindowVisible(hwnd) },
        0,
        "配置后的测试窗必须通过无焦点 ShowWindow 显示"
    );
    let rect = window_rect(hwnd);
    let center = POINT {
        x: rect.left + (rect.right - rect.left) / 2,
        y: rect.top + (rect.bottom - rect.top) / 2,
    };
    let ensure_under_cursor = || -> bool {
        for _ in 0..20 {
            // SAFETY: 仅将光标移回本测试窗口中心，供后续 SendInput 命中自建测试窗口。
            let _ = unsafe { SetCursorPos(center.x, center.y) };
            pump_for(Duration::from_millis(20));
            let mut cursor: POINT = unsafe { std::mem::zeroed() };
            let at_center = unsafe { GetCursorPos(&mut cursor) } != 0
                && cursor.x == center.x
                && cursor.y == center.y;
            let visible = unsafe { IsWindowVisible(hwnd) } != 0;
            if at_center && visible && unsafe { WindowFromPoint(center) } == hwnd {
                return true;
            }
        }
        false
    };
    let assert_under_cursor = |phase: &str| {
        let hit = ensure_under_cursor();
        let mut cursor: POINT = unsafe { std::mem::zeroed() };
        let _ = unsafe { GetCursorPos(&mut cursor) };
        assert!(
            hit,
            "{phase} 前必须命中自建测试窗口；cursor=({},{}) center=({},{})（锁屏/安全桌面时请在解锁交互桌面显式运行）",
            cursor.x, cursor.y, center.x, center.y
        );
    };
    let mut release_guard = MouseButtonReleaseGuard::default();

    clear_base_log();
    let tagged_before = host_controlled_banner_tagged_consumption_snapshot(window.raw());
    let fg_before = unsafe { GetForegroundWindow() };
    // 最后一次命中校验紧邻 LEFTDOWN，中间不插入额外延迟或消息泵。
    assert_under_cursor("带标记 LEFTDOWN");
    send_mouse_button(
        MOUSEEVENTF_LEFTDOWN,
        NNDESK_INJECTED_EXTRA_INFO,
        &mut release_guard,
    );
    // LEFTUP 前再次确认窗口可见、光标仍在本窗中心；该检查本身会泵送已排队消息。
    assert_under_cursor("带标记 LEFTUP");
    send_mouse_button(
        MOUSEEVENTF_LEFTUP,
        NNDESK_INJECTED_EXTRA_INFO,
        &mut release_guard,
    );
    let tagged_observed = pump_until(Duration::from_millis(500), || {
        let snapshot = host_controlled_banner_tagged_consumption_snapshot(window.raw());
        snapshot.mouse_activate > tagged_before.mouse_activate
            || snapshot.mouse_button > tagged_before.mouse_button
    });
    let tagged_after = host_controlled_banner_tagged_consumption_snapshot(window.raw());
    assert!(
        tagged_observed,
        "必须正向观测到 MouseActivate 或鼠标按键消费 before={tagged_before:?} after={tagged_after:?}"
    );
    assert!(
        tagged_after.total() > tagged_before.total(),
        "subclass 必须正向观测到并消费带 NNDESK_INJECTED_EXTRA_INFO 的事件 before={tagged_before:?} after={tagged_after:?}"
    );
    assert_eq!(
        unsafe { GetForegroundWindow() },
        fg_before,
        "带标记 SendInput 点击不得改变前台窗口"
    );
    let tagged_log = base_log();
    assert!(
        !base_log_contains(WM_LBUTTONDOWN) && !base_log_contains(WM_LBUTTONUP),
        "携带 NNDESK_INJECTED_EXTRA_INFO 的真实 SendInput 点击必须被 subclass 消费 log={tagged_log:?}"
    );
    assert!(!take_host_controlled_banner_action_authorization(
        window.raw()
    ));

    clear_base_log();
    let untagged_tagged_before = host_controlled_banner_tagged_consumption_snapshot(window.raw());
    assert_under_cursor("未标记 LEFTDOWN");
    send_mouse_button(MOUSEEVENTF_LEFTDOWN, 0, &mut release_guard);
    assert!(
        pump_until(Duration::from_millis(500), || base_log_contains(
            WM_LBUTTONDOWN
        )),
        "未标记真实 SendInput 按下必须放行到基础窗口过程 log={:?}",
        base_log()
    );
    assert_eq!(
        unsafe { GetForegroundWindow() },
        fg_before,
        "未标记 SendInput 按下不得改变前台窗口"
    );
    assert_under_cursor("未标记 LEFTUP");
    send_mouse_button(MOUSEEVENTF_LEFTUP, 0, &mut release_guard);
    assert!(
        pump_until(Duration::from_millis(500), || base_log_contains(
            WM_LBUTTONUP
        )),
        "未标记真实 SendInput 抬起必须放行到基础窗口过程 log={:?}",
        base_log()
    );
    assert_eq!(
        unsafe { GetForegroundWindow() },
        fg_before,
        "未标记 SendInput 点击不得改变前台窗口"
    );
    let clicks: Vec<usize> = base_log()
        .into_iter()
        .filter(|(msg, _)| matches!(*msg, WM_LBUTTONDOWN | WM_LBUTTONUP))
        .map(|(_, extra)| extra)
        .collect();
    assert!(
        clicks.iter().all(|extra| *extra == 0),
        "放行的本地点击 extra info 应为 0，实际={clicks:?}"
    );
    assert_eq!(
        take_up_auth_consumptions(),
        vec![(true, false)],
        "真实本地 SendInput 点击必须在 on_click 同步消费一次性授权"
    );
    assert_eq!(
        host_controlled_banner_tagged_consumption_snapshot(window.raw()),
        untagged_tagged_before,
        "本地点击不得增加注入消费计数"
    );
    assert!(!take_host_controlled_banner_action_authorization(
        window.raw()
    ));
    drop(window);
}

/// 验证真实 `SendInput` 传递的 `dwExtraInfo` 能区分注入点击与本地点击；使用独立测试窗不修改用户窗口。
#[test]
#[ignore = "需在解锁的专用 Windows 交互桌面显式运行真实 SendInput 验收"]
fn real_sendinput_extra_info_is_observed_and_isolated_by_subclass() {
    let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    verify_sendinput_extra_info_distinction();
}
