//! Windows 被控悬浮胶囊真实 Win32 回归用例（由 `controlled_banner_win32.rs` 引入共享夹具）。
//!
//! @author kongweiguang

use super::*;

const MK_LBUTTON: WPARAM = 0x0001;

/// 验证隐藏创建、重复配置幂等、置顶 + WDA_NONE、主屏 rcWork 定位、延迟无焦点显示与 WM_NCDESTROY 清理。
#[test]
fn hidden_configure_position_show_and_repeat_configure_are_idempotent() {
    let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_base_log();
    let window = TestWindow::create(false, WS_EX_TOOLWINDOW | WS_EX_TOPMOST, 40, 50, 388, 44);
    let hwnd = window.hwnd();
    let raw = window.raw();

    // 预先设置采集排除，随后由 configure 显式改回 WDA_NONE 证明不是默认值假阳性。
    // SAFETY: 测试窗口有效，SetWindowDisplayAffinity 只修改本进程窗口采集亲和性。
    unsafe {
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    }
    assert!(configure_host_controlled_banner_native_window(raw));
    assert!(
        configure_host_controlled_banner_native_window(raw),
        "重复配置必须幂等成功"
    );
    assert!(is_host_controlled_banner_input_installed(raw));
    assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0);
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    assert_ne!(ex_style & WS_EX_TOPMOST, 0, "被控胶囊必须保持置顶层级");
    assert_ne!(
        ex_style & WS_EX_NOACTIVATE,
        0,
        "configure 必须为生产 PopUp 窗口补写 WS_EX_NOACTIVATE"
    );
    let mut affinity = WDA_EXCLUDEFROMCAPTURE;
    // SAFETY: 只读查询采集亲和性。
    assert_ne!(unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }, 0);
    assert_eq!(
        affinity, WDA_NONE,
        "Windows 被控胶囊必须取消采集排除以便主控可见"
    );

    assert!(position_host_controlled_banner_initial(raw));
    let expected = expected_initial_rect(hwnd);
    let actual = window_rect(hwnd);
    assert_eq!(
        (actual.left, actual.top, actual.right, actual.bottom),
        (expected.left, expected.top, expected.right, expected.bottom),
        "首次定位必须按主屏 rcWork 底部居中物理像素放置"
    );
    assert!(
        !position_host_controlled_banner_initial(raw),
        "二次定位不得再次生效"
    );

    // 模拟用户本地拖动后位置变化：后续会话刷新 configure 不得重置位置。
    // SAFETY: 仅移动本测试隐藏窗口，不激活不改变尺寸。
    assert_ne!(
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                321,
                123,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        },
        0
    );
    assert!(configure_host_controlled_banner_native_window(raw));
    let after_refresh = window_rect(hwnd);
    assert_eq!(
        (after_refresh.left, after_refresh.top),
        (321, 123),
        "会话刷新不得重置本地拖动位置"
    );
    assert!(!position_host_controlled_banner_initial(raw));
    assert_eq!((window_rect(hwnd).left, window_rect(hwnd).top), (321, 123));

    assert!(show_host_controlled_banner_no_activate(raw));
    assert_ne!(
        unsafe { IsWindowVisible(hwnd) },
        0,
        "延迟显示后窗口必须可见"
    );
    assert_ne!(
        unsafe { GetForegroundWindow() },
        hwnd,
        "无焦点显示不得抢占前台窗口"
    );

    assert!(is_host_controlled_banner_input_installed(raw));
    drop(window);
    assert!(
        !is_host_controlled_banner_input_installed(raw),
        "WM_NCDESTROY 必须卸载 subclass 并清理状态"
    );
}

/// 验证注入消息全量拦截、本地严格配对一次性授权、同步捕获变化保护、拖动接管与销毁重建清理。
#[test]
fn subclass_intercepts_injected_messages_and_guards_local_gestures_and_drag() {
    let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_base_log();
    let window = TestWindow::create(false, WS_EX_TOOLWINDOW | WS_EX_TOPMOST, 120, 140, 388, 44);
    let hwnd = window.hwnd();
    let raw = window.raw();
    assert!(configure_host_controlled_banner_native_window(raw));

    // 注入来源覆盖客户区/非客户区按下、双击、抬起、移动、滚轮与键盘消息：全部消费且不触达基础过程。
    let xbutton = |button: u16| (usize::from(button) << 16) as WPARAM;
    let tagged_cases = [
        (WM_LBUTTONDOWN, 0, 0, 0),
        (WM_LBUTTONDBLCLK, 0, 0, 0),
        (WM_RBUTTONDOWN, 0, 0, 0),
        (WM_RBUTTONUP, 0, 0, 0),
        (WM_MBUTTONDOWN, 0, 0, 0),
        (WM_MBUTTONUP, 0, 0, 0),
        (WM_XBUTTONDOWN, xbutton(1), 0, 1),
        (WM_XBUTTONUP, xbutton(2), 0, 1),
        (WM_MOUSEMOVE, 0, 0, 0),
        (WM_MOUSEWHEEL, 0, 0, 0),
        (WM_MOUSEHWHEEL, 0, 0, 0),
        (
            WM_NCLBUTTONDOWN,
            HTCAPTION as WPARAM,
            client_lparam(200, 200),
            0,
        ),
        (
            WM_NCLBUTTONDBLCLK,
            HTCAPTION as WPARAM,
            client_lparam(200, 200),
            0,
        ),
        (WM_NCRBUTTONDOWN, HTCAPTION as WPARAM, 0, 0),
        (WM_NCRBUTTONUP, HTCAPTION as WPARAM, 0, 0),
        (WM_NCMBUTTONDOWN, HTCAPTION as WPARAM, 0, 0),
        (WM_NCMBUTTONUP, HTCAPTION as WPARAM, 0, 0),
        (WM_NCXBUTTONDOWN, (1 << 16) | HTCAPTION as WPARAM, 0, 1),
        (WM_NCXBUTTONUP, (2 << 16) | HTCAPTION as WPARAM, 0, 1),
        (WM_NCMOUSEMOVE, 0, 0, 0),
        (WM_KEYDOWN, 0x0D, 0, 0),
        (WM_KEYUP, 0x0D, 0, 0),
        (WM_SYSKEYDOWN, 0x0D, 0, 0),
        (WM_SYSKEYUP, 0x0D, 0, 0),
        (WM_CHAR, 0x0D, 0, 0),
    ];
    for (msg, wparam, lparam, expected) in tagged_cases {
        clear_base_log();
        let result = send_tagged(hwnd, msg, wparam, lparam);
        assert_eq!(result, expected, "注入消息返回值错误 msg=0x{msg:X}");
        assert!(
            !base_log_contains(msg),
            "注入消息不得透传到基础过程 msg=0x{msg:X}"
        );
        assert!(!take_host_controlled_banner_action_authorization(raw));
    }
    assert!(unsafe { GetCapture() }.is_null());
    assert!(
        host_controlled_banner_tagged_consumed_count(raw) > 0,
        "subclass 必须正向记录已消费的 NndeskTagged 消息"
    );
    let tagged_snapshot = host_controlled_banner_tagged_consumption_snapshot(raw);
    assert!(tagged_snapshot.mouse_button > 0);
    assert!(tagged_snapshot.keyboard > 0);

    // B2：生产 PopUp 样式本身没有 WS_EX_NOACTIVATE，configure 必须补写；
    // WM_MOUSEACTIVATE 按来源返回 MA_NOACTIVATEANDEAT / MA_NOACTIVATE，远程点击不得改变前台窗口。
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    assert_ne!(
        ex_style & WS_EX_NOACTIVATE,
        0,
        "configure 必须为生产 PopUp 窗口补写 WS_EX_NOACTIVATE"
    );
    let foreground_before = unsafe { GetForegroundWindow() };
    assert!(show_host_controlled_banner_no_activate(raw));
    assert_eq!(
        unsafe { GetForegroundWindow() },
        foreground_before,
        "无焦点显示不得改变前台窗口"
    );
    let mouse_activate_before =
        host_controlled_banner_tagged_consumption_snapshot(raw).mouse_activate;
    assert_eq!(
        send_tagged(hwnd, WM_MOUSEACTIVATE, HTCLIENT as WPARAM, 0),
        MA_NOACTIVATEANDEAT as isize,
        "注入 WM_MOUSEACTIVATE 必须返回 MA_NOACTIVATEANDEAT"
    );
    assert_eq!(
        host_controlled_banner_tagged_consumption_snapshot(raw).mouse_activate,
        mouse_activate_before + 1,
        "必须正向区分并计数注入 MouseActivate"
    );
    assert_eq!(
        send_local(hwnd, WM_MOUSEACTIVATE, HTCLIENT as WPARAM, 0),
        MA_NOACTIVATE as isize,
        "本地 WM_MOUSEACTIVATE 必须返回 MA_NOACTIVATE"
    );
    assert_eq!(
        host_controlled_banner_tagged_consumption_snapshot(raw).mouse_activate,
        mouse_activate_before + 1,
        "本地 MouseActivate 不得增加注入计数"
    );
    assert!(!base_log_contains(WM_MOUSEACTIVATE));
    send_tagged(hwnd, WM_LBUTTONDOWN, 0, 0);
    send_tagged(hwnd, WM_LBUTTONUP, 0, 0);
    assert_eq!(
        unsafe { GetForegroundWindow() },
        foreground_before,
        "远程点击前后前台窗口必须保持不变"
    );

    // 本地按下 + 注入抬起：注入抬起被消费且绝不完成点击。
    clear_base_log();
    assert_eq!(send_local(hwnd, WM_LBUTTONDOWN, 0, 0), 0);
    assert!(base_log_contains(WM_LBUTTONDOWN));
    assert_eq!(send_tagged(hwnd, WM_LBUTTONUP, 0, 0), 0);
    assert!(!base_log_contains(WM_LBUTTONUP));
    assert!(!take_host_controlled_banner_action_authorization(raw));
    send_local(hwnd, WM_CANCELMODE, 0, 0);
    assert!(
        unsafe { GetCapture() }.is_null(),
        "取消模式必须释放按下阶段捕获"
    );

    // 本地完整按下/抬起：基础过程收到抬起、同步 ReleaseCapture 产生 WM_CAPTURECHANGED 后，
    // 模拟 on_click 同步消费授权且仅一次；转发返回后不得残留。
    clear_base_log();
    assert_eq!(send_local(hwnd, WM_LBUTTONDOWN, 0, 0), 0);
    assert_eq!(send_local(hwnd, WM_LBUTTONUP, 0, 0), 0);
    assert!(base_log_contains(WM_LBUTTONUP));
    assert_eq!(
        take_up_auth_consumptions(),
        vec![(true, false)],
        "按钮回调必须同步消费当次授权且二次消费返回 false"
    );
    assert!(!take_host_controlled_banner_action_authorization(raw));

    // 点击空白区（不消费授权）时，SendMessageW(WM_LBUTTONUP) 返回后授权必须立即清空。
    clear_base_log();
    set_click_consumes_authorization(false);
    assert_eq!(send_local(hwnd, WM_LBUTTONDOWN, 0, 0), 0);
    assert_eq!(send_local(hwnd, WM_LBUTTONUP, 0, 0), 0);
    assert!(
        take_up_auth_consumptions().is_empty(),
        "空白点击不得模拟按钮消费"
    );
    assert!(
        !take_host_controlled_banner_action_authorization(raw),
        "空白点击转发完成后未消费授权必须立即清空"
    );
    set_click_consumes_authorization(true);

    // 孤立本地抬起与取消/捕获变化均不授权或清空授权。
    clear_base_log();
    assert_eq!(send_local(hwnd, WM_LBUTTONUP, 0, 0), 0);
    assert!(!take_host_controlled_banner_action_authorization(raw));

    send_local(hwnd, WM_LBUTTONDOWN, 0, 0);
    send_local(hwnd, WM_CANCELMODE, 0, 0);
    send_local(hwnd, WM_LBUTTONUP, 0, 0);
    assert!(!take_host_controlled_banner_action_authorization(raw));

    send_local(hwnd, WM_LBUTTONDOWN, 0, 0);
    send_local(hwnd, WM_LBUTTONUP, 0, 0);
    send_local(hwnd, WM_CAPTURECHANGED, 0, 0);
    assert!(
        !take_host_controlled_banner_action_authorization(raw),
        "真实捕获丢失必须清空残留授权"
    );
    send_local(hwnd, WM_LBUTTONDOWN, 0, 0);
    send_local(hwnd, WM_LBUTTONUP, 0, 0);
    send_local(hwnd, WM_ACTIVATE, WA_INACTIVE as WPARAM, 0);
    assert!(
        !take_host_controlled_banner_action_authorization(raw),
        "失焦必须清空残留授权"
    );

    // 自定义拖动：本地 HTCAPTION 按下不触达基础过程，自行捕获；注入移动不移动窗口，本地移动按偏移移动。
    clear_base_log();
    let before_drag = window_rect(hwnd);
    let grab_x = before_drag.left + 10;
    let grab_y = before_drag.top + 10;
    assert_eq!(
        send_local(
            hwnd,
            WM_NCLBUTTONDOWN,
            HTCAPTION as WPARAM,
            client_lparam(grab_x, grab_y)
        ),
        0
    );
    assert!(
        !base_log_contains(WM_NCLBUTTONDOWN),
        "本地 HTCAPTION 按下不得进入 GPUI/DefWindowProc"
    );
    assert_eq!(unsafe { GetCapture() }, hwnd);

    assert_eq!(
        send_tagged(
            hwnd,
            WM_MOUSEMOVE,
            0,
            client_lparam(grab_x + 90, grab_y + 80)
        ),
        0
    );
    assert!(!base_log_contains(WM_MOUSEMOVE));
    assert_eq!(
        window_rect(hwnd).left,
        before_drag.left,
        "注入移动不得移动被控胶囊"
    );
    assert_eq!(window_rect(hwnd).top, before_drag.top);

    let mut local_point = POINT { x: 40, y: 30 };
    assert_ne!(unsafe { ClientToScreen(hwnd, &mut local_point) }, 0);
    let target_x = local_point.x - 10;
    let target_y = local_point.y - 10;
    assert_eq!(
        send_local(hwnd, WM_MOUSEMOVE, MK_LBUTTON, client_lparam(40, 30)),
        0
    );
    let moved = window_rect(hwnd);
    assert_eq!(
        (moved.left, moved.top),
        (target_x, target_y),
        "本地移动必须按抓取偏移移动窗口"
    );
    assert_eq!(
        (moved.right - moved.left, moved.bottom - moved.top),
        (
            before_drag.right - before_drag.left,
            before_drag.bottom - before_drag.top
        )
    );

    // 注入抬起不能结束拖动；本地抬起结束并释放捕获且不授予点击授权。
    send_tagged(hwnd, WM_LBUTTONUP, 0, 0);
    assert_eq!(unsafe { GetCapture() }, hwnd);
    assert_eq!(send_local(hwnd, WM_LBUTTONUP, 0, 0), 0);
    assert!(unsafe { GetCapture() }.is_null());
    assert!(!take_host_controlled_banner_action_authorization(raw));

    // 先建立真实非激活 HTCAPTION 拖动，再验证丢失左键标志的本地移动必须放行、释放捕获且停止移动。
    assert_eq!(
        send_local(
            hwnd,
            WM_NCLBUTTONDOWN,
            HTCAPTION as WPARAM,
            client_lparam(grab_x, grab_y),
        ),
        0
    );
    assert_eq!(
        unsafe { GetCapture() },
        hwnd,
        "前置条件：必须已进入拖动捕获态"
    );
    let before_lost_button = window_rect(hwnd);
    clear_base_log();
    assert_eq!(send_local(hwnd, WM_MOUSEMOVE, 0, client_lparam(90, 70)), 0);
    assert!(base_log_contains(WM_MOUSEMOVE), "失配移动应透传到基础过程");
    assert!(unsafe { GetCapture() }.is_null(), "只释放属于胶囊窗的捕获");
    let after_lost_button = window_rect(hwnd);
    assert_eq!(
        (
            after_lost_button.left,
            after_lost_button.top,
            after_lost_button.right,
            after_lost_button.bottom,
        ),
        (
            before_lost_button.left,
            before_lost_button.top,
            before_lost_button.right,
            before_lost_button.bottom,
        ),
        "左键状态丢失后不得再移动窗口"
    );
    clear_base_log();
    assert_eq!(
        send_local(hwnd, WM_MOUSEMOVE, MK_LBUTTON, client_lparam(120, 90)),
        0
    );
    assert!(base_log_contains(WM_MOUSEMOVE));
    let after_stale_move = window_rect(hwnd);
    assert_eq!(
        (
            after_stale_move.left,
            after_stale_move.top,
            after_stale_move.right,
            after_stale_move.bottom,
        ),
        (
            before_lost_button.left,
            before_lost_button.top,
            before_lost_button.right,
            before_lost_button.bottom,
        ),
        "拖动状态已结束"
    );

    // 再次开始拖动后取消模式必须结束拖动并释放捕获。
    assert_eq!(
        send_local(
            hwnd,
            WM_NCLBUTTONDOWN,
            HTCAPTION as WPARAM,
            client_lparam(grab_x, grab_y)
        ),
        0
    );
    assert_eq!(unsafe { GetCapture() }, hwnd);
    send_local(hwnd, WM_CANCELMODE, 0, 0);
    assert!(unsafe { GetCapture() }.is_null());

    // 销毁窗口后状态表清理；新窗口重建后输入状态全新且能正常安装。
    assert!(is_host_controlled_banner_input_installed(raw));
    drop(window);
    assert!(!is_host_controlled_banner_input_installed(raw));
    clear_base_log();
    let rebuilt = TestWindow::create(false, WS_EX_TOOLWINDOW | WS_EX_TOPMOST, 160, 180, 388, 44);
    let rebuilt_raw = rebuilt.raw();
    assert!(configure_host_controlled_banner_native_window(rebuilt_raw));
    assert!(is_host_controlled_banner_input_installed(rebuilt_raw));
    assert!(!take_host_controlled_banner_action_authorization(
        rebuilt_raw
    ));
    assert_eq!(
        send_tagged(rebuilt.hwnd(), WM_XBUTTONDOWN, xbutton(1), 0),
        1
    );
    drop(rebuilt);
    assert!(!is_host_controlled_banner_input_installed(rebuilt_raw));
}

/// 验证无效句柄与销毁后重配必须 fail-closed，重新创建窗口后配置可恢复。
#[test]
fn invalid_handle_and_reconfigure_recovery_fail_closed() {
    let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    assert!(!configure_host_controlled_banner_native_window(0));
    assert!(!position_host_controlled_banner_initial(0));
    assert!(!show_host_controlled_banner_no_activate(0));
    assert!(!is_host_controlled_banner_input_installed(0));
    assert_eq!(host_controlled_banner_tagged_consumed_count(0), 0);

    let window = TestWindow::create(false, WS_EX_TOOLWINDOW | WS_EX_TOPMOST, 220, 240, 388, 44);
    let raw = window.raw();
    assert!(configure_host_controlled_banner_native_window(raw));
    assert!(is_host_controlled_banner_input_installed(raw));
    drop(window);
    assert!(!is_host_controlled_banner_input_installed(raw));
    assert!(
        !configure_host_controlled_banner_native_window(raw),
        "销毁后的无效句柄必须配置失败"
    );

    let rebuilt = TestWindow::create(false, WS_EX_TOOLWINDOW | WS_EX_TOPMOST, 260, 280, 388, 44);
    let rebuilt_raw = rebuilt.raw();
    assert!(configure_host_controlled_banner_native_window(rebuilt_raw));
    assert!(is_host_controlled_banner_input_installed(rebuilt_raw));
    drop(rebuilt);
    assert!(!is_host_controlled_banner_input_installed(rebuilt_raw));
}
