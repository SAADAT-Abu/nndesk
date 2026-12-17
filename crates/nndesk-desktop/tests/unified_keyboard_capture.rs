//! 统一 Windows 物理键盘捕获路由回归测试：`Ctrl+1` 等快捷键精确有序转发、本地保留动作释放、
//! RemoteApp/Desktop 模式策略、精确 HWND 隔离、焦点切换 KeyUp 归属、队列满溢屏障与 `Ctrl+V` 粘贴前同步判定。
//!
//! @author kongweiguang

use nndesk_desktop::{
    session_bridge::{HookModifierPolicySnapshot, ReliableInputSequenceGate},
    win_key_hook::{
        HookCaptureDecision, HookCaptureState, HookLocalAction, HookPhysicalModifiers,
        KeyboardCaptureMode, KeyboardCaptureTarget, classify_captured_key,
        hook_processing_required, is_paste_forward_event, is_paste_forward_event_for_policy,
        normalize_hook_scancode, prepare_hook_event_for_policy, register_keyboard_capture_hook,
        remap_hook_event_for_policy, route_physical_key,
    },
};
use nndesk_protocol::{
    KeyState, ModifierFlags, ReliableInputEvent,
    hid::{MacKeyMapping, MacModifierTarget, ModifierMappingPolicy, usage},
};
use nndesk_ui::LocalShortcutAction;
use std::sync::{Arc, Mutex};

fn desktop_target() -> KeyboardCaptureTarget {
    KeyboardCaptureTarget {
        registration_id: 11,
        foreground_hwnd: 0x100,
        generation: 1,
        mode: KeyboardCaptureMode::Desktop,
        enabled: true,
        capture_system_combos: true,
    }
}

fn remote_app_target() -> KeyboardCaptureTarget {
    KeyboardCaptureTarget {
        registration_id: 22,
        foreground_hwnd: 0x200,
        generation: 2,
        mode: KeyboardCaptureMode::RemoteApp,
        enabled: true,
        capture_system_combos: false,
    }
}

fn phys_ctrl() -> HookPhysicalModifiers {
    HookPhysicalModifiers {
        ctrl: true,
        lctrl: true,
        ..Default::default()
    }
}

fn phys_ctrl_alt() -> HookPhysicalModifiers {
    HookPhysicalModifiers {
        ctrl: true,
        alt: true,
        lctrl: true,
        lalt: true,
        ..Default::default()
    }
}

/// 断言路由结果全部指向指定 owner 且本地必须抑制。
fn key_events(route: &nndesk_desktop::win_key_hook::HookKeyRoute) -> Vec<(u16, KeyState)> {
    route
        .deliveries
        .iter()
        .filter_map(|delivery| match &delivery.event {
            ReliableInputEvent::Key {
                hid_usage: Some(hid),
                state,
                ..
            } => Some((*hid, *state)),
            _ => None,
        })
        .collect()
}

/// 取首个键事件的 `(hid, state, modifiers)`，用于断言修饰位图而非仅断言键序列。
fn first_key(route: &nndesk_desktop::win_key_hook::HookKeyRoute) -> (u16, KeyState, ModifierFlags) {
    route
        .deliveries
        .iter()
        .find_map(|delivery| match &delivery.event {
            ReliableInputEvent::Key {
                hid_usage: Some(hid),
                state,
                modifiers,
                ..
            } => Some((*hid, *state, *modifiers)),
            _ => None,
        })
        .expect("期望至少一个键事件")
}

/// 核心回归：`Ctrl+1` 在捕获目标激活时由钩子拦截，按 `Ctrl down → 1 down → 1 up → Ctrl up`
/// 精确顺序发往远端，且本地全部抑制、没有任何本地动作事件。
#[test]
fn ctrl_digit_forwards_exact_physical_order_and_suppresses_local() {
    let target = desktop_target();
    let mut state = HookCaptureState::default();

    let ctrl_down = state.route(Some(&target), 0xA2, 0x1D, false, true, phys_ctrl());
    assert!(ctrl_down.suppress_local);
    assert!(ctrl_down.local_action.is_none());
    assert_eq!(ctrl_down.deliveries.len(), 1);
    assert_eq!(ctrl_down.deliveries[0].owner, target.registration_id);

    let digit_down = state.route(Some(&target), 0x31, 0x02, false, true, phys_ctrl());
    assert!(digit_down.suppress_local);
    match &digit_down.deliveries[0].event {
        ReliableInputEvent::Key {
            hid_usage: Some(hid),
            state: KeyState::Pressed,
            modifiers,
            ..
        } => {
            assert_eq!(*hid, 0x1E, "数字 1 必须映射为 HID 0x1E");
            assert!(modifiers.contains(ModifierFlags::CTRL));
        }
        other => panic!("期望 1 Pressed，收到 {other:?}"),
    }

    let digit_up = state.route(Some(&target), 0x31, 0x02, false, false, phys_ctrl());
    assert!(digit_up.suppress_local);
    let ctrl_up = state.route(
        Some(&target),
        0xA2,
        0x1D,
        false,
        false,
        HookPhysicalModifiers::default(),
    );
    assert!(ctrl_up.suppress_local);

    let mut all = Vec::new();
    for route in [ctrl_down, digit_down, digit_up, ctrl_up] {
        all.extend(key_events(&route));
        assert!(route.local_action.is_none());
    }
    assert_eq!(
        all,
        vec![
            (usage::CONTROL_LEFT, KeyState::Pressed),
            (0x1E, KeyState::Pressed),
            (0x1E, KeyState::Released),
            (usage::CONTROL_LEFT, KeyState::Released),
        ]
    );
    assert_eq!(state.owned_count(), 0);
}

/// 验证 `Ctrl+W`、`Ctrl+T`、`Ctrl+Shift+T` 均由统一钩子捕获一次并转发远端，不泄漏本地。
#[test]
fn common_ctrl_shortcuts_forward_once_without_local_leak() {
    let target = desktop_target();
    for (vk, _scan, expected_hid) in [(0x57u32, 0x11u32, 0x1Au16), (0x54, 0x14, 0x17)] {
        assert_eq!(
            classify_captured_key(&target, vk, expected_hid, &phys_ctrl()),
            HookCaptureDecision::Remote
        );
    }
    assert_eq!(
        classify_captured_key(&target, 0x09, 0x2B, &phys_ctrl()),
        HookCaptureDecision::Remote,
        "Ctrl+Tab 必须由远端接管而非本地焦点遍历"
    );

    // Ctrl+Shift+T 完整序列：Ctrl down → Shift down → T down/up → Shift up → Ctrl up。
    let mut state = HookCaptureState::default();
    let mut phys = phys_ctrl();
    let ctrl_down = state.route(Some(&target), 0xA2, 0x1D, false, true, phys);
    phys.shift = true;
    phys.lshift = true;
    let shift_down = state.route(Some(&target), 0xA0, 0x2A, false, true, phys);
    let t_down = state.route(Some(&target), 0x54, 0x14, false, true, phys);
    let t_up = state.route(Some(&target), 0x54, 0x14, false, false, phys);
    phys.shift = false;
    phys.lshift = false;
    let shift_up = state.route(Some(&target), 0xA0, 0x2A, false, false, phys);
    let ctrl_up = state.route(
        Some(&target),
        0xA2,
        0x1D,
        false,
        false,
        HookPhysicalModifiers::default(),
    );

    let mut all = Vec::new();
    for route in [ctrl_down, shift_down, t_down, t_up, shift_up, ctrl_up] {
        assert!(route.suppress_local, "组合键任一阶段都必须抑制本地投递");
        assert!(route.local_action.is_none());
        all.extend(key_events(&route));
    }
    assert_eq!(
        all,
        vec![
            (usage::CONTROL_LEFT, KeyState::Pressed),
            (usage::SHIFT_LEFT, KeyState::Pressed),
            (0x17, KeyState::Pressed),
            (0x17, KeyState::Released),
            (usage::SHIFT_LEFT, KeyState::Released),
            (usage::CONTROL_LEFT, KeyState::Released),
        ]
    );
}

/// 验证桌面本地保留快捷键触发前释放全部远端已按住修饰键并派发本地动作，重复按下不重复派发。
#[test]
fn local_reserved_shortcuts_release_remote_modifiers_and_dispatch_once() {
    let target = desktop_target();

    // Ctrl+Alt+M -> ToggleControlCenter
    let mut state = HookCaptureState::default();
    let phys = phys_ctrl_alt();
    let ctrl = state.route(Some(&target), 0xA2, 0x1D, false, true, phys_ctrl());
    assert!(ctrl.deliveries.iter().any(|d| matches!(
        d.event,
        ReliableInputEvent::Key {
            hid_usage: Some(usage::CONTROL_LEFT),
            state: KeyState::Pressed,
            ..
        }
    )));
    let alt = state.route(Some(&target), 0xA4, 0x38, false, true, phys);
    assert!(alt.deliveries.iter().any(|d| matches!(
        d.event,
        ReliableInputEvent::Key {
            hid_usage: Some(usage::ALT_LEFT),
            state: KeyState::Pressed,
            ..
        }
    )));
    let m_down = state.route(Some(&target), 0x4D, 0x32, false, true, phys);
    assert!(m_down.suppress_local);
    assert_eq!(
        m_down.local_action,
        Some(HookLocalAction::LocalShortcut(
            LocalShortcutAction::ToggleControlCenter
        ))
    );
    assert_eq!(m_down.local_action_owner, Some(target.registration_id));
    let has_ctrl_release = m_down.deliveries.iter().any(|d| {
        matches!(
            d.event,
            ReliableInputEvent::Key {
                hid_usage: Some(usage::CONTROL_LEFT),
                state: KeyState::Released,
                ..
            }
        )
    });
    let has_alt_release = m_down.deliveries.iter().any(|d| {
        matches!(
            d.event,
            ReliableInputEvent::Key {
                hid_usage: Some(usage::ALT_LEFT),
                state: KeyState::Released,
                ..
            }
        )
    });
    assert!(
        has_ctrl_release && has_alt_release,
        "本地动作前必须释放远端 Ctrl/Alt"
    );
    assert!(
        m_down
            .deliveries
            .iter()
            .any(|d| matches!(d.event, ReliableInputEvent::ReleaseAllModifiers))
    );
    assert!(
        !m_down.deliveries.iter().any(|d| matches!(
            d.event,
            ReliableInputEvent::Key {
                hid_usage: Some(0x10),
                state: KeyState::Pressed,
                ..
            }
        )),
        "本地保留按键 M 绝不能泄漏到远端"
    );
    assert_eq!(state.owned_count(), 0);

    // 按住重复的 M 不再二次触发本地动作。
    let repeat = state.route(Some(&target), 0x4D, 0x32, false, true, phys);
    assert!(repeat.suppress_local);
    assert!(repeat.local_action.is_none());
    assert!(repeat.deliveries.is_empty());

    // 修饰键/触发键释放阶段全部吞掉，不再误发给远端或本地。
    for (vk, scan, extended) in [
        (0x4D, 0x32, false),
        (0xA4, 0x38, false),
        (0xA2, 0x1D, false),
    ] {
        let up = state.route(
            Some(&target),
            vk,
            scan,
            extended,
            false,
            HookPhysicalModifiers::default(),
        );
        assert!(up.suppress_local);
        assert!(up.deliveries.is_empty());
        assert!(up.local_action.is_none());
    }

    // Ctrl+Alt+F / F11 与 Alt+Shift+V 同样命中对应本地动作。
    assert_eq!(
        classify_captured_key(&target, 0x46, 0x09, &phys_ctrl_alt()),
        HookCaptureDecision::LocalAction(HookLocalAction::LocalShortcut(
            LocalShortcutAction::ToggleFullscreen
        ))
    );
    assert_eq!(
        classify_captured_key(&target, 0x7A, 0x44, &phys_ctrl_alt()),
        HookCaptureDecision::LocalAction(HookLocalAction::LocalShortcut(
            LocalShortcutAction::ToggleFullscreen
        ))
    );
    let alt_shift_v = HookPhysicalModifiers {
        alt: true,
        lalt: true,
        shift: true,
        lshift: true,
        ..Default::default()
    };
    assert_eq!(
        classify_captured_key(&target, 0x56, 0x19, &alt_shift_v),
        HookCaptureDecision::LocalAction(HookLocalAction::LocalShortcut(
            LocalShortcutAction::ToggleViewOnly
        ))
    );
}

/// 验证 RemoteApp 独立策略：Ctrl+Alt+M/F/F11 与 Alt+F4 本地处理，Win/Alt+Tab 交还本地系统，
/// 桌面专属保留键 `Ctrl+Alt+T` 不再被静默吞掉而是完整转发到远端应用。
#[test]
fn remote_app_policy_keeps_local_controls_and_forwards_desktop_only_shortcuts() {
    let target = remote_app_target();
    let phys = phys_ctrl_alt();

    assert_eq!(
        classify_captured_key(&target, 0x54, 0x17, &phys),
        HookCaptureDecision::Remote,
        "RemoteApp 的 Ctrl+Alt+T 必须转发给远端应用"
    );
    assert_eq!(
        classify_captured_key(&target, 0x4D, 0x10, &phys),
        HookCaptureDecision::LocalAction(HookLocalAction::ToggleAppMenu)
    );
    assert_eq!(
        classify_captured_key(&target, 0x46, 0x09, &phys),
        HookCaptureDecision::LocalAction(HookLocalAction::ToggleAppFullscreen)
    );
    assert_eq!(
        classify_captured_key(&target, 0x7A, 0x44, &phys),
        HookCaptureDecision::LocalAction(HookLocalAction::ToggleAppFullscreen)
    );
    let alt_only = HookPhysicalModifiers {
        alt: true,
        lalt: true,
        ..Default::default()
    };
    assert_eq!(
        classify_captured_key(&target, 0x73, 0x3D, &alt_only),
        HookCaptureDecision::LocalAction(HookLocalAction::DetachWindow),
        "RemoteApp Alt+F4 必须本地解绑窗口而不是转发关闭远端应用"
    );
    let win_phys = HookPhysicalModifiers {
        lwin: true,
        ..Default::default()
    };
    assert_eq!(
        classify_captured_key(&target, 0x5B, usage::META_LEFT, &win_phys),
        HookCaptureDecision::PassThrough,
        "RemoteApp 下 Win 键交还本地窗口切换"
    );
    assert_eq!(
        classify_captured_key(&target, 0x09, usage::TAB, &alt_only),
        HookCaptureDecision::PassThrough,
        "RemoteApp 下 Alt+Tab 交还本地窗口切换"
    );

    // 实际路由 Ctrl+Alt+T：三次按键全部发往 remote app 目标。
    let mut state = HookCaptureState::default();
    let mut all = Vec::new();
    for (vk, scan, extended, is_down) in [
        (0xA2u32, 0x1Du32, false, true),
        (0xA4, 0x38, false, true),
        (0x54, 0x14, false, true),
        (0x54, 0x14, false, false),
        (0xA4, 0x38, false, false),
        (0xA2, 0x1D, false, false),
    ] {
        let phys_now = match (vk, is_down) {
            (0xA2, true) => phys_ctrl(),
            (0xA2, false) => HookPhysicalModifiers::default(),
            (0xA4, true) => phys,
            (0xA4, false) => phys_ctrl(),
            _ => phys,
        };
        let route = state.route(Some(&target), vk, scan, extended, is_down, phys_now);
        assert!(route.suppress_local);
        assert!(route.local_action.is_none());
        for delivery in route.deliveries {
            assert_eq!(delivery.owner, target.registration_id);
            all.push(delivery.event);
        }
    }
    assert!(all.iter().any(|event| matches!(
        event,
        ReliableInputEvent::Key {
            hid_usage: Some(0x17),
            state: KeyState::Pressed,
            modifiers,
            ..
        } if modifiers.contains(ModifierFlags::CTRL) && modifiers.contains(ModifierFlags::ALT)
    )));
}

/// 验证捕获目标精确绑定前台 HWND：其他窗口或未启用目标 produce 透传，不产生任何远端事件。
#[test]
fn exact_hwnd_mismatch_ignores_non_viewer_foreground_window() {
    let target = desktop_target();
    assert!(target.matches_foreground(0x100));
    assert!(!target.matches_foreground(0x101));
    assert!(!target.matches_foreground(0));
    let mut disabled = target;
    disabled.enabled = false;
    assert!(!disabled.matches_foreground(0x100));
    let mut unbound = target;
    unbound.foreground_hwnd = 0;
    assert!(!unbound.matches_foreground(0));

    let mut state = HookCaptureState::default();
    let route = state.route(None, 0xA2, 0x1D, false, true, phys_ctrl());
    assert!(!route.suppress_local);
    assert!(route.deliveries.is_empty());
    assert_eq!(state.owned_count(), 0);

    let wrong_target = KeyboardCaptureTarget {
        foreground_hwnd: 0x999,
        ..target
    };
    let mut state2 = HookCaptureState::default();
    let matched = state2.route(
        Some(&wrong_target).filter(|t| t.matches_foreground(0x100)),
        0x31,
        0x02,
        false,
        true,
        phys_ctrl(),
    );
    assert!(!matched.suppress_local);
    assert!(matched.deliveries.is_empty());
    let _ = route;
}

/// 验证焦点切换时按下键归属原会话：即使未及时清理，KeyUp 也绝不会误发给新会话；
/// 激活清理屏障后物理 KeyUp 被吞掉且新会话从干净状态开始。
#[test]
fn focus_change_key_up_never_leaks_to_new_viewer() {
    let target_a = desktop_target();
    let target_b = remote_app_target();
    let mut state = HookCaptureState::default();
    let _ = state.route(Some(&target_a), 0xA2, 0x1D, false, true, phys_ctrl());
    let _ = state.route(Some(&target_a), 0x31, 0x02, false, true, phys_ctrl());

    let up_one = state.route(Some(&target_b), 0x31, 0x02, false, false, phys_ctrl());
    assert!(up_one.suppress_local);
    assert_eq!(up_one.deliveries.len(), 1);
    assert_eq!(up_one.deliveries[0].owner, target_a.registration_id);
    assert!(matches!(
        up_one.deliveries[0].event,
        ReliableInputEvent::Key {
            hid_usage: Some(0x1E),
            state: KeyState::Released,
            ..
        }
    ));
    let up_ctrl = state.route(
        Some(&target_b),
        0xA2,
        0x1D,
        false,
        false,
        HookPhysicalModifiers::default(),
    );
    assert_eq!(up_ctrl.deliveries[0].owner, target_a.registration_id);

    // 激活新目标前的清理路径：旧 owner 收到全释放屏障，残留物理抬起被新目标吞掉。
    let mut state = HookCaptureState::default();
    let _ = state.route(Some(&target_a), 0xA2, 0x1D, false, true, phys_ctrl());
    let _ = state.route(Some(&target_a), 0x31, 0x02, false, true, phys_ctrl());
    let drained = state.release_owner(target_a.registration_id);
    assert!(
        drained
            .iter()
            .any(|d| matches!(d.event, ReliableInputEvent::ReleaseAllModifiers))
    );
    assert!(
        drained
            .iter()
            .filter(|d| matches!(
                d.event,
                ReliableInputEvent::Key {
                    state: KeyState::Released,
                    ..
                }
            ))
            .count()
            >= 2
    );
    assert_eq!(state.owned_count(), 0);
    let stale_up = state.route(Some(&target_b), 0x31, 0x02, false, false, phys_ctrl());
    assert!(stale_up.suppress_local);
    assert!(
        stale_up.deliveries.is_empty(),
        "清理后残留 KeyUp 不得发给新会话"
    );
    let stale_ctrl_up = state.route(
        Some(&target_b),
        0xA2,
        0x1D,
        false,
        false,
        HookPhysicalModifiers::default(),
    );
    assert!(stale_ctrl_up.suppress_local && stale_ctrl_up.deliveries.is_empty());

    // 旧物理键全部抬起后，新会话重新按 Ctrl 归属新 owner 且状态干净。
    let new_ctrl = state.route(Some(&target_b), 0xA2, 0x1D, false, true, phys_ctrl());
    assert_eq!(new_ctrl.deliveries[0].owner, target_b.registration_id);
    assert_eq!(new_ctrl.deliveries.len(), 1);
}

/// 验证右修饰键、AltGr 伪左 Ctrl 抑制、扩展方向键与数字小键盘物理映射准确。
#[test]
fn right_modifiers_altgr_extended_and_numpad_map_correctly() {
    assert_eq!(normalize_hook_scancode(0x4B, true), 0xE04B);
    assert_eq!(normalize_hook_scancode(0x1D, true), 0xE01D);
    assert_eq!(
        HookCaptureState::resolve_hid_usage(0x25, 0x4B, true),
        Some(usage::ARROW_LEFT)
    );
    assert_eq!(
        HookCaptureState::resolve_hid_usage(0x27, 0x4D, true),
        Some(usage::ARROW_RIGHT)
    );
    assert_eq!(
        HookCaptureState::resolve_hid_usage(0x61, 0x4F, false),
        Some(0x59),
        "数字小键盘 1 应映射为 HID Numpad 1"
    );
    assert_eq!(
        HookCaptureState::resolve_hid_usage(0xA3, 0x1D, true),
        Some(usage::CONTROL_RIGHT)
    );

    let target = desktop_target();
    let mut state = HookCaptureState::default();
    let right_alt_phys = HookPhysicalModifiers {
        alt: true,
        ralt: true,
        ..Default::default()
    };
    let alt_down = state.route(Some(&target), 0xA5, 0x38, true, true, right_alt_phys);
    assert!(matches!(
        alt_down.deliveries[0].event,
        ReliableInputEvent::Key {
            hid_usage: Some(usage::ALT_RIGHT),
            state: KeyState::Pressed,
            ..
        }
    ));

    let pseudo_phys = HookPhysicalModifiers {
        ctrl: true,
        alt: true,
        lctrl: true,
        ralt: true,
        ..right_alt_phys
    };
    let pseudo_ctrl = state.route(Some(&target), 0xA2, 0x1D, false, true, pseudo_phys);
    assert!(pseudo_ctrl.suppress_local);
    assert!(
        pseudo_ctrl.deliveries.is_empty(),
        "AltGr 伪 LCtrl 不得发给远端"
    );

    let q_down = state.route(Some(&target), 0x51, 0x10, false, true, pseudo_phys);
    assert!(q_down.suppress_local);
    let q_event = &q_down.deliveries[0].event;
    assert!(matches!(
        q_event,
        ReliableInputEvent::Key {
            hid_usage: Some(0x14),
            state: KeyState::Pressed,
            ..
        }
    ));
    if let ReliableInputEvent::Key { modifiers, .. } = q_event {
        assert!(!modifiers.contains(ModifierFlags::CTRL));
        assert!(modifiers.contains(ModifierFlags::ALT));
    }

    let pseudo_ctrl_up = state.route(Some(&target), 0xA2, 0x1D, false, false, right_alt_phys);
    assert!(pseudo_ctrl_up.suppress_local && pseudo_ctrl_up.deliveries.is_empty());
    let alt_up = state.route(
        Some(&target),
        0xA5,
        0x38,
        true,
        false,
        HookPhysicalModifiers::default(),
    );
    assert!(matches!(
        alt_up.deliveries[0].event,
        ReliableInputEvent::Key {
            hid_usage: Some(usage::ALT_RIGHT),
            state: KeyState::Released,
            ..
        }
    ));

    // 右 Ctrl 独立映射为 HID CONTROL_RIGHT。
    let right_ctrl_phys = HookPhysicalModifiers {
        ctrl: true,
        rctrl: true,
        ..Default::default()
    };
    let rctrl_down = state.route(Some(&target), 0xA3, 0x1D, true, true, right_ctrl_phys);
    assert!(matches!(
        rctrl_down.deliveries[0].event,
        ReliableInputEvent::Key {
            hid_usage: Some(usage::CONTROL_RIGHT),
            state: KeyState::Pressed,
            ..
        }
    ));
    let rctrl_up = state.route(
        Some(&target),
        0xA3,
        0x1D,
        true,
        false,
        HookPhysicalModifiers::default(),
    );
    assert!(matches!(
        rctrl_up.deliveries[0].event,
        ReliableInputEvent::Key {
            hid_usage: Some(usage::CONTROL_RIGHT),
            state: KeyState::Released,
            ..
        }
    ));
}

/// 验证队列满溢门控：推进 epoch 丢弃旧事件、挂起强制释放屏障且二次溢出继续推进。
#[test]
fn queue_overflow_advances_epoch_and_requires_release_barrier() {
    let gate = ReliableInputSequenceGate::new();
    assert_eq!(gate.snapshot_epoch(), 0);
    assert!(!gate.barrier_pending());
    assert_eq!(gate.take_barrier(), None);

    assert_eq!(gate.mark_overflow(), 1);
    assert!(gate.barrier_pending());
    assert!(gate.is_stale(0), "溢出前入队的旧事件必须全部失效");
    assert!(!gate.is_stale(1), "溢出后新 epoch 事件可在屏障后继续投递");
    assert_eq!(gate.take_barrier(), Some(1));
    assert!(!gate.barrier_pending());
    assert_eq!(gate.take_barrier(), None);

    assert_eq!(gate.mark_overflow(), 2);
    assert!(gate.is_stale(1));
    assert!(!gate.is_stale(2));
    assert_eq!(gate.take_barrier(), Some(2));
}

/// 验证钩子捕获的 `Ctrl+V` 事件仍被识别为粘贴前剪贴板抢同步触发条件。
#[test]
fn hook_captured_ctrl_v_preserves_pre_paste_detection() {
    let target = desktop_target();
    let mut state = HookCaptureState::default();
    let _ = state.route(Some(&target), 0xA2, 0x1D, false, true, phys_ctrl());
    let v_down = state.route(Some(&target), 0x56, 0x2F, false, true, phys_ctrl());
    assert!(v_down.suppress_local);
    let v_event = &v_down.deliveries[0].event;
    assert!(
        is_paste_forward_event(v_event),
        "Ctrl+V 被钩子捕获后仍必须触发 pre-paste 剪贴板同步"
    );

    let plain_v = ReliableInputEvent::Key {
        scancode: 0x2F,
        hid_usage: Some(0x19),
        state: KeyState::Pressed,
        modifiers: ModifierFlags::default(),
    };
    assert!(!is_paste_forward_event(&plain_v));
    let released_v = ReliableInputEvent::Key {
        scancode: 0x2F,
        hid_usage: Some(0x19),
        state: KeyState::Released,
        modifiers: ModifierFlags(ModifierFlags::CTRL),
    };
    assert!(!is_paste_forward_event(&released_v));
    let meta_v = ReliableInputEvent::Key {
        scancode: 0x2F,
        hid_usage: Some(0x19),
        state: KeyState::Pressed,
        modifiers: ModifierFlags(ModifierFlags::META),
    };
    assert!(is_paste_forward_event(&meta_v));
}

/// 核心回归（P0-03）：钩子抑制修饰键后 Windows 异步键盘状态可能仍报 `false`，
/// `owned_down` 必须是权威来源，否则被抑制的 Ctrl 会让 `Ctrl+1`/`Ctrl+C`/`Ctrl+V`/`Ctrl+Alt+M`
/// 全部退化成普通输入，本地保留快捷键也会失效。
#[test]
fn suppressed_modifier_ledger_is_authoritative_for_shortcut_classification() {
    let target = desktop_target();
    let mut state = HookCaptureState::default();
    // 最坏采样：Ctrl 已被钩子吞掉，`GetAsyncKeyState` 全程报 false。
    let blind = HookPhysicalModifiers::default();

    let ctrl_down = state.route(Some(&target), 0xA2, 0x1D, false, true, blind);
    assert!(ctrl_down.suppress_local);
    assert_eq!(
        key_events(&ctrl_down),
        vec![(usage::CONTROL_LEFT, KeyState::Pressed)]
    );

    // Ctrl+1：必须仍被归为远控组合键并带上 CTRL 修饰位。
    let digit_down = state.route(Some(&target), 0x31, 0x02, false, true, blind);
    assert!(digit_down.suppress_local);
    let (hid, st, modifiers) = first_key(&digit_down);
    assert_eq!((hid, st), (0x1E, KeyState::Pressed));
    assert!(modifiers.contains(ModifierFlags::CTRL));
    assert!(
        state
            .route(Some(&target), 0x31, 0x02, false, false, blind)
            .suppress_local
    );

    // Ctrl+C：同上，必须发给远端而不是泄漏成本地输入。
    let c_down = state.route(Some(&target), 0x43, 0x2E, false, true, blind);
    assert!(c_down.suppress_local && c_down.local_action.is_none());
    let (c_hid, c_state, c_modifiers) = first_key(&c_down);
    assert_eq!((c_hid, c_state), (0x06, KeyState::Pressed));
    assert!(c_modifiers.contains(ModifierFlags::CTRL));
    let _ = state.route(Some(&target), 0x43, 0x2E, false, false, blind);

    // Ctrl+V：必须同时保持粘贴前同步判定。
    let v_down = state.route(Some(&target), 0x56, 0x2F, false, true, blind);
    assert!(v_down.suppress_local);
    let (v_hid, _, v_modifiers) = first_key(&v_down);
    assert_eq!(v_hid, 0x19);
    assert!(v_modifiers.contains(ModifierFlags::CTRL));
    assert!(
        is_paste_forward_event(&v_down.deliveries[0].event),
        "被抑制的 Ctrl 不得让 Ctrl+V 丢失 pre-paste 判定"
    );
    let _ = state.route(Some(&target), 0x56, 0x2F, false, false, blind);

    // Ctrl+Alt+M：本地保留快捷键必须在同样失真的采样下仍然生效。
    let alt_down = state.route(Some(&target), 0xA4, 0x38, false, true, blind);
    assert!(alt_down.suppress_local);
    let m_down = state.route(Some(&target), 0x4D, 0x32, false, true, blind);
    assert_eq!(
        m_down.local_action,
        Some(HookLocalAction::LocalShortcut(
            LocalShortcutAction::ToggleControlCenter
        ))
    );
    assert!(
        m_down
            .deliveries
            .iter()
            .any(|delivery| matches!(delivery.event, ReliableInputEvent::ReleaseAllModifiers))
    );

    // 释放阶段全部吞掉，账本最终清空。
    for (vk, scan) in [(0x4Du32, 0x32u32), (0xA4, 0x38), (0xA2, 0x1D)] {
        let up = state.route(Some(&target), vk, scan, false, false, blind);
        assert!(up.suppress_local && up.deliveries.is_empty());
    }
    assert!(!state.has_pending_hook_state());
}

/// 回归：捕获激活前就已物理按住的修饰键仍必须通过异步采样补入（账本不得过度否定采样）。
#[test]
fn modifiers_held_before_capture_are_synthesized_from_sampled_state() {
    let target = desktop_target();
    let mut state = HookCaptureState::default();
    let pre_held = HookPhysicalModifiers {
        ctrl: true,
        lctrl: true,
        ..Default::default()
    };
    let x_down = state.route(Some(&target), 0x58, 0x2D, false, true, pre_held);
    assert!(x_down.suppress_local);
    assert_eq!(
        key_events(&x_down),
        vec![
            (usage::CONTROL_LEFT, KeyState::Pressed),
            (0x1B, KeyState::Pressed)
        ]
    );
    let (_, _, modifiers) = first_key(&x_down);
    assert!(modifiers.contains(ModifierFlags::CTRL));
}

/// 核心回归（P1-04）：只按住 Right Win 时绝不能凭空合成 Left Win，否则远端会永久残留幻影修饰位。
#[test]
fn right_win_never_synthesizes_phantom_left_win() {
    let target = desktop_target();
    let mut state = HookCaptureState::default();
    let right_win = HookPhysicalModifiers {
        rwin: true,
        ..Default::default()
    };
    let space = state.route(Some(&target), 0x20, 0x39, false, true, right_win);
    assert!(space.suppress_local);
    let events = key_events(&space);
    assert!(
        events.contains(&(usage::META_RIGHT, KeyState::Pressed)),
        "实际事件：{events:?}"
    );
    assert!(
        !events.iter().any(|(hid, _)| *hid == usage::META_LEFT),
        "只按住 Right Win 不得合成 Left Win：{events:?}"
    );
    let (_, _, modifiers) = first_key(&space);
    assert!(modifiers.contains(ModifierFlags::META));

    // 右 Win 物理抬起必须精确释放合成的右 Win，不留任何残留修饰键。
    let space_up = state.route(Some(&target), 0x20, 0x39, false, false, right_win);
    assert_eq!(key_events(&space_up), vec![(0x2C, KeyState::Released)]);
    let right_win_up = state.route(
        Some(&target),
        0x5C,
        0x5B,
        true,
        false,
        HookPhysicalModifiers::default(),
    );
    assert_eq!(
        key_events(&right_win_up),
        vec![(usage::META_RIGHT, KeyState::Released)]
    );
    assert_eq!(state.owned_count(), 0);

    // 对称校验：只按住 Left Win 时只合成 Left Win。
    let mut state = HookCaptureState::default();
    let left_win = HookPhysicalModifiers {
        lwin: true,
        ..Default::default()
    };
    let space = state.route(Some(&target), 0x20, 0x39, false, true, left_win);
    let events = key_events(&space);
    assert!(events.contains(&(usage::META_LEFT, KeyState::Pressed)));
    assert!(!events.iter().any(|(hid, _)| *hid == usage::META_RIGHT));
}

/// 回归（P1-05）：钩子转发前必须能应用与 GPUI 同源的 `ModifierMappingPolicy`，
/// 否则 Windows → macOS 的 `Ctrl→Command` 映射会被绕过。
#[test]
fn hook_events_apply_modifier_mapping_policy() {
    let ctrl_v = ReliableInputEvent::Key {
        scancode: 0x2F,
        hid_usage: Some(usage::CONTROL_LEFT),
        state: KeyState::Pressed,
        modifiers: ModifierFlags(ModifierFlags::CTRL),
    };
    let policy = ModifierMappingPolicy::ToMacOs(MacKeyMapping::ctrl_command_swap());
    let remapped = remap_hook_event_for_policy(ctrl_v.clone(), policy);
    let ReliableInputEvent::Key {
        scancode,
        hid_usage,
        state,
        modifiers,
    } = remapped
    else {
        panic!("键事件重映射后仍必须是键事件");
    };
    assert_eq!(hid_usage, Some(usage::META_LEFT), "Ctrl 必须映射为 Command");
    assert_eq!(state, KeyState::Pressed);
    assert!(modifiers.contains(ModifierFlags::META));
    assert!(!modifiers.contains(ModifierFlags::CTRL));
    assert_eq!(
        scancode,
        nndesk_ui::hid_to_wire_scancode(usage::META_LEFT),
        "线上扫描码必须跟随重映射后的 HID"
    );
    // `Identity` 必须逐字保留原事件，供同构平台直接上行。
    assert_eq!(
        remap_hook_event_for_policy(ctrl_v.clone(), ModifierMappingPolicy::Identity),
        ctrl_v
    );
    // 非键事件不得被改写。
    assert_eq!(
        remap_hook_event_for_policy(ReliableInputEvent::ReleaseAllModifiers, policy),
        ReliableInputEvent::ReleaseAllModifiers
    );

    let v_after_remap = ReliableInputEvent::Key {
        scancode: 0x2F,
        hid_usage: Some(0x19),
        state: KeyState::Pressed,
        modifiers: modifiers.with(0),
    };
    assert!(
        is_paste_forward_event_for_policy(&v_after_remap, policy),
        "Ctrl→Command 后 `Cmd+V` 仍必须触发 pre-paste 同步"
    );
    assert!(is_paste_forward_event(&v_after_remap));
    assert!(!is_paste_forward_event_for_policy(
        &ReliableInputEvent::Key {
            scancode: 0x2F,
            hid_usage: Some(0x19),
            state: KeyState::Released,
            modifiers,
        },
        policy
    ));
}

/// 用真实钩子状态机按“Ctrl 已按下”的物理顺序产出一枚组合键按下路由，
/// 与线上 `hook_sender` 收到的原始事件逐字一致。
fn hook_ctrl_press(key_vk: u32, key_scan: u32) -> nndesk_desktop::win_key_hook::HookKeyRoute {
    let target = desktop_target();
    let mut state = HookCaptureState::default();
    let _ = state.route(Some(&target), 0xA2, 0x1D, false, true, phys_ctrl());
    let route = state.route(Some(&target), key_vk, key_scan, false, true, phys_ctrl());
    assert!(route.suppress_local, "Ctrl 组合键必须被钩子截获并转发远端");
    route
}

/// 从钩子路由结果中取出指定 HID 的按下事件；缺失即失败，避免断言静默跳过。
fn hook_pressed_event(
    route: &nndesk_desktop::win_key_hook::HookKeyRoute,
    hid: u16,
) -> ReliableInputEvent {
    route
        .deliveries
        .iter()
        .find(|delivery| {
            matches!(
                &delivery.event,
                ReliableInputEvent::Key {
                    hid_usage: Some(delivered),
                    state: KeyState::Pressed,
                    ..
                } if *delivered == hid
            )
        })
        .map(|delivery| delivery.event.clone())
        .unwrap_or_else(|| panic!("钩子必须产出 HID 0x{hid:02X} 的按下事件"))
}

/// 解构键事件为 `(scancode, hid, state, modifiers)`；非键事件直接失败。
fn expect_key(event: &ReliableInputEvent) -> (u32, u16, KeyState, ModifierFlags) {
    match event {
        ReliableInputEvent::Key {
            scancode,
            hid_usage: Some(hid),
            state,
            modifiers,
        } => (*scancode, *hid, *state, *modifiers),
        other => panic!("期望键事件，实际收到 {other:?}"),
    }
}

/// 回归（P1-05 收口）：会话桥接 `hook_sender` 必须按会话当前 `ModifierMappingPolicy`
/// 改写钩子捕获的按键（转发事件），并同步判定粘贴触发键（pre-paste 抢同步），
/// 覆盖 Windows → macOS 的 `Ctrl↔Command` 及其反向 macOS → Windows。
///
/// 设计原因：钩子先于 GPUI 拿到物理按键，`hook_sender` 只通过
/// `HookModifierPolicySnapshot`（单字节原子）读取策略，再经 `prepare_hook_event_for_policy`
/// 一次性完成改写与粘贴判定，因此这三者必须被同一份断言锁定。
#[test]
fn session_bridge_hook_sender_applies_modifier_mapping_policy() {
    const TARGETS: [MacModifierTarget; 3] = [
        MacModifierTarget::Command,
        MacModifierTarget::Option,
        MacModifierTarget::Control,
    ];
    // 钩子线程零锁读取依赖单字节位编码：Identity + 双向 × 27 种三键组合必须全部严格无损，
    // 否则钩子会静默降级为透传（`Ctrl↔Command` 被绕过或错误互换）。
    let snapshot = HookModifierPolicySnapshot::new(ModifierMappingPolicy::Identity);
    assert_eq!(snapshot.load(), ModifierMappingPolicy::Identity);
    for win_key in TARGETS {
        for alt_key in TARGETS {
            for ctrl_key in TARGETS {
                let mapping = MacKeyMapping {
                    win_key,
                    alt_key,
                    ctrl_key,
                };
                for policy in [
                    ModifierMappingPolicy::ToMacOs(mapping),
                    ModifierMappingPolicy::FromMacOs(mapping),
                ] {
                    snapshot.store(policy);
                    assert_eq!(snapshot.load(), policy, "策略快照必须无损往返：{policy:?}");
                }
            }
        }
    }

    // GPUI 每次快照同步写入会话当前策略（此处为办公预设：Ctrl→Command、Win→Control）。
    snapshot.store(ModifierMappingPolicy::ToMacOs(
        MacKeyMapping::ctrl_command_swap(),
    ));

    // 钩子捕获的 Ctrl 按下必须改写为 Command，证明转发事件走同一份策略。
    let ctrl_target = desktop_target();
    let mut ctrl_state = HookCaptureState::default();
    let ctrl_down = ctrl_state.route(Some(&ctrl_target), 0xA2, 0x1D, false, true, phys_ctrl());
    let (ctrl_event, ctrl_pre_paste) = prepare_hook_event_for_policy(
        hook_pressed_event(&ctrl_down, usage::CONTROL_LEFT),
        snapshot.load(),
    );
    let (ctrl_scancode, ctrl_hid, ctrl_key_state, ctrl_modifiers) = expect_key(&ctrl_event);
    assert_eq!(
        ctrl_hid,
        usage::META_LEFT,
        "Windows 的 Ctrl 必须映射为 macOS 的 Command"
    );
    assert_eq!(ctrl_key_state, KeyState::Pressed);
    assert_eq!(
        ctrl_scancode,
        nndesk_ui::hid_to_wire_scancode(usage::META_LEFT),
        "线上扫描码必须跟随重映射后的 HID"
    );
    assert!(ctrl_modifiers.contains(ModifierFlags::META));
    assert!(!ctrl_modifiers.contains(ModifierFlags::CTRL));
    assert!(!ctrl_pre_paste, "修饰键按下不得被判为粘贴触发键");

    // Ctrl+C：必须改写为 Cmd+C，且非修饰键 HID 与线上扫描码保持不变。
    let (c_press, c_pre_paste) = prepare_hook_event_for_policy(
        hook_pressed_event(&hook_ctrl_press(0x43, 0x2E), 0x06),
        snapshot.load(),
    );
    let (c_scancode, c_hid, c_key_state, c_modifiers) = expect_key(&c_press);
    assert_eq!((c_hid, c_key_state), (0x06, KeyState::Pressed));
    assert_eq!(c_scancode, 0x2E, "HID 未变时线上扫描码必须原样保留");
    assert!(c_modifiers.contains(ModifierFlags::META));
    assert!(!c_modifiers.contains(ModifierFlags::CTRL));
    assert!(!c_pre_paste);

    // Ctrl+V：改写为 Cmd+V 的同时，仍必须保留 pre-paste 剪贴板抢同步判定。
    let (v_press, v_pre_paste) = prepare_hook_event_for_policy(
        hook_pressed_event(&hook_ctrl_press(0x56, 0x2F), 0x19),
        snapshot.load(),
    );
    let (_, v_hid, v_key_state, v_modifiers) = expect_key(&v_press);
    assert_eq!((v_hid, v_key_state), (0x19, KeyState::Pressed));
    assert!(v_modifiers.contains(ModifierFlags::META));
    assert!(!v_modifiers.contains(ModifierFlags::CTRL));
    assert!(
        v_pre_paste,
        "Ctrl→Command 后 `Cmd+V` 仍必须触发 pre-paste 抢同步"
    );

    // 反向 macOS → Windows：`Cmd` 与 `Cmd+V` 必须还原为 `Ctrl` 与 `Ctrl+V`，粘贴判定不回退。
    snapshot.store(ModifierMappingPolicy::FromMacOs(
        MacKeyMapping::ctrl_command_swap(),
    ));
    let (meta_press, _) = prepare_hook_event_for_policy(
        ReliableInputEvent::Key {
            scancode: nndesk_ui::hid_to_wire_scancode(usage::META_LEFT),
            hid_usage: Some(usage::META_LEFT),
            state: KeyState::Pressed,
            modifiers: ModifierFlags(ModifierFlags::META),
        },
        snapshot.load(),
    );
    let (meta_scancode, meta_hid, _, meta_modifiers) = expect_key(&meta_press);
    assert_eq!(meta_hid, usage::CONTROL_LEFT);
    assert_eq!(
        meta_scancode,
        nndesk_ui::hid_to_wire_scancode(usage::CONTROL_LEFT)
    );
    assert!(meta_modifiers.contains(ModifierFlags::CTRL));
    assert!(!meta_modifiers.contains(ModifierFlags::META));

    let (cmd_v, cmd_v_pre_paste) = prepare_hook_event_for_policy(
        ReliableInputEvent::Key {
            scancode: 0x2F,
            hid_usage: Some(0x19),
            state: KeyState::Pressed,
            modifiers: ModifierFlags(ModifierFlags::META),
        },
        snapshot.load(),
    );
    let (_, cmd_v_hid, _, cmd_v_modifiers) = expect_key(&cmd_v);
    assert_eq!(cmd_v_hid, 0x19);
    assert!(cmd_v_modifiers.contains(ModifierFlags::CTRL));
    assert!(
        cmd_v_pre_paste,
        "`Cmd+V` 映射为 `Ctrl+V` 后仍必须触发 pre-paste 抢同步"
    );
}

/// 注册表测试串行锁：`hook_processing_required()` 等标志是进程级全局状态，
/// 并行执行会互相污染断言。
static HOOK_REGISTRY_TEST_LOCK: Mutex<()> = Mutex::new(());

/// 测试接收器捕获的事件列表。
type HookEventLog = Arc<Mutex<Vec<ReliableInputEvent>>>;
/// 与 `register_keyboard_capture_hook` 对齐的钩子发送器回调类型。
type HookInputSender = Arc<dyn Fn(ReliableInputEvent) + Send + Sync>;

/// 收集钩子转发事件的测试接收器。
fn recording_sender() -> (HookEventLog, HookInputSender) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let sender: HookInputSender = Arc::new(move |event| {
        sink.lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(event);
    });
    (events, sender)
}

/// 核心回归（P0-04）：失焦后物理松开 Ctrl 必须仍然被处理并清理账本，
/// 否则回到 nnDesk 后第一次 `Ctrl+V` 会被陈旧抑制吞掉。
#[test]
fn unfocused_physical_release_clears_suppression_before_reactivation() {
    let _serial = HOOK_REGISTRY_TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let (events, sender) = recording_sender();
    let handle = register_keyboard_capture_hook(
        nndesk_domain::SessionId::new(),
        KeyboardCaptureMode::Desktop,
        sender,
        Arc::new(|_| {}),
    );
    handle.update_capture_target(0x100, KeyboardCaptureMode::Desktop, 1, true, true);
    assert!(hook_processing_required());

    // 聚焦时按下 Ctrl：由钩子转发并记入账本。
    assert_eq!(
        route_physical_key(
            0xA2,
            0x1D,
            false,
            true,
            HookPhysicalModifiers::default(),
            Some(0x100)
        ),
        Some(true)
    );

    // 失焦（等价于画布失活）：Ctrl 被移入 `suppressed_until_up`，此时已无活跃捕获目标。
    handle.update_state(false, false);
    assert!(
        hook_processing_required(),
        "失焦后低级钩子仍必须处理物理抬起，否则抑制会永久残留"
    );

    // 失焦状态下松开 Ctrl：必须被路由（快路不得吞掉）并清空账本。
    assert_eq!(
        route_physical_key(
            0xA2,
            0x1D,
            false,
            false,
            HookPhysicalModifiers::default(),
            Some(0x100)
        ),
        Some(true)
    );
    assert!(
        !hook_processing_required(),
        "物理抬起后账本必须清空，不得继续阻塞快路"
    );

    // 回到 nnDesk 重新按下 Ctrl+V：必须正常转发且识别为粘贴。
    handle.update_capture_target(0x100, KeyboardCaptureMode::Desktop, 2, true, true);
    events
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clear();
    assert_eq!(
        route_physical_key(
            0xA2,
            0x1D,
            false,
            true,
            HookPhysicalModifiers::default(),
            Some(0x100)
        ),
        Some(true)
    );
    assert_eq!(
        route_physical_key(
            0x56,
            0x2F,
            false,
            true,
            HookPhysicalModifiers::default(),
            Some(0x100)
        ),
        Some(true)
    );
    let captured = events
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert_eq!(
        captured
            .iter()
            .filter_map(|event| match event {
                ReliableInputEvent::Key {
                    hid_usage: Some(hid),
                    state,
                    ..
                } => Some((*hid, *state)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![
            (usage::CONTROL_LEFT, KeyState::Pressed),
            (0x19, KeyState::Pressed)
        ],
        "失焦回归后第一次 Ctrl+V 必须完整转发"
    );
    assert!(
        is_paste_forward_event(captured.last().expect("V Pressed")),
        "回归后的 Ctrl+V 仍必须触发 pre-paste 同步"
    );

    // 收尾：释放物理键并注销句柄，让进程级标志归零。
    for (vk, scan) in [(0x56u32, 0x2Fu32), (0xA2, 0x1D)] {
        let _ = route_physical_key(
            vk,
            scan,
            false,
            false,
            HookPhysicalModifiers::default(),
            Some(0x100),
        );
    }
    drop(handle);
    assert!(!hook_processing_required());
}

/// 核心回归（P1-06）：句柄销毁必须先派发释放事件、再注销会话，
/// 否则异常窗口销毁时释放事件会因找不到发送器而全部丢弃，远端永久卡键。
#[test]
fn dropped_handle_dispatches_pending_release_before_unregistering() {
    let _serial = HOOK_REGISTRY_TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let (events, sender) = recording_sender();
    let handle = register_keyboard_capture_hook(
        nndesk_domain::SessionId::new(),
        KeyboardCaptureMode::Desktop,
        sender,
        Arc::new(|_| {}),
    );
    handle.update_capture_target(0x100, KeyboardCaptureMode::Desktop, 1, true, true);
    assert_eq!(
        route_physical_key(
            0xA2,
            0x1D,
            false,
            true,
            HookPhysicalModifiers::default(),
            Some(0x100)
        ),
        Some(true)
    );

    drop(handle);
    let captured = events
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert!(
        captured.iter().any(|event| matches!(
            event,
            ReliableInputEvent::Key {
                hid_usage: Some(usage::CONTROL_LEFT),
                state: KeyState::Released,
                ..
            }
        )),
        "句柄销毁必须释放仍按住的 Ctrl：{captured:?}"
    );
    assert!(
        captured
            .iter()
            .any(|event| matches!(event, ReliableInputEvent::ReleaseAllModifiers)),
        "句柄销毁必须补发 ReleaseAllModifiers 屏障：{captured:?}"
    );

    // 注册已移除但抑制账本仍在：物理抬起仍要被处理并清理，不得永久占用快路。
    assert!(hook_processing_required());
    let _ = route_physical_key(
        0xA2,
        0x1D,
        false,
        false,
        HookPhysicalModifiers::default(),
        None,
    );
    assert!(!hook_processing_required());
}
