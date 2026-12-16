//! 独立窗口的 Shell 身份与原生图标回收回归。
//! @author kongweiguang

use crate::win_taskbar_identity::{
    CONSOLE_TASKBAR_APP_ID, build_session_taskbar_app_id, is_valid_taskbar_app_id,
    standalone_app_taskbar_app_id,
};
use nndesk_domain::SessionId;

/// 同一设备上每个会话与每个窗口都需不同，且最大窗口编号不可超出 Shell 限制。
#[test]
fn independent_ids() {
    let session = SessionId::new();
    let id = standalone_app_taskbar_app_id(session, u64::MAX);
    assert_eq!(
        id,
        format!("NNDesk.StandaloneApp.S{}.W{}", session.0.simple(), u64::MAX)
    );
    assert!(is_valid_taskbar_app_id(&id));
    assert_ne!(id, CONSOLE_TASKBAR_APP_ID);
    // 桌面会话窗统一复用主控台 AppID，而独立应用窗仍须保持独立分组。
    assert_eq!(
        build_session_taskbar_app_id(session, None),
        CONSOLE_TASKBAR_APP_ID
    );
    assert_ne!(id, build_session_taskbar_app_id(session, None));
    assert_ne!(id, standalone_app_taskbar_app_id(session, 1));
    assert_ne!(
        id,
        standalone_app_taskbar_app_id(SessionId::new(), u64::MAX)
    );
}

#[cfg(windows)]
mod windows {
    use std::ptr::{null, null_mut};

    use image::ImageEncoder;
    use windows_sys::Win32::{
        Foundation::HWND,
        System::Threading::{GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources},
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, ICON_BIG, ICON_SMALL, SendMessageW,
            WM_GETICON,
        },
    };

    use super::SessionId;
    use crate::{
        win_taskbar_identity::{
            assign_standalone_app_taskbar_identity, clear_session_window_taskbar_identity,
            read_session_window_taskbar_identity,
        },
        win_window_icon::WindowIconGuard,
        win_window_ops::SessionWindowTarget,
    };

    struct Hidden(HWND);

    impl Hidden {
        /// 仅消息窗口走真实 DefWindowProc，但不出现在用户的桌面上。
        fn new() -> Self {
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    windows_sys::w!("STATIC"),
                    null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            assert!(!hwnd.is_null());
            Self(hwnd)
        }

        /// 不依赖当前前台窗口，确保每次循环只操作本测试窗口。
        fn target(&self) -> SessionWindowTarget {
            SessionWindowTarget {
                win32_hwnd: Some(self.0 as isize),
                ..SessionWindowTarget::headless(SessionId::new())
            }
        }

        /// 大小图标分别读回，防止只装入其中一种也被判成功。
        fn icons(&self) -> [isize; 2] {
            [ICON_SMALL, ICON_BIG]
                .map(|kind| unsafe { SendMessageW(self.0, WM_GETICON, kind as usize, 0) })
        }
    }

    impl Drop for Hidden {
        /// 在创建线程销毁测试窗口，防止污染进程级计数。
        fn drop(&mut self) {
            assert_ne!(unsafe { DestroyWindow(self.0) }, 0);
        }
    }

    /// 真实属性存储必须在代理关闭前可读回空身份。
    #[test]
    fn property_round_trip() {
        let window = Hidden::new();
        let target = window.target();
        let id = assign_standalone_app_taskbar_identity(&target, target.session_id, 42).unwrap();
        assert_eq!(
            read_session_window_taskbar_identity(&target).unwrap(),
            Some(id)
        );
        clear_session_window_taskbar_identity(&target);
        assert_eq!(read_session_window_taskbar_identity(&target).unwrap(), None);
    }

    /// USER 与 GDI 资源归属不同，必须同时统计。
    fn counts() -> [u32; 2] {
        [GR_USEROBJECTS, GR_GDIOBJECTS]
            .map(|kind| unsafe { GetGuiResources(GetCurrentProcess(), kind) })
    }

    /// 损坏载荷和重叠安装均不得破坏已有图标，正常析构必须精确还原旧值。
    fn cycle(png: &[u8]) {
        let window = Hidden::new();
        let target = window.target();
        let before = window.icons();
        assert!(WindowIconGuard::apply(&target, &png[..12]).is_err());
        assert_eq!(window.icons(), before);
        let guard = WindowIconGuard::apply(&target, png).unwrap();
        let [small, big] = window.icons();
        assert_ne!(small, 0);
        assert_ne!(big, 0);
        assert_ne!(small, big);
        assert!(WindowIconGuard::apply(&target, png).is_err());
        drop(guard);
        assert_eq!(window.icons(), before);
    }

    /// 进程级计数必须隔离并行测试；预热一次排除系统类首次加载的固定开销。
    #[test]
    fn no_icon_leaks() {
        const CHILD: &str = "NNDESK_ICON_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .env(CHILD, "1")
                .args(["--exact", "win_window_icon::tests::windows::no_icon_leaks"])
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && stdout.contains("1 passed"),
                "{stdout} {}",
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&[128; 32 * 32 * 4], 32, 32, image::ExtendedColorType::Rgba8)
            .unwrap();
        cycle(&png);
        let baseline = counts();
        for _ in 0..128 {
            cycle(&png);
        }
        assert_eq!(counts(), baseline);
    }
}
