//! @author kongweiguang

use super::*;

/// Simulates focus loss and secure desktop switches, with failure retries neither losing keys nor
/// touching the real desktop.
#[test]
fn lost_focus_and_uac_release_all_edges() {
    let mut engine = WindowInputEngine::with_worker(std::sync::Arc::new(WinSendInputWorker::new()));
    engine.keys.insert(resolve_win_key(30, None).unwrap());
    engine.buttons.insert(MouseButton::Left);
    engine.held = Some(HeldInput {
        window_id: 1,
        stream_slot: 1,
        generation: 1,
        handle: 1001,
        input_epoch: 1,
        point: Some((0, 0)),
        mapped_rect: Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        },
    });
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

/// Before desktop ownership switches to a single-app window, the desktop held keys must be fully
/// released; on failure the old ownership is kept and the switch blocked.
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

/// Switching between single-app windows also releases the old window's held keys first, without
/// establishing new ownership on failure; closing a single app does not affect a coexisting desktop
/// ownership.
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

/// A late RemoteApp `ReleaseAll` must not grab the desktop ownership, nor release the Ctrl the
/// desktop is holding.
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

/// A target failing the foreground/visibility precheck must not evict the current ownership; only a
/// real "press" passing the precheck may take over.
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

/// Desktop trailing events (key up/mouse up/empty scroll/forced release) never claim ownership;
/// only real presses and text do.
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

/// Geometry changes and passive ignores must not synthesize releases; security, occlusion, focus
/// loss and hard barriers must all release held keys.
#[test]
fn geometry_change_preserves_held_input_but_security_failures_release() {
    assert!(!outcome_requires_release(
        WindowInputOutcome::GeometryChanged
    ));
    assert!(!outcome_requires_release(WindowInputOutcome::Ignored));
    assert!(!outcome_requires_release(WindowInputOutcome::Injected));
    for outcome in [
        WindowInputOutcome::InputBlocked(InputBlockReason::FocusLost),
        WindowInputOutcome::InputBlocked(InputBlockReason::Occluded),
        WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied),
        WindowInputOutcome::HardPause(Pause::Locked),
        WindowInputOutcome::HardPause(Pause::UacOrSecureDesktop),
        WindowInputOutcome::HardPause(Pause::Minimized),
        WindowInputOutcome::HardPause(Pause::CaptureError),
    ] {
        assert!(
            outcome_requires_release(outcome),
            "{outcome:?} 必须立即释放"
        );
    }
}

/// Inspection priority: security and foreground failures return a release first, and a pure
/// geometry change only returns a rescan without hit testing.
#[test]
fn inspection_prefers_security_failures_and_geometry_never_hits_or_releases() {
    assert_eq!(
        resolve_inspection(
            Err(WindowInputOutcome::HardPause(Pause::Locked)),
            Ok(()),
            true,
            false,
            || panic!("安全失败后不得继续命中测试"),
        ),
        Err(WindowInputOutcome::HardPause(Pause::Locked))
    );
    assert_eq!(
        resolve_inspection(
            Ok(()),
            Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::FocusLost
            )),
            true,
            false,
            || panic!("失焦后不得继续命中测试"),
        ),
        Err(WindowInputOutcome::InputBlocked(
            InputBlockReason::FocusLost
        ))
    );
    assert_eq!(
        resolve_inspection(Ok(()), Ok(()), true, false, || panic!(
            "几何变化不得用旧点命中"
        )),
        Err(WindowInputOutcome::GeometryChanged)
    );
    assert!(!outcome_requires_release(
        WindowInputOutcome::GeometryChanged
    ));
    assert_eq!(
        resolve_inspection(Ok(()), Ok(()), false, false, || {
            Err(WindowInputOutcome::InputBlocked(
                InputBlockReason::IntegrityDenied,
            ))
        }),
        Err(WindowInputOutcome::InputBlocked(
            InputBlockReason::IntegrityDenied
        ))
    );
    assert_eq!(
        resolve_inspection(Ok(()), Ok(()), true, true, || panic!("键盘持键不得命中")),
        Err(WindowInputOutcome::GeometryChanged)
    );
}

/// A same-window generation/slot change only rebinds the held key ledger, and an HWND identity
/// change or mismatched old binding must refuse the rebind.
#[test]
fn held_drag_rebinds_only_for_same_window_identity_and_binding() {
    let mut engine = WindowInputEngine::default();
    let key = resolve_win_key(30, None).unwrap();
    engine.keys.insert(key);
    engine.buttons.insert(MouseButton::Left);
    engine.held = Some(HeldInput {
        window_id: 7,
        stream_slot: 2,
        generation: 3,
        handle: 1001,
        input_epoch: 9,
        point: Some((120, 240)),
        mapped_rect: Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        },
    });
    let rebind = |handle, input_epoch| WindowInputRebind {
        window_id: 7,
        old_slot: 2,
        old_generation: 3,
        new_slot: 4,
        new_generation: 5,
        handle,
        input_epoch,
    };
    assert!(!engine.rebind_binding(rebind(2002, 9)));
    assert_eq!(engine.held_target(), Some((7, 2, 3)));
    assert!(!engine.rebind_binding(WindowInputRebind {
        old_slot: 1,
        ..rebind(1001, 9)
    }));
    assert!(!engine.rebind_binding(rebind(1001, 8)));
    assert!(engine.rebind_binding(rebind(1001, 9)));
    assert_eq!(engine.held_target(), Some((7, 4, 5)));
    assert_eq!(engine.held.unwrap().handle, 1001);
    assert!(engine.keys.contains(&key) && engine.buttons.contains(&MouseButton::Left));
}

/// Ownership renaming only accepts an old binding of the same window in the current session,
/// refusing smuggled held keys across sessions or identity changes.
#[test]
fn coordinator_rebind_preserves_held_input_without_transition_release() {
    let session = SessionId::new();
    let owner = InputOwner::AppWindow {
        session_id: session,
        window_id: 7,
        generation: 3,
    };
    let mut coord = InputCoordinator {
        owner: owner.clone(),
        app: WindowInputEngine::default(),
        desktop_held: None,
        epoch: 0,
    };
    coord.app.buttons.insert(MouseButton::Left);
    coord.app.held = Some(HeldInput {
        window_id: 7,
        stream_slot: 2,
        generation: 3,
        handle: 1001,
        input_epoch: 9,
        point: Some((10, 20)),
        mapped_rect: Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        },
    });
    let rebind = |handle| WindowInputRebind {
        window_id: 7,
        old_slot: 2,
        old_generation: 3,
        new_slot: 4,
        new_generation: 5,
        handle,
        input_epoch: 9,
    };
    assert!(!coord.rebind_app_window(SessionId::new(), rebind(1001)));
    assert!(!coord.rebind_app_window(session, rebind(2002)));
    assert_eq!(coord.owner, owner);
    assert_eq!(coord.app.held_target(), Some((7, 2, 3)));
    assert!(coord.rebind_app_window(session, rebind(1001)));
    assert_eq!(coord.app.held_target(), Some((7, 4, 5)));
    assert_eq!(
        coord.owner,
        InputOwner::AppWindow {
            session_id: session,
            window_id: 7,
            generation: 5
        }
    );
    assert!(coord.app.buttons.contains(&MouseButton::Left));
    assert_eq!(coord.epoch, 1);
}

/// A failed release keeps the original ledger for retries and clears it on success, producing no
/// fake releases or omissions.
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

/// Builds a held key ledger with Ctrl and the left button, so the release tests do not start a real
/// input thread.
fn release_ledger() -> WindowInputEngine {
    let mut engine = WindowInputEngine::with_worker(std::sync::Arc::new(WinSendInputWorker::new()));
    engine.keys.insert(resolve_win_key(0x1d, None).unwrap());
    engine.buttons.insert(MouseButton::Left);
    engine.held = Some(HeldInput {
        window_id: 7,
        stream_slot: 2,
        generation: 3,
        handle: 1001,
        input_epoch: 41,
        point: Some((120, 240)),
        mapped_rect: Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        },
    });
    engine
}

/// Geometry changes at the first, second and final worker checks must not drop releases; transient
/// failures must be compensated until the ledger is zero.
#[test]
fn geometry_changed_at_every_release_check_still_releases_and_zeroes_ledger() {
    let checkpoints = [
        ("initial refresh_geometry", 0),
        ("secondary check_keyboard/check_positional", 1),
        ("worker verify_kind", 2),
    ];
    for (name, _) in checkpoints {
        let mut engine = release_ledger();
        assert_eq!(
            release_validation(Err(WindowInputOutcome::GeometryChanged), true),
            Ok(()),
            "{name} 不得把 GeometryChanged 变成丢释放"
        );
        let mut attempts = 0;
        let outcome = engine.compensate_release_with(
            WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied),
            |_, batch| {
                attempts += 1;
                assert_eq!(
                    batch.len(),
                    9,
                    "{name} 补偿必须包含去重后的 8 个修饰键与左键释放"
                );
                if attempts == 1 {
                    Err(AppError::Media("transient boundary".into()))
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(outcome, WindowInputOutcome::Injected, "{name}");
        assert_eq!(attempts, 2, "{name} 应确定性重试一次后成功");
        assert!(engine.keys.is_empty(), "{name} 键盘账本必须归零");
        assert!(engine.buttons.is_empty(), "{name} 鼠标账本必须归零");
        assert!(engine.held.is_none(), "{name} held 记录必须归零");
        assert!(!engine.retry, "{name} 成功后不得残留重试态");
    }
}

/// Scripted system facts for three outer frame queries, returning geometry unavailable only on
/// query number `failure_at`.
struct ScriptedSystem {
    desktop: VirtualDesktopBounds,
    state: Mutex<(std::collections::VecDeque<Option<Rect>>, usize)>,
}

impl ScriptedSystem {
    /// Builds a script of exactly three queries and records the real call count, for asserting no
    /// checkpoint was skipped.
    fn new(rect: Rect, failure_at: usize) -> Self {
        let results = (1..=3)
            .map(|index| {
                if index == failure_at {
                    None
                } else {
                    Some(rect)
                }
            })
            .collect();
        Self {
            desktop: VirtualDesktopBounds {
                left: -1920,
                top: -100,
                width: 3840,
                height: 1080,
            },
            state: Mutex::new((results, 0)),
        }
    }

    /// Returns the number of outer frame queries already run.
    fn calls(&self) -> usize {
        self.state.lock().unwrap().1
    }
}

impl WindowInputSystem for ScriptedSystem {
    /// The test window is never minimized.
    fn is_iconic(&self, _: u64) -> bool {
        false
    }

    /// The foreground is always the target parent window, isolating the geometry check scenario.
    fn foreground_window(&self) -> u64 {
        1001
    }

    /// Returns the result of the Nth real outer frame query per the script.
    fn bounds(&self, _: &WindowInstanceToken, _: bool) -> Option<Rect> {
        let mut state = self.state.lock().unwrap();
        state.1 += 1;
        state
            .0
            .pop_front()
            .unwrap_or_else(|| panic!("外框查询超过脚本的三次检查点"))
    }

    /// Foreground UIPI is always valid.
    fn check_foreground_integrity(&self) -> Result<(), WindowInputOutcome> {
        Ok(())
    }

    /// Hit point UIPI is always valid.
    fn check_point_integrity(&self, _: (i32, i32)) -> Result<(), WindowInputOutcome> {
        Ok(())
    }

    /// The hit root window is always the target parent window.
    fn window_root_at(&self, _: (i32, i32)) -> u64 {
        1001
    }

    /// Uses a fixed virtual desktop with negative coordinates, so the real display topology does
    /// not affect coordinate assertions.
    fn virtual_desktop_bounds(&self) -> VirtualDesktopBounds {
        self.desktop
    }
}

/// A discoverer that only accepts the current target instance, with parent window foreground and
/// hit authorization always valid.
struct AcceptDiscovery;

impl WindowDiscoveryPort for AcceptDiscovery {
    /// This test does not enumerate the directory.
    fn enumerate(
        &self,
        _: &str,
        _: u32,
    ) -> Result<Vec<Window>, nndesk_application::WindowCaptureError> {
        Err(nndesk_application::WindowCaptureError::Unsupported)
    }

    /// The target instance is always valid.
    fn validate(&self, _: &WindowInstanceToken) -> bool {
        true
    }

    /// This test has no child overlays.
    fn owned_popups(
        &self,
        _: &WindowInstanceToken,
    ) -> Result<Vec<Window>, nndesk_application::WindowCaptureError> {
        Ok(Vec::new())
    }

    /// This test does not subscribe to lifecycle.
    fn subscribe(
        &self,
    ) -> Result<
        Box<dyn nndesk_application::WindowLifecycleSubscription>,
        nndesk_application::WindowCaptureError,
    > {
        Err(nndesk_application::WindowCaptureError::Unsupported)
    }
}

/// Builds a real InputTarget with the same identity and outer frame as `release_ledger`.
fn scripted_target(system: Arc<ScriptedSystem>, rect: Rect) -> InputTarget {
    InputTarget {
        discovery: Arc::new(AcceptDiscovery),
        window: Window {
            window_id: 7,
            parent_window_id: None,
            token: WindowInstanceToken {
                handle: nndesk_application::NativeWindowHandle(1001),
                pid: 42,
                process_create_time_100ns: 123,
                class_name: "App".into(),
            },
            app_id: "app".into(),
            title: "App".into(),
            kind: nndesk_application::DiscoveredWindowKind::Main,
            rect,
            client_rect: rect,
            dpi_scale_percent: 100,
            minimized: false,
            maximized: false,
            focused: true,
            z_order: 0,
        },
        owned: Vec::new(),
        desktop: Arc::new(|| Ok(())),
        system,
    }
}

/// Keyboard and mouse releases must actually pass the initial, second and worker checkpoints,
/// compensating deterministically after failure until the ledger is zero.
#[test]
fn send_checkpoints_preserve_releases_coordinates_and_compensation() {
    let rect = Rect {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    let pos = NormalizedCoord::from_unit_f32(0.75, 0.25);
    for failure_at in 1..=3 {
        for mouse in [false, true] {
            let checkpoint = match failure_at {
                1 => "initial refresh_geometry",
                2 => "secondary check_keyboard/check_positional",
                _ => "worker verify_kind",
            };
            let system = Arc::new(ScriptedSystem::new(rect, failure_at));
            let desktop = system.desktop;
            let expected_mouse = if mouse && failure_at < 3 {
                absolute_from_pixel((120, 240), desktop).unwrap()
            } else {
                map_point(rect, pos, desktop).unwrap().1
            };
            let event = if mouse {
                Event::Button {
                    pos,
                    button: MouseButton::Left,
                    state: KeyState::Released,
                }
            } else {
                Event::Key {
                    scancode: 0x1d,
                    hid_usage: None,
                    state: KeyState::Released,
                    modifiers: Mods(0),
                }
            };
            let mut engine = release_ledger();
            let mut guard_calls = 0;
            let mut compensate_calls = 0;
            let outcome = engine.send_with_hooks(
                InputDispatch {
                    target: scripted_target(system.clone(), rect),
                    slot: 2,
                    generation: 3,
                    input_epoch: 41,
                    event,
                },
                |batch, verify| {
                    guard_calls += 1;
                    assert_eq!(batch.len(), if mouse { 2 } else { 1 }, "{checkpoint}");
                    if mouse {
                        assert_eq!(batch[0].r#type, INPUT_MOUSE);
                        // SAFETY: the first INPUT has been asserted to be the mouse branch.
                        let input = unsafe { batch[0].Anonymous.mi };
                        assert_eq!(
                            (input.dx, input.dy),
                            expected_mouse,
                            "{checkpoint} 鼠标释放坐标来源错误"
                        );
                    }
                    assert_eq!(verify(), Ok(()), "{checkpoint} 必须豁免几何变化");
                    Err(WindowInputOutcome::InputBlocked(
                        InputBlockReason::IntegrityDenied,
                    ))
                },
                |_, batch| {
                    compensate_calls += 1;
                    assert_eq!(batch.len(), 9, "{checkpoint} 补偿批次必须去重且完整");
                    if compensate_calls == 1 {
                        Err(AppError::Media("transient boundary".into()))
                    } else {
                        Ok(())
                    }
                },
            );
            assert_eq!(outcome, WindowInputOutcome::Injected, "{checkpoint}");
            assert_eq!(system.calls(), 3, "{checkpoint} 不得跳过任何后续校验");
            assert_eq!(guard_calls, 1, "{checkpoint}");
            assert_eq!(compensate_calls, 2, "{checkpoint} 应瞬时失败后重试一次");
            assert!(engine.keys.is_empty(), "{checkpoint} 键盘账本必须归零");
            assert!(engine.buttons.is_empty(), "{checkpoint} 鼠标账本必须归零");
            assert!(engine.held.is_none(), "{checkpoint} held 记录必须归零");
            assert!(!engine.retry, "{checkpoint} 成功后不得残留重试态");
            assert!(!engine.worker.is_spawned(), "测试不得启动真实输入线程");
        }
    }
}

/// The geometry exemption does not cover security failures; a persistent failure keeps the ledger,
/// and only a later successful compensation clears it.
#[test]
fn release_geometry_waiver_preserves_security_and_retry_ledger() {
    assert_eq!(
        release_validation(Err(WindowInputOutcome::HardPause(Pause::Locked)), true),
        Err(WindowInputOutcome::HardPause(Pause::Locked))
    );
    let mut engine = release_ledger();
    let outcome = engine.compensate_release_with(WindowInputOutcome::GeometryChanged, |_, _| {
        Err(AppError::PermissionDenied("UIPI".into()))
    });
    assert_eq!(
        outcome,
        WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied)
    );
    assert!(engine.retry && engine.held.is_some());
    assert_eq!(engine.keys.len(), 1);
    assert_eq!(engine.buttons.len(), 1);
    let outcome =
        engine.compensate_release_with(WindowInputOutcome::GeometryChanged, |_, batch| {
            assert_eq!(batch.len(), 9);
            Ok(())
        });
    assert_eq!(outcome, WindowInputOutcome::Injected);
    assert!(engine.keys.is_empty() && engine.buttons.is_empty());
    assert!(engine.held.is_none() && !engine.retry);
}

/// The held key degraded point and ordinary mapping use the same virtual desktop conversion, so a
/// secondary display with negative coordinates is not clamped onto another window.
#[test]
fn degraded_mouse_point_uses_the_same_absolute_mapping() {
    let desktop = VirtualDesktopBounds {
        left: -1920,
        top: -100,
        width: 3840,
        height: 1080,
    };
    let point = (-1200, 300);
    assert_eq!(
        absolute_from_pixel(point, desktop),
        map_point(
            Rect {
                x: point.0,
                y: point.1,
                width: 800,
                height: 600,
            },
            nndesk_protocol::NormalizedCoord::default(),
            desktop,
        )
        .map(|(_, absolute)| absolute)
    );
}

/// After a rebind while the window holds the left mouse button, `inspect` run before the next
/// frame/pointer move arrives must never keep reporting `GeometryChanged` because of the old
/// `mapped_rect`.
#[test]
fn inspect_after_rebind_suppresses_stale_mapped_rect_storm() {
    let mut engine = release_ledger();
    let rebind = WindowInputRebind {
        window_id: 7,
        old_slot: 2,
        old_generation: 3,
        new_slot: 4,
        new_generation: 5,
        handle: 1001,
        input_epoch: 41,
    };
    assert!(engine.rebind_binding(rebind));
    assert!(engine.rebound_pending_pointer);

    let new_rect = Rect {
        x: 100,
        y: 50,
        width: 1280,
        height: 720,
    };
    let target = scripted_target(
        std::sync::Arc::new(ScriptedSystem::new(new_rect, usize::MAX)),
        new_rect,
    );
    // `bounds()` call #1 (`geometry_changed`) and #2 (`check_positional`) both match `new_rect`,
    // and must not trigger `GeometryChanged` from the old `800x600`.
    assert_eq!(engine.inspect(Some(&target)), WindowInputOutcome::Ignored);
}
