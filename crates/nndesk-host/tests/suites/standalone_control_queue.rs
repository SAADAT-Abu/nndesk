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
            set_foreground: Box::new(move |_| request_result),
            occluded: Box::new(|_| false),
        };
        let mut controller = activation::ActivationController::default();
        let request = activation::ActivationRequest {
            window_id: suspended.window_id,
            generation: after.generation,
            handle: 1005,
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
