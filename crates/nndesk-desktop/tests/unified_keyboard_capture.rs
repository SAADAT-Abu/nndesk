//! 统一 Windows 物理键盘捕获路由回归测试：`Ctrl+1` 等快捷键精确有序转发、本地保留动作释放、
//! RemoteApp/Desktop 模式策略、精确 HWND 隔离、焦点切换 KeyUp 归属、队列满溢屏障与 `Ctrl+V` 粘贴前同步判定。
//!
//! @author kongweiguang

use nndesk_desktop::{
    session_bridge::ReliableInputSequenceGate,
    win_key_hook::{
        HookCaptureDecision, HookCaptureState, HookLocalAction, HookPhysicalModifiers,
        KeyboardCaptureMode, KeyboardCaptureTarget, classify_captured_key, is_paste_forward_event,
        normalize_hook_scancode,
    },
};
use nndesk_protocol::{KeyState, ModifierFlags, ReliableInputEvent, hid::usage};
use nndesk_ui::LocalShortcutAction;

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
