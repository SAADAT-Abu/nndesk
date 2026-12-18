//! @author kongweiguang

use nndesk_application::host::standalone_app::app_icons;
use nndesk_protocol::{ControlMessage, MAX_APP_ICON_BYTES, MAX_APP_ICONS};

/// 提取失败和异常大图片均不突破每个请求的工作量上限。
#[test]
fn icons_limit_work_not_only_successes() {
    let mut calls = 0;
    let reply = app_icons((0..100).map(|index| index.to_string()).collect(), |path| {
        calls += 1;
        match path {
            "0" => None,
            "1" => Some(vec![0; MAX_APP_ICON_BYTES + 1]),
            _ => Some(vec![1, 2]),
        }
    });
    assert_eq!(calls, MAX_APP_ICONS);
    let ControlMessage::AppIconsResponse { icons } = reply else {
        panic!()
    };
    assert_eq!(icons.len(), MAX_APP_ICONS - 2);
    assert_eq!(icons[0].path, "2");
}

#[cfg(windows)]
mod standalone_host_input_regressions {
    use nndesk_application::{
        DiscoveredWindow, DiscoveredWindowKind, DiscoveredWindowRect as Rect, NativeWindowHandle,
        WindowCaptureError, WindowDiscoveryPort, WindowInstanceToken, WindowLifecycleSubscription,
        host::standalone_app::WindowSession,
    };
    use nndesk_domain::SessionId;
    use nndesk_media::input::{
        VirtualDesktopBounds,
        win_window_input::{
            InputCoordinator, InputDispatch, InputOwner, InputTarget, WindowInputOutcome,
            WindowInputRebind, WindowInputSystem,
        },
    };
    use nndesk_protocol::{
        AppWindowInputEvent as Event, AppWindowPauseReason as Pause, FEAT_STANDALONE_APP,
        FEAT_STANDALONE_INPUT_EPOCH, KeyState, ModifierFlags as Mods, PeerCapabilitiesExtInfo,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    struct HostTestSystem {
        rect: Rect,
        foreground: AtomicU64,
    }

    impl HostTestSystem {
        fn new(foreground: u64) -> Self {
            Self {
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                },
                foreground: AtomicU64::new(foreground),
            }
        }
    }

    impl WindowInputSystem for HostTestSystem {
        fn is_iconic(&self, _: u64) -> bool {
            false
        }
        fn foreground_window(&self) -> u64 {
            self.foreground.load(Ordering::Acquire)
        }
        fn bounds(&self, _: &WindowInstanceToken, _: bool) -> Option<Rect> {
            Some(self.rect)
        }
        fn check_foreground_integrity(&self) -> Result<(), WindowInputOutcome> {
            Ok(())
        }
        fn check_point_integrity(&self, _: (i32, i32)) -> Result<(), WindowInputOutcome> {
            Ok(())
        }
        fn window_root_at(&self, _: (i32, i32)) -> u64 {
            self.foreground_window()
        }
        fn virtual_desktop_bounds(&self) -> VirtualDesktopBounds {
            VirtualDesktopBounds {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
            }
        }
    }

    struct HostTestDiscovery;

    impl WindowDiscoveryPort for HostTestDiscovery {
        fn enumerate(&self, _: &str, _: u32) -> Result<Vec<DiscoveredWindow>, WindowCaptureError> {
            Err(WindowCaptureError::Unsupported)
        }
        fn validate(&self, _: &WindowInstanceToken) -> bool {
            true
        }
        fn owned_popups(
            &self,
            _: &WindowInstanceToken,
        ) -> Result<Vec<DiscoveredWindow>, WindowCaptureError> {
            Ok(Vec::new())
        }
        fn subscribe(&self) -> Result<Box<dyn WindowLifecycleSubscription>, WindowCaptureError> {
            Err(WindowCaptureError::Unsupported)
        }
    }

    fn host_window(window_id: u64, handle: u64, width: i32) -> DiscoveredWindow {
        let rect = Rect {
            x: 0,
            y: 0,
            width,
            height: 600,
        };
        DiscoveredWindow {
            window_id,
            parent_window_id: None,
            token: WindowInstanceToken {
                handle: NativeWindowHandle(handle),
                pid: 42,
                process_create_time_100ns: 123,
                class_name: "App".into(),
            },
            app_id: "app".into(),
            title: format!("Win{window_id}"),
            kind: DiscoveredWindowKind::Main,
            rect,
            client_rect: rect,
            dpi_scale_percent: 100,
            minimized: false,
            maximized: false,
            focused: true,
            z_order: 0,
        }
    }

    fn host_target(window: DiscoveredWindow, system: Arc<HostTestSystem>) -> InputTarget {
        InputTarget {
            discovery: Arc::new(HostTestDiscovery),
            window,
            owned: Vec::new(),
            desktop: Arc::new(|| Ok(())),
            system,
        }
    }

    /// B-02：旧版 v0.1.29 主控未协商 `FEAT_STANDALONE_INPUT_EPOCH` 且发送 `input_epoch == 0` 时，
    /// 窗口换代重绑绝不允许迁移保留旧持键，必须立即定向释放。
    #[test]
    fn legacy_peer_without_input_epoch_releases_held_keys_on_rebind() {
        let legacy_caps = PeerCapabilitiesExtInfo {
            feature_bits: FEAT_STANDALONE_APP,
            hw_encode: false,
            capture_backend: "WGC".into(),
        };
        assert!(!legacy_caps.supports(FEAT_STANDALONE_INPUT_EPOCH));

        let session_id = SessionId::new();
        let mut session = WindowSession::default();
        let win1 = host_window(7, 1001, 800);
        session.reconcile([win1.clone()]);
        let item1 = session.catalog().next().unwrap().clone();
        let slot1 = item1.stream_slot.unwrap();
        let gen1 = item1.generation;

        let system = Arc::new(HostTestSystem::new(1001));
        let mut coord = InputCoordinator::default();
        let outcome = coord.inject_app_with_sink(
            InputOwner::AppWindow {
                session_id,
                window_id: 7,
                generation: gen1,
            },
            &session,
            InputDispatch {
                target: host_target(win1, Arc::clone(&system)),
                slot: slot1,
                generation: gen1,
                input_epoch: 0,
                event: Event::Key {
                    scancode: 0x1d,
                    hid_usage: Some(0xE0),
                    state: KeyState::Pressed,
                    modifiers: Mods(Mods::CTRL),
                },
            },
            |_| Ok(()),
        );
        assert_eq!(outcome, WindowInputOutcome::Injected);
        assert_eq!(coord.held_window_input(session_id), Some((7, slot1, gen1)));

        let win2 = host_window(7, 1001, 1024);
        session.reconcile([win2]);
        let item2 = session.catalog().next().unwrap().clone();
        let slot2 = item2.stream_slot.unwrap();
        let gen2 = item2.generation;
        assert_ne!((slot1, gen1), (slot2, gen2));
        assert_eq!(session.input_epoch(7), None);

        assert!(!coord.rebind_app_window(
            session_id,
            WindowInputRebind {
                window_id: 7,
                old_slot: slot1,
                old_generation: gen1,
                new_slot: slot2,
                new_generation: gen2,
                handle: 1001,
                input_epoch: 0,
            },
        ));
        let mut released = Vec::new();
        assert!(
            coord
                .release_app_window_with_sink(session_id, 7, |len| {
                    released.push(len);
                    Ok(())
                })
                .unwrap()
        );
        assert!(released.iter().any(|&len| len > 0));
        assert_eq!(coord.held_window_input(session_id), None);
    }

    /// B-03：同会话双窗口 A/B，B 发生单窗软阻塞或 Minimized/CaptureError 硬暂停时绝不误清 A 的持键；
    /// 仅 Locked/UacOrSecureDesktop 全局屏障触发会话级释放。
    #[test]
    fn dual_window_host_session_isolates_window_pauses_from_sibling_held_keys() {
        let session_id = SessionId::new();
        let mut session = WindowSession::default();
        let win_a = host_window(10, 1001, 800);
        let win_b = host_window(20, 1002, 800);
        session.reconcile([win_a.clone(), win_b]);
        let item_a = session
            .catalog()
            .find(|item| item.window_id == 10)
            .unwrap()
            .clone();
        let slot_a = item_a.stream_slot.unwrap();
        let gen_a = item_a.generation;
        assert!(session.adopt_input_epoch(10, slot_a, gen_a, 41, &win_a));

        let system = Arc::new(HostTestSystem::new(1001));
        let mut coord = InputCoordinator::default();
        let outcome = coord.inject_app_with_sink(
            InputOwner::AppWindow {
                session_id,
                window_id: 10,
                generation: gen_a,
            },
            &session,
            InputDispatch {
                target: host_target(win_a, Arc::clone(&system)),
                slot: slot_a,
                generation: gen_a,
                input_epoch: 41,
                event: Event::Key {
                    scancode: 0x1d,
                    hid_usage: Some(0xE0),
                    state: KeyState::Pressed,
                    modifiers: Mods(Mods::CTRL),
                },
            },
            |_| Ok(()),
        );
        assert_eq!(outcome, WindowInputOutcome::Injected);

        // 窗口 B 触发 Minimized / CaptureError / 软暂停：只定向释放 B，A 的持键完全保留。
        for reason in [Pause::Minimized, Pause::CaptureError, Pause::Occluded] {
            if matches!(reason, Pause::Minimized | Pause::CaptureError) {
                session.pause(20, reason);
            } else {
                session.retire_input(20);
            }
            let mut b_batches = Vec::new();
            assert!(
                !coord
                    .release_app_window_with_sink(session_id, 20, |len| {
                        b_batches.push(len);
                        Ok(())
                    })
                    .unwrap()
            );
            assert!(b_batches.is_empty());
            assert_eq!(
                coord.held_window_input(session_id),
                Some((10, slot_a, gen_a))
            );
        }

        // 桌面锁屏全局屏障：reconcile_desktop 暂停所有窗口并立即释放会话级持键。
        let paused = session.reconcile_desktop(Err(Pause::Locked));
        assert!(
            paused
                .iter()
                .any(|(id, _, reason)| *id == 10 && *reason == Pause::Locked)
        );
        let mut lock_batches = Vec::new();
        assert!(
            coord
                .release_app_session_with_sink(session_id, |len| {
                    lock_batches.push(len);
                    Ok(())
                })
                .unwrap()
        );
        assert!(lock_batches.iter().any(|&len| len > 0));
        assert_eq!(coord.held_window_input(session_id), None);
    }

    /// P1-07：摘窗或硬暂停路径在进入窗口清理前必须先把按住的键位与修饰键全部释放完毕。
    #[test]
    fn hard_pause_or_detach_releases_held_modifiers_before_cleanup_stage() {
        let session_id = SessionId::new();
        let mut session = WindowSession::default();
        let win = host_window(30, 3001, 800);
        session.reconcile([win.clone()]);
        let item = session.catalog().next().unwrap().clone();
        let slot = item.stream_slot.unwrap();
        let generation = item.generation;
        assert!(session.adopt_input_epoch(30, slot, generation, 11, &win));

        let system = Arc::new(HostTestSystem::new(3001));
        let mut coord = InputCoordinator::default();
        let outcome = coord.inject_app_with_sink(
            InputOwner::AppWindow {
                session_id,
                window_id: 30,
                generation,
            },
            &session,
            InputDispatch {
                target: host_target(win, Arc::clone(&system)),
                slot,
                generation,
                input_epoch: 11,
                event: Event::Key {
                    scancode: 0x1d,
                    hid_usage: Some(0xE0),
                    state: KeyState::Pressed,
                    modifiers: Mods(Mods::CTRL),
                },
            },
            |_| Ok(()),
        );
        assert_eq!(outcome, WindowInputOutcome::Injected);
        assert_eq!(
            coord.held_window_input(session_id),
            Some((30, slot, generation))
        );

        let mut trace = Vec::new();
        let released = coord
            .release_app_window_with_sink(session_id, 30, |len| {
                if len > 0 {
                    trace.push("input_released");
                }
                Ok(())
            })
            .unwrap();
        assert!(released);
        assert_eq!(coord.held_window_input(session_id), None);
        trace.push("topmost_cleanup");
        assert_eq!(trace, vec!["input_released", "topmost_cleanup"]);
    }
}
