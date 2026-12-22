//! @author kongweiguang

use nndesk_application::{
    ControlMessage as Message, DiscoveredWindow as Window, DiscoveredWindowKind as Kind,
    DiscoveredWindowRect as Rect, NativeWindowHandle, WindowInstanceToken,
    host::standalone_app::{
        LAUNCH_TIMEOUT_MS, LaunchBook, LaunchPermit, MAX_LIVE_APP_STREAMS, PointerCoalescer,
        ReattachContinuity, WindowSession,
    },
};
use nndesk_protocol::{
    AppLaunchStatus as Launch, AppWindowPauseReason as Pause, RemoteAppWindowState as State,
};

#[path = "suites/standalone_cycles.rs"]
mod cycles;

/// The ID deliberately differs from the native handle, locking in the session mapping semantics.
fn window(id: u64) -> Window {
    let rect = Rect {
        x: -800,
        y: 20,
        width: 701,
        height: 501,
    };
    Window {
        window_id: id,
        parent_window_id: None,
        token: WindowInstanceToken {
            handle: NativeWindowHandle(1000 + id),
            pid: 30,
            process_create_time_100ns: 20,
            class_name: "App".into(),
        },
        app_id: "app".into(),
        title: id.to_string(),
        kind: Kind::Main,
        rect,
        client_rect: rect,
        dpi_scale_percent: 125,
        minimized: false,
        maximized: false,
        focused: false,
        z_order: 0,
    }
}

/// Fast drags only let the final size through the control queue, without writing previews into the
/// host ledger.
#[test]
fn resize_coalesces_to_commit() {
    let forwarded = (1..=200)
        .map(|width| Message::AppWindowCommand {
            window_id: 7,
            generation: 3,
            command: nndesk_protocol::RemoteAppWindowCommand::Resize {
                width,
                height: 600,
                commit: width == 200,
            },
        })
        .filter(|message| !nndesk_application::host::standalone_app::resize_preview(message))
        .collect::<Vec<_>>();
    assert!(matches!(
        forwarded.as_slice(),
        [Message::AppWindowCommand {
            command: nndesk_protocol::RemoteAppWindowCommand::Resize {
                width: 200,
                commit: true,
                ..
            },
            ..
        }]
    ));
}

/// When WGC and the frame disagree the slot is reassigned, but the click coordinate system must
/// stay unchanged.
#[test]
fn capture_surface_is_not_the_click_rect() {
    let mut session = WindowSession::default();
    session.reconcile([window(1)]);
    session.surface_changed(1, 720, 510);
    let messages = session.reconcile([window(1)]);
    assert!(matches!(
        messages[1],
        Message::AppWindowStreamBound {
            width: 720,
            height: 510,
            stream_slot: 2,
            ..
        }
    ));
    assert_eq!(session.bound(1, 2, 2).unwrap().rect.width, 701);
    assert!(session.reconcile([window(1)]).is_empty());
}

/// Cancelling one waiter does not revoke the launch permit and does not affect another waiter.
#[test]
fn launch_once_cancel_one_and_timeout() {
    let mut book = LaunchBook::default();
    assert!(book.begin(1, "app", None, false, 0));
    assert!(!book.begin(1, "app", None, false, 0));
    assert!(!book.begin(2, "app", None, false, 0));
    assert!(matches!(
        book.cancel(1),
        Some(Message::AppLaunchResult {
            status: Launch::Cancelled,
            ..
        })
    ));
    assert!(!book.begin(3, "app", None, false, 100));
    assert!(book.poll("app", &[], LAUNCH_TIMEOUT_MS - 1).is_empty());
    assert!(matches!(
        book.poll("app", &[], LAUNCH_TIMEOUT_MS).as_slice(),
        [Message::AppLaunchResult {
            request_id: 2,
            status: Launch::Failed,
            ..
        }]
    ));
    assert!(matches!(
        book.poll("app", &[window(1)], LAUNCH_TIMEOUT_MS + 1)
            .as_slice(),
        [Message::AppLaunchResult {
            request_id: 3,
            status: Launch::StartedAndAttached,
            ..
        }]
    ));
    assert!(!book.begin(1, "app", None, false, 20000));
}

/// The selection must come from a verified snapshot; even a real HWND passed over the wire cannot
/// be attached directly.
#[test]
fn single_multiple_and_explicit_attach() {
    let mut book = LaunchBook::default();
    let windows = [window(1), window(2)];
    assert!(!book.begin(1, "app", None, true, 0));
    assert!(matches!(
        book.poll("app", &windows[..1], 1).as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Attached,
            ..
        }]
    ));
    assert!(!book.begin(2, "app", None, true, 0));
    assert!(
        matches!(book.poll("app",&windows,1).as_slice(),[Message::AppLaunchResult{status:Launch::MultipleCandidates,windows,..}] if windows.len()==2)
    );
    assert!(!book.begin(3, "app", Some(2), true, 0));
    assert!(
        matches!(book.poll("app",&windows,1).as_slice(),[Message::AppLaunchResult{status:Launch::Attached,windows,..}] if windows[0].window_id==2)
    );
    assert!(!book.begin(4, "app", Some(1002), false, 0));
    assert!(matches!(
        book.poll("app", &windows, 1).as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
}

/// The candidate dialog still depends on the connection; the waiting state is released only after
/// selection, cancellation or timeout.
#[test]
fn candidate_selection_keeps_connection_until_resolved() {
    let mut book = LaunchBook::default();
    book.begin(1, "app", None, true, 0);
    book.poll("app", &[window(1), window(2)], 1);
    assert!(book.has_waiters());
    book.begin(2, "app", Some(2), true, 2);
    book.poll("app", &[window(1), window(2)], 2);
    assert!(!book.has_waiters());
    book.begin(3, "app", None, true, 3);
    book.poll("app", &[window(1), window(2)], 4);
    assert!(book.cancel(3).is_some());
    assert!(!book.has_waiters());
    book.begin(4, "app", None, true, 5);
    book.poll("app", &[window(1), window(2)], 6);
    book.poll("app", &[], LAUNCH_TIMEOUT_MS + 6);
    assert!(!book.has_waiters());
}

/// When candidates are found close to the launch timeout, the window selection still gets its full
/// independent waiting time.
#[test]
fn late_candidates_receive_full_selection_timeout() {
    let mut book = LaunchBook::default();
    let discovered = LAUNCH_TIMEOUT_MS - 1;
    book.begin(1, "app", None, true, 0);
    assert!(matches!(
        book.poll("app", &[window(1), window(2)], discovered)
            .as_slice(),
        [Message::AppLaunchResult {
            status: Launch::MultipleCandidates,
            ..
        }]
    ));
    book.poll("app", &[], LAUNCH_TIMEOUT_MS);
    assert!(book.has_waiters());
    book.poll("app", &[], discovered + LAUNCH_TIMEOUT_MS - 1);
    assert!(book.has_waiters());
    book.poll("app", &[], discovered + LAUNCH_TIMEOUT_MS);
    assert!(!book.has_waiters());
}

/// Explicitly focusing a healthy stream must keep its slot and generation, so the viewer's picture
/// is not cleared by a pointless generation bump.
#[test]
fn focus_preserves_existing_stream() {
    let mut session = WindowSession::default();
    session.reconcile([window(1)]);
    session.focus(1);
    let messages = session.reconcile([window(1)]);
    assert!(messages.is_empty());
    assert!(session.bound(1, 1, 1).is_some());
    let item = session.catalog().find(|item| item.window_id == 1).unwrap();
    assert_eq!((item.stream_slot, item.generation), (Some(1), 1));
}

/// Old viewers are only given a new slot when they explicitly request recovery after the host
/// recorded a soft hint.
#[test]
fn legacy_recovery_allocates_new_slot_only_when_explicitly_requested() {
    let mut session = WindowSession::default();
    session.reconcile([window(1)]);
    session.focus(1);
    assert!(session.reconcile([window(1)]).is_empty());
    session.rebind_for_legacy_recovery(1);
    let messages = session.reconcile([window(1)]);
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::AppWindowStreamBound {
            window_id: 1,
            stream_slot: 2,
            generation: 2,
            ..
        }
    )));
    assert!(session.bound(1, 1, 1).is_none());
    assert!(session.bound(1, 2, 2).is_some());
}

/// 10,000 A/B foreground switches only update priority and catalog focus, consuming no extra stream
/// slots.
#[test]
fn ten_thousand_foreground_switches_consume_zero_extra_slots() {
    let mut windows = [window(1), window(2)];
    windows[0].app_id = "a".into();
    windows[1].app_id = "b".into();
    let mut session = WindowSession::default();
    let initial = session.reconcile(windows.clone());
    let bound_count = initial
        .iter()
        .filter(|message| matches!(message, Message::AppWindowStreamBound { .. }))
        .count();
    assert_eq!(bound_count, 2);
    for step in 0..10_000u32 {
        let active = (step % 2) as usize;
        windows[0].focused = active == 0;
        windows[1].focused = active == 1;
        let messages = session.reconcile(windows.clone());
        assert!(messages.iter().all(|message| !matches!(
            message,
            Message::AppWindowStreamBound { .. } | Message::AppWindowPauseNotice { .. }
        )));
    }
    let catalog: Vec<_> = session.catalog().collect();
    assert_eq!(catalog.len(), 2);
    for item in catalog {
        let expected = session_binding(&item.window_id);
        assert_eq!((item.stream_slot, item.generation), expected);
        assert_eq!(item.state, State::Streaming);
    }
    fn session_binding(id: &u64) -> (Option<u16>, u64) {
        match id {
            1 => (Some(1), 1),
            2 => (Some(2), 2),
            _ => unreachable!(),
        }
    }
}

/// One desktop lock reconcile should pause every live unblocked window and return the original
/// generation, and repeated scans do not announce again;
/// once the interactive desktop is back, leftover Locked/UAC barriers must be cleared
/// unconditionally without needing a state edge.
#[test]
fn desktop_lock_pauses_all_live_once_and_recovery_clears_without_edge() {
    let mut windows = [window(1), window(2), window(3)];
    windows[2].minimized = true;
    let mut session = WindowSession::default();
    session.reconcile(windows.clone());
    let paused = session.reconcile_desktop(Err(Pause::Locked));
    assert_eq!(
        paused.len(),
        2,
        "两个实时窗口应在同一轮暂停，最小化窗口不重复处理"
    );
    assert!(paused.iter().all(|(_, _, reason)| *reason == Pause::Locked));
    assert!(session.reconcile_desktop(Err(Pause::Locked)).is_empty());
    let messages = session.reconcile(windows.clone());
    assert!(
        session
            .catalog()
            .filter(|item| item.window_id != 3)
            .all(|item| item.state == State::PausedBlocked && item.stream_slot.is_none())
    );
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::AppWindowPauseNotice {
            reason: Pause::Locked,
            ..
        }
    )));

    // No "previous desktop state" field is set: a single Ok reconcile must also clear leftover
    // Locked/UAC.
    assert!(session.reconcile_desktop(Ok(())).is_empty());
    session.reconcile(windows.clone());
    assert!(
        session
            .catalog()
            .filter(|item| item.window_id != 3)
            .all(|item| item.state == State::Streaming && item.stream_slot.is_some())
    );

    // UAC recovered between two scans: the earlier UAC barrier is cleared without depending on a
    // true->false edge.
    session.pause(1, Pause::UacOrSecureDesktop);
    session.reconcile(windows.clone());
    assert!(
        session
            .catalog()
            .find(|item| item.window_id == 1)
            .is_some_and(|item| item.state == State::PausedBlocked)
    );
    assert!(session.reconcile_desktop(Ok(())).is_empty());
    session.reconcile(windows);
    assert!(
        session
            .catalog()
            .find(|item| item.window_id == 1)
            .is_some_and(|item| item.state == State::Streaming && item.stream_slot.is_some())
    );
}

/// After a UAC pause, even with no scan in between, the next reconcile once the interactive desktop
/// is back must swap slots, bump the generation and send the update.
#[test]
fn desktop_pause_marks_rebind_without_intermediate_scan() {
    let mut session = WindowSession::default();
    let target = window(1);
    session.reconcile([target.clone()]);
    let before = session.catalog().next().unwrap().clone();
    let paused = session.reconcile_desktop(Err(Pause::UacOrSecureDesktop));
    assert_eq!(paused.len(), 1);
    assert!(session.reconcile_desktop(Ok(())).is_empty());

    let messages = session.reconcile([target]);
    let after = session.catalog().next().unwrap().clone();
    assert_ne!(after.generation, before.generation);
    assert_ne!(after.stream_slot, before.stream_slot);
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, Message::AppWindowCatalogUpdate { .. }))
    );
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::AppWindowStreamBound {
            window_id: 1,
            stream_slot,
            generation,
            ..
        } if *stream_slot == after.stream_slot.unwrap() && *generation == after.generation
    )));
}

/// Neither passive foreground discovery nor explicit focus may clear hard barriers; only an
/// explicit retry for the matching reason recovers.
#[test]
fn passive_foreground_discovery_cannot_clear_hard_blocks() {
    for reason in [
        Pause::CaptureError,
        Pause::Locked,
        Pause::UacOrSecureDesktop,
    ] {
        let mut windows = [window(1)];
        let mut session = WindowSession::default();
        session.reconcile(windows.clone());
        session.pause(1, reason);
        session.reconcile(windows.clone());
        assert!(session.bound(1, 1, 1).is_none());
        windows[0].focused = true;
        let messages = session.reconcile(windows.clone());
        assert!(
            messages
                .iter()
                .all(|message| !matches!(message, Message::AppWindowStreamBound { .. }))
        );
        assert!(
            session
                .catalog()
                .any(|item| item.state == State::PausedBlocked && item.stream_slot.is_none())
        );
        session.focus(1);
        session.reconcile(windows.clone());
        assert!(session.bound(1, 1, 1).is_none());
        session.retry(1);
        session.reconcile(windows);
        match reason {
            Pause::CaptureError => assert!(
                session
                    .catalog()
                    .any(|item| item.state == State::Streaming && item.stream_slot.is_some())
            ),
            _ => assert!(
                session
                    .catalog()
                    .any(|item| item.state == State::PausedBlocked)
            ),
        }
    }
}

/// Five apps are still bound by the four live stream budget; those not selected are paused by
/// budget and take no video slot.
#[test]
fn five_apps_still_obey_four_stream_budget() {
    let mut windows = (1..=5).map(window).collect::<Vec<_>>();
    for (index, item) in windows.iter_mut().enumerate() {
        item.app_id = format!("app-{index}");
    }
    let mut session = WindowSession::default();
    session.reconcile(windows.clone());
    let active = session
        .catalog()
        .filter(|item| item.stream_slot.is_some())
        .count();
    assert_eq!(active, MAX_LIVE_APP_STREAMS);
    assert_eq!(session.catalog().count(), 5);
}

/// The pointer coalescing queue is invalidated per binding, never clearing sibling windows' pending
/// moves.
#[test]
fn pointer_invalidation_is_binding_scoped() {
    use nndesk_application::host::standalone_app::PointerCoalescer;
    let mut coalescer = PointerCoalescer::default();
    let pointer = |window_id: u64, generation: u64| Message::AppWindowInput {
        window_id,
        stream_slot: 1,
        generation,
        event: nndesk_protocol::AppWindowInputEvent::Pointer {
            pos: nndesk_protocol::NormalizedCoord::default(),
        },
    };
    assert!(coalescer.push(pointer(1, 1)).is_none());
    assert!(coalescer.push(pointer(2, 2)).is_none());
    assert_eq!(coalescer.remove_binding(1, 1, 1), 1);
    let remaining = coalescer.take();
    assert_eq!(remaining.len(), 1);
    assert!(matches!(
        &remaining[0],
        Message::AppWindowInput { window_id: 2, .. }
    ));
}

/// After an explicit launch failure new requests are allowed again, so the same app is never stuck
/// forever.
#[test]
fn failed_launch_releases_launch_permit() {
    let mut book = LaunchBook::default();
    assert!(book.begin(10, "editor", None, false, 0));
    assert!(matches!(
        book.launch_failed(10),
        Some(Message::AppLaunchResult {
            request_id: 10,
            status: Launch::Failed,
            ..
        })
    ));
    assert!(book.begin(11, "editor", None, false, 10));
}

/// Cancellation and launch race on the same atomic state, so successfully cancelled work can never
/// call the system launcher.
#[test]
fn cancellation_and_launch_claim_are_exclusive() {
    let cancelled = LaunchPermit::default();
    assert!(cancelled.cancel());
    assert!(!cancelled.claim());
    let launched = LaunchPermit::default();
    assert!(launched.claim());
    assert!(!launched.cancel());
    assert!(!launched.claim());
}

/// Only app connections can receive reconnect attaches; desktop connections cannot use the new
/// message to cross purpose isolation.
#[test]
fn reattach_is_restricted_to_app_connection() {
    use nndesk_application::ports::transport::ConnectionPurpose;
    let request = Message::AppReattach {
        request_id: 5,
        app_id: "editor".into(),
        executable_path: "editor.exe".into(),
    };
    assert!(ConnectionPurpose::StandaloneApp.allows_host_control(&request));
    assert!(!ConnectionPurpose::Desktop.allows_host_control(&request));
}

/// Desktop connections must not use the input epoch bit to bypass standalone app purpose isolation.
#[test]
fn desktop_connection_rejects_standalone_input_epoch() {
    use nndesk_application::ports::transport::ConnectionPurpose;
    let input = Message::AppWindowInputEpoch {
        window_id: 7,
        stream_slot: 1,
        generation: 2,
        input_epoch: 3,
        event: nndesk_protocol::AppWindowInputEvent::ReleaseAll,
    };
    assert!(ConnectionPurpose::StandaloneApp.allows_host_control(&input));
    assert!(!ConnectionPurpose::Desktop.allows_host_control(&input));
}

/// Standalone app connections must let the `PeerCapabilitiesExt` capability extension through, so
/// host codec and discovery information arrives.
#[test]
fn peer_capabilities_ext_is_allowed_by_standalone_app_purpose() {
    use nndesk_application::ports::transport::ConnectionPurpose;
    let ext = Message::PeerCapabilitiesExt {
        feature_bits: nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH,
        hw_encode: true,
        capture_backend: "dxgi".into(),
    };
    assert!(ConnectionPurpose::StandaloneApp.allows_host_control(&ext));
}

/// A new connection without proof of continuity cannot implicitly select an instance; even with
/// only one window found the user must choose again.
#[test]
fn reconnect_does_not_implicitly_choose_an_instance() {
    let mut book = LaunchBook::default();
    book.begin_reattach(17, "app", 0);
    assert!(matches!(book.poll("app", &[window(1)], 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::MultipleCandidates, windows, .. }] if windows.len() == 1));
}

/// When a native token of the same level proves continuity, the original window resumes directly
/// without the picker.
#[test]
fn verified_reattach_resumes_previous_window_without_picker() {
    let mut book = LaunchBook::default();
    let target = window(2);
    book.begin_reattach_with_continuity(
        21,
        "app",
        0,
        ReattachContinuity {
            previous_token: Some(target.token.clone()),
            previous_tokens: vec![target.token.clone()],
            single_instance: false,
        },
    );
    assert!(matches!(
        book.poll("app", &[window(1), target], 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::Attached, windows, .. }]
            if windows.len() == 1 && windows[0].window_id == 2
    ));
    assert!(book.take_reattach_attachment(21));
}

/// With a single verified instance and no competing candidate, a reconnect with the continuity
/// marker resumes the single window automatically.
#[test]
fn verified_single_instance_reattach_resumes_single_candidate() {
    let mut book = LaunchBook::default();
    book.begin_reattach_with_continuity(
        22,
        "app",
        0,
        ReattachContinuity {
            previous_token: None,
            previous_tokens: Vec::new(),
            single_instance: true,
        },
    );
    assert!(matches!(
        book.poll("app", &[window(1)], 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::Attached, windows, .. }]
            if windows.len() == 1 && windows[0].window_id == 1
    ));
}

/// When multiple candidates are ambiguous the user must pick explicitly, even with the
/// single-instance marker.
#[test]
fn ambiguous_reattach_still_requires_picker() {
    let mut book = LaunchBook::default();
    book.begin_reattach_with_continuity(
        23,
        "app",
        0,
        ReattachContinuity {
            previous_token: None,
            previous_tokens: Vec::new(),
            single_instance: true,
        },
    );
    assert!(matches!(
        book.poll("app", &[window(1), window(2)], 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::MultipleCandidates, windows, .. }]
            if windows.len() == 2
    ));
}

/// When the last attached token is remembered but invalid and only an unrelated window is left, it
/// must never be taken over automatically as "the same app still running".
///
/// This is the root-cause scenario of release audit P1-08: window A was closed and an unrelated
/// window B survives, so a single candidate is not enough to prove continuity.
#[test]
fn mismatched_remembered_token_requires_explicit_picker() {
    let mut book = LaunchBook::default();
    let closed = window(2);
    book.begin_reattach_with_continuity(
        24,
        "app",
        0,
        ReattachContinuity {
            previous_token: Some(closed.token.clone()),
            previous_tokens: vec![closed.token.clone()],
            single_instance: true,
        },
    );
    assert!(matches!(
        book.poll("app", &[window(9)], 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::MultipleCandidates, windows, .. }]
            if windows.len() == 1 && windows[0].window_id == 9
    ));
    assert!(!book.take_reattach_attachment(24));
}

/// Pointer moves are coalesced per binding into the latest position, while clicks and keyboard
/// events keep the ordered reliable channel semantics.
#[test]
fn pointer_flood_coalesces_per_binding_without_dropping_clicks() {
    let mut coalescer = PointerCoalescer::default();
    for step in 0..500u16 {
        let pointer = Message::AppWindowInput {
            window_id: 7,
            stream_slot: 2,
            generation: 3,
            event: nndesk_protocol::AppWindowInputEvent::Pointer {
                pos: nndesk_protocol::NormalizedCoord::from_unit_f32(f32::from(step) / 500.0, 0.5),
            },
        };
        assert!(coalescer.push(pointer).is_none());
        assert_eq!(coalescer.len(), 1);
    }
    let click = Message::AppWindowInput {
        window_id: 7,
        stream_slot: 2,
        generation: 3,
        event: nndesk_protocol::AppWindowInputEvent::Button {
            pos: nndesk_protocol::NormalizedCoord::default(),
            button: nndesk_protocol::MouseButton::Left,
            state: nndesk_protocol::KeyState::Pressed,
        },
    };
    assert!(matches!(
        coalescer.push(click),
        Some(Message::AppWindowInput { .. })
    ));
    let drained = coalescer.take();
    assert_eq!(drained.len(), 1);
    assert!(matches!(
        &drained[0],
        Message::AppWindowInput {
            event: nndesk_protocol::AppWindowInputEvent::Pointer { .. },
            ..
        }
    ));
    assert!(coalescer.is_empty());
}

/// Reconnect candidates cover secondary windows and modals, but the selection may only reference
/// the snapshot verified this time.
#[test]
fn reconnect_selects_verified_secondary_or_dialog_only() {
    let mut book = LaunchBook::default();
    let main = window(1);
    let mut secondary = window(2);
    secondary.kind = Kind::Secondary;
    secondary.parent_window_id = Some(1);
    let mut dialog = window(3);
    dialog.kind = Kind::ModalDialog;
    dialog.parent_window_id = Some(2);
    let mut popup = window(4);
    popup.kind = Kind::TransientPopup;
    let windows = [main, secondary, dialog, popup];
    book.begin_reattach(10, "app", 0);
    assert!(matches!(book.poll("app", &windows, 1).as_slice(),
        [Message::AppLaunchResult { status: Launch::MultipleCandidates, windows, .. }]
            if windows.iter().map(|item| item.window_id).collect::<Vec<_>>() == [1, 2, 3]));
    book.begin(11, "app", Some(2), true, 2);
    assert!(matches!(book.poll("app", &windows, 3).as_slice(),
        [Message::AppLaunchResult { status: Launch::Attached, windows, .. }] if windows[0].window_id == 2));
    assert!(book.take_reattach_attachment(11));
    assert!(!book.take_reattach_attachment(11));

    book.begin_reattach(12, "app", 4);
    book.poll("app", &windows[..2], 5);
    book.begin(13, "app", Some(3), true, 6);
    assert!(matches!(
        book.poll("app", &windows, 7).as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
    assert!(!book.take_reattach_attachment(13));

    book.begin_reattach(14, "app", 8);
    book.poll("app", &windows, 9);
    book.begin(15, "app", Some(2), true, LAUNCH_TIMEOUT_MS + 9);
    assert!(matches!(
        book.poll("app", &windows, LAUNCH_TIMEOUT_MS + 10)
            .as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
    assert!(!book.take_reattach_attachment(15));

    book.begin(16, "app", None, true, LAUNCH_TIMEOUT_MS + 11);
    assert!(
        matches!(book.poll("app", &windows, LAUNCH_TIMEOUT_MS + 12).as_slice(),
        [Message::AppLaunchResult { status: Launch::Attached, windows, .. }] if windows[0].window_id == 1)
    );
}

/// An expired candidate cannot regain instance authorization because a secondary window was
/// re-identified as the main window.
#[test]
fn expired_candidate_cannot_attach_promoted_secondary() {
    let mut book = LaunchBook::default();
    let mut secondary = window(2);
    secondary.kind = Kind::Secondary;
    book.begin_reattach(1, "app", 0);
    book.poll("app", &[window(1), secondary.clone()], 1);
    secondary.kind = Kind::Main;
    book.begin(2, "app", Some(2), true, LAUNCH_TIMEOUT_MS + 1);
    assert!(matches!(
        book.poll("app", &[secondary], LAUNCH_TIMEOUT_MS + 1)
            .as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
    assert!(!book.take_reattach_attachment(2));
}

/// Ordinary window selection must also reference the current candidate snapshot, so new windows
/// cannot bypass authorization through an existing session.
#[test]
fn ordinary_selection_requires_unexpired_candidate_membership() {
    let mut book = LaunchBook::default();
    book.begin(1, "app", None, true, 0);
    book.poll("app", &[window(1), window(2)], 1);
    book.begin(2, "app", Some(3), true, 2);
    assert!(matches!(
        book.poll("app", &[window(1), window(2), window(3)], 3)
            .as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
    book.begin(3, "app", None, true, 4);
    book.poll("app", &[window(1), window(2)], 5);
    book.begin(4, "app", Some(2), true, LAUNCH_TIMEOUT_MS + 4);
    assert!(matches!(
        book.poll("app", &[window(1), window(2)], LAUNCH_TIMEOUT_MS + 5)
            .as_slice(),
        [Message::AppLaunchResult {
            status: Launch::Rejected,
            ..
        }]
    ));
}

/// The same connection does not reclaim slots until exhausted and closed, so old video frames
/// cannot hit a new window.
#[test]
fn stream_slots_never_wrap_in_a_connection() {
    let mut session = WindowSession::default();
    for id in 1..=65534 {
        session.reconcile([window(id)]);
    }
    assert!(!session.exhausted());
    let messages = session.reconcile([window(65535)]);
    assert!(session.exhausted());
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, Message::SessionClosing { .. }))
    );
    assert!(session.catalog().all(|item| item.stream_slot != Some(1)));
}

/// The generation only updates on effective binding changes, and title changes do not disturb the
/// decoder.
#[test]
fn resize_invalidates_input_and_detach_excludes_rediscovery() {
    let mut session = WindowSession::default();
    let mut windows = [window(1), window(2)];
    let initial = session.reconcile(windows.clone());
    assert!(matches!(
        initial[1],
        Message::AppWindowStreamBound {
            stream_slot: 1,
            generation: 1,
            width: 702,
            height: 502,
            ..
        }
    ));
    assert!(session.bound(1, 1, 1).is_some());
    assert!(session.bound(2, 1, 1).is_none());
    assert!(session.bound(1, 2, 1).is_none());
    assert!(session.bound(1, 1, 2).is_none());
    windows[0].title = "changed".into();
    assert_eq!(session.reconcile(windows.clone()).len(), 1);
    windows[0].rect.width = 900;
    session.reconcile(windows.clone());
    assert!(session.bound(1, 1, 1).is_none());
    assert!(session.bound(1, 3, 3).is_some());
    assert!(session.current_target(1).is_some());
    session.detach(1);
    session.reconcile(windows.clone());
    assert!(session.current_target(1).is_none());
    assert!(session.bound(2, 2, 2).is_some());
    assert!(session.reconcile(windows).is_empty());
    assert_eq!(session.catalog().count(), 1);
}

/// Minimizing gives up a place, and a focus wakeup evicts the least recently used window rather
/// than an arbitrary background one.
#[test]
fn lru_budget_minimize_resume_and_fair_share() {
    let mut windows = (1..=5).map(window).collect::<Vec<_>>();
    windows[0].focused = true;
    let mut session = WindowSession::default();
    for id in 1..=4 {
        session.focus(id);
    }
    let messages = session.reconcile(windows.clone());
    assert_eq!(
        session
            .catalog()
            .filter(|item| item.stream_slot.is_some())
            .count(),
        MAX_LIVE_APP_STREAMS
    );
    assert!(messages.iter().any(|msg| matches!(
        msg,
        Message::AppWindowPauseNotice {
            window_id: 5,
            reason: Pause::BudgetSuspended,
            ..
        }
    )));
    assert_eq!(session.budget(1, 12000, 60), (3000, 60));
    assert_eq!(session.budget(3, 12000, 60), (3000, 15));
    session.focus(5);
    session.reconcile(windows.clone());
    assert!(
        session
            .catalog()
            .any(|item| item.window_id == 2 && item.state == State::PausedBudget)
    );
    assert!(
        session
            .catalog()
            .any(|item| item.window_id == 5 && item.stream_slot == Some(5))
    );
    windows[4].minimized = true;
    let messages = session.reconcile(windows);
    assert!(messages.iter().any(|msg| matches!(
        msg,
        Message::AppWindowPauseNotice {
            window_id: 5,
            reason: Pause::Minimized,
            ..
        }
    )));
    assert!(
        session
            .catalog()
            .any(|item| item.window_id == 2 && item.stream_slot == Some(6))
    );
}

/// Popup menus only take part in composition, modals and secondary windows each have their own
/// stream, and a single failure does not reset sibling windows.
#[test]
fn lifecycle_and_isolated_failure() {
    let mut session = WindowSession::default();
    let mut windows = [window(1), window(2), window(3), window(4)];
    windows[1].kind = Kind::ModalDialog;
    windows[2].kind = Kind::Secondary;
    windows[3].kind = Kind::TransientPopup;
    session.reconcile(windows.clone());
    assert_eq!(session.catalog().count(), 3);
    session.pause(2, Pause::CaptureError);
    session.reconcile(windows.clone());
    assert!(session.bound(1, 1, 1).is_some());
    assert!(session.bound(3, 3, 3).is_some());
    assert!(session.bound(2, 2, 2).is_none());
    session.reconcile([windows[0].clone()]);
    assert_eq!(session.budget(1, 12000, 60).0, 12000);
}

/// When the capture thread exits first reporting Minimized, even a fast restore at the same size
/// must retire the old binding and assign a new Runner slot.
#[test]
fn minimized_terminal_event_forces_fresh_runner_binding_on_same_size_restore() {
    let mut session = WindowSession::default();
    let restored = window(1);
    session.reconcile([restored.clone()]);
    let old = session.catalog().next().unwrap().clone();
    assert_eq!((old.stream_slot, old.generation), (Some(1), 1));

    // The media event arrives before the discovery scan; the next snapshot is already the restored
    // minimized=false.
    session.pause(1, Pause::Minimized);
    let messages = session.reconcile([restored.clone()]);
    let current = session.catalog().next().unwrap().clone();
    assert_eq!(current.state, State::Streaming);
    assert_ne!(current.stream_slot, old.stream_slot);
    assert_ne!(current.generation, old.generation);
    assert!(
        session
            .bound(1, old.stream_slot.unwrap(), old.generation)
            .is_none()
    );
    let slot = current.stream_slot.unwrap();
    assert!(session.bound(1, slot, current.generation).is_some());
    assert!(messages.iter().any(|message| matches!(
        message,
        Message::AppWindowStreamBound {
            window_id: 1,
            stream_slot,
            generation,
            ..
        } if *stream_slot == slot && *generation == current.generation
    )));
}

/// An old video alias in the same continuous chain may route releases; soft pause, hard pause and
/// old epochs across connections are always invalid.
#[test]
fn input_epoch_aliases_never_cross_termination_or_connection_boundaries() {
    let mut session = WindowSession::default();
    let original = window(1);
    session.reconcile([original.clone()]);
    let first = session.catalog().next().unwrap().clone();
    assert!(session.adopt_input_epoch(
        1,
        first.stream_slot.unwrap(),
        first.generation,
        41,
        &original,
    ));

    let mut resized = original.clone();
    resized.rect.width += 200;
    session.reconcile([resized.clone()]);
    let second = session.catalog().next().unwrap().clone();
    let route = session
        .resolve_input_route(
            1,
            first.stream_slot.unwrap(),
            first.generation,
            41,
            &resized,
        )
        .expect("普通 resize 必须保留同一输入连续链");
    assert_eq!(route.stream_slot, second.stream_slot.unwrap());
    assert_eq!(route.generation, second.generation);
    assert_eq!(route.input_epoch, 41);

    // A soft pause keeps the video binding but retires the old epoch immediately; only a new
    // ordinary press can establish a new epoch.
    session.retire_input(1);
    assert!(
        session
            .resolve_input_route(
                1,
                first.stream_slot.unwrap(),
                first.generation,
                41,
                &resized,
            )
            .is_none()
    );
    session.reconcile([resized.clone()]);
    let current = session.catalog().next().unwrap().clone();
    assert!(session.adopt_input_epoch(
        1,
        current.stream_slot.unwrap(),
        current.generation,
        42,
        &resized,
    ));
    assert!(
        session
            .resolve_input_route(
                1,
                current.stream_slot.unwrap(),
                current.generation,
                41,
                &resized,
            )
            .is_none()
    );
    assert!(
        session
            .resolve_input_route(
                1,
                current.stream_slot.unwrap(),
                current.generation,
                42,
                &resized,
            )
            .is_some()
    );

    // Even if a reconnect reuses window_id/slot/generation, the old connection's epoch cannot
    // release new held keys.
    let mut reconnected = WindowSession::default();
    reconnected.reconcile([resized.clone()]);
    let reused = reconnected.catalog().next().unwrap().clone();
    assert!(reconnected.adopt_input_epoch(
        1,
        reused.stream_slot.unwrap(),
        reused.generation,
        42,
        &resized,
    ));
    assert!(
        reconnected
            .resolve_input_route(
                1,
                reused.stream_slot.unwrap(),
                reused.generation,
                41,
                &resized,
            )
            .is_none()
    );
}

/// The epoch lower bound retired by a soft pause must refuse in-flight old presses reviving it; IDs
/// may only be reused after the window disappears.
#[test]
fn retired_input_epoch_blocks_stale_readoption_until_window_disappears() {
    let mut session = WindowSession::default();
    let target = window(1);
    session.reconcile([target.clone()]);
    let first = session.catalog().next().unwrap().clone();
    let slot = first.stream_slot.unwrap();
    assert!(session.adopt_input_epoch(1, slot, first.generation, 1, &target));
    session.retire_input(1);
    assert!(
        !session.adopt_input_epoch(1, slot, first.generation, 1, &target),
        "已退休 epoch 不得被在途旧按下重新采纳"
    );
    assert!(
        session.adopt_input_epoch(1, slot, first.generation, 2, &target),
        "更高 epoch 必须能够建立新连续链"
    );

    session.reconcile([]);
    session.reconcile([target.clone()]);
    let reborn = session.catalog().next().unwrap().clone();
    assert!(
        session.adopt_input_epoch(
            1,
            reborn.stream_slot.unwrap(),
            reborn.generation,
            1,
            &target,
        ),
        "窗口消失后退休下界必须清理，避免新实例被旧编号锁死"
    );
}

/// Locking before a scan and new child windows during the lock both create zero streams; after
/// recovery exactly the four-stream budget is rebuilt.
#[test]
fn early_lock_and_new_child_create_zero_runners_then_restore_exact_budget() {
    let mut windows: Vec<_> = (1..=8).map(window).collect();
    let mut session = WindowSession::default();

    // The Denied/lock screen fact arrives before the first catalog scan.
    session.reconcile_desktop(Err(Pause::Locked));
    let messages = session.reconcile(windows.clone());
    assert!(
        !messages
            .iter()
            .any(|message| matches!(message, Message::AppWindowStreamBound { .. }))
    );
    assert!(session.catalog().all(|item| item.stream_slot.is_none()));
    assert!(
        session
            .catalog()
            .all(|item| item.state == State::PausedBlocked)
    );

    let mut child = window(9);
    child.parent_window_id = Some(1);
    child.kind = Kind::ModalDialog;
    windows.push(child);
    let messages = session.reconcile(windows.clone());
    assert!(
        !messages
            .iter()
            .any(|message| matches!(message, Message::AppWindowStreamBound { .. })),
        "锁屏期间新增子窗也不得创建 Runner"
    );
    assert_eq!(session.catalog().count(), 9);
    assert!(session.catalog().all(|item| item.stream_slot.is_none()));

    session.reconcile_desktop(Ok(()));
    let messages = session.reconcile(windows);
    let bound: Vec<_> = messages
        .iter()
        .filter(|message| matches!(message, Message::AppWindowStreamBound { .. }))
        .collect();
    assert_eq!(bound.len(), MAX_LIVE_APP_STREAMS);
    let streaming: Vec<_> = session
        .catalog()
        .filter(|item| item.state == State::Streaming)
        .collect();
    assert_eq!(streaming.len(), MAX_LIVE_APP_STREAMS);
    assert!(streaming.iter().all(|item| item.stream_slot.is_some()));
    assert_eq!(
        session
            .catalog()
            .filter(|item| item.state == State::PausedBudget)
            .count(),
        9 - MAX_LIVE_APP_STREAMS
    );
}
