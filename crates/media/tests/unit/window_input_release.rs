//! @author kongweiguang

use super::*;

/// 模拟失焦与安全桌面切换，失败重试不丢键也不触碰真实桌面。
#[test]
fn lost_focus_and_uac_release_all_edges() {
    for reason in [
        Pause::FocusLost,
        Pause::UacOrSecureDesktop,
        Pause::Occluded,
        Pause::Locked,
    ] {
        let mut engine = WindowInputEngine::default();
        engine.keys.insert(resolve_win_key(30, None).unwrap());
        engine.buttons.insert(MouseButton::Left);
        engine.held = Some((1, 1, 1, Some((0, 0))));
        let mut attempts = 0;
        assert_eq!(
            engine.recover(Err(reason), |_, batch| {
                assert_eq!(batch.len(), 10);
                attempts += 1;
                Err(AppError::Media("UIPI".into()))
            }),
            Err(Pause::UacOrSecureDesktop)
        );
        assert_eq!(attempts, 3);
        assert!(engine.retry && engine.held.is_some());
        assert_eq!(
            engine.recover(Err(reason), |_, batch| {
                assert_eq!(batch.len(), 10);
                Ok(())
            }),
            Err(reason)
        );
        assert!(engine.keys.is_empty() && engine.buttons.is_empty() && engine.held.is_none());
        assert!(!engine.worker.is_spawned());
    }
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
