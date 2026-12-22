//! @author kongweiguang
#![cfg(feature = "desktop")]
#![cfg(windows)]

use nndesk_application::DiscoveredWindowRect as Rect;
use nndesk_media::input::{
    VirtualDesktopBounds,
    win_sendinput::resolve_win_key,
    win_window_input::{
        InputBlockReason, WindowInputOutcome, blocked_key, claims_input_ownership, map_point,
    },
};
use nndesk_protocol::{
    AppWindowInputEvent as Event, AppWindowPauseReason as Pause, KeyState, ModifierFlags as Mods,
    MouseButton, NormalizedCoord,
};

/// The physical outer frame already accounts for DPI, and must not be multiplied again for screen
/// scaling.
#[test]
fn physical_negative_monitors_and_offscreen_padding() {
    let desktop = VirtualDesktopBounds {
        left: -2560,
        top: -720,
        width: 4480,
        height: 2160,
    };
    for scale in [100, 125, 150, 200] {
        let rect = Rect {
            x: -2000,
            y: -500,
            width: 8 * scale,
            height: 5 * scale,
        };
        let (point, absolute) =
            map_point(rect, NormalizedCoord::from_unit_f32(1.0, 1.0), desktop).unwrap();
        assert_eq!(point, (-2001 + 8 * scale, -501 + 5 * scale));
        assert_eq!(absolute.0 * 4480 / 65536 - 2560, point.0);
        assert_eq!(absolute.1 * 2160 / 65536 - 720, point.1);
        assert!(
            map_point(
                Rect { x: -2561, ..rect },
                NormalizedCoord::default(),
                desktop
            )
            .is_none()
        );
    }
    assert!(map_point(Rect::default(), NormalizedCoord::default(), desktop).is_none());
}

/// After a window moves or resizes, drag coordinates must be mapped by the new outer frame, never
/// using the old cached rect to send release events outside the window.
#[test]
fn resized_window_maps_drag_to_fresh_bounds() {
    let desktop = VirtualDesktopBounds {
        left: 0,
        top: 0,
        width: 3840,
        height: 2160,
    };
    let position = NormalizedCoord::from_unit_f32(0.0, 0.0);
    let old = Rect {
        x: 100,
        y: 100,
        width: 800,
        height: 600,
    };
    let fresh = Rect {
        x: 420,
        y: 260,
        width: 1024,
        height: 768,
    };
    let (old_pixel, _) = map_point(old, position, desktop).unwrap();
    let (fresh_pixel, _) = map_point(fresh, position, desktop).unwrap();
    assert_eq!(old_pixel, (100, 100));
    assert_eq!(fresh_pixel, (420, 260));
    assert_ne!(old_pixel, fresh_pixel);
}

/// Even when HID takes priority, combinations must be checked by the key actually injected.
#[test]
fn system_switches_blocked_with_hid_and_scancodes() {
    for (scan, flags) in [
        (0xf, Mods::ALT),
        (0xf, Mods::META),
        (0x26, Mods::META),
        (0x20, Mods::META),
        (0xe053, Mods::CTRL | Mods::ALT),
        (0xe05b, 0),
    ] {
        assert!(blocked_key(
            resolve_win_key(scan, None).unwrap(),
            Mods(flags)
        ));
    }
    assert!(blocked_key(
        resolve_win_key(0x20, Some(0x2b)).unwrap(),
        Mods(Mods::ALT)
    ));
    assert!(!blocked_key(
        resolve_win_key(0x2e, None).unwrap(),
        Mods(Mods::CTRL)
    ));
}

/// CapsLock 物理扫描码必须通过 RemoteApp 注入检查，既有虚拟键与系统屏蔽组合继续拒绝。
#[test]
fn capslock_passes_blocked_key_while_virtual_and_system_combos_stay_blocked() {
    let caps = resolve_win_key(0x3A, Some(nndesk_protocol::hid::usage::CAPS_LOCK))
        .expect("CapsLock 必须解析为物理扫描码");
    assert!(!blocked_key(caps, Mods(0)));
    assert!(!blocked_key(caps, Mods(Mods::SHIFT)));
    assert!(!blocked_key(caps, Mods(Mods::CTRL)));
    assert!(!blocked_key(caps, Mods(Mods::ALT)));
    assert!(
        blocked_key(caps, Mods(Mods::META)),
        "CapsLock 带 Meta 仍必须遵守系统屏蔽策略"
    );

    let pause = resolve_win_key(0, Some(nndesk_protocol::hid::usage::PAUSE))
        .expect("Pause 必须解析为虚拟键兜底");
    assert!(
        blocked_key(pause, Mods(0)),
        "VirtualKey 路径（如 Pause）仍必须被拒绝"
    );
    for (scan, flags) in [
        (0x0f, Mods::ALT),
        (0x0f, Mods::META),
        (0x26, Mods::META),
        (0x20, Mods::META),
        (0xe053, Mods::CTRL | Mods::ALT),
        (0xe05b, 0),
    ] {
        let key = resolve_win_key(scan, None).expect("系统键必须可解析");
        assert!(
            blocked_key(key, Mods(flags)),
            "既有系统屏蔽组合不得被松开：scan=0x{scan:X} flags={flags:?}"
        );
    }
}

/// 被动悬停、抬键/抬鼠标、空滚轮与强制释放不得申请输入归属。
#[test]
fn passive_pointer_and_tail_events_never_claim_ownership() {
    let pos = NormalizedCoord::default();
    assert!(!claims_input_ownership(&Event::Pointer { pos }));
    assert!(!claims_input_ownership(&Event::ReleaseAll));
    assert!(!claims_input_ownership(&Event::Key {
        scancode: 30,
        hid_usage: None,
        state: KeyState::Released,
        modifiers: Mods(0),
    }));
    assert!(!claims_input_ownership(&Event::Button {
        pos,
        button: MouseButton::Left,
        state: KeyState::Released,
    }));
    assert!(!claims_input_ownership(&Event::Wheel {
        pos,
        delta_x: 0,
        delta_y: 0,
        high_resolution: false,
    }));
    assert!(!claims_input_ownership(&Event::Text {
        text: String::new()
    }));
    assert!(claims_input_ownership(&Event::Key {
        scancode: 30,
        hid_usage: None,
        state: KeyState::Pressed,
        modifiers: Mods(0),
    }));
    assert!(claims_input_ownership(&Event::Button {
        pos,
        button: MouseButton::Left,
        state: KeyState::Pressed,
    }));
    assert!(claims_input_ownership(&Event::Wheel {
        pos,
        delta_x: 0,
        delta_y: 1,
        high_resolution: false,
    }));
    assert!(claims_input_ownership(&Event::Text { text: "x".into() }));
}

/// Elevated UIPI windows are only mapped to occlusion, not posing as the secure desktop; hard
/// barrier reasons are kept as-is item by item.
#[test]
fn outcome_wire_mapping_separates_integrity_from_secure_desktop() {
    assert_eq!(
        WindowInputOutcome::InputBlocked(InputBlockReason::IntegrityDenied).wire_pause(),
        Some(Pause::Occluded)
    );
    assert_eq!(
        WindowInputOutcome::InputBlocked(InputBlockReason::FocusLost).wire_pause(),
        Some(Pause::FocusLost)
    );
    for reason in [
        Pause::Locked,
        Pause::UacOrSecureDesktop,
        Pause::Minimized,
        Pause::CaptureError,
        Pause::BudgetSuspended,
    ] {
        assert_eq!(
            WindowInputOutcome::HardPause(reason).wire_pause(),
            Some(reason)
        );
        assert!(!WindowInputOutcome::HardPause(reason).injected());
    }
    assert_eq!(WindowInputOutcome::GeometryChanged.wire_pause(), None);
    assert_eq!(WindowInputOutcome::Ignored.wire_pause(), None);
    assert!(WindowInputOutcome::Injected.injected());
}

/// The input authorization matrix verifies directly that InputTarget consumes the strong ownership
/// check live, rather than only trusting that the instance is valid.
#[test]
fn input_target_relationship_matrix_rejects_weak_modal_and_sibling_windows() {
    use nndesk_application::{
        DiscoveredWindow, DiscoveredWindowKind, NativeWindowHandle, WindowCaptureError,
        WindowDiscoveryPort, WindowInstanceToken, WindowLifecycleSubscription, WindowRelationRole,
        relation_allows_parent_input,
    };
    use nndesk_media::input::win_window_input::{InputTarget, Win32InputSystem};
    use std::sync::Arc;
    use windows::Win32::Foundation::HWND;

    struct Relationships;
    impl WindowDiscoveryPort for Relationships {
        fn enumerate(&self, _: &str, _: u32) -> Result<Vec<DiscoveredWindow>, WindowCaptureError> {
            Err(WindowCaptureError::Unsupported)
        }

        fn validate(&self, _: &WindowInstanceToken) -> bool {
            true
        }

        fn validate_owned(&self, _: &WindowInstanceToken, child: &WindowInstanceToken) -> bool {
            let role = match child.handle.0 {
                11 => WindowRelationRole::IndependentModal,
                12 => WindowRelationRole::VerifiedTransient,
                13 => WindowRelationRole::WeaklyAssociatedOverlay,
                _ => WindowRelationRole::UnrelatedSibling,
            };
            relation_allows_parent_input(role)
        }

        fn owned_popups(
            &self,
            _: &WindowInstanceToken,
        ) -> Result<Vec<DiscoveredWindow>, WindowCaptureError> {
            Err(WindowCaptureError::Unsupported)
        }

        fn subscribe(&self) -> Result<Box<dyn WindowLifecycleSubscription>, WindowCaptureError> {
            Err(WindowCaptureError::Unsupported)
        }
    }

    fn token(handle: u64) -> WindowInstanceToken {
        WindowInstanceToken {
            handle: NativeWindowHandle(handle),
            pid: 42,
            process_create_time_100ns: 123,
            class_name: "App".into(),
        }
    }

    fn hwnd(handle: u64) -> HWND {
        HWND(handle as usize as *mut std::ffi::c_void)
    }

    let rect = Rect {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    let target = InputTarget {
        discovery: Arc::new(Relationships),
        window: DiscoveredWindow {
            window_id: 1,
            parent_window_id: None,
            token: token(1),
            app_id: "app".into(),
            title: "App".into(),
            kind: DiscoveredWindowKind::Main,
            rect,
            client_rect: rect,
            dpi_scale_percent: 100,
            minimized: false,
            maximized: false,
            focused: true,
            z_order: 0,
        },
        owned: vec![token(11), token(12), token(13), token(14)],
        desktop: Arc::new(|| Ok(())),
        system: Arc::new(Win32InputSystem),
    };
    assert!(target.allows(hwnd(1)), "目标自身必须允许输入");
    assert!(!target.allows(hwnd(11)), "独立模态不得继承父窗输入");
    assert!(target.allows(hwnd(12)), "强归属瞬态必须允许父窗输入");
    assert!(!target.allows(hwnd(13)), "弱关联浮层不得获得输入授权");
    assert!(!target.allows(hwnd(14)), "无关兄弟窗口不得获得输入授权");
    assert!(!target.allows(hwnd(15)), "未登记窗口不得获得输入授权");
}

/// System facts and discovery adapter for isolated tests, always treating the given window set as
/// in the foreground and not minimized, never touching real system input.
struct TestWindowSystem {
    rect: Rect,
    foreground: std::sync::atomic::AtomicU64,
}

impl TestWindowSystem {
    fn new(foreground: u64) -> Self {
        Self {
            rect: Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            foreground: std::sync::atomic::AtomicU64::new(foreground),
        }
    }
}

impl nndesk_media::input::win_window_input::WindowInputSystem for TestWindowSystem {
    fn is_iconic(&self, _: u64) -> bool {
        false
    }
    fn foreground_window(&self) -> u64 {
        self.foreground.load(std::sync::atomic::Ordering::Acquire)
    }
    fn bounds(&self, _: &nndesk_application::WindowInstanceToken, _: bool) -> Option<Rect> {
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

struct TestDiscovery;

impl nndesk_application::WindowDiscoveryPort for TestDiscovery {
    fn enumerate(
        &self,
        _: &str,
        _: u32,
    ) -> Result<Vec<nndesk_application::DiscoveredWindow>, nndesk_application::WindowCaptureError>
    {
        Err(nndesk_application::WindowCaptureError::Unsupported)
    }
    fn validate(&self, _: &nndesk_application::WindowInstanceToken) -> bool {
        true
    }
    fn owned_popups(
        &self,
        _: &nndesk_application::WindowInstanceToken,
    ) -> Result<Vec<nndesk_application::DiscoveredWindow>, nndesk_application::WindowCaptureError>
    {
        Ok(Vec::new())
    }
    fn subscribe(
        &self,
    ) -> Result<
        Box<dyn nndesk_application::WindowLifecycleSubscription>,
        nndesk_application::WindowCaptureError,
    > {
        Err(nndesk_application::WindowCaptureError::Unsupported)
    }
}

fn test_discovered_window(
    window_id: u64,
    handle: u64,
    width: i32,
) -> nndesk_application::DiscoveredWindow {
    let rect = Rect {
        x: 0,
        y: 0,
        width,
        height: 600,
    };
    nndesk_application::DiscoveredWindow {
        window_id,
        parent_window_id: None,
        token: nndesk_application::WindowInstanceToken {
            handle: nndesk_application::NativeWindowHandle(handle),
            pid: 42,
            process_create_time_100ns: 123,
            class_name: "App".into(),
        },
        app_id: "app".into(),
        title: format!("Win{window_id}"),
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

fn test_input_target(
    window: nndesk_application::DiscoveredWindow,
    system: std::sync::Arc<TestWindowSystem>,
) -> nndesk_media::input::win_window_input::InputTarget {
    nndesk_media::input::win_window_input::InputTarget {
        discovery: std::sync::Arc::new(TestDiscovery),
        window,
        owned: Vec::new(),
        desktop: std::sync::Arc::new(|| Ok(())),
        system,
    }
}

/// B-02: an old protocol (`input_epoch == 0`) window generation rebind must refuse migration and
/// release old held keys immediately,
/// and only a non-zero, consistent `input_epoch` allows migrating while keeping held keys.
#[test]
fn legacy_zero_epoch_rebind_rejects_migration_and_releases_held_keys() {
    use nndesk_application::host::standalone_app::WindowSession;
    use nndesk_domain::SessionId;
    use nndesk_media::input::win_window_input::{
        InputCoordinator, InputDispatch, InputOwner, WindowInputRebind,
    };
    use std::sync::Arc;

    let session_id = SessionId::new();
    let mut session = WindowSession::default();
    let win1 = test_discovered_window(7, 1001, 800);
    session.reconcile([win1.clone()]);
    let first = session.catalog().next().unwrap().clone();
    let slot1 = first.stream_slot.unwrap();
    let gen1 = first.generation;

    let system = Arc::new(TestWindowSystem::new(1001));
    let mut coord = InputCoordinator::default();
    let owner = InputOwner::AppWindow {
        session_id,
        window_id: 7,
        generation: gen1,
    };
    let mut batches = Vec::new();
    let outcome = coord.inject_app_with_sink(
        owner,
        &session,
        InputDispatch {
            target: test_input_target(win1, Arc::clone(&system)),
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
        |len| {
            batches.push(len);
            Ok(())
        },
    );
    assert_eq!(outcome, WindowInputOutcome::Injected);
    assert_eq!(coord.held_window_input(session_id), Some((7, slot1, gen1)));

    // A size change causes a directory generation and slot change, and under the old protocol
    // input_epoch == 0 must not migrate to the new binding.
    let win2 = test_discovered_window(7, 1001, 1024);
    session.reconcile([win2]);
    let second = session.catalog().next().unwrap().clone();
    let slot2 = second.stream_slot.unwrap();
    let gen2 = second.generation;
    assert_ne!((slot1, gen1), (slot2, gen2));

    assert!(
        !coord.rebind_app_window(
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
        ),
        "input_epoch == 0 旧协议重绑绝不允许迁移"
    );

    let mut release_batches = Vec::new();
    assert!(
        coord
            .release_app_window_with_sink(session_id, 7, |len| {
                release_batches.push(len);
                Ok(())
            })
            .unwrap()
    );
    assert!(
        release_batches.iter().any(|&len| len > 0),
        "旧协议重绑拒绝迁移后必须立即释放旧持键"
    );
    assert_eq!(coord.held_window_input(session_id), None);
}

/// B-03: two windows A/B in the same session; while A holds keys, a soft block or non-desktop hard
/// pause of B must never release A's held keys by mistake;
/// a desktop lock screen session-level barrier releases A immediately.
#[test]
fn single_window_pause_never_releases_sibling_held_inputs_in_same_session() {
    use nndesk_application::host::standalone_app::WindowSession;
    use nndesk_domain::SessionId;
    use nndesk_media::input::win_window_input::{InputCoordinator, InputDispatch, InputOwner};
    use std::sync::Arc;

    let session_id = SessionId::new();
    let mut session = WindowSession::default();
    let win_a = test_discovered_window(10, 1001, 800);
    let win_b = test_discovered_window(20, 1002, 800);
    session.reconcile([win_a.clone(), win_b]);
    let item_a = session
        .catalog()
        .find(|item| item.window_id == 10)
        .unwrap()
        .clone();
    let slot_a = item_a.stream_slot.unwrap();
    let gen_a = item_a.generation;
    assert!(session.adopt_input_epoch(10, slot_a, gen_a, 41, &win_a));

    let system = Arc::new(TestWindowSystem::new(1001));
    let mut coord = InputCoordinator::default();
    let owner_a = InputOwner::AppWindow {
        session_id,
        window_id: 10,
        generation: gen_a,
    };
    let outcome = coord.inject_app_with_sink(
        owner_a.clone(),
        &session,
        InputDispatch {
            target: test_input_target(win_a, Arc::clone(&system)),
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
    assert_eq!(
        coord.held_window_input(session_id),
        Some((10, slot_a, gen_a))
    );

    // Window B hits a soft block (FocusLost/Occluded) or a single-window hard pause
    // (Minimized/CaptureError): the targeted release of B must not affect A.
    let mut b_release_batches = Vec::new();
    let released_b = coord
        .release_app_window_with_sink(session_id, 20, |len| {
            b_release_batches.push(len);
            Ok(())
        })
        .unwrap();
    assert!(!released_b);
    assert!(b_release_batches.is_empty());
    assert_eq!(
        coord.held_window_input(session_id),
        Some((10, slot_a, gen_a))
    );
    assert_eq!(coord.owner(), &owner_a);

    // A desktop lock screen / UAC global barrier triggers a session-level release: A's held keys
    // are released immediately and the ownership cleared.
    let mut global_release_batches = Vec::new();
    let released_session = coord
        .release_app_session_with_sink(session_id, |len| {
            global_release_batches.push(len);
            Ok(())
        })
        .unwrap();
    assert!(released_session);
    assert!(global_release_batches.iter().any(|&len| len > 0));
    assert_eq!(coord.held_window_input(session_id), None);
    assert_eq!(coord.owner(), &InputOwner::None);
}

/// When taking over across ownerships, if the target window's cached geometry lags slightly behind
/// the system's live outer frame, the outer frame should be refreshed before checking, so the first
/// takeover does not wrongly return `GeometryChanged`.
#[test]
fn takeover_refreshes_stale_target_geometry_before_check() {
    use nndesk_application::host::standalone_app::WindowSession;
    use nndesk_domain::SessionId;
    use nndesk_media::input::win_window_input::{InputCoordinator, InputDispatch, InputOwner};
    use std::sync::Arc;

    let session_id = SessionId::new();
    let mut session = WindowSession::default();
    let stale_win = test_discovered_window(7, 1001, 800);
    session.reconcile([stale_win.clone()]);
    let item = session.catalog().next().unwrap().clone();
    let slot = item.stream_slot.unwrap();
    let generation = item.generation;

    let mut system = TestWindowSystem::new(1001);
    system.rect = Rect {
        x: 120,
        y: 80,
        width: 1024,
        height: 600,
    };
    let system = Arc::new(system);

    let mut coord = InputCoordinator::default();
    let outcome = coord.inject_app_with_sink(
        InputOwner::AppWindow {
            session_id,
            window_id: 7,
            generation,
        },
        &session,
        InputDispatch {
            target: test_input_target(stale_win, Arc::clone(&system)),
            slot,
            generation,
            input_epoch: 0,
            event: Event::Button {
                pos: NormalizedCoord::default(),
                button: MouseButton::Left,
                state: KeyState::Pressed,
            },
        },
        |_| Ok(()),
    );
    assert_eq!(outcome, WindowInputOutcome::Injected);
}
