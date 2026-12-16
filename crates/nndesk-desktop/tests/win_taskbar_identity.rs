//! Windows 任务栏分组标识（`System.AppUserModel.ID`）回归测试：
//! - 校验主控台与全部远控会话窗/副屏窗共用同一合法 `AppUserModelID`，确保任务栏合并为单图标；
//! - 校验无窗口 / 空句柄目标的安全拒绝；
//! - 在 Windows 下创建零可见、零抢焦点的 `HWND_MESSAGE` 消息窗口，实测
//!   `SHGetPropertyStoreForWindow` + `PKEY_AppUserModel_ID` 写入 → 回读 → 清空闭环。
//!
//! @author kongweiguang

use nndesk_desktop::{
    win_taskbar_identity::{
        CONSOLE_TASKBAR_APP_ID, MAX_APP_USER_MODEL_ID_CHARS,
        assign_session_window_taskbar_identity, build_session_taskbar_app_id,
        is_valid_taskbar_app_id,
    },
    win_window_ops::SessionWindowTarget,
};
use nndesk_domain::SessionId;

#[test]
fn console_and_session_taskbar_app_ids_satisfy_windows_shell_constraints() {
    assert!(is_valid_taskbar_app_id(CONSOLE_TASKBAR_APP_ID));

    let s1 = SessionId::new();
    let s2 = SessionId::new();
    let main_1 = build_session_taskbar_app_id(s1, None);
    let sec_1_d0 = build_session_taskbar_app_id(s1, Some(0));
    let sec_1_d1 = build_session_taskbar_app_id(s1, Some(1));
    let main_2 = build_session_taskbar_app_id(s2, None);

    for candidate in [&main_1, &sec_1_d0, &sec_1_d1, &main_2] {
        assert!(
            is_valid_taskbar_app_id(candidate),
            "生成的 AppUserModelID 不符合 Windows Shell 规范：{candidate}"
        );
        assert!(candidate.len() <= MAX_APP_USER_MODEL_ID_CHARS);
    }

    // 主控台、主会话窗、拆出副屏窗口与不同远控会话必须统一分组到同一个任务栏图标。
    assert_eq!(main_1, CONSOLE_TASKBAR_APP_ID);
    assert_eq!(sec_1_d0, CONSOLE_TASKBAR_APP_ID);
    assert_eq!(sec_1_d1, CONSOLE_TASKBAR_APP_ID);
    assert_eq!(main_2, CONSOLE_TASKBAR_APP_ID);
    // 同参数重入必须确定性幂等。
    assert_eq!(main_1, build_session_taskbar_app_id(s1, None));
}

#[test]
fn validator_rejects_malformed_or_oversized_app_user_model_ids() {
    assert!(!is_valid_taskbar_app_id(""));
    assert!(!is_valid_taskbar_app_id("SingleSegmentOnly"));
    assert!(!is_valid_taskbar_app_id("NNDesk..EmptySegment"));
    assert!(!is_valid_taskbar_app_id("NNDesk.Has Space.Session"));
    assert!(!is_valid_taskbar_app_id("A.B.C.D.FiveSegments"));
    let oversized = format!("NNDesk.{}", "A".repeat(MAX_APP_USER_MODEL_ID_CHARS));
    assert!(!is_valid_taskbar_app_id(&oversized));
}

#[test]
fn headless_window_target_is_safely_rejected() {
    let target = SessionWindowTarget::headless(SessionId::new());
    assert!(assign_session_window_taskbar_identity(&target).is_err());
}

#[cfg(windows)]
#[test]
fn win32_property_store_round_trips_primary_and_secondary_app_user_model_id() {
    use nndesk_desktop::win_taskbar_identity::{
        clear_session_window_taskbar_identity, read_session_window_taskbar_identity,
    };
    use windows_sys::Win32::{
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE},
    };

    struct MessageWindowGuard(windows_sys::Win32::Foundation::HWND);
    impl Drop for MessageWindowGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 本测试独占创建的 `HWND_MESSAGE` 隐藏窗口，退出时销毁。
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
    }

    let class_name: Vec<u16> = "STATIC\0".encode_utf16().collect();
    let title: Vec<u16> = "nndesk-taskbar-id-test\0".encode_utf16().collect();
    // SAFETY: 创建挂在 `HWND_MESSAGE` 下的纯消息窗口（不可见、不出现在桌面或任务栏、绝不抢焦点）。
    let hwnd = unsafe {
        let hinstance = GetModuleHandleW(core::ptr::null());
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            core::ptr::null_mut(),
            hinstance,
            core::ptr::null(),
        )
    };
    assert!(!hwnd.is_null(), "创建 HWND_MESSAGE 测试消息窗口失败");
    let _guard = MessageWindowGuard(hwnd);

    let session_id = SessionId::new();
    let primary_target = SessionWindowTarget {
        session_id,
        secondary_display_id: None,
        win32_hwnd: Some(hwnd as isize),
        x11_window: None,
        appkit_ns_view: None,
    };
    let assigned_primary =
        assign_session_window_taskbar_identity(&primary_target).expect("写入主会话 AppID 应成功");
    assert_eq!(assigned_primary, CONSOLE_TASKBAR_APP_ID);
    let read_primary =
        read_session_window_taskbar_identity(&primary_target).expect("回读主会话 AppID 应成功");
    assert_eq!(read_primary.as_deref(), Some(assigned_primary.as_str()));

    let secondary_target = SessionWindowTarget {
        secondary_display_id: Some(2),
        ..primary_target
    };
    let assigned_secondary =
        assign_session_window_taskbar_identity(&secondary_target).expect("写入副屏 AppID 应成功");
    assert_eq!(assigned_secondary, assigned_primary);
    let read_secondary =
        read_session_window_taskbar_identity(&secondary_target).expect("回读副屏 AppID 应成功");
    assert_eq!(read_secondary.as_deref(), Some(assigned_secondary.as_str()));

    clear_session_window_taskbar_identity(&secondary_target);
    let after_clear =
        read_session_window_taskbar_identity(&secondary_target).expect("清空后回读应成功");
    assert_eq!(after_clear, None, "关闭窗口前清空属性后应回到 VT_EMPTY");
}
