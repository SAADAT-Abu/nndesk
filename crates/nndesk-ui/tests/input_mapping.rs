//! 键鼠输入映射、本地保留快捷键拦截、观看模式静默屏蔽与失焦防卡键测试。
//!
//! @author kongweiguang

use nndesk_application::{
    KeyState, ModifierFlags, MouseButton as ProtocolMouseButton, NormalizedCoord,
    ReliableInputEvent,
};
use nndesk_domain::AccessMode;
use nndesk_ui::{
    InputBridge, KeyDispatchOutcome, LOCAL_CAPTURE_KEY_CONTEXT, LocalShortcutAction,
    gpui_kit::{Keystroke, Modifiers, MouseButton as GpuiMouseButton, NavigationDirection},
    key_name_to_scancode, map_mouse_button, to_modifier_flags,
};

#[path = "input_mapping/remote_passthrough.rs"]
mod remote_passthrough;

/// 构造仅开启 Ctrl+Alt 的按键事件，用于验证最高优先级本地保留组合键。
fn ctrl_alt_key(key: &str) -> Keystroke {
    Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        },
        key: key.to_owned(),
        key_char: None,
    }
}

/// 所有保留组合键均优先本地执行，包括主全屏组合被占用时的功能键备选。
#[test]
fn local_reserved_shortcuts_match_strictly_and_never_leak_to_remote() {
    assert_eq!(LOCAL_CAPTURE_KEY_CONTEXT, "NndeskRemoteCaptured");

    let cases = [
        ("f", LocalShortcutAction::ToggleFullscreen),
        ("F", LocalShortcutAction::ToggleFullscreen),
        ("F11", LocalShortcutAction::ToggleFullscreen),
        ("left", LocalShortcutAction::PrevDisplay),
        ("ArrowLeft", LocalShortcutAction::PrevDisplay),
        ("right", LocalShortcutAction::NextDisplay),
        ("ArrowRight", LocalShortcutAction::NextDisplay),
        ("m", LocalShortcutAction::ToggleControlCenter),
        ("enter", LocalShortcutAction::ToggleCursorMode),
        ("g", LocalShortcutAction::ToggleHideFullscreenStrip),
        ("h", LocalShortcutAction::ToggleTelemetryHud),
        ("u", LocalShortcutAction::ToggleMiniWindow),
        ("t", LocalShortcutAction::OpenRemoteTerminal),
        ("end", LocalShortcutAction::SendCtrlAltDel),
        ("break", LocalShortcutAction::SendCtrlAltDel),
    ];

    for (key, expected) in cases {
        let mut bridge = InputBridge::new();
        // 先按下一个普通键，确保触发本地快捷键时预先释放并发送 ReleaseAllModifiers
        let normal = Keystroke {
            modifiers: Modifiers::none(),
            key: "a".to_owned(),
            key_char: Some("a".to_owned()),
        };
        assert!(matches!(
            bridge.on_key_down(&normal, AccessMode::FullControl, true, false),
            KeyDispatchOutcome::RemoteEvents(_)
        ));

        let outcome = bridge.on_key_down(&ctrl_alt_key(key), AccessMode::FullControl, true, false);
        match outcome {
            KeyDispatchOutcome::LocalShortcut { action, pre_events } => {
                assert_eq!(action, expected);
                assert!(
                    pre_events.contains(&ReliableInputEvent::ReleaseAllModifiers),
                    "触发本地保留组合键前必须释放所有远端修饰键"
                );
            }
            other => panic!("期望拦截本地保留快捷键 {key}，却得到 {other:?}"),
        }
    }

    // 附加 Shift 或 Platform 修饰键的组合不应被误拦为本地快捷键
    let ctrl_alt_shift_f = Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            shift: true,
            ..Modifiers::none()
        },
        key: "f".to_owned(),
        key_char: None,
    };
    assert_eq!(InputBridge::match_local_shortcut(&ctrl_alt_shift_f), None);

    // Alt+Shift+V 精准命中观看模式切换，带额外 Ctrl 时不误拦
    let alt_shift_v = Keystroke {
        modifiers: Modifiers {
            alt: true,
            shift: true,
            ..Modifiers::none()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    assert_eq!(
        InputBridge::match_local_shortcut(&alt_shift_v),
        Some(LocalShortcutAction::ToggleViewOnly)
    );
    let ctrl_alt_shift_v = Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            shift: true,
            ..Modifiers::none()
        },
        key: "v".to_owned(),
        key_char: None,
    };
    assert_eq!(InputBridge::match_local_shortcut(&ctrl_alt_shift_v), None);
}

/// 裸 F11 必须成对发送 HID 0x44，让浏览器等远端应用继续使用自身的全屏快捷键。
#[test]
fn bare_f11_forwards_both_remote_key_edges() {
    let mut bridge = InputBridge::new();
    let key = Keystroke {
        modifiers: Modifiers::none(),
        ..ctrl_alt_key("F11")
    };
    let KeyDispatchOutcome::RemoteEvents(events) =
        bridge.on_key_down(&key, AccessMode::FullControl, true, false)
    else {
        panic!("裸 F11 应发往远端");
    };
    assert!(matches!(
        events.as_slice(),
        [ReliableInputEvent::Key {
            hid_usage: Some(0x44),
            state: KeyState::Pressed,
            ..
        }]
    ));
    assert!(matches!(
        bridge.on_key_up(&key, AccessMode::FullControl),
        Some(ReliableInputEvent::Key {
            hid_usage: Some(0x44),
            state: KeyState::Released,
            ..
        })
    ));
}

#[test]
fn view_only_mode_blocks_all_remote_inputs_but_allows_local_shortcuts() {
    let mut bridge = InputBridge::new();
    let key_a = Keystroke {
        modifiers: Modifiers::none(),
        key: "a".to_owned(),
        key_char: Some("a".to_owned()),
    };

    assert_eq!(
        bridge.on_key_down(&key_a, AccessMode::ViewOnly, true, false),
        KeyDispatchOutcome::Ignored
    );
    assert_eq!(bridge.on_key_up(&key_a, AccessMode::ViewOnly), None);
    assert!(
        bridge
            .on_modifiers_changed(
                Modifiers {
                    control: true,
                    ..Modifiers::none()
                },
                AccessMode::ViewOnly
            )
            .is_empty()
    );
    assert_eq!(
        bridge.on_mouse_move(
            NormalizedCoord::from_unit_f32(0.5, 0.5),
            AccessMode::ViewOnly
        ),
        None
    );
    assert_eq!(
        bridge.on_mouse_button(
            GpuiMouseButton::Left,
            KeyState::Pressed,
            0,
            Some(NormalizedCoord::from_unit_f32(0.5, 0.5)),
            AccessMode::ViewOnly
        ),
        None
    );

    // 观看模式下仍允许本地快捷键显隐 HUD 或切全屏，且不发送远端释放包
    assert_eq!(
        bridge.on_key_down(&ctrl_alt_key("h"), AccessMode::ViewOnly, true, false),
        KeyDispatchOutcome::LocalShortcut {
            action: LocalShortcutAction::ToggleTelemetryHud,
            pre_events: Vec::new(),
        }
    );
}

#[test]
fn non_streaming_keys_never_pollute_tracked_keys_and_keep_local_shortcuts() {
    let mut bridge = InputBridge::new();
    let key_a = Keystroke {
        modifiers: Modifiers::none(),
        key: "a".to_owned(),
        key_char: Some("a".to_owned()),
    };

    assert_eq!(
        bridge.on_key_down(&key_a, AccessMode::FullControl, false, false),
        KeyDispatchOutcome::Ignored
    );
    assert_eq!(bridge.tracked_key_count(), 0);
    assert_eq!(bridge.on_key_up(&key_a, AccessMode::FullControl), None);

    // 非推流阶段本地保留组合键仍应生效，且不产生远端预释放包
    assert_eq!(
        bridge.on_key_down(&ctrl_alt_key("f"), AccessMode::FullControl, false, false),
        KeyDispatchOutcome::LocalShortcut {
            action: LocalShortcutAction::ToggleFullscreen,
            pre_events: Vec::new(),
        }
    );
    assert_eq!(bridge.tracked_key_count(), 0);
}

/// RemoteApp 回退键盘路径：桌面专属保留键 `Ctrl+Alt+T` 完整发往远端，本地菜单/全屏保留动作仍可识别。
#[test]
fn remote_app_forwards_desktop_only_reserved_shortcut_and_keeps_local_controls() {
    let ctrl_alt_t = Keystroke {
        modifiers: Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        },
        key: "t".to_owned(),
        key_char: None,
    };
    // 桌面模式仍为本地保留动作
    let mut desktop = InputBridge::new();
    match desktop.on_key_down(&ctrl_alt_t, AccessMode::FullControl, true, false) {
        KeyDispatchOutcome::LocalShortcut { action, pre_events } => {
            assert_eq!(action, LocalShortcutAction::OpenRemoteTerminal);
            assert!(pre_events.contains(&ReliableInputEvent::ReleaseAllModifiers));
        }
        other => panic!("桌面 Ctrl+Alt+T 应为本地保留动作，收到 {other:?}"),
    }
    // RemoteApp 模式不吞桌面专属保留键，而是带 CTRL|ALT 发往远端
    let mut app = InputBridge::new();
    let outcome = app.on_key_down_remote_app(&ctrl_alt_t, AccessMode::FullControl, true, false);
    match outcome {
        KeyDispatchOutcome::RemoteEvents(events) => {
            assert!(events.iter().any(|event| matches!(
                event,
                ReliableInputEvent::Key {
                    hid_usage: Some(0x17),
                    state: KeyState::Pressed,
                    modifiers,
                    ..
                } if modifiers.contains(ModifierFlags::CTRL) && modifiers.contains(ModifierFlags::ALT)
            )));
        }
        other => panic!("RemoteApp Ctrl+Alt+T 应发往远端，收到 {other:?}"),
    }

    let ctrl_alt_m = Keystroke {
        key: "m".to_owned(),
        ..ctrl_alt_t.clone()
    };
    assert_eq!(
        InputBridge::match_remote_app_local_shortcut(&ctrl_alt_m),
        Some(LocalShortcutAction::ToggleControlCenter)
    );
    assert_eq!(
        InputBridge::match_remote_app_local_shortcut(&ctrl_alt_t),
        None
    );
    let ctrl_alt_f11 = Keystroke {
        key: "F11".to_owned(),
        ..ctrl_alt_t
    };
    assert_eq!(
        InputBridge::match_remote_app_local_shortcut(&ctrl_alt_f11),
        Some(LocalShortcutAction::ToggleFullscreen)
    );
}

#[test]
fn focus_loss_releases_tracked_keys_and_emits_release_all_modifiers() {
    let mut bridge = InputBridge::new();
    bridge.set_capturing(true);

    let key_w = Keystroke {
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::none()
        },
        key: "w".to_owned(),
        key_char: Some("W".to_owned()),
    };
    assert!(matches!(
        bridge.on_key_down(&key_w, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(_)
    ));
    assert_eq!(bridge.tracked_key_count(), 1);

    let released = bridge.on_focus_lost(AccessMode::FullControl);
    assert!(!bridge.is_capturing());
    assert_eq!(bridge.tracked_key_count(), 0);
    assert!(released.iter().any(|ev| matches!(
        ev,
        ReliableInputEvent::Key {
            scancode: 0x0011,
            state: KeyState::Released,
            ..
        }
    )));
    let release_all_count = released
        .iter()
        .filter(|ev| matches!(ev, ReliableInputEvent::ReleaseAllModifiers))
        .count();
    assert_eq!(release_all_count, 1);
    assert_eq!(
        released.last(),
        Some(&ReliableInputEvent::ReleaseAllModifiers)
    );
}

#[test]
fn scancode_modifier_flags_and_mouse_button_mappings_are_accurate() {
    assert_eq!(key_name_to_scancode("escape"), Some(0x0001));
    assert_eq!(key_name_to_scancode("enter"), Some(0x001C));
    assert_eq!(key_name_to_scancode("delete"), Some(0xE053));
    assert_eq!(key_name_to_scancode("ArrowRight"), Some(0xE04D));

    let flags = to_modifier_flags(Modifiers {
        control: true,
        shift: true,
        alt: false,
        platform: true,
        function: false,
    });
    assert!(flags.contains(ModifierFlags::CTRL));
    assert!(flags.contains(ModifierFlags::SHIFT));
    assert!(!flags.contains(ModifierFlags::ALT));
    assert!(flags.contains(ModifierFlags::META));

    assert_eq!(
        map_mouse_button(GpuiMouseButton::Navigate(NavigationDirection::Back)),
        ProtocolMouseButton::Back
    );
    assert_eq!(
        map_mouse_button(GpuiMouseButton::Navigate(NavigationDirection::Forward)),
        ProtocolMouseButton::Forward
    );
}

#[test]
fn input_elevation_required_ack_is_silent_in_tracker() {
    use nndesk_ui::{SystemControlAck, SystemControlAckTracker, SystemControlKind};

    let mut tracker = SystemControlAckTracker::default();
    let blocked = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::InputElevationRequired,
        accepted: false,
        detail: Some("SendInput 被系统 UIPI 拦截".to_owned()),
    });
    assert!(blocked.message.is_empty());
    let recovered = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::InputElevationRequired,
        accepted: true,
        detail: None,
    });
    assert!(recovered.message.is_empty());
}

/// 回归测试：设置页功能快捷键一览必须完整补齐控制中心 (`Ctrl+Alt+M` / `⌃⌥M`) 与 `Ctrl+Alt+Del`，
/// 同时锁定各平台的全屏备用键提示，让快捷键冲突时仍可从设置发现替代路径。
#[test]
fn settings_shortcut_labels_cover_control_center_ctrl_alt_del_and_top_strip_copy() {
    use nndesk_domain::DeviceOs;
    use nndesk_ui::settings_shortcut_labels_for_os;

    let win = settings_shortcut_labels_for_os(DeviceOs::Windows);
    assert_eq!(win.len(), 10);
    assert!(win.contains(&("Open / close control center", "Ctrl + Alt + M")));
    assert!(
        win.iter()
            .any(|(l, k)| l.contains("Ctrl+Alt+Del") && *k == "Ctrl + Alt + End")
    );
    assert!(
        win.iter()
            .any(|(l, _)| *l == "Hide the full-screen top bar")
    );
    assert!(win.iter().all(|(l, _)| !l.contains("悬浮球")));

    let mac = settings_shortcut_labels_for_os(DeviceOs::MacOs);
    assert!(mac.contains(&("Open / close control center", "⌃⌥M")));
    assert!(
        mac.iter()
            .any(|(l, k)| l.contains("Ctrl+Alt+Del") && *k == "⌃⌥⌫")
    );
    assert!(
        mac.iter()
            .any(|(l, _)| *l == "Hide the full-screen top bar")
    );

    let linux = settings_shortcut_labels_for_os(DeviceOs::Linux);
    for (rows, label) in [
        (win, "Ctrl + Alt + F / F11"),
        (linux, "Ctrl + Alt + F / F11"),
        (mac, "⌃⌥F / F11"),
    ] {
        assert!(rows.contains(&("Toggle exclusive full screen", label)));
    }
    assert!(linux.contains(&("Open / close control center", "Ctrl + Alt + M")));
    assert!(
        linux
            .iter()
            .any(|(l, k)| l.contains("Ctrl+Alt+Del") && *k == "Ctrl + Alt + End")
    );
}

/// 回归测试：macOS 开启中文输入法控制 Windows 时，`，`、`。`、`、`、`【`、`】` 等物理标点键必须映射为
/// 真实物理 USB HID / Windows 扫描码，而非被静默丢弃；且按下与抬起期间切换 Shift 或输入法（如 `>` 按下、`.` 抬起，
/// 或 `。` 按下、`.` 抬起）必须按物理 HID 严格成对释放，杜绝卡键；未知小语种单字符回退 `UnicodeText`。
#[test]
fn macos_cjk_ime_punctuation_and_shifted_release_work_without_stuck_keys() {
    use nndesk_domain::DeviceOs;

    let mut bridge = InputBridge::with_local_os(DeviceOs::MacOs);
    bridge.set_remote_os(Some(DeviceOs::Windows));

    // 1. macOS 中文输入法下按下 `，` (0x36 -> 0x33) 与 `。` (0x37 -> 0x34)，`prefer_character_input = false`
    for (ime_key, ascii_key, expected_hid, expected_sc) in
        [("，", ",", 0x36u16, 0x33u32), ("。", ".", 0x37u16, 0x34u32)]
    {
        let down = Keystroke {
            modifiers: Modifiers::none(),
            key: ime_key.to_owned(),
            key_char: Some(ime_key.to_owned()),
        };
        let outcome = bridge.on_key_down(&down, AccessMode::FullControl, true, false);
        assert_eq!(
            outcome,
            KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::Key {
                scancode: expected_sc,
                hid_usage: Some(expected_hid),
                state: KeyState::Pressed,
                modifiers: ModifierFlags::default(),
            }])
        );
        assert_eq!(bridge.tracked_key_count(), 1);

        // 模拟按下期间切换输入法，抬起时上报 ASCII 键名，仍能按物理 HID 精准配对释放
        let up = Keystroke {
            modifiers: Modifiers::none(),
            key: ascii_key.to_owned(),
            key_char: Some(ascii_key.to_owned()),
        };
        assert_eq!(
            bridge.on_key_up(&up, AccessMode::FullControl),
            Some(ReliableInputEvent::Key {
                scancode: expected_sc,
                hid_usage: Some(expected_hid),
                state: KeyState::Released,
                modifiers: ModifierFlags::default(),
            })
        );
        assert_eq!(bridge.tracked_key_count(), 0);
    }

    // 2. Shift 先松开场景：GPUI 按下 `Shift+.` 上报 `key = ">"`，松开 Shift 后抬起 `.` 上报 `key = "."`，绝不卡键
    let shifted_down = Keystroke {
        modifiers: Modifiers::none(),
        key: ">".to_owned(),
        key_char: Some(">".to_owned()),
    };
    assert!(matches!(
        bridge.on_key_down(&shifted_down, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(_)
    ));
    let unshifted_up = Keystroke {
        modifiers: Modifiers::none(),
        key: ".".to_owned(),
        key_char: Some(".".to_owned()),
    };
    assert_eq!(
        bridge.on_key_up(&unshifted_up, AccessMode::FullControl),
        Some(ReliableInputEvent::Key {
            scancode: 0x34,
            hid_usage: Some(0x37),
            state: KeyState::Released,
            modifiers: ModifierFlags::default(),
        })
    );
    assert_eq!(bridge.tracked_key_count(), 0);

    // 3. 未收录到物理 HID 表的非 ASCII 可打印字符（如欧语重音 `é`）在无功能修饰键时回退 UnicodeText；
    //    纯 ASCII 未知标识符仍保持 Ignored。
    let accented = Keystroke {
        modifiers: Modifiers::none(),
        key: "é".to_owned(),
        key_char: Some("é".to_owned()),
    };
    assert_eq!(
        bridge.on_key_down(&accented, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::RemoteEvents(vec![ReliableInputEvent::UnicodeText {
            text: "é".to_owned(),
        }])
    );
    let unknown_ident = Keystroke {
        modifiers: Modifiers::none(),
        key: "UnknownKey".to_owned(),
        key_char: None,
    };
    assert_eq!(
        bridge.on_key_down(&unknown_ident, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::Ignored
    );
    // 未知功能键名即便意外携带 ASCII `key_char`，也不得误发为 `UnicodeText`
    let unknown_with_ascii_char = Keystroke {
        modifiers: Modifiers::none(),
        key: "UnknownSpecialKey".to_owned(),
        key_char: Some("x".to_owned()),
    };
    assert_eq!(
        bridge.on_key_down(
            &unknown_with_ascii_char,
            AccessMode::FullControl,
            true,
            false
        ),
        KeyDispatchOutcome::Ignored
    );

    // 4. 中文/全角输入法下 `Ctrl+Alt+【/『/〔`、`Ctrl+Alt+】/』/〕` 及全角 `Ctrl+Alt+Ｆ` 均经 HID 唯一真值源命中本地快捷键
    for prev_key in ["【", "「", "『", "〔", "［"] {
        assert_eq!(
            InputBridge::match_local_shortcut(&ctrl_alt_key(prev_key)),
            Some(LocalShortcutAction::PrevDisplay),
            "键 {prev_key:?} 应命中 PrevDisplay"
        );
    }
    for next_key in ["】", "」", "』", "〕", "］"] {
        assert_eq!(
            InputBridge::match_local_shortcut(&ctrl_alt_key(next_key)),
            Some(LocalShortcutAction::NextDisplay),
            "键 {next_key:?} 应命中 NextDisplay"
        );
    }
    assert_eq!(
        InputBridge::match_local_shortcut(&ctrl_alt_key("Ｆ")),
        Some(LocalShortcutAction::ToggleFullscreen)
    );
}
