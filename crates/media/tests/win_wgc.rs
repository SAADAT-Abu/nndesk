//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_application::{
    DiscoveredWindow, DiscoveredWindowKind, DiscoveredWindowRect as Rect, NativeWindowHandle,
    WindowInstanceToken,
};
use nndesk_media::capture::win_wgc_popup::{aligned_size, composite, same_process_popup};

/// Uses a non-zero origin and negative coordinates, avoiding degenerate samples that only cover the
/// top-left corner of a single display.
fn area(x: i32, y: i32) -> Rect {
    Rect {
        x,
        y,
        width: 3,
        height: 3,
    }
}

/// Even row pitch is kept separate from valid content; even when a popup extends past the
/// bottom-right edge it must not overwrite the padding.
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

/// Top-left cropping must advance both source rows and columns, and short buffers or no
/// intersection must not modify the parent frame.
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

/// The same handle is no proof of the same instance, and popup authorization cannot span a process
/// restart.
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

/// Initialization, readback or popup branches are forbidden from looping back to the full-screen
/// capture factory, and this list must be reviewed whenever a backend is added.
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
        /// The capture side must not replace exact verification with global enumeration.
        fn enumerate(&self, _: &str, _: u32) -> Result<Vec<DiscoveredWindow>, Error> {
            panic!("unexpected scan")
        }
        /// Simulates an expired token with a fixed local identity.
        fn validate(&self, token: &WindowInstanceToken) -> bool {
            self.0.matches(token)
        }
        /// Popups should not be queried when the parent frame cannot be captured.
        fn owned_popups(&self, _: &WindowInstanceToken) -> Result<Vec<DiscoveredWindow>, Error> {
            panic!("unexpected popup")
        }
        /// The hook lifecycle is maintained by the host, and the capture side should not create it.
        fn subscribe(&self) -> Result<Box<dyn WindowLifecycleSubscription>, Error> {
            panic!("unexpected subscription")
        }
    }

    /// A message window has no composition surface and cannot be printed, so after failure output
    /// must be refused rather than giving a desktop frame.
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
