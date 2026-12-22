//! Wave 1E 跨平台原生 UI、USB HID 键位闭环、MacKeyMapping、Cmd 吞键补偿、AltGr 过滤、
//! 滚轮契约、1:1 DPI 校正、0ms 硬件光标叠加、macOS 标题栏预算、能力灰显与 Ack 零假成功测试。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_application::{
    CursorShapeUpdate, HostPlatformCapabilities, IdrReason, KeyState, MacKeyMapping,
    MacModifierTarget, ModifierFlags, ReliableInputEvent, RemotePowerAction, SystemControlKind,
    ViewerSessionSnapshot, hid,
    ports::{
        media::VirtualDisplaySpec,
        storage::AppSettings,
        system::{PermissionStatus, PlatformPermissionState},
    },
};
use nndesk_domain::{
    AccessMode, CursorMode, DeviceOs, EndpointIdentity, SessionGeneration, SessionId, SessionPhase,
    StreamProfile, TelemetrySnapshot,
};
use nndesk_ui::{
    BannerTone, CursorOverlayStore, InMemoryUiBridge, InputBridge, KeyDispatchOutcome,
    LocalShortcutAction, MACOS_TRAFFIC_LIGHT_INSET_PX, ScaleMode, SessionCommandBridge,
    SessionFeature, SystemControlAck, SystemControlAckTracker, ThemeTokens, UiAppBridge,
    ViewportGeometry, compute_cursor_overlay_bounds, console_titlebar_budget,
    control_center_right_offset_px, evaluate_feature_capability, format_shortcut_for_os,
    gpui_kit::{Keystroke, Modifiers, ScrollDelta, point, px},
    is_modifier_hid, key_name_to_scancode, map_scroll_delta_to_wheel, permission_banner_summary,
    resolve_key_name_to_hid, resolve_local_display_spec,
    session::capabilities::{
        CustomCursorGateInput, evaluate_custom_cursor_render, should_refresh_local_display_spec,
        sync_input_bridge_from_snapshot,
    },
    session_topbar_budget, settings_shortcut_labels_for_os,
};

/// 构造指定修饰键与键名的测试按键事件。
fn make_keystroke(key: &str, modifiers: Modifiers) -> Keystroke {
    Keystroke {
        modifiers,
        key: key.to_owned(),
        key_char: None,
    }
}

#[test]
fn hid_hub_populates_hid_usage_across_all_key_paths_and_extended_keys() {
    // 校验 Numpad、右修饰键、ContextMenu、Pause/Break 全部纳入 USB HID 0x07 枢纽
    assert_eq!(resolve_key_name_to_hid("numpad0"), Some(0x62));
    assert_eq!(resolve_key_name_to_hid("numpad_5"), Some(0x5D));
    assert_eq!(
        resolve_key_name_to_hid("kp_enter"),
        Some(hid::usage::NUMPAD_ENTER)
    );
    assert_eq!(resolve_key_name_to_hid("numpadadd"), Some(0x57));
    assert_eq!(
        resolve_key_name_to_hid("controlright"),
        Some(hid::usage::CONTROL_RIGHT)
    );
    assert_eq!(
        resolve_key_name_to_hid("right_control"),
        Some(hid::usage::CONTROL_RIGHT)
    );
    assert_eq!(
        resolve_key_name_to_hid("shiftright"),
        Some(hid::usage::SHIFT_RIGHT)
    );
    assert_eq!(
        resolve_key_name_to_hid("altright"),
        Some(hid::usage::ALT_RIGHT)
    );
    assert_eq!(
        resolve_key_name_to_hid("metaright"),
        Some(hid::usage::META_RIGHT)
    );
    assert_eq!(
        resolve_key_name_to_hid("contextmenu"),
        Some(hid::usage::CONTEXT_MENU)
    );
    assert_eq!(
        resolve_key_name_to_hid("apps"),
        Some(hid::usage::CONTEXT_MENU)
    );
    assert_eq!(resolve_key_name_to_hid("pause"), Some(hid::usage::PAUSE));
    assert_eq!(resolve_key_name_to_hid("break"), Some(hid::usage::PAUSE));

    assert_eq!(key_name_to_scancode("numpadenter"), Some(0xE01C));
    assert_eq!(key_name_to_scancode("controlright"), Some(0xE01D));
    assert_eq!(key_name_to_scancode("contextmenu"), Some(0xE05D));
    assert_eq!(key_name_to_scancode("pause"), Some(0x0045));

    // 校验 5 处构造 ReliableInputEvent::Key 全部携带 Some(hid_usage)
    let mut bridge = InputBridge::with_local_os(DeviceOs::Windows);
    bridge.set_remote_os(Some(DeviceOs::Windows));

    // 1. on_modifiers_changed Pressed
    let mod_down = bridge.on_modifiers_changed(
        Modifiers {
            shift: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );
    assert_eq!(mod_down.len(), 1);
    assert!(matches!(
        mod_down[0],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::SHIFT_LEFT),
            state: KeyState::Pressed,
            ..
        }
    ));

    // 2. on_key_down
    let ks_num5 = make_keystroke("numpad5", Modifiers::none());
    let down = bridge.on_key_down(&ks_num5, AccessMode::FullControl, true, false);
    match down {
        KeyDispatchOutcome::RemoteEvents(events) => {
            assert_eq!(events.len(), 1);
            assert!(matches!(
                events[0],
                ReliableInputEvent::Key {
                    hid_usage: Some(0x5D),
                    state: KeyState::Pressed,
                    ..
                }
            ));
        }
        other => panic!("期望 RemoteEvents，实际 {other:?}"),
    }

    // 3. on_key_up
    let up = bridge.on_key_up(&ks_num5, AccessMode::FullControl);
    assert!(matches!(
        up,
        Some(ReliableInputEvent::Key {
            hid_usage: Some(0x5D),
            state: KeyState::Released,
            ..
        })
    ));

    // 4. on_modifiers_changed Released
    let mod_up = bridge.on_modifiers_changed(Modifiers::none(), AccessMode::FullControl);
    assert!(matches!(
        mod_up.as_slice(),
        [ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::SHIFT_LEFT),
            state: KeyState::Released,
            ..
        }]
    ));

    // 5. on_focus_lost（含同时按下普通键与右修饰键，验证先释放非修饰键、后释放修饰键）
    let ks_rmeta = make_keystroke("metaright", Modifiers::none());
    let ks_a = make_keystroke("a", Modifiers::none());
    let _ = bridge.on_key_down(&ks_rmeta, AccessMode::FullControl, true, false);
    let _ = bridge.on_key_down(&ks_a, AccessMode::FullControl, true, false);
    let guard_events = bridge.on_focus_lost(AccessMode::FullControl);
    assert_eq!(guard_events.len(), 3);
    assert!(matches!(
        guard_events[0],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::A),
            state: KeyState::Released,
            ..
        }
    ));
    assert!(matches!(
        guard_events[1],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::META_RIGHT),
            state: KeyState::Released,
            ..
        }
    ));
    assert_eq!(guard_events[2], ReliableInputEvent::ReleaseAllModifiers);
}

#[test]
fn mac_key_mapping_remaps_bidirectionally_after_local_shortcuts() {
    // 场景 A：Windows 控制 macOS，启用 Ctrl ↔ Command 办公互换
    let mut win_to_mac = InputBridge::with_local_os(DeviceOs::Windows);
    win_to_mac.set_remote_os(Some(DeviceOs::MacOs));
    win_to_mac.set_mac_key_mapping(MacKeyMapping::ctrl_command_swap());

    // 按下本地 Ctrl 应映射为 macOS Command (META_LEFT = 0xE3) + ModifierFlags::META
    let ctrl_down = win_to_mac.on_modifiers_changed(
        Modifiers {
            control: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );
    assert!(matches!(
        ctrl_down.as_slice(),
        [ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::META_LEFT),
            state: KeyState::Pressed,
            modifiers,
            ..
        }] if modifiers.contains(ModifierFlags::META) && !modifiers.contains(ModifierFlags::CTRL)
    ));

    // 按下本地 Ctrl+C 应携带 remapped ModifierFlags::META 发往远端 macOS
    let ctrl_c = make_keystroke(
        "c",
        Modifiers {
            control: true,
            ..Modifiers::none()
        },
    );
    match win_to_mac.on_key_down(&ctrl_c, AccessMode::FullControl, true, false) {
        KeyDispatchOutcome::RemoteEvents(events) => {
            assert!(matches!(
                events.as_slice(),
                [ReliableInputEvent::Key {
                    hid_usage: Some(0x06),
                    state: KeyState::Pressed,
                    modifiers,
                    ..
                }] if modifiers.contains(ModifierFlags::META) && !modifiers.contains(ModifierFlags::CTRL)
            ));
        }
        other => panic!("期望透传映射后的 Cmd+C，实际 {other:?}"),
    }

    // 即使启用了 Ctrl↔Command 映射，本地保留快捷键 Ctrl+Alt+F 依然优先命中绝不泄漏
    let local_fs = make_keystroke(
        "f",
        Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        },
    );
    assert!(matches!(
        win_to_mac.on_key_down(&local_fs, AccessMode::FullControl, true, false),
        KeyDispatchOutcome::LocalShortcut {
            action: LocalShortcutAction::ToggleFullscreen,
            ..
        }
    ));

    // 场景 B：macOS 控制 Windows，启用智能快捷键互换（Command -> Control）
    let mut mac_to_win = InputBridge::with_local_os(DeviceOs::MacOs);
    mac_to_win.set_remote_os(Some(DeviceOs::Windows));
    mac_to_win.set_mac_key_mapping(MacKeyMapping {
        win_key: MacModifierTarget::Control,
        alt_key: MacModifierTarget::Option,
        ctrl_key: MacModifierTarget::Command,
    });

    let cmd_down = mac_to_win.on_modifiers_changed(
        Modifiers {
            platform: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );
    assert!(matches!(
        cmd_down.as_slice(),
        [ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Pressed,
            modifiers,
            ..
        }] if modifiers.contains(ModifierFlags::CTRL) && !modifiers.contains(ModifierFlags::META)
    ));
}

#[test]
fn macos_cmd_swallowed_keyup_compensation_releases_non_modifiers_before_modifier() {
    let mut bridge = InputBridge::with_local_os(DeviceOs::MacOs);
    bridge.set_remote_os(Some(DeviceOs::MacOs));

    // 按下 Command
    let _ = bridge.on_modifiers_changed(
        Modifiers {
            platform: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );

    // 按住 Command 期间先后按下 C 与 V，模拟 AppKit 吞掉二者的 KeyUp
    let cmd_mod = Modifiers {
        platform: true,
        ..Modifiers::none()
    };
    let _ = bridge.on_key_down(
        &make_keystroke("c", cmd_mod),
        AccessMode::FullControl,
        true,
        false,
    );
    let _ = bridge.on_key_down(
        &make_keystroke("v", cmd_mod),
        AccessMode::FullControl,
        true,
        false,
    );
    assert_eq!(bridge.tracked_key_count(), 2);

    // 松开 Command：必须先自动补发 V/C 的 Released，最后才释放 META_LEFT
    let released = bridge.on_modifiers_changed(Modifiers::none(), AccessMode::FullControl);
    assert_eq!(bridge.tracked_key_count(), 0);
    assert_eq!(released.len(), 3);

    let released_hids: Vec<u16> = released
        .iter()
        .map(|ev| match ev {
            ReliableInputEvent::Key {
                hid_usage: Some(code),
                state: KeyState::Released,
                ..
            } => *code,
            other => panic!("期望 Key Released 且携带 hid_usage，实际 {other:?}"),
        })
        .collect();

    assert!(!is_modifier_hid(released_hids[0]));
    assert!(!is_modifier_hid(released_hids[1]));
    assert_eq!(released_hids[2], hid::usage::META_LEFT);
}

#[test]
fn windows_simultaneous_ctrl_alt_preserves_both_modifiers_without_false_altgr() {
    let mut bridge = InputBridge::with_local_os(DeviceOs::Windows);
    bridge.set_remote_os(Some(DeviceOs::Linux));

    // Windows 单次事件同时按下 Ctrl+Alt 属于高频组合键，绝不能误判为 AltGr 而丢弃 LCtrl
    let ctrl_alt_down = bridge.on_modifiers_changed(
        Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );
    assert_eq!(ctrl_alt_down.len(), 2);
    assert!(matches!(
        ctrl_alt_down[0],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Pressed,
            modifiers,
            ..
        } if modifiers.contains(ModifierFlags::CTRL) && modifiers.contains(ModifierFlags::ALT)
    ));
    assert!(matches!(
        ctrl_alt_down[1],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::ALT_LEFT),
            state: KeyState::Pressed,
            modifiers,
            ..
        } if modifiers.contains(ModifierFlags::CTRL) && modifiers.contains(ModifierFlags::ALT)
    ));

    // Ctrl+Alt 期间按非保留普通键 Q：修饰键位图同时保留 CTRL 与 ALT
    let q_down = bridge.on_key_down(
        &make_keystroke(
            "q",
            Modifiers {
                control: true,
                alt: true,
                ..Modifiers::none()
            },
        ),
        AccessMode::FullControl,
        true,
        false,
    );
    match q_down {
        KeyDispatchOutcome::RemoteEvents(events) => {
            assert!(matches!(
                events.as_slice(),
                [ReliableInputEvent::Key {
                    hid_usage: Some(0x14),
                    modifiers,
                    ..
                }] if modifiers.contains(ModifierFlags::CTRL) && modifiers.contains(ModifierFlags::ALT)
            ));
        }
        other => panic!("期望透传同时携带 Ctrl+Alt 的 Q，实际 {other:?}"),
    }

    // 同时松开 Ctrl+Alt：逆序释放 ALT_LEFT 与 CONTROL_LEFT，零粘滞键
    let ctrl_alt_up = bridge.on_modifiers_changed(Modifiers::none(), AccessMode::FullControl);
    assert_eq!(ctrl_alt_up.len(), 2);
    assert!(matches!(
        ctrl_alt_up[0],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::ALT_LEFT),
            state: KeyState::Released,
            ..
        }
    ));
    assert!(matches!(
        ctrl_alt_up[1],
        ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Released,
            ..
        }
    ));

    // 先后按下 Ctrl 再按下 Alt 同样正常透传 CONTROL_LEFT 与 ALT_LEFT
    let step1 = bridge.on_modifiers_changed(
        Modifiers {
            control: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );
    assert!(matches!(
        step1.as_slice(),
        [ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Pressed,
            ..
        }]
    ));
    let step2 = bridge.on_modifiers_changed(
        Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );
    assert!(matches!(
        step2.as_slice(),
        [ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::ALT_LEFT),
            state: KeyState::Pressed,
            ..
        }]
    ));
}

#[test]
fn platform_adaptive_shortcuts_cover_macbook_and_linux_alternatives() {
    let ctrl_alt = Modifiers {
        control: true,
        alt: true,
        ..Modifiers::none()
    };
    // MacBook 无物理 End/Break：支持 Backspace / Delete
    assert_eq!(
        InputBridge::match_local_shortcut(&make_keystroke("backspace", ctrl_alt)),
        Some(LocalShortcutAction::SendCtrlAltDel)
    );
    assert_eq!(
        InputBridge::match_local_shortcut(&make_keystroke("delete", ctrl_alt)),
        Some(LocalShortcutAction::SendCtrlAltDel)
    );
    // Linux 防工作区切换冲突：额外支持 [ / ] 切屏
    assert_eq!(
        InputBridge::match_local_shortcut(&make_keystroke("[", ctrl_alt)),
        Some(LocalShortcutAction::PrevDisplay)
    );
    assert_eq!(
        InputBridge::match_local_shortcut(&make_keystroke("]", ctrl_alt)),
        Some(LocalShortcutAction::NextDisplay)
    );

    assert_eq!(
        format_shortcut_for_os(LocalShortcutAction::ToggleFullscreen, DeviceOs::MacOs),
        "⌃⌥F"
    );
    assert_eq!(
        format_shortcut_for_os(LocalShortcutAction::SendCtrlAltDel, DeviceOs::MacOs),
        "⌃⌥⌫"
    );
    assert_eq!(
        format_shortcut_for_os(LocalShortcutAction::NextDisplay, DeviceOs::Linux),
        "Ctrl+Alt+→ / ]"
    );
    assert_eq!(
        format_shortcut_for_os(LocalShortcutAction::ToggleFullscreen, DeviceOs::Windows),
        "Ctrl+Alt+F"
    );

    let mac_list = settings_shortcut_labels_for_os(DeviceOs::MacOs);
    assert!(
        mac_list
            .iter()
            .all(|(_, text)| text.contains("⌃⌥") || text.contains("⌥⇧"))
    );
    let linux_list = settings_shortcut_labels_for_os(DeviceOs::Linux);
    assert!(linux_list.iter().any(|(_, text)| text.contains("[ / ]")));
}

#[test]
fn scroll_wheel_contract_eliminates_120x120_multiplier_bug() {
    // 离散滚轮 Lines(0, 1) -> 精确 1 格 + high_resolution = false（严禁乘 120！）
    assert_eq!(
        map_scroll_delta_to_wheel(ScrollDelta::Lines(point(0.0, 1.0))),
        Some(ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 1,
            high_resolution: false,
        })
    );
    assert_eq!(
        map_scroll_delta_to_wheel(ScrollDelta::Lines(point(-2.0, -3.0))),
        Some(ReliableInputEvent::MouseWheel {
            delta_x: -2,
            delta_y: -3,
            high_resolution: false,
        })
    );

    // 精细像素滚动 Pixels(0, 40px) -> 1 个标准刻度 = 120 微步 + high_resolution = true
    assert_eq!(
        map_scroll_delta_to_wheel(ScrollDelta::Pixels(point(px(0.0), px(40.0)))),
        Some(ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 120,
            high_resolution: true,
        })
    );
    assert_eq!(
        map_scroll_delta_to_wheel(ScrollDelta::Pixels(point(px(-10.0), px(10.0)))),
        Some(ReliableInputEvent::MouseWheel {
            delta_x: -30,
            delta_y: 30,
            high_resolution: true,
        })
    );
    // 极小非零滑动不丢失，零滚动返回 None
    assert_eq!(
        map_scroll_delta_to_wheel(ScrollDelta::Pixels(point(px(0.0), px(0.1)))),
        Some(ReliableInputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 1,
            high_resolution: true,
        })
    );
    assert_eq!(
        map_scroll_delta_to_wheel(ScrollDelta::Lines(point(0.0, 0.0))),
        None
    );
}

#[test]
fn native_one_to_one_dpi_scaling_and_cursor_overlay_math_are_exact() {
    // macOS Retina 2×：1920×1080 远端帧放入 1440×900 逻辑窗口 -> 逻辑尺寸 960×540，居中 (240, 180)
    let retina = ViewportGeometry::new_with_scale_factor(
        1440.0,
        900.0,
        1920,
        1080,
        ScaleMode::NativeOneToOne,
        2.0,
    );
    let (ox, oy, w, h) = retina.image_bounds();
    assert!((w - 960.0).abs() < 0.01);
    assert!((h - 540.0).abs() < 0.01);
    assert!((ox - 240.0).abs() < 0.01);
    assert!((oy - 180.0).abs() < 0.01);
    assert_eq!(retina.map_to_remote_pixel(240.0, 180.0), Some((0, 0)));
    assert_eq!(retina.map_to_remote_pixel(720.0, 450.0), Some((960, 540)));

    // Windows 150% DPI：2560×1440 远端帧放入 1200×800 逻辑窗口 -> 逻辑尺寸 1706.67×960，溢出 (506.67, 160)
    let clamped = ViewportGeometry::clamp_native_scroll_with_scale(
        1200.0,
        800.0,
        2560,
        1440,
        1.5,
        (9999.0, 9999.0),
    );
    assert!((clamped.0 - (2560.0 / 1.5 - 1200.0)).abs() < 0.1);
    assert!((clamped.1 - (1440.0 / 1.5 - 800.0)).abs() < 0.1);

    // 0ms 硬件光标叠加几何（Retina 2× 下 display_scale = 0.5，32×32 光标绘制为 16×16 逻辑像素）
    let cursor_rect = compute_cursor_overlay_bounds(&retina, (400.0, 300.0), 32, 32, 6, 4)
        .expect("有效画布内应返回光标绘制矩形");
    assert!((cursor_rect.0 - 397.0).abs() < 0.01);
    assert!((cursor_rect.1 - 298.0).abs() < 0.01);
    assert!((cursor_rect.2 - 16.0).abs() < 0.01);
    assert!((cursor_rect.3 - 16.0).abs() < 0.01);
    // 落在画面外黑边区不绘制光标
    assert_eq!(
        compute_cursor_overlay_bounds(&retina, (10.0, 10.0), 32, 32, 0, 0),
        None
    );

    // CursorOverlayStore RGBA32 -> BGRA8 转换、shape_id 去重与退休队列回收
    let mut store = CursorOverlayStore::default();
    let update1 = CursorShapeUpdate {
        shape_id: 101,
        visible: true,
        width: 2,
        height: 1,
        hotspot_x: 1,
        hotspot_y: 0,
        // RGBA: 像素0=(R=0x11, G=0x22, B=0x33, A=0xFF), 像素1=(R=0xAA, G=0xBB, B=0xCC, A=0x80)
        rgba_pixels: vec![0x11, 0x22, 0x33, 0xFF, 0xAA, 0xBB, 0xCC, 0x80],
    };
    assert!(store.apply_update(&update1).is_ok());
    assert!(store.is_active());
    assert_eq!(store.metrics(), (2, 1, 1, 0));
    let (img1, _) = store.current_image_with_flag().expect("cursor image");
    assert_eq!(
        img1.as_bytes(0),
        Some([0x33, 0x22, 0x11, 0xFF, 0xCC, 0xBB, 0xAA, 0x80].as_slice())
    );
    store.mark_current_painted();

    // 相同 shape_id 仅更新热点不触发退休
    let update1_same = CursorShapeUpdate {
        hotspot_x: 0,
        ..update1.clone()
    };
    assert!(store.apply_update(&update1_same).is_ok());
    assert_eq!(store.retired_count(), 0);
    assert_eq!(store.metrics().2, 0);

    // 更换新 shape_id 后旧已绘纹理入退休队列
    let update2 = CursorShapeUpdate {
        shape_id: 102,
        visible: true,
        width: 1,
        height: 1,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![0xFF, 0x00, 0x00, 0xFF],
    };
    assert!(store.apply_update(&update2).is_ok());
    assert_eq!(store.retired_count(), 1);
    store.mark_current_painted();
    assert_eq!(store.drain_all().len(), 2);
    assert!(!store.is_active());
}

#[test]
fn macos_titlebar_layout_budget_and_cross_platform_fonts_are_consistent() {
    let mac_console = console_titlebar_budget(DeviceOs::MacOs, 46.0, 3);
    assert_eq!(mac_console.left_inset_px, MACOS_TRAFFIC_LIGHT_INSET_PX);
    assert!(!mac_console.show_right_window_controls);
    assert_eq!(mac_console.right_controls_width_px, 0.0);

    let mac_session = session_topbar_budget(DeviceOs::MacOs, 46.0, 3);
    assert_eq!(mac_session.left_inset_px, 76.0);
    assert!(!mac_session.show_right_window_controls);

    let win_session = session_topbar_budget(DeviceOs::Windows, 46.0, 3);
    assert_eq!(win_session.left_inset_px, 10.0);
    assert!(win_session.show_right_window_controls);
    assert_eq!(win_session.right_controls_width_px, 138.0);

    // 控制中心右锚点：macOS 贴齐右边距 10px 绝不右偏，Windows 按按钮数量动态偏移
    assert_eq!(
        control_center_right_offset_px(DeviceOs::MacOs, false, 46.0, 3),
        10.0
    );
    assert_eq!(
        control_center_right_offset_px(DeviceOs::Windows, false, 46.0, 3),
        148.0
    );
    assert_eq!(
        control_center_right_offset_px(DeviceOs::Windows, false, 46.0, 2),
        102.0
    );
    assert_eq!(
        control_center_right_offset_px(DeviceOs::MacOs, true, 46.0, 3),
        16.0
    );

    // Linux 字体回退栈不再硬编码单一 JetBrains Mono
    assert_ne!(
        ThemeTokens::mono_font_family_for_os(DeviceOs::Linux).as_ref(),
        "JetBrains Mono"
    );
    assert_eq!(
        ThemeTokens::mono_font_family_for_os(DeviceOs::Linux).as_ref(),
        "monospace"
    );
    assert_eq!(
        ThemeTokens::ui_font_fallbacks_for_os(DeviceOs::Linux)[0],
        ".SystemUIFont"
    );
}

#[test]
fn capability_gating_ack_state_machine_local_display_spec_and_permission_banner_work() {
    let mac_caps = HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: false,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: true,
        supports_display_mode_switch: true,
        supports_display_scale_switch: false,
        supports_quick_launch: false,
        supports_remote_terminal: false,
        missing_permissions: vec!["Screen recording".to_owned()],
    };

    let privacy = evaluate_feature_capability(
        SessionFeature::PrivacyScreen,
        Some(DeviceOs::MacOs),
        Some(&mac_caps),
    );
    assert!(!privacy.enabled);
    let reason = privacy.disabled_reason.expect("应提供可读中文禁用原因");
    assert!(reason.contains("macOS"));
    assert!(reason.contains("Screen recording"));

    let cad = evaluate_feature_capability(
        SessionFeature::CtrlAltDel,
        Some(DeviceOs::MacOs),
        Some(&mac_caps),
    );
    assert!(!cad.enabled);

    let mute = evaluate_feature_capability(
        SessionFeature::HostMute,
        Some(DeviceOs::MacOs),
        Some(&mac_caps),
    );
    assert!(mute.enabled);
    assert_eq!(mute.disabled_reason, None);

    // 能力未下发时默认不误封
    assert!(
        evaluate_feature_capability(SessionFeature::PrivacyScreen, Some(DeviceOs::Windows), None)
            .enabled
    );

    // Ack 驱动零假成功状态机
    let mut tracker = SystemControlAckTracker::default();
    let _ = tracker.begin_privacy_screen(true);
    assert!(
        !tracker.privacy_screen_enabled,
        "等待 Ack 前绝不能乐观翻转开关"
    );
    let fail = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: false,
        detail: Some("驱动未安装".to_owned()),
    });
    assert!(!tracker.privacy_screen_enabled);
    assert_eq!(fail.tone, BannerTone::Error);
    assert!(fail.message.contains("驱动未安装"));

    let _ = tracker.begin_privacy_screen(true);
    let ok = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PrivacyScreen,
        accepted: true,
        detail: None,
    });
    assert!(tracker.privacy_screen_enabled);
    assert_eq!(ok.tone, BannerTone::Success);

    let power_fail = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::PowerAction(RemotePowerAction::Restart),
        accepted: false,
        detail: Some("权限不足".to_owned()),
    });
    assert_eq!(power_fail.tone, BannerTone::Error);
    assert!(power_fail.message.contains("权限不足"));

    // 真实本机屏幕规格解析（替代硬编码 2560×1440@144Hz）
    let from_window = resolve_local_display_spec(None, Some((1728.0, 1117.0)), 2.0, Some(120));
    assert_eq!(from_window.width, 3456);
    assert_eq!(from_window.height, 2234);
    assert_eq!(from_window.refresh_hz, 120);

    let from_bridge = resolve_local_display_spec(
        Some(VirtualDisplaySpec::super_screen(3440, 1440, 165)),
        Some((1280.0, 720.0)),
        1.0,
        Some(60),
    );
    assert_eq!(from_bridge.width, 3440);
    assert_eq!(from_bridge.refresh_hz, 165);

    let fallback = resolve_local_display_spec(None, None, 1.0, None);
    assert_eq!(fallback.width, 1920);
    assert_eq!(fallback.height, 1080);
    assert_eq!(fallback.refresh_hz, 60);

    // 权限就绪提示条：缺失时展示、授权后自动消失
    let missing = PlatformPermissionState {
        screen_capture: PermissionStatus::Denied,
        input_injection: PermissionStatus::Denied,
        audio_capture: PermissionStatus::Granted,
        missing_permissions: vec!["Screen recording".to_owned(), "Accessibility".to_owned()],
        guidance: None,
    };
    let (summary, primary) = permission_banner_summary(&missing).expect("缺权限时应生成引导条");
    assert!(summary.contains("Screen recording"));
    assert!(summary.contains("Accessibility"));
    assert_eq!(primary, "Screen recording");

    let ready = PlatformPermissionState {
        screen_capture: PermissionStatus::Granted,
        input_injection: PermissionStatus::Granted,
        audio_capture: PermissionStatus::Granted,
        missing_permissions: Vec::new(),
        guidance: None,
    };
    assert_eq!(permission_banner_summary(&ready), None);

    // InMemoryUiBridge 权限状态与打开设置闭环
    let ep = EndpointIdentity::parse("b87e34129900aabbccddfaae").expect("valid endpoint");
    let bridge = InMemoryUiBridge::new(ep, Vec::new(), Vec::new(), AppSettings::default());
    assert!(bridge.platform_permission_state().is_ready_for_host());
    bridge.set_permission_state(missing);
    assert!(!bridge.platform_permission_state().is_ready_for_host());
    bridge
        .open_permission_settings("Screen recording")
        .expect("open permission settings");
    assert_eq!(
        bridge.opened_permission_settings(),
        vec!["Screen recording"]
    );
}

/// 轻量测试用 `SessionCommandBridge`：可按需控制 `supports_local_cursor_hiding` 与实时 `MacKeyMapping`。
struct MockSessionBridge {
    can_hide_local_cursor: Option<bool>,
    mac_key_mapping: Mutex<MacKeyMapping>,
}

impl MockSessionBridge {
    /// 构造默认测试桥接（可选覆盖本地光标隐藏能力，便于模拟 Linux 等不可隐藏平台）。
    fn new(can_hide_local_cursor: Option<bool>, mapping: MacKeyMapping) -> Self {
        Self {
            can_hide_local_cursor,
            mac_key_mapping: Mutex::new(mapping),
        }
    }

    /// 模拟用户在设置页实时修改 `MacKeyMapping` 配置。
    fn set_mac_key_mapping(&self, mapping: MacKeyMapping) {
        *self.mac_key_mapping.lock().expect("mapping lock") = mapping;
    }
}

impl SessionCommandBridge for MockSessionBridge {
    fn send_reliable_input(&self, _event: ReliableInputEvent) -> Result<(), String> {
        Ok(())
    }

    fn send_mouse_move(&self, _display_id: u16, _x_norm: u16, _y_norm: u16) -> Result<(), String> {
        Ok(())
    }

    fn send_mouse_relative(&self, _dx: i16, _dy: i16) -> Result<(), String> {
        Ok(())
    }

    fn release_all_modifiers(&self) -> Result<(), String> {
        Ok(())
    }

    fn switch_display(&self, _display_id: u16) -> Result<(), String> {
        Ok(())
    }

    fn request_virtual_display(&self, _spec: VirtualDisplaySpec) -> Result<(), String> {
        Ok(())
    }

    fn restore_physical_displays(&self) -> Result<(), String> {
        Ok(())
    }

    fn update_profile(&self, _profile: StreamProfile) -> Result<(), String> {
        Ok(())
    }

    fn request_idr(&self, _reason: IdrReason) -> Result<(), String> {
        Ok(())
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }

    fn set_lock_remote_input(&self, _locked: bool) -> Result<(), String> {
        Ok(())
    }

    fn set_host_muted(&self, _muted: bool) -> Result<(), String> {
        Ok(())
    }

    fn set_mic_passthrough(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }

    fn set_always_on_top(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }

    fn send_power_action(&self, _action: RemotePowerAction) -> Result<(), String> {
        Ok(())
    }

    fn capture_screenshot(&self) -> Result<String, String> {
        Ok("ok".to_owned())
    }

    fn export_diagnostics(&self) -> Result<String, String> {
        Ok("ok".to_owned())
    }

    fn upload_dropped_files(&self, _paths: Vec<String>) -> Result<(), String> {
        Ok(())
    }

    fn open_file_transfer(&self) -> Result<(), String> {
        Ok(())
    }

    fn open_port_forward(&self) -> Result<(), String> {
        Ok(())
    }

    fn reconnect(&self) -> Result<(), String> {
        Ok(())
    }

    fn disconnect(&self, _reason: &str) -> Result<(), String> {
        Ok(())
    }

    fn mac_key_mapping(&self) -> MacKeyMapping {
        *self.mac_key_mapping.lock().expect("mapping lock")
    }

    fn supports_local_cursor_hiding(&self) -> bool {
        self.can_hide_local_cursor
            .unwrap_or(cfg!(any(windows, target_os = "macos")))
    }
}

/// 构造用于测试快照同步与自定义光标门控的最小推流态 `ViewerSessionSnapshot`。
fn make_streaming_snapshot(remote_os: Option<DeviceOs>) -> ViewerSessionSnapshot {
    ViewerSessionSnapshot {
        session_id: SessionId::new(),
        generation: SessionGeneration(1),
        phase: SessionPhase::Streaming,
        target_endpoint: EndpointIdentity::parse("b87e34129900aabbccddfaae").expect("endpoint"),
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::default(),
        negotiated: None,
        displays: Vec::new(),
        active_display_id: Some(0),
        subscribed_displays: Vec::new(),
        force_relay: false,
        remote_os,
        remote_host_name: None,
        remote_capabilities: None,
        telemetry: TelemetrySnapshot::default(),
        last_error: None,
    }
}

#[test]
fn unsupported_local_cursor_hiding_never_renders_custom_cursor_overlay() {
    // 默认实现严格与平台能力一致：仅 Windows / macOS 返回 true
    let default_bridge = MockSessionBridge::new(None, MacKeyMapping::default());
    assert_eq!(
        default_bridge.supports_local_cursor_hiding(),
        cfg!(any(windows, target_os = "macos"))
    );

    // 即使收到有效 CursorShapeUpdate 并激活 CursorOverlayStore
    let mut cursor_store = CursorOverlayStore::default();
    cursor_store
        .apply_update(&CursorShapeUpdate {
            shape_id: 7,
            visible: true,
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_pixels: vec![0xFF; 16],
        })
        .expect("cursor shape update");
    assert!(cursor_store.is_active());

    let linux_bridge = MockSessionBridge::new(Some(false), MacKeyMapping::default());
    assert!(!linux_bridge.supports_local_cursor_hiding());

    let base_input = CustomCursorGateInput {
        supports_local_cursor_hiding: linux_bridge.supports_local_cursor_hiding(),
        is_streaming: true,
        cursor_mode: CursorMode::DesktopLocal,
        cursor_overlay_active: cursor_store.is_active(),
        has_blocking_overlay: false,
        canvas_size: Some((1280.0, 720.0)),
        pointer_canvas: Some((640.0, 360.0)),
        remote_resolution: (1920, 1080),
        scale_mode: ScaleMode::Fit,
        window_scale_factor: 1.0,
        native_scroll: (0.0, 0.0),
    };
    // 核心铁律：supports_local_cursor_hiding() == false 时绝不叠加自定义光标（零双光标）
    assert!(!evaluate_custom_cursor_render(base_input));

    // 对照组：支持隐藏本地系统光标时，同一有效画布状态正常允许绘制自定义光标
    let supported_bridge = MockSessionBridge::new(Some(true), MacKeyMapping::default());
    assert!(evaluate_custom_cursor_render(CustomCursorGateInput {
        supports_local_cursor_hiding: supported_bridge.supports_local_cursor_hiding(),
        ..base_input
    }));
    // 打开控制中心等遮挡弹层时仍会立即关闭自定义光标
    assert!(!evaluate_custom_cursor_render(CustomCursorGateInput {
        supports_local_cursor_hiding: true,
        has_blocking_overlay: true,
        ..base_input
    }));
}

#[test]
fn apply_snapshot_hot_refreshes_mac_key_mapping_and_scale_refresh_guard() {
    let bridge = MockSessionBridge::new(Some(true), MacKeyMapping::default());
    let mut input_bridge = InputBridge::with_local_os(DeviceOs::Windows);
    let snapshot = make_streaming_snapshot(Some(DeviceOs::MacOs));

    // 初始快照同步：保持默认直觉映射，本地 Ctrl 仍发 CONTROL_LEFT
    sync_input_bridge_from_snapshot(
        &mut input_bridge,
        &bridge,
        &snapshot,
        AccessMode::FullControl,
        true,
    );
    assert_eq!(input_bridge.mac_key_mapping(), MacKeyMapping::default());
    assert!(input_bridge.is_capturing());
    let before = input_bridge.on_modifiers_changed(
        Modifiers {
            control: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );
    assert!(matches!(
        before.as_slice(),
        [ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::CONTROL_LEFT),
            state: KeyState::Pressed,
            ..
        }]
    ));
    let _ = input_bridge.on_modifiers_changed(Modifiers::none(), AccessMode::FullControl);

    // 设置页实时切换为「Ctrl ↔ ⌘ 办公互换」，无需重连，下一次快照同步立即热生效
    let swapped = MacKeyMapping::ctrl_command_swap();
    bridge.set_mac_key_mapping(swapped);
    sync_input_bridge_from_snapshot(
        &mut input_bridge,
        &bridge,
        &snapshot,
        AccessMode::FullControl,
        true,
    );
    assert_eq!(input_bridge.mac_key_mapping(), swapped);
    let after = input_bridge.on_modifiers_changed(
        Modifiers {
            control: true,
            ..Modifiers::none()
        },
        AccessMode::FullControl,
    );
    assert!(matches!(
        after.as_slice(),
        [ReliableInputEvent::Key {
            hid_usage: Some(hid::usage::META_LEFT),
            state: KeyState::Pressed,
            modifiers,
            ..
        }] if modifiers.contains(ModifierFlags::META) && !modifiers.contains(ModifierFlags::CTRL)
    ));

    // 验证 render() 仅在 DPI scale_factor 变化超过阈值（> 0.001）时才重新解析本机屏幕规格
    assert!(!should_refresh_local_display_spec(1.0, 1.0));
    assert!(!should_refresh_local_display_spec(1.5, 1.5005));
    assert!(!should_refresh_local_display_spec(1.0, f32::NAN));
    assert!(should_refresh_local_display_spec(1.0, 1.25));
    assert!(should_refresh_local_display_spec(2.0, 1.5));
}
