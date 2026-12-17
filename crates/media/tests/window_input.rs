//! @author kongweiguang
#![cfg(feature = "desktop")]
#![cfg(windows)]

use nndesk_application::DiscoveredWindowRect as Rect;
use nndesk_media::input::{
    VirtualDesktopBounds,
    win_sendinput::resolve_win_key,
    win_window_input::{blocked_key, focus_gate, map_point},
};
use nndesk_protocol::{AppWindowPauseReason as Pause, ModifierFlags as Mods, NormalizedCoord};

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
