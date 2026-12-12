//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_application::{
    DiscoveredWindow, DiscoveredWindowKind, DiscoveredWindowRect as Rect, NativeWindowHandle,
    WindowInstanceToken,
};
use nndesk_media::capture::win_wgc_popup::{aligned_size, composite, same_process_popup};

/// 使用非零原点及负坐标，避免只覆盖单屏左上角的退化样例。
fn area(x: i32, y: i32) -> Rect {
    Rect {
        x,
        y,
        width: 3,
        height: 3,
    }
}

/// 偶数行距与有效内容分开；即使弹窗超过右下边缘也不能覆盖补边。
#[test]
fn odd_content_has_zero_padding() {
    assert_eq!(aligned_size(1, 1), Some((2, 2)));
    assert_eq!(aligned_size(1919, 1080), Some((1920, 1080)));
    assert_eq!(aligned_size(0, 7), None);
    assert_eq!(aligned_size(i32::MAX, 7), None);
    let mut output = [0; 64];
    assert!(composite(
        area(-8, 40),
        &mut output,
        area(-7, 41),
        &[99; 64]
    ));
    for (index, pixel) in output.as_chunks::<4>().0.iter().enumerate() {
        let inside = matches!(index, 5 | 6 | 9 | 10);
        assert_eq!(pixel, if inside { &[99; 4] } else { &[0; 4] });
    }
}

/// 左上角裁剪必须同时推进源行与列，短缓冲区或无交集不能修改父帧。
#[test]
fn negative_origin_clips_source_without_partial_write() {
    let parent = area(-10, -20);
    let popup = area(-11, -21);
    let mut output = [0; 64];
    let pixels = std::array::from_fn::<_, 64, _>(|index| index as u8);
    assert!(composite(parent, &mut output, popup, &pixels));
    assert_eq!(output[..8], pixels[20..28]);
    assert_eq!(output[16..24], pixels[36..44]);
    let expected = output;
    assert!(!composite(parent, &mut output, popup, &[99; 43]));
    assert!(!composite(
        parent,
        &mut output,
        area(i32::MAX, -20),
        &pixels
    ));
    assert_eq!(expected, output);
}

/// 相同句柄不是同一实例的证明，弹窗授权也不能跨越进程重启。
#[test]
fn token_and_popup_mismatch_refused() {
    let parent = WindowInstanceToken {
        handle: NativeWindowHandle(1),
        pid: 17,
        process_create_time_100ns: 90,
        class_name: "Main".into(),
    };
    let mut other = parent.clone();
    other.pid += 1;
    assert!(!parent.matches(&other));
    other.pid = parent.pid;
    other.process_create_time_100ns += 1;
    assert!(!parent.matches(&other));
    other.handle = NativeWindowHandle(2);
    other.class_name = "#32768".into();
    let mut popup = DiscoveredWindow {
        token: other,
        window_id: 7,
        parent_window_id: Some(6),
        kind: DiscoveredWindowKind::TransientPopup,
        app_id: "app".into(),
        title: String::new(),
        rect: area(0, 0),
        client_rect: area(0, 0),
        dpi_scale_percent: 125,
        minimized: false,
        maximized: false,
        focused: false,
        z_order: 0,
    };
    assert!(!same_process_popup(&parent, &popup));
    popup.token.process_create_time_100ns = parent.process_create_time_100ns;
    assert!(same_process_popup(&parent, &popup));
    popup.kind = DiscoveredWindowKind::Secondary;
    assert!(!same_process_popup(&parent, &popup));
}

/// 禁止初始化、读回或弹窗分支绕回全屏采集工厂，含新增后端时也必须审查此清单。
#[test]
fn no_desktop_capture_dependencies() {
    let sources = [
        include_str!("../src/capture/win_wgc.rs"),
        include_str!("../src/capture/win_wgc/session.rs"),
        include_str!("../src/capture/win_wgc_popup.rs"),
        include_str!("../src/capture/win_wgc_d3d.rs"),
    ]
    .join("\n");
    for forbidden in [
        "CaptureFactory",
        "win_dxgi",
        "win_gdi",
        "ScreenCapturer",
        "DuplicateOutput",
        "CreateForMonitor",
        "GetDC(",
        "GetWindowDC(",
        "BitBlt",
        "StretchBlt",
        "GetDesktopWindow",
    ] {
        assert!(
            !sources.contains(forbidden),
            "unexpected desktop API: {forbidden}"
        );
    }
    assert!(sources.contains("PrintWindow(") && sources.contains("PW_RENDERFULLCONTENT"));
}

#[cfg(windows)]
mod native {
    use super::*;
    use nndesk_application::{
        WindowCaptureError as Error, WindowCaptureOutcome, WindowCaptureTarget, WindowCapturer,
        WindowDiscoveryPort, WindowLifecycleSubscription,
    };
    use nndesk_media::capture::win_wgc::WinWgcWindowCapturer;
    use std::sync::Arc;
    use windows::{Win32::UI::WindowsAndMessaging::*, core::w};

    struct Local(WindowInstanceToken);
    impl WindowDiscoveryPort for Local {
        /// 采集端不得用全局枚举替代精确验证。
        fn enumerate(&self, _: &str, _: u32) -> Result<Vec<DiscoveredWindow>, Error> {
            panic!("unexpected scan")
        }
        /// 以固定本地身份模拟过期令牌。
        fn validate(&self, token: &WindowInstanceToken) -> bool {
            self.0.matches(token)
        }
        /// 无法捕获父帧时不应查询弹窗。
        fn owned_popups(&self, _: &WindowInstanceToken) -> Result<Vec<DiscoveredWindow>, Error> {
            panic!("unexpected popup")
        }
        /// 钩子生命周期由宿主维护，采集端不应创建。
        fn subscribe(&self) -> Result<Box<dyn WindowLifecycleSubscription>, Error> {
            panic!("unexpected subscription")
        }
    }

    /// 消息窗没有合成表面且不可打印，失败后必须拒绝输出而非给出桌面帧。
    #[test]
    fn inaccessible_window_fails_closed_and_rebind_revokes() {
        let handle = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WS_CHILD,
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
            .unwrap()
        };
        let token = WindowInstanceToken {
            handle: NativeWindowHandle(handle.0 as u64),
            pid: std::process::id(),
            process_create_time_100ns: 1,
            class_name: "Static".into(),
        };
        let mut capture = WinWgcWindowCapturer::new(Arc::new(Local(token.clone())), None);
        let mut target = WindowCaptureTarget {
            token,
            include_owned_popups: true,
        };
        capture.attach(target.clone()).unwrap();
        assert!(!capture.supports_gpu_sharing());
        assert!(matches!(
            capture.capture_next(0),
            Ok(WindowCaptureOutcome::AccessDeniedOrUac)
        ));
        target.token.process_create_time_100ns += 1;
        assert!(matches!(capture.attach(target), Err(Error::InvalidTarget)));
        assert!(matches!(capture.capture_next(0), Err(Error::InvalidTarget)));
        unsafe {
            DestroyWindow(handle).unwrap();
        }
    }
}
