//! 验证 `sync_current_thread_to_active_input_desktop` 在线程附着与退出后不泄漏 `HDESK` 句柄。
//!
//! @author kongweiguang
#![cfg(windows)]

use std::thread;

use nndesk_infrastructure::platform::win_session::sync_current_thread_to_active_input_desktop;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> isize;
    fn GetProcessHandleCount(h_process: isize, pdw_handle_count: *mut u32) -> i32;
}

/// 查询当前进程内核句柄总数，用于检测 `HDESK` 泄漏。
fn process_handle_count() -> u32 {
    let mut count = 0u32;
    // SAFETY: 传入有效输出指针与伪句柄 `GetCurrentProcess()`。
    let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
    assert!(ok != 0, "GetProcessHandleCount 调用失败");
    count
}

#[test]
fn repeated_sync_across_threads_does_not_leak_desktop_handles() {
    // 预热：首个新线程会初始化运行时/加载器所需的共享句柄，不计入泄漏基线。
    thread::spawn(|| {
        for _ in 0..2 {
            assert!(sync_current_thread_to_active_input_desktop());
        }
    })
    .join()
    .expect("预热线程不应 panic");

    let before = process_handle_count();

    for index in 0..24 {
        thread::spawn(move || {
            for cycle in 0..2 {
                assert!(
                    sync_current_thread_to_active_input_desktop(),
                    "线程 {index} 第 {cycle} 次附着活动输入桌面失败"
                );
            }
        })
        .join()
        .expect("附着线程不应 panic");
    }

    let after = process_handle_count();
    eprintln!("win_session_desktop_attach handle count: before={before}, after={after}");
    assert!(
        after <= before + 4,
        "跨线程附着活动输入桌面后句柄数异常增长：before={before}, after={after}"
    );
}
