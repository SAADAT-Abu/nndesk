//! 远程画布和终端的按键分发与编码回归。
//!
//! @author kongweiguang

use nndesk_application::{KeyState, ModifierFlags, ReliableInputEvent};
use nndesk_domain::AccessMode;
use nndesk_ui::{
    InputBridge, KeyDispatchOutcome, LOCAL_CAPTURE_KEY_CONTEXT, REMOTE_APP_CAPTURED_KEY_CONTEXT,
    REMOTE_APP_KEY_CONTEXT, REMOTE_CANVAS_CAPTURED_KEY_CONTEXT, REMOTE_CANVAS_KEY_CONTEXT,
    REMOTE_TERMINAL_KEY_CONTEXT, encode_terminal_keystroke,
    gpui_kit::{Keystroke, Modifiers},
    gpui_pre::{KeyBinding, KeyContext, Keymap},
    remote_passthrough_key_bindings,
};

/// 通过 GPUI 实际的上下文匹配验证：仅远程输入层应屏蔽 Root 的导航与复制动作。
#[test]
fn remote_contexts_suppress_root_navigation_and_copy() {
    nndesk_ui::gpui_pre::actions!(test_root_keys, [RootTab, RootTabPrev, RootCopy]);
    let copy_key = if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    };
    let mut bindings = vec![
        KeyBinding::new("tab", RootTab, Some("Root")),
        KeyBinding::new("shift-tab", RootTabPrev, Some("Root")),
        KeyBinding::new(copy_key, RootCopy, Some("Root")),
    ];
    bindings.extend(remote_passthrough_key_bindings());
    let keymap = Keymap::new(bindings);

    let root_ctx = KeyContext::parse("Root").expect("parse Root context");
    let canvas_ctx = KeyContext::parse(REMOTE_CANVAS_KEY_CONTEXT).expect("parse canvas context");
    assert_eq!(
        REMOTE_CANVAS_CAPTURED_KEY_CONTEXT,
        format!("{REMOTE_CANVAS_KEY_CONTEXT} {LOCAL_CAPTURE_KEY_CONTEXT}")
    );
    let canvas_captured_ctx = KeyContext::parse(REMOTE_CANVAS_CAPTURED_KEY_CONTEXT)
        .expect("parse captured canvas context");
    let terminal_ctx =
        KeyContext::parse(REMOTE_TERMINAL_KEY_CONTEXT).expect("parse terminal context");
    let app_ctx = KeyContext::parse(REMOTE_APP_KEY_CONTEXT).expect("parse app context");
    let app_captured_ctx =
        KeyContext::parse(REMOTE_APP_CAPTURED_KEY_CONTEXT).expect("parse captured app context");

    for key in ["tab", "shift-tab", copy_key] {
        let input = [Keystroke::parse(key).expect("parse keystroke")];
        assert_eq!(
            keymap
                .bindings_for_input(&input, std::slice::from_ref(&root_ctx))
                .0
                .len(),
            1,
            "Root 应保留 {key}"
        );
        for remote in [
            &canvas_ctx,
            &canvas_captured_ctx,
            &terminal_ctx,
            &app_ctx,
            &app_captured_ctx,
        ] {
            let stack = [root_ctx.clone(), remote.clone()];
            assert!(
                keymap.bindings_for_input(&input, &stack).0.is_empty(),
                "{remote:?} 应压制 {key}"
            );
        }
    }
}

/// 保留终端补全和中断字节，避免平台快捷键中的字符键和特殊键泄漏到 PTY。
#[test]
fn terminal_passthrough_encodes_navigation_and_interrupt() {
    for (key, expected) in [
        ("tab", Some(b"\t".as_slice())),
        ("shift-tab", Some(b"\x1b[Z".as_slice())),
        ("ctrl-c", Some([0x03].as_slice())),
        ("cmd-c", None),
        ("cmd-tab", None),
        ("cmd-enter", None),
        ("cmd-backspace", None),
        ("cmd-left", None),
        ("cmd-space", None),
    ] {
        let stroke = Keystroke::parse(key).expect("parse keystroke");
        assert_eq!(
            encode_terminal_keystroke(&stroke).as_deref(),
            expected,
            "{key}"
        );
    }
}

/// 画布使用 HID 与扫描码，按下和释放必须成对以免远端卡键。
#[test]
fn canvas_tab_and_shift_tab_map_to_hid_0x2b() {
    let mut bridge = InputBridge::new();
    let plain_tab = Keystroke {
        modifiers: Modifiers::none(),
        key: "tab".to_owned(),
        key_char: Some("\t".to_owned()),
    };
    assert_eq!(
        bridge.on_key_down(&plain_tab, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::Key {
            scancode: 0x0F,
            hid_usage: Some(0x2B),
            state: KeyState::Pressed,
            modifiers: ModifierFlags::default(),
        }])
    );
    assert_eq!(
        bridge.on_key_up(&plain_tab, AccessMode::FullControl),
        Some(ReliableInputEvent::Key {
            scancode: 0x0F,
            hid_usage: Some(0x2B),
            state: KeyState::Released,
            modifiers: ModifierFlags::default(),
        })
    );

    let shift_tab = Keystroke {
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::none()
        },
        key: "tab".to_owned(),
        key_char: None,
    };
    assert_eq!(
        bridge.on_key_down(&shift_tab, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::Key {
            scancode: 0x0F,
            hid_usage: Some(0x2B),
            state: KeyState::Pressed,
            modifiers: ModifierFlags(ModifierFlags::SHIFT),
        }])
    );
    assert_eq!(
        bridge.on_key_up(&shift_tab, AccessMode::FullControl),
        Some(ReliableInputEvent::Key {
            scancode: 0x0F,
            hid_usage: Some(0x2B),
            state: KeyState::Released,
            modifiers: ModifierFlags(ModifierFlags::SHIFT),
        })
    );
    assert_eq!(bridge.tracked_key_count(), 0);
}
