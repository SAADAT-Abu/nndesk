//! 控制队列合并顺序回归：目录全量快照必须原位替换，始终排在同窗 `AppWindowStreamBound` 之前。
//!
//! @author kongweiguang

use super::*;

/// 构造一条目录快照消息，只需要能被识别为 `AppWindowCatalogUpdate`。
fn catalog(title: &str) -> nndesk_application::ControlMessage {
    nndesk_application::ControlMessage::AppWindowCatalogUpdate {
        windows: vec![nndesk_protocol::RemoteAppWindowDescriptor {
            window_id: 1,
            parent_window_id: None,
            app_id: "dbx".to_owned(),
            title: title.to_owned(),
            kind: nndesk_protocol::RemoteAppWindowKind::Main,
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            dpi_scale_percent: 100,
            minimized: false,
            maximized: false,
            focused: true,
            stream_slot: Some(1),
            generation: 1,
            state: nndesk_protocol::RemoteAppWindowState::Streaming,
        }],
    }
}

/// 一段目录绑定消息，用于验证其相对目录的先后位置。
fn bound() -> nndesk_application::ControlMessage {
    nndesk_application::ControlMessage::AppWindowStreamBound {
        window_id: 1,
        stream_slot: 1,
        generation: 1,
        width: 800,
        height: 600,
        dpi_scale_percent: 100,
    }
}

/// 队满后的标题变更只能原位替换目录，绝不得把目录挪到绑定之后。
#[test]
fn catalog_update_stays_before_binding_after_coalescing() {
    let mut queue = VecDeque::new();
    coalesce_pending_control(&mut queue, catalog("旧标题"));
    coalesce_pending_control(&mut queue, bound());
    coalesce_pending_control(&mut queue, catalog("新标题"));

    let kinds: Vec<&'static str> = queue
        .iter()
        .map(|message| match message {
            nndesk_application::ControlMessage::AppWindowCatalogUpdate { .. } => "catalog",
            nndesk_application::ControlMessage::AppWindowStreamBound { .. } => "bound",
            _ => "other",
        })
        .collect();
    assert_eq!(
        kinds,
        vec!["catalog", "bound"],
        "目录必须原位替换并保持在绑定之前"
    );
    match &queue[0] {
        nndesk_application::ControlMessage::AppWindowCatalogUpdate { windows } => {
            assert_eq!(windows[0].title, "新标题");
        }
        other => panic!("首项必须是刷新后的目录快照，实际为 {other:?}"),
    }
}

/// 同一窗口的暂停通告也原位覆盖，不得因为重复通告把次序推到最后。
#[test]
fn pause_notice_replaces_in_place() {
    let mut queue = VecDeque::new();
    coalesce_pending_control(
        &mut queue,
        nndesk_application::ControlMessage::AppWindowPauseNotice {
            window_id: 7,
            generation: 1,
            reason: nndesk_protocol::AppWindowPauseReason::FocusLost,
        },
    );
    coalesce_pending_control(&mut queue, bound());
    coalesce_pending_control(
        &mut queue,
        nndesk_application::ControlMessage::AppWindowPauseNotice {
            window_id: 7,
            generation: 1,
            reason: nndesk_protocol::AppWindowPauseReason::Minimized,
        },
    );
    assert_eq!(queue.len(), 2);
    assert!(matches!(
        queue[0],
        nndesk_application::ControlMessage::AppWindowPauseNotice {
            reason: nndesk_protocol::AppWindowPauseReason::Minimized,
            ..
        }
    ));
}

/// 不同代次的同窗暂停通告保持生命周期顺序，不得提前越过目录更新。
#[test]
fn pause_notice_coalesces_only_within_same_generation() {
    let mut queue = VecDeque::new();
    let notice = |generation, reason| nndesk_application::ControlMessage::AppWindowPauseNotice {
        window_id: 7,
        generation,
        reason,
    };
    coalesce_pending_control(
        &mut queue,
        notice(1, nndesk_protocol::AppWindowPauseReason::Locked),
    );
    coalesce_pending_control(&mut queue, catalog("旧标题"));
    coalesce_pending_control(
        &mut queue,
        notice(2, nndesk_protocol::AppWindowPauseReason::FocusLost),
    );
    assert_eq!(queue.len(), 3);
    assert!(matches!(
        &queue[0],
        nndesk_application::ControlMessage::AppWindowPauseNotice { generation: 1, .. }
    ));
    assert!(matches!(
        &queue[1],
        nndesk_application::ControlMessage::AppWindowCatalogUpdate { .. }
    ));
    assert!(matches!(
        &queue[2],
        nndesk_application::ControlMessage::AppWindowPauseNotice { generation: 2, .. }
    ));
}

/// 同代次硬暂停不可被后续软提示覆盖，硬提示始终优先保留。
#[test]
fn soft_notice_never_overwrites_hard_notice() {
    let mut queue = VecDeque::new();
    coalesce_pending_control(
        &mut queue,
        nndesk_application::ControlMessage::AppWindowPauseNotice {
            window_id: 7,
            generation: 1,
            reason: nndesk_protocol::AppWindowPauseReason::UacOrSecureDesktop,
        },
    );
    coalesce_pending_control(
        &mut queue,
        nndesk_application::ControlMessage::AppWindowPauseNotice {
            window_id: 7,
            generation: 1,
            reason: nndesk_protocol::AppWindowPauseReason::FocusLost,
        },
    );
    assert!(matches!(
        queue[0],
        nndesk_application::ControlMessage::AppWindowPauseNotice {
            reason: nndesk_protocol::AppWindowPauseReason::UacOrSecureDesktop,
            ..
        }
    ));
}

/// 窗口 A 的输入失效只丢弃 A 的点击与释放，兄弟窗口 B 的点击/释放保留顺序。
#[test]
fn invalidated_binding_keeps_sibling_clicks_and_release_barriers() {
    let press = |window_id: u64, stream_slot: u16, generation: u64| {
        nndesk_application::ControlMessage::AppWindowInput {
            window_id,
            stream_slot,
            generation,
            event: nndesk_protocol::AppWindowInputEvent::Button {
                pos: nndesk_protocol::NormalizedCoord::default(),
                button: nndesk_protocol::MouseButton::Left,
                state: nndesk_protocol::KeyState::Pressed,
            },
        }
    };
    let release = |window_id: u64, stream_slot: u16, generation: u64| {
        nndesk_application::ControlMessage::AppWindowInput {
            window_id,
            stream_slot,
            generation,
            event: nndesk_protocol::AppWindowInputEvent::ReleaseAll,
        }
    };
    let queued = [
        press(1, 1, 1),
        press(2, 2, 2),
        release(1, 1, 1),
        release(2, 2, 2),
    ];
    let retained: Vec<_> = queued
        .into_iter()
        .filter(|message| {
            !nndesk_application::host::standalone_app::input_matches_binding(message, 1, 1, 1)
        })
        .collect();
    assert_eq!(retained.len(), 2);
    assert!(retained.iter().all(|message| matches!(
        message,
        nndesk_application::ControlMessage::AppWindowInput { window_id: 2, .. }
    )));
    assert!(matches!(
        &retained[1],
        nndesk_application::ControlMessage::AppWindowInput {
            event: nndesk_protocol::AppWindowInputEvent::ReleaseAll,
            ..
        }
    ));
}

/// 交互桌面上的普通捕获拒绝必须归为 CaptureError，只有桌面级锁定/安全桌面才保留原因。
#[test]
fn media_denied_separates_interactive_capture_failure_from_desktop_barriers() {
    assert_eq!(media_denied_pause(Ok(())), Pause::CaptureError);
    assert_eq!(media_denied_pause(Err(Pause::Locked)), Pause::Locked);
    assert_eq!(
        media_denied_pause(Err(Pause::UacOrSecureDesktop)),
        Pause::UacOrSecureDesktop
    );
}

/// 同窗 resize 换代/换槽应改绑持键，关闭、暂停、丢槽与令牌失效一律立即释放。
#[test]
fn held_input_rebind_plan_preserves_resize_and_releases_terminal_states() {
    let rect = nndesk_application::DiscoveredWindowRect {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    let window = nndesk_application::DiscoveredWindow {
        window_id: 7,
        parent_window_id: None,
        token: nndesk_application::WindowInstanceToken {
            handle: nndesk_application::NativeWindowHandle(1007),
            pid: 30,
            process_create_time_100ns: 20,
            class_name: "App".into(),
        },
        app_id: "app".into(),
        title: "Window".into(),
        kind: nndesk_application::DiscoveredWindowKind::Main,
        rect,
        client_rect: rect,
        dpi_scale_percent: 100,
        minimized: false,
        maximized: false,
        focused: false,
        z_order: 0,
    };
    let mut session = WindowSession::default();
    session.reconcile([window.clone()]);
    let held = (7, 1, 1);
    assert_eq!(
        held_binding_action(&session, held, Some((&window, true))),
        HeldBindingAction::Keep
    );
    assert_eq!(
        held_binding_action(&session, held, Some((&window, false))),
        HeldBindingAction::Release,
        "令牌失效必须释放持键"
    );

    let mut resized = window.clone();
    resized.rect.width += 200;
    session.reconcile([resized.clone()]);
    let item = session
        .catalog()
        .find(|item| item.window_id == 7)
        .expect("窗口仍在目录");
    assert_eq!(
        held_binding_action(&session, held, Some((&resized, true))),
        HeldBindingAction::Rebind {
            stream_slot: item.stream_slot.unwrap(),
            generation: item.generation,
            handle: 1007,
        }
    );

    for reason in [Pause::Minimized, Pause::Locked, Pause::UacOrSecureDesktop] {
        let mut paused = WindowSession::default();
        // P1-01：Pause::Minimized 现在建模为实时环境状态事实——reconcile() 中
        // 若快照报告 minimized==false 会无条件清除该屏障。测试需让快照与阻塞原因一致：
        // 模拟最小化场景时快照中的 minimized 标志也必须为 true。
        let mut snapshot_window = window.clone();
        if reason == Pause::Minimized {
            snapshot_window.minimized = true;
        }
        paused.reconcile([snapshot_window.clone()]);
        paused.pause(7, reason);
        paused.reconcile([snapshot_window.clone()]);
        assert_eq!(
            held_binding_action(&paused, held, Some((&snapshot_window, true))),
            HeldBindingAction::Release,
            "暂停态必须释放持键"
        );
    }
    let mut budget = WindowSession::default();
    budget.reconcile([window.clone()]);
    let others: Vec<_> = (8..=11)
        .map(|id| {
            let mut extra = window.clone();
            extra.window_id = id;
            extra.title = format!("Window {id}");
            extra.token.handle = nndesk_application::NativeWindowHandle(1000 + id);
            extra
        })
        .collect();
    let mut all = vec![window.clone()];
    all.extend(others.iter().cloned());
    for id in 8..=11 {
        budget.focus(id);
    }
    budget.reconcile(all);
    let after = budget
        .catalog()
        .find(|item| item.window_id == 7)
        .expect("窗口目录");
    assert_eq!(
        after.state,
        nndesk_protocol::RemoteAppWindowState::PausedBudget
    );
    assert!(after.stream_slot.is_none());
    assert_eq!(
        held_binding_action(&budget, held, Some((&window, true))),
        HeldBindingAction::Release,
        "预算暂停丢失槽位必须释放持键"
    );
    session.reconcile([]);
    assert_eq!(
        held_binding_action(&session, held, None),
        HeldBindingAction::Release,
        "关闭窗口必须释放持键"
    );
    assert_eq!(
        held_binding_action(&session, held, Some((&window, true))),
        HeldBindingAction::Release,
        "已关闭窗口不得再改绑"
    );
}

/// 确认激活时已发布的目录不得重复补发，未发布或已取消时补发判定保持明确。
#[test]
fn activation_catalog_fallback_prevents_duplicate_catalog_updates() {
    assert!(!activation_catalog_fallback(true, false));
    assert!(!activation_catalog_fallback(true, true));
    assert!(activation_catalog_fallback(false, false));
    assert!(!activation_catalog_fallback(false, true));
}

/// 预算暂停窗口收到 Focus 时先校准目录分配新流，不因激活被拒绝或仍在等待而丢失槽位。
#[test]
fn budget_suspended_focus_allocates_stream_before_activation_result() {
    fn window(id: u64) -> nndesk_application::DiscoveredWindow {
        let rect = nndesk_application::DiscoveredWindowRect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        nndesk_application::DiscoveredWindow {
            window_id: id,
            parent_window_id: None,
            token: nndesk_application::WindowInstanceToken {
                handle: nndesk_application::NativeWindowHandle(1000 + id),
                pid: 30,
                process_create_time_100ns: 20,
                class_name: "App".into(),
            },
            app_id: format!("app-{id}"),
            title: format!("Window {id}"),
            kind: nndesk_application::DiscoveredWindowKind::Main,
            rect,
            client_rect: rect,
            dpi_scale_percent: 100,
            minimized: false,
            maximized: false,
            focused: false,
            z_order: 0,
        }
    }

    let windows: Vec<_> = (1..=5).map(window).collect();
    let suspended = windows[4].clone();
    let mut session = WindowSession::default();
    session.reconcile(windows.clone());
    let before = session
        .catalog()
        .find(|item| item.window_id == suspended.window_id)
        .expect("预算暂停窗口在目录中");
    assert!(before.stream_slot.is_none());
    let old_generation = before.generation;
    assert!(activation_needs_scan(&session, &suspended, false));
    session.prioritize(suspended.window_id);
    session.reconcile(windows);
    let after = session
        .catalog()
        .find(|item| item.window_id == suspended.window_id)
        .expect("优先后窗口在目录中")
        .clone();
    let slot = after.stream_slot.expect("预算暂停窗口应立刻分配流槽");
    assert_ne!(after.generation, old_generation);
    assert!(
        session
            .bound(suspended.window_id, slot, after.generation)
            .is_some()
    );
    assert!(!activation_needs_scan(&session, &suspended, false));
    assert!(activation_needs_scan(&session, &suspended, true));
    for request_result in [false, true] {
        let hooks = activation::ActivationHooks {
            is_foreground: Box::new(|_| false),
            is_iconic: Box::new(|_| false),
            show_restore: Box::new(|_| {}),
            set_foreground: Box::new(move |_, _| request_result),
            occluded: Box::new(|_| false),
        };
        let mut controller = activation::ActivationController::default();
        let request = activation::ActivationRequest {
            request_id: 1,
            window_id: suspended.window_id,
            generation: after.generation,
            handle: 1005,
            window_instance: activation::ActivationWindowInstance {
                handle: 1005,
                pid: 30,
                process_create_time_100ns: 20,
            },
            command: activation::ActivationCommand::Focus,
        };
        let effects = controller.begin(request, &hooks, Instant::now());
        if request_result {
            assert!(effects.is_empty());
            assert!(controller.pending().is_some());
        } else {
            assert!(matches!(
                effects.as_slice(),
                [activation::ActivationEffect::Failed { .. }]
            ));
        }
        assert!(
            session
                .bound(suspended.window_id, slot, after.generation)
                .is_some()
        );
    }
}

/// 构造捕获恢复测试窗口，尺寸在最小化往返中保持完全不变。
fn recovery_window() -> nndesk_application::DiscoveredWindow {
    let rect = nndesk_application::DiscoveredWindowRect {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    nndesk_application::DiscoveredWindow {
        window_id: 7,
        parent_window_id: None,
        token: nndesk_application::WindowInstanceToken {
            handle: nndesk_application::NativeWindowHandle(1007),
            pid: 30,
            process_create_time_100ns: 20,
            class_name: "App".into(),
        },
        app_id: "app".into(),
        title: "Window".into(),
        kind: nndesk_application::DiscoveredWindowKind::Main,
        rect,
        client_rect: rect,
        dpi_scale_percent: 100,
        minimized: false,
        maximized: false,
        focused: true,
        z_order: 0,
    }
}

/// 连续重绑后旧绑定普通按下必须拒绝，只有同 epoch 释放允许映射到新槽位。
#[test]
fn stale_binding_press_is_rejected_but_same_epoch_release_rebinds() {
    let mut session = WindowSession::default();
    let original = recovery_window();
    session.reconcile([original.clone()]);
    let first = session.catalog().next().unwrap().clone();
    let first_slot = first.stream_slot.unwrap();
    let epoch = 17;
    assert!(session.adopt_input_epoch(7, first_slot, first.generation, epoch, &original));

    let mut resized = original.clone();
    resized.rect.width += 200;
    session.reconcile([resized.clone()]);
    let second = session.catalog().next().unwrap().clone();
    let second_slot = second.stream_slot.unwrap();
    assert_ne!(
        (first_slot, first.generation),
        (second_slot, second.generation)
    );

    let old_binding = InputBindingRef {
        window_id: 7,
        stream_slot: first_slot,
        generation: first.generation,
        input_epoch: Some(epoch),
    };
    let press = nndesk_protocol::AppWindowInputEvent::Button {
        pos: nndesk_protocol::NormalizedCoord::default(),
        button: nndesk_protocol::MouseButton::Left,
        state: nndesk_protocol::KeyState::Pressed,
    };
    assert!(
        resolve_input_binding(&mut session, old_binding, false, &press, &resized).is_none(),
        "旧绑定按下不得绕过绑定复核注入新窗口"
    );
    let key_press = nndesk_protocol::AppWindowInputEvent::Key {
        scancode: 0x1e,
        hid_usage: Some(0x04),
        state: nndesk_protocol::KeyState::Pressed,
        modifiers: nndesk_protocol::ModifierFlags::default(),
    };
    assert!(
        resolve_input_binding(&mut session, old_binding, false, &key_press, &resized).is_none(),
        "旧绑定按键按下同样不得跨绑定注入"
    );

    let release = nndesk_protocol::AppWindowInputEvent::Button {
        pos: nndesk_protocol::NormalizedCoord::default(),
        button: nndesk_protocol::MouseButton::Left,
        state: nndesk_protocol::KeyState::Released,
    };
    assert_eq!(
        resolve_input_binding(&mut session, old_binding, true, &release, &resized),
        Some((second_slot, second.generation, epoch))
    );
    let key_release = nndesk_protocol::AppWindowInputEvent::Key {
        scancode: 0x1e,
        hid_usage: Some(0x04),
        state: nndesk_protocol::KeyState::Released,
        modifiers: nndesk_protocol::ModifierFlags::default(),
    };
    assert_eq!(
        resolve_input_binding(&mut session, old_binding, true, &key_release, &resized),
        Some((second_slot, second.generation, epoch))
    );
}

/// Minimized 终止后同尺寸恢复必须换槽换代，不能 reconfigure 已退出的旧 Runner。
#[test]
fn minimized_restore_retires_terminal_binding_even_with_identical_geometry() {
    let mut session = WindowSession::default();
    let window = recovery_window();
    session.reconcile([window.clone()]);
    let old = session.catalog().next().unwrap().clone();
    session.pause(7, Pause::Minimized);
    let messages = session.reconcile([window]);
    let current = session.catalog().next().unwrap().clone();
    assert_ne!(current.generation, old.generation);
    assert_ne!(current.stream_slot, old.stream_slot);
    assert!(
        session
            .bound(7, old.stream_slot.unwrap(), old.generation)
            .is_none()
    );
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, Message::AppWindowStreamBound { window_id: 7, .. }))
    );
}

/// 只有真实成功帧推动连续计数；Failed/Denied 等故障入口立即清零。
#[test]
fn capture_success_streak_is_driven_only_by_real_frames_and_faults_reset() {
    let mut success = streams::CaptureSuccess::default();
    for _ in 0..streams::CAPTURE_SUCCESS_STREAK_RESET_THRESHOLD - 1 {
        assert!(!success.on_frame(7, 3));
    }
    success.on_fault(7);
    for _ in 0..streams::CAPTURE_SUCCESS_STREAK_RESET_THRESHOLD - 1 {
        assert!(!success.on_frame(7, 3), "故障后不得保留之前的成功连续计数");
    }
    assert!(success.on_frame(7, 3));
    assert!(!success.on_frame(7, 3), "达到阈值后必须重新计数");
    success.on_fault(7);
    assert!(!success.on_frame(7, 4), "新代次故障清理不得误增成功数");
}

/// Closed 重扫区分消失与存活；存活窗口仅获得有界的 1s/2s 重建退避。
#[test]
fn closed_rescan_distinguishes_removed_window_from_bounded_rebuild() {
    assert_eq!(
        streams::plan_closed_recovery(false, 0),
        streams::ClosedRecovery::Remove
    );
    assert_eq!(
        streams::plan_closed_recovery(true, 0),
        streams::ClosedRecovery::Rebuild {
            attempts: 1,
            delay: Some(Duration::from_secs(1)),
        }
    );
    assert_eq!(
        streams::plan_closed_recovery(true, 1),
        streams::ClosedRecovery::Rebuild {
            attempts: 2,
            delay: Some(Duration::from_secs(2)),
        }
    );
    assert_eq!(
        streams::plan_closed_recovery(true, MAX_WINDOW_MEDIA_RETRIES),
        streams::ClosedRecovery::Rebuild {
            attempts: MAX_WINDOW_MEDIA_RETRIES + 1,
            delay: None,
        }
    );
}
