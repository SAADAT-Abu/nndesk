//! @author kongweiguang
#![cfg(feature = "desktop")]
#![cfg(windows)]

use nndesk_application::DiscoveredWindowRect as Rect;
use nndesk_media::input::{
    VirtualDesktopBounds,
    win_sendinput::resolve_win_key,
    win_window_input::{
        InputBlockReason, WindowInputOutcome, blocked_key, claims_input_ownership, focus_gate,
        map_point,
    },
};
use nndesk_protocol::{
    AppWindowInputEvent as Event, AppWindowPauseReason as Pause, KeyState, ModifierFlags as Mods,
    MouseButton, NormalizedCoord,
};

/// 物理外框已经计入 DPI，不能因为屏幕缩放再乘一次。
#[test]
fn physical_negative_monitors_and_offscreen_padding() {
    let desktop = VirtualDesktopBounds {
        left: -2560,
        top: -720,
        width: 4480,
        height: 2160,
    };
    for scale in [100, 125, 150, 200] {
        let rect = Rect {
            x: -2000,
            y: -500,
            width: 8 * scale,
            height: 5 * scale,
        };
        let (point, absolute) =
            map_point(rect, NormalizedCoord::from_unit_f32(1.0, 1.0), desktop).unwrap();
        assert_eq!(point, (-2001 + 8 * scale, -501 + 5 * scale));
        assert_eq!(absolute.0 * 4480 / 65536 - 2560, point.0);
        assert_eq!(absolute.1 * 2160 / 65536 - 720, point.1);
        assert!(
            map_point(
                Rect { x: -2561, ..rect },
                NormalizedCoord::default(),
                desktop
            )
            .is_none()
        );
    }
    assert!(map_point(Rect::default(), NormalizedCoord::default(), desktop).is_none());
}

/// 首次按下只能触发激活申请；被遮挡时不允许向覆盖者转发。
#[test]
fn activation_does_not_forward_first_click() {
    assert_eq!(focus_gate(false, true, true), Err(Pause::FocusLost));
    assert_eq!(focus_gate(false, false, false), Err(Pause::Occluded));
    assert_eq!(focus_gate(true, false, true), Err(Pause::Occluded));
    assert_eq!(focus_gate(true, true, true), Ok(()));
}

/// HID 优先时也要按实际注入的键检查组合。
#[test]
fn system_switches_blocked_with_hid_and_scancodes() {
    for (scan, flags) in [
        (0xf, Mods::ALT),
        (0xf, Mods::META),
        (0x26, Mods::META),
        (0x20, Mods::META),
        (0xe053, Mods::CTRL | Mods::ALT),
        (0xe05b, 0),
    ] {
        assert!(blocked_key(
            resolve_win_key(scan, None).unwrap(),
            Mods(flags)
        ));
    }
    assert!(blocked_key(
        resolve_win_key(0x20, Some(0x2b)).unwrap(),
        Mods(Mods::ALT)
    ));
    assert!(!blocked_key(
        resolve_win_key(0x2e, None).unwrap(),
        Mods(Mods::CTRL)
    ));
}

/// 被动悬停、抬键/抬鼠标、空滚轮与强制释放不得申请输入归属。
#[test]
fn passive_pointer_and_tail_events_never_claim_ownership() {
    let pos = NormalizedCoord::default();
    assert!(!claims_input_ownership(&Event::Pointer { pos }));
    assert!(!claims_input_ownership(&Event::ReleaseAll));
    assert!(!claims_input_ownership(&Event::Key {
        scancode: 30,
        hid_usage: None,
        state: KeyState::Released,
        modifiers: Mods(0),
    }));
    assert!(!claims_input_ownership(&Event::Button {
        pos,
        button: MouseButton::Left,
        state: KeyState::Released,
    }));
    assert!(!claims_input_ownership(&Event::Wheel {
        pos,
        delta_x: 0,
        delta_y: 0,
        high_resolution: false,
    }));
    assert!(!claims_input_ownership(&Event::Text {
        text: String::new()
    }));
    assert!(claims_input_ownership(&Event::Key {
        scancode: 30,
        hid_usage: None,
        state: KeyState::Pressed,
        modifiers: Mods(0),
    }));
    assert!(claims_input_ownership(&Event::Button {
        pos,
        button: MouseButton::Left,
        state: KeyState::Pressed,
    }));
    assert!(claims_input_ownership(&Event::Wheel {
        pos,
        delta_x: 0,
        delta_y: 1,
        high_resolution: false,
    }));
    assert!(claims_input_ownership(&Event::Text { text: "x".into() }));
}

/// UIPI 提权窗口只映射为遮挡，不冒充安全桌面；硬屏障原因逐项原样保留。
#[test]
fn outcome_wire_mapping_separates_integrity_from_secure_desktop() {
    assert_eq!(
        WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied).wire_pause(),
        Some(Pause::Occluded)
    );
    assert_eq!(
        WindowInputOutcome::InputBlocked(InputBlockReason::FocusLost).wire_pause(),
        Some(Pause::FocusLost)
    );
    for reason in [
        Pause::Locked,
        Pause::UacOrSecureDesktop,
        Pause::Minimized,
        Pause::CaptureError,
        Pause::BudgetSuspended,
    ] {
        assert_eq!(
            WindowInputOutcome::HardPause(reason).wire_pause(),
            Some(reason)
        );
        assert!(!WindowInputOutcome::HardPause(reason).injected());
    }
    assert_eq!(WindowInputOutcome::GeometryChanged.wire_pause(), None);
    assert_eq!(WindowInputOutcome::Ignored.wire_pause(), None);
    assert!(WindowInputOutcome::Injected.injected());
}
