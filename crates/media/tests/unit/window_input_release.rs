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

/// 会话交接失败时必须保留旧账本并同时阻止桌面与窗口输入接手。
#[test]
fn handoff_waits_for_successful_release() {
    let shared = std::sync::RwLock::new(WindowInputEngine::default());
    {
        let mut first = acquire_window(&shared, |_| Ok(())).unwrap();
        first.keys.insert(resolve_win_key(30, None).unwrap());
        first.buttons.insert(MouseButton::Left);
        assert!(
            first
                .release_with(|_, _| Err(AppError::Media("UIPI".into())))
                .is_err()
        );
        assert!(acquire_desktop(&shared, |_| Ok(())).is_err());
        assert!(acquire_window(&shared, |_| Ok(())).is_err());
    }
    assert!(
        acquire_desktop(&shared, |engine| engine.release_with(|_, batch| {
            assert_eq!(batch.len(), 10);
            Err(AppError::Media("UIPI".into()))
        }))
        .is_err()
    );
    assert!(
        acquire_window(&shared, |engine| engine
            .release_with(|_, _| Err(AppError::Media("UIPI".into()))))
        .is_err()
    );
    let next = acquire_desktop(&shared, |engine| {
        engine.release_with(|_, batch| {
            assert_eq!(batch.len(), 10);
            Ok(())
        })
    })
    .unwrap();
    assert!(next.keys.is_empty() && next.buttons.is_empty());
    assert!(
        acquire_desktop(&shared, |_| panic!(
            "桌面读锁可并行，且已释放输入不能重复投递"
        ))
        .is_ok()
    );
}

/// 桌面持键跨越单次投递后仍须阻止窗口接手，直到每个旧桌面账本成功释放。
#[test]
fn desktop_held_inputs_block_window_handoff() {
    let shared = std::sync::RwLock::new(WindowInputEngine::default());
    let first = acquire_desktop(&shared, |_| Ok(())).unwrap();
    let second = acquire_desktop(&shared, |_| Ok(())).unwrap();
    first.update_desktop_ownership(false, true);
    second.update_desktop_ownership(false, true);
    drop(first);
    drop(second);
    assert!(acquire_window(&shared, |_| Ok(())).is_err());
    let first = acquire_desktop(&shared, |_| Ok(())).unwrap();
    first.update_desktop_ownership(true, false);
    drop(first);
    assert!(acquire_window(&shared, |_| Ok(())).is_err());
    let second = acquire_desktop(&shared, |_| Ok(())).unwrap();
    second.update_desktop_ownership(true, false);
    drop(second);
    assert!(acquire_window(&shared, |_| Ok(())).is_ok());
}

/// 析构转移的桌面账本不能因一次补释放失败而丢失。
#[test]
fn abandoned_desktop_ledger_survives_failed_recovery() {
    let mut pending = vec![(
        HashSet::from([resolve_win_key(30, None).unwrap()]),
        HashSet::from([MouseButton::Left]),
    )];
    assert!(
        release_pending_desktop(&mut pending, |_, _| Err(AppError::Media("UIPI".into()))).is_err()
    );
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].0.len(), 1);
    assert_eq!(pending[0].1.len(), 1);
    release_pending_desktop(&mut pending, |keys, buttons| {
        keys.clear();
        buttons.clear();
        Ok(())
    })
    .unwrap();
    assert!(pending.is_empty());
}
