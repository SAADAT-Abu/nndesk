//! @author kongweiguang

use super::*;

/// 模拟失焦与安全桌面切换，失败重试不丢键也不触碰真实桌面。
#[test]
fn lost_focus_and_uac_release_all_edges() {
    let mut engine = WindowInputEngine::default();
    engine.keys.insert(resolve_win_key(30, None).unwrap());
    engine.buttons.insert(MouseButton::Left);
    engine.held = Some((1, 1, 1, Some((0, 0))));
    let mut attempts = 0;
    assert!(
        engine
            .release_with(|_, batch| {
                assert_eq!(batch.len(), 10);
                attempts += 1;
                Err(AppError::PermissionDenied("UIPI".into()))
            })
            .is_err()
    );
    assert_eq!(attempts, 3);
    assert!(engine.retry && engine.held.is_some());
    assert!(
        engine
            .release_with(|_, batch| {
                assert_eq!(batch.len(), 10);
                Ok(())
            })
            .is_ok()
    );
    assert!(engine.keys.is_empty() && engine.buttons.is_empty() && engine.held.is_none());
    assert!(!engine.worker.is_spawned());
    assert_eq!(
        release_error_outcome(AppError::PermissionDenied("UIPI".into())),
        WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied)
    );
    assert_eq!(
        release_error_outcome(AppError::Media("线程关闭".into())),
        WindowInputOutcome::HardPause(Pause::CaptureError)
    );
    assert!(!claims_input_ownership(&Event::Pointer {
        pos: nndesk_protocol::NormalizedCoord::default(),
    }));
    assert!(!claims_input_ownership(&Event::ReleaseAll));
    let rect = Rect {
        x: -100,
        y: -50,
        width: 800,
        height: 600,
    };
    assert_eq!(classify_geometry(Some(rect), rect), Ok(()));
    assert_eq!(
        classify_geometry(None, rect),
        Err(WindowInputOutcome::GeometryChanged)
    );
    assert_eq!(
        classify_geometry(Some(Rect { x: -99, ..rect }), rect),
        Err(WindowInputOutcome::GeometryChanged)
    );
}

/// 桌面归属切换到单应用窗口前必须完整释放桌面持键；失败保留旧归属并阻塞切换。
#[test]
fn desktop_to_app_transition_releases_held_inputs_or_blocks_switch() {
    let desktop = InputOwner::Desktop {
        session_id: SessionId::new(),
        generation: 1,
    };
    let app = InputOwner::AppWindow {
        session_id: SessionId::new(),
        window_id: 7,
        generation: 2,
    };
    let key = resolve_win_key(30, None).unwrap();
    let mut coord = InputCoordinator {
        owner: desktop.clone(),
        app: WindowInputEngine::default(),
        desktop_held: Some((
            desktop.clone(),
            HashSet::from([key]),
            HashSet::from([MouseButton::Left]),
        )),
        epoch: 0,
    };
    let mut app_release_called = false;
    let result = coord.transition_with(
        &app,
        |_| {
            app_release_called = true;
            Ok(())
        },
        |_, _keys, _buttons| Err(AppError::Media("UIPI".into())),
    );
    assert!(result.is_err());
    assert_eq!(coord.owner, desktop);
    assert!(coord.desktop_held.is_some());
    assert_eq!(coord.epoch, 0);
    assert!(!app_release_called);

    let mut released = (0usize, 0usize);
    let changed = coord
        .transition_with(
            &app,
            |_| {
                app_release_called = true;
                Ok(())
            },
            |_, keys, buttons| {
                released = (keys.len(), buttons.len());
                keys.clear();
                buttons.clear();
                Ok(())
            },
        )
        .unwrap();
    assert!(changed);
    assert_eq!(released, (1, 1));
    assert_eq!(coord.owner, app);
    assert!(coord.desktop_held.is_none());
    assert_eq!(coord.epoch, 1);
    assert!(!app_release_called);
}

/// 单应用窗口间切换也先释放旧窗持键，失败时不建立新归属；关闭单应用不影响并存桌面归属。
#[test]
fn app_window_switch_releases_keys_and_close_preserves_desktop() {
    let first_session = SessionId::new();
    let second_session = SessionId::new();
    let first = InputOwner::AppWindow {
        session_id: first_session,
        window_id: 10,
        generation: 1,
    };
    let second = InputOwner::AppWindow {
        session_id: second_session,
        window_id: 20,
        generation: 2,
    };
    let mut coord = InputCoordinator {
        owner: first.clone(),
        app: WindowInputEngine::default(),
        desktop_held: None,
        epoch: 0,
    };
    coord.app.keys.insert(resolve_win_key(30, None).unwrap());
    coord.app.buttons.insert(MouseButton::Left);

    assert!(
        coord
            .transition_with(
                &second,
                |_| Err(AppError::Media("UIPI".into())),
                |_, _, _| Ok(()),
            )
            .is_err()
    );
    assert_eq!(coord.owner, first);
    assert_eq!(coord.app.keys.len(), 1);

    let mut released = false;
    assert!(
        coord
            .transition_with(
                &second,
                |app| {
                    released = true;
                    app.keys.clear();
                    app.buttons.clear();
                    Ok(())
                },
                |_, _, _| Ok(()),
            )
            .unwrap()
    );
    assert!(released);
    assert_eq!(coord.owner, second);
    assert!(coord.app.keys.is_empty() && coord.app.buttons.is_empty());

    let desktop = InputOwner::Desktop {
        session_id: SessionId::new(),
        generation: 1,
    };
    coord.owner = desktop.clone();
    let closed = coord
        .release_app_session_with(first_session, |_| panic!("桌面归属下不得释放应用输入"))
        .unwrap();
    assert!(!closed);
    assert_eq!(coord.owner, desktop);

    coord.owner = second.clone();
    let closed = coord
        .release_app_session_with(second_session, |app| {
            app.keys.clear();
            Ok(())
        })
        .unwrap();
    assert!(closed);
    assert_eq!(coord.owner, InputOwner::None);
}

/// 迟到的 RemoteApp `ReleaseAll` 不得抢走桌面归属，也不得释放桌面按住的 Ctrl。
#[test]
fn delayed_app_release_all_never_steals_desktop_ownership() {
    let desktop = InputOwner::Desktop {
        session_id: SessionId::new(),
        generation: 1,
    };
    let app = InputOwner::AppWindow {
        session_id: SessionId::new(),
        window_id: 9,
        generation: 3,
    };
    let ctrl = resolve_win_key(0x1d, None).unwrap();
    let mut coord = InputCoordinator {
        owner: desktop.clone(),
        app: WindowInputEngine::default(),
        desktop_held: Some((
            desktop.clone(),
            HashSet::from([ctrl]),
            HashSet::from([MouseButton::Left]),
        )),
        epoch: 7,
    };
    let mut injected = false;
    coord.dispatch_app_event_with(
        &app,
        &Event::ReleaseAll,
        true,
        |_| panic!("迟到释放不得驱动应用释放流程"),
        |_, _, _| panic!("迟到释放不得释放桌面持键"),
        |_| {
            injected = true;
            WindowInputOutcome::Injected
        },
    );
    assert!(!injected, "迟到释放不得向应用注入任何事件");
    assert_eq!(coord.owner, desktop);
    assert!(coord.desktop_held.is_some(), "桌面按住的 Ctrl 必须仍然保留");
    assert_eq!(coord.epoch, 7, "归属不应发生任何切换");
}

/// 前台/可见性预检失败的目标不得驱逐当前归属；预检通过的真实「按下」才允许接管。
#[test]
fn ineligible_app_target_never_displaces_current_owner() {
    let desktop = InputOwner::Desktop {
        session_id: SessionId::new(),
        generation: 1,
    };
    let app = InputOwner::AppWindow {
        session_id: SessionId::new(),
        window_id: 11,
        generation: 2,
    };
    let press = Event::Key {
        scancode: 0x2f,
        hid_usage: Some(0x19),
        state: KeyState::Pressed,
        modifiers: nndesk_protocol::ModifierFlags(nndesk_protocol::ModifierFlags::CTRL),
    };
    let mut coord = InputCoordinator {
        owner: desktop.clone(),
        app: WindowInputEngine::default(),
        desktop_held: None,
        epoch: 2,
    };
    coord.dispatch_app_event_with(
        &app,
        &press,
        false,
        |_| Ok(()),
        |_, _, _| Ok(()),
        |_| panic!("背景窗口不得注入按下事件"),
    );
    assert_eq!(coord.owner, desktop);
    assert_eq!(coord.epoch, 2);

    let mut injected = false;
    coord.dispatch_app_event_with(
        &app,
        &press,
        true,
        |_| Ok(()),
        |_, _, _| Ok(()),
        |_| {
            injected = true;
            WindowInputOutcome::Injected
        },
    );
    assert!(injected);
    assert_eq!(coord.owner, app);
    assert_eq!(coord.epoch, 3);
}

/// 桌面尾事件（抬键/抬鼠标/空滚轮/强制释放）绝不申请归属，只有真实按下与文本才申请。
#[test]
fn desktop_tail_events_never_claim_ownership() {
    let released_key = nndesk_protocol::ReliableInputEvent::Key {
        scancode: 0x1d,
        hid_usage: None,
        state: KeyState::Released,
        modifiers: nndesk_protocol::ModifierFlags(nndesk_protocol::ModifierFlags::CTRL),
    };
    let released_button = nndesk_protocol::ReliableInputEvent::MouseButton {
        button: MouseButton::Left,
        state: KeyState::Released,
        display_id: 0,
        pos: None,
    };
    let empty_wheel = nndesk_protocol::ReliableInputEvent::MouseWheel {
        delta_x: 0,
        delta_y: 0,
        high_resolution: false,
    };
    assert!(!desktop_event_claims_ownership(&released_key));
    assert!(!desktop_event_claims_ownership(&released_button));
    assert!(!desktop_event_claims_ownership(&empty_wheel));
    assert!(!desktop_event_claims_ownership(
        &nndesk_protocol::ReliableInputEvent::ReleaseAllModifiers
    ));
    assert!(desktop_event_claims_ownership(
        &nndesk_protocol::ReliableInputEvent::Key {
            scancode: 0x1d,
            hid_usage: None,
            state: KeyState::Pressed,
            modifiers: nndesk_protocol::ModifierFlags(nndesk_protocol::ModifierFlags::CTRL),
        }
    ));
    assert!(desktop_event_claims_ownership(
        &nndesk_protocol::ReliableInputEvent::UnicodeText {
            text: "x".to_owned()
        }
    ));
}

/// 失败释放保留原账本供重试，成功后清空，不产生虚假抬起或遗漏。
#[test]
fn failed_release_preserves_ledger_until_retry_succeeds() {
    let mut engine = WindowInputEngine::default();
    engine.keys.insert(resolve_win_key(30, None).unwrap());
    engine.buttons.insert(MouseButton::Left);
    assert!(
        engine
            .release_with(|_, _| Err(AppError::Media("UIPI".into())))
            .is_err()
    );
    assert_eq!(engine.keys.len(), 1);
    assert_eq!(engine.buttons.len(), 1);
    assert!(engine.retry);
    engine
        .release_with(|_, batch| {
            assert_eq!(batch.len(), 10);
            Ok(())
        })
        .unwrap();
    assert!(engine.keys.is_empty() && engine.buttons.is_empty());
    assert!(!engine.retry);
}
