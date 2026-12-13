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
