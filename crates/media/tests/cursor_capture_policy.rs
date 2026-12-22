//! Root-cause regression tests for cursor capture policy, runner confirmed hot switching,
//! coordinate normalization and SCK.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

#[path = "cursor_capture_policy/support.rs"]
mod support;

use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use nndesk_application::{AppError, ports::media::CursorInfo};
use nndesk_domain::CursorCaptureMode;
use nndesk_media::{
    CursorBoundaryFeed, CursorCaptureBoundary, CursorStateTracker, HostMediaConfig,
    capture::{
        cursor::{
            CursorVisibilityCheckInput, pointer_origin_to_hotspot,
            resolve_cursor_visibility_with_os_check,
        },
        sck_cursor_state::SckCursorConfigState,
    },
};
use nndesk_protocol::CursorShapeUpdate;

/// Builds a single-pixel shape, reused by the visibility and shape dedup tests.
fn shape(shape_id: u64, visible: bool) -> CursorShapeUpdate {
    CursorShapeUpdate {
        shape_id,
        visible,
        width: 1,
        height: 1,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![1, 2, 3, 255],
    }
}

#[test]
fn host_config_defaults_to_excluded_and_builder_preserves_requested_mode() {
    assert_eq!(
        HostMediaConfig::default().cursor_capture_mode,
        CursorCaptureMode::Excluded
    );
    assert_eq!(
        HostMediaConfig::default()
            .with_cursor_capture_mode(CursorCaptureMode::Separate)
            .cursor_capture_mode,
        CursorCaptureMode::Separate
    );
}

#[test]
fn visibility_transitions_are_independent_from_shape_deduplication() {
    let mut tracker = CursorStateTracker::new();
    let first = tracker
        .filter_delta(CursorInfo {
            x: 1,
            y: 1,
            visible: true,
            shape_update: Some(shape(42, true)),
        })
        .expect("initial shape");
    assert_eq!(first.shape_update.expect("shape").shape_id, 42);

    let moved = tracker
        .filter_delta(CursorInfo {
            x: 2,
            y: 2,
            visible: true,
            shape_update: Some(shape(42, true)),
        })
        .expect("movement");
    assert!(moved.shape_update.is_none(), "位置帧不得重复位图");

    let hidden = tracker
        .filter_delta(CursorInfo {
            x: 2,
            y: 2,
            visible: false,
            shape_update: None,
        })
        .expect("hide transition");
    let hidden_shape = hidden.shape_update.expect("cached hide shape");
    assert_eq!(hidden_shape.shape_id, 42);
    assert!(!hidden_shape.visible);

    let restored = tracker
        .filter_delta(CursorInfo {
            x: 2,
            y: 2,
            visible: true,
            shape_update: None,
        })
        .expect("restore transition");
    let restored_shape = restored.shape_update.expect("cached restore shape");
    assert_eq!(restored_shape.shape_id, 42);
    assert!(restored_shape.visible);
}

#[test]
fn dxgi_origin_becomes_hotspot_and_leaving_display_emits_hidden() {
    assert_eq!(pointer_origin_to_hotspot((100, 200), (3, 4)), (103, 204));
    assert_eq!(
        pointer_origin_to_hotspot((i32::MAX, -5), (1, -10)),
        (i32::MAX, -15)
    );

    let resolved = resolve_cursor_visibility_with_os_check(CursorVisibilityCheckInput {
        mouse_updated: false,
        dxgi_visible: true,
        dxgi_pos: (10, 10),
        os_cursor: Some((true, 2_000, 100)),
        display_origin: (0, 0),
        display_size: (1920, 1080),
        prev_visible: true,
        prev_pos: (10, 10),
    });
    assert_eq!(resolved, Some((false, (10, 10))));
}

#[test]
fn sck_source_never_hardcodes_cursor_and_confirms_epoch_flush() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let bridge = std::fs::read_to_string(root.join("src/capture/mac_sck_bridge.m"))
        .expect("read SCK bridge");
    assert!(!bridge.contains("cfg.showsCursor = YES"));
    assert!(bridge.contains("cfg.showsCursor = _showsCursor"));
    assert!(bridge.contains("nndesk_sck_set_shows_cursor"));
    assert!(bridge.contains("updateConfiguration:cfg completionHandler:"));
    assert!(bridge.contains("updateError"));
    assert!(bridge.contains("_cursorConfigEpoch"));
    assert!(bridge.contains("_cursorConfigRequestId"));
    assert!(bridge.contains("1500 * NSEC_PER_MSEC"));
    assert!(bridge.contains("dispatch_async(self->_sampleQueue"));
    assert!(!bridge.contains("dispatch_sync(_sampleQueue"));

    let rust = std::fs::read_to_string(root.join("src/capture/mac_sck.rs"))
        .expect("read SCK Rust capturer");
    assert!(rust.contains("nndesk_sck_set_shows_cursor"));
    assert!(rust.contains("CursorCaptureMode::Embedded"));
    assert!(rust.contains("map_sck_cursor_error"));
    assert!(rust.contains("cursor_config_indeterminate"));
    assert!(rust.contains("take_cursor_recovery_confirmation"));
    assert!(rust.contains("allocate_handle_generation"));
    assert!(rust.contains("on_handle_replaced"));
    assert!(rust.contains("sync_native_for_handle"));
    assert!(rust.contains("nndesk_sck_cursor_config_shows_cursor"));
    assert!(bridge.contains("_cursorConfigIndeterminate"));
    assert!(bridge.contains("nndesk_sck_recover_cursor"));
    assert!(bridge.contains("nndesk_sck_cursor_config_indeterminate"));
    assert!(bridge.contains("nndesk_sck_cursor_config_shows_cursor"));
    let ffi = std::fs::read_to_string(root.join("src/capture/mac_sck_ffi.rs"))
        .expect("read SCK FFI error mapping");
    assert!(ffi.contains("AppError::Timeout"));
    assert!(ffi.contains("AppError::InvalidState"));
    assert!(ffi.contains("SCK_CURSOR_CONFIG_INDETERMINATE"));
}

#[cfg(target_os = "linux")]
#[test]
fn wayland_portal_mode_fallback_is_truthful() {
    use nndesk_media::capture::linux_wayland::{
        CURSOR_MODE_EMBEDDED, CURSOR_MODE_HIDDEN, resolve_portal_cursor_mode,
    };

    let hidden = resolve_portal_cursor_mode(
        CursorCaptureMode::Excluded,
        CURSOR_MODE_HIDDEN | CURSOR_MODE_EMBEDDED,
    );
    assert_eq!(hidden.option, CURSOR_MODE_HIDDEN);
    assert_eq!(hidden.capture_mode, CursorCaptureMode::Excluded);

    let fallback = resolve_portal_cursor_mode(CursorCaptureMode::Excluded, CURSOR_MODE_EMBEDDED);
    assert_eq!(fallback.option, CURSOR_MODE_EMBEDDED);
    assert_eq!(fallback.capture_mode, CursorCaptureMode::Embedded);

    let separate = resolve_portal_cursor_mode(CursorCaptureMode::Separate, 0xFFFF);
    assert_eq!(separate.capture_mode, CursorCaptureMode::Embedded);
}

#[cfg(target_os = "linux")]
#[test]
fn xfixes_shape_propagates_actual_visibility_and_argb_channels() {
    use nndesk_media::capture::linux_x11::convert_xfixes_argb_to_shape;
    use x11rb::protocol::xfixes::GetCursorImageReply;

    let reply = GetCursorImageReply {
        width: 1,
        height: 1,
        cursor_image: vec![0x8011_2233],
        ..Default::default()
    };
    let converted = convert_xfixes_argb_to_shape(&reply, false).expect("XFixes shape");
    assert!(!converted.visible);
    assert_eq!(converted.rgba_pixels, vec![0x11, 0x22, 0x33, 0x80]);
}

#[test]
fn runner_mailbox_survives_legacy_backpressure_and_mode_changes_confirm_idr() {
    let (host, capturer, _) = support::spawn_runner(CursorCaptureMode::Separate, true, false);
    let mailbox = host.cursor_mailbox();
    let initial_boundary = host.cursor_capture_boundary_rx();
    assert_eq!(initial_boundary.borrow().revision, 0);
    assert_eq!(initial_boundary.borrow().first_runner_frame_seq, 1);
    assert_eq!(
        initial_boundary.borrow().capture_mode,
        CursorCaptureMode::Separate
    );
    assert!(support::wait_for_cursor_publications(&capturer, 8));
    let latest = mailbox.take_pending().expect("latest mailbox state");
    assert_eq!(latest.shape_id, 99, "legacy queue full must not drop shape");
    assert!(latest.shape.is_some());
    assert!(host.cursor_receiver().len() <= 1);

    support::set_fail_changes(&capturer, true);
    assert!(
        matches!(
            host.set_cursor_capture_mode(CursorCaptureMode::Excluded),
            Err(AppError::InvalidState(_))
        ),
        "backend failure category must survive the per-command reply channel"
    );
    assert_eq!(host.cursor_capture_mode(), CursorCaptureMode::Separate);
    support::set_fail_changes(&capturer, false);

    let mut boundary = host.cursor_capture_boundary_rx();
    support::drain_encoded(&host);
    assert_eq!(
        host.set_cursor_capture_mode(CursorCaptureMode::Excluded)
            .expect("exclude cursor"),
        CursorCaptureMode::Excluded
    );
    assert!(
        mailbox.snapshot().is_none(),
        "mode switch must flush old state"
    );
    let marker = support::release_frame(&capturer);
    let packet = support::wait_boundary_packet(&host, &mut boundary, 1);
    assert_eq!(packet.payload.first(), Some(&marker));
    assert!(
        packet
            .header
            .frame_flags()
            .expect("frame flags")
            .is_key_frame()
    );

    support::drain_encoded(&host);
    assert_eq!(
        host.set_cursor_capture_mode(CursorCaptureMode::Embedded)
            .expect("embed cursor"),
        CursorCaptureMode::Embedded
    );
    let marker = support::release_frame(&capturer);
    let packet = support::wait_boundary_packet(&host, &mut boundary, 2);
    assert_eq!(packet.payload.first(), Some(&marker));
    assert!(
        packet
            .header
            .frame_flags()
            .expect("frame flags")
            .is_key_frame()
    );
    support::shutdown(host);
}

#[test]
fn confirmed_display_switch_waits_for_real_frame_and_returns_actual_id() {
    let (host, capturer, _) = support::spawn_runner(CursorCaptureMode::Separate, true, false);
    assert!(support::wait_for_cursor_publications(&capturer, 2));
    support::set_display_fallback(&capturer, Some(8));

    thread::scope(|scope| {
        let request = scope.spawn(|| host.switch_display_confirmed(7));
        assert!(support::wait_for_display_selection(&capturer, 8));
        host.cursor_mailbox().publish(Default::default());
        thread::sleep(Duration::from_millis(20));
        assert!(
            !request.is_finished(),
            "select_display reply must not confirm the switch"
        );
        support::release_frame(&capturer);
        let actual = request
            .join()
            .expect("display request thread")
            .expect("confirmed display request");
        assert_eq!(
            actual, 8,
            "reply must use the real frame display, not requested 7"
        );
    });

    assert_eq!(host.active_display_id(), 8);
    assert!(
        host.cursor_mailbox().snapshot().is_none(),
        "real-frame confirmation must clear observations published while waiting"
    );
    support::shutdown(host);
}

#[test]
fn confirmed_display_switch_accepts_real_frame_when_enumeration_lags() {
    let (host, capturer, _) = support::spawn_runner(CursorCaptureMode::Excluded, false, false);
    support::set_display_enumeration_lag(&capturer, true);

    thread::scope(|scope| {
        let request = scope.spawn(|| host.switch_display_confirmed(100));
        assert!(support::wait_for_display_selection(&capturer, 100));
        support::release_frame(&capturer);
        let actual = request
            .join()
            .expect("display request thread")
            .expect("enumeration lag must not reject a real display frame");
        assert_eq!(actual, 100);
    });

    assert_eq!(host.active_display_id(), 100);
    support::shutdown(host);
}

#[test]
fn confirmed_display_switch_timeout_rolls_back_before_late_frame() {
    let (host, capturer, _) = support::spawn_runner(CursorCaptureMode::Excluded, false, false);
    let initial = host
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("initial display A frame");
    assert_eq!(initial.header.display_id, 0);

    thread::scope(|scope| {
        let request = scope
            .spawn(|| host.switch_display_confirmed_with_timeout(100, Duration::from_millis(80)));
        assert!(support::wait_for_display_selection(&capturer, 100));
        support::release_frame_with_delay(&capturer, Duration::from_millis(200));
        assert!(
            support::wait_for_delayed_frame_started(&capturer),
            "display B must already be inside its delayed capture window"
        );
        let result = request.join().expect("display request thread");
        assert!(
            matches!(result, Err(AppError::Timeout(_))),
            "late confirmation must time out: {result:?}"
        );
    });

    assert!(
        support::wait_for_display_selection(&capturer, 0),
        "media loop must restore display A after the late frame"
    );
    support::drain_encoded(&host);
    let marker = support::release_frame(&capturer);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "restored display A frame timeout");
        let packet = host
            .encoded_receiver()
            .recv_timeout(remaining)
            .expect("encoded frame after rollback");
        assert_ne!(
            packet.header.display_id, 100,
            "cancelled display B frame must never be encoded"
        );
        if packet.payload.first() == Some(&marker) {
            assert_eq!(packet.header.display_id, 0);
            break;
        }
    }

    assert_eq!(host.active_display_id(), 0);
    let selections = support::display_selections(&capturer);
    assert!(selections.contains(&100));
    assert_eq!(selections.last(), Some(&0));
    support::shutdown(host);
}

/// Pauses the old pipeline to establish a deterministic baseline, then verifies that after
/// migration only explicitly released real new frames can be encoded and publish boundaries.
fn assert_fresh_epoch_transition(
    initial: CursorCaptureMode,
    requested: CursorCaptureMode,
    fallback_separate: bool,
) {
    let (host, capturer, encoder) = support::spawn_runner(initial, false, fallback_separate);
    assert!(
        support::wait_encoder_calls(&encoder, 2),
        "initial real frame and its cached-still re-encode must both occur"
    );
    let markers = support::encoder_markers(&encoder);
    assert!(markers.len() >= 2 && markers.iter().all(|marker| *marker == 1));

    let mut boundary = host.cursor_capture_boundary_rx();
    host.set_budget_paused(true);
    thread::sleep(Duration::from_millis(80));
    support::drain_encoded(&host);
    let baseline_seq = host.next_frame_seq();
    assert_eq!(
        host.set_cursor_capture_mode(requested)
            .expect("confirmed runtime cursor transition"),
        CursorCaptureMode::Excluded
    );
    assert_eq!(
        boundary.borrow().revision,
        0,
        "command reply is not an encoded boundary"
    );

    host.set_budget_paused(false);
    support::assert_no_packet_at_or_after(&host, baseline_seq, Duration::from_millis(150));
    assert_eq!(boundary.borrow().revision, 0);
    assert_eq!(support::cursor_publications(&capturer), 0);

    let marker = support::release_frame(&capturer);
    let packet = support::wait_boundary_packet(&host, &mut boundary, 1);
    assert_eq!(packet.header.frame_seq, baseline_seq);
    assert_eq!(
        packet.payload.first(),
        Some(&marker),
        "old cached still was encoded"
    );
    assert!(
        packet
            .header
            .frame_flags()
            .expect("frame flags")
            .is_key_frame()
    );
    let published = *boundary.borrow();
    assert_eq!(published.revision, 1);
    assert_eq!(published.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(published.first_runner_frame_seq, packet.header.frame_seq);
    support::shutdown(host);
}

#[test]
fn cached_still_embedded_to_excluded_waits_for_fresh_epoch_frame() {
    assert_fresh_epoch_transition(
        CursorCaptureMode::Embedded,
        CursorCaptureMode::Excluded,
        false,
    );
}

#[test]
fn separate_backend_fallback_to_excluded_with_zero_cursor_waits_for_fresh_frame() {
    assert_fresh_epoch_transition(
        CursorCaptureMode::Excluded,
        CursorCaptureMode::Separate,
        true,
    );
}

fn test_boundary(revision: u64, mode: CursorCaptureMode, frame_seq: u64) -> CursorCaptureBoundary {
    CursorCaptureBoundary {
        revision,
        capture_mode: mode,
        first_runner_frame_seq: frame_seq,
    }
}

#[test]
fn runner_id_is_move_invariant_and_unique_across_runners() {
    let (first, _, _) = support::spawn_runner(CursorCaptureMode::Excluded, false, false);
    let (second, _, _) = support::spawn_runner(CursorCaptureMode::Excluded, false, false);
    let first_id = first.runner_id();
    assert_eq!(
        first.instance_id(),
        first_id,
        "legacy ID alias must stay compatible"
    );
    assert_ne!(first_id, second.runner_id());

    let slot = Mutex::new(Some(first));
    let moved_id = slot
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .expect("runner in slot")
        .runner_id();
    assert_eq!(
        moved_id, first_id,
        "moving into session storage changed runner ID"
    );

    let first = slot
        .into_inner()
        .unwrap_or_else(|p| p.into_inner())
        .expect("runner in slot");
    support::shutdown(first);
    support::shutdown(second);
}

#[test]
fn cursor_command_handle_clones_identity_state_and_mode_execution() {
    let (host, _capturer, _) = support::spawn_runner(CursorCaptureMode::Excluded, false, false);
    let handle = host.cursor_command_handle();
    let cloned = handle.clone();

    assert_eq!(handle.runner_id(), host.runner_id());
    assert_eq!(cloned.runner_id(), host.runner_id());
    assert_eq!(
        handle.applied_cursor_capture_state(),
        (0, CursorCaptureMode::Excluded)
    );

    // A clone moved to a separate thread must own every handle resource, and cannot borrow
    // `HostMediaRunner`.
    let confirmed =
        thread::spawn(move || cloned.set_cursor_capture_mode(CursorCaptureMode::Embedded))
            .join()
            .expect("cursor command handle thread")
            .expect("cursor mode confirmation");
    assert_eq!(confirmed, CursorCaptureMode::Embedded);
    assert_eq!(
        handle.applied_cursor_capture_state(),
        (1, CursorCaptureMode::Embedded)
    );
    assert_eq!(host.cursor_capture_mode(), CursorCaptureMode::Embedded);
    support::shutdown(host);
}

#[test]
fn boundary_feed_drains_fifo_synchronously_without_watch_or_waiter() {
    let initial = test_boundary(0, CursorCaptureMode::Excluded, 1);
    let (sender, feed) = CursorBoundaryFeed::new_pair(initial);
    let first = test_boundary(1, CursorCaptureMode::Embedded, 10);
    let second = test_boundary(2, CursorCaptureMode::Excluded, 11);
    let third = test_boundary(3, CursorCaptureMode::Embedded, 12);
    sender.send_boundary(first);
    sender.send_boundary(second);
    sender.send_boundary(third);

    assert_eq!(feed.drain_up_to(11), vec![first, second]);
    assert_eq!(feed.latest(), third);
    assert_eq!(feed.drain_up_to(12), vec![third]);
    assert!(feed.drain_up_to(u64::MAX).is_empty());

    let lower_but_later = test_boundary(4, CursorCaptureMode::Excluded, 9);
    let higher = test_boundary(5, CursorCaptureMode::Embedded, 13);
    sender.send_boundary(higher);
    sender.send_boundary(lower_but_later);
    assert_eq!(feed.drain_up_to(11), vec![lower_but_later]);
    assert_eq!(feed.latest(), lower_but_later);
    assert_eq!(feed.drain_up_to(u64::MAX), vec![higher]);
}

#[test]
fn boundary_feed_peek_drain_requeue_preserves_exact_fifo_order() {
    let initial = test_boundary(0, CursorCaptureMode::Excluded, 1);
    let (sender, feed) = CursorBoundaryFeed::new_pair(initial);
    let first = test_boundary(1, CursorCaptureMode::Embedded, 10);
    let second = test_boundary(2, CursorCaptureMode::Excluded, 11);
    let third = test_boundary(3, CursorCaptureMode::Embedded, 12);
    sender.send_boundary(first);
    sender.send_boundary(second);
    sender.send_boundary(third);

    assert_eq!(feed.peek_up_to(11), vec![first, second]);
    assert_eq!(
        feed.peek_up_to(11),
        vec![first, second],
        "peek must not consume boundaries"
    );
    let drained = feed.drain_up_to(11);
    assert_eq!(drained, vec![first, second]);
    assert_eq!(feed.peek_up_to(u64::MAX), vec![third]);

    feed.requeue_front(drained);
    assert_eq!(feed.peek_up_to(u64::MAX), vec![first, second, third]);
    assert_eq!(feed.latest(), third, "requeue is not a new publication");
    assert_eq!(feed.drain_up_to(10), vec![first]);
    feed.requeue_front(vec![first]);
    assert_eq!(
        feed.drain_up_to(u64::MAX),
        vec![first, second, third],
        "requeue_front must restore original FIFO order"
    );
}

#[tokio::test]
async fn boundary_feed_notified_wakes_for_publication() {
    let initial = test_boundary(0, CursorCaptureMode::Excluded, 1);
    let (sender, feed) = CursorBoundaryFeed::new_pair(initial);
    let earlier = test_boundary(1, CursorCaptureMode::Excluded, 3);
    sender.send_boundary(earlier);
    assert_eq!(feed.drain_up_to(3), vec![earlier]);
    let waiter_feed = feed.clone();
    let waiter = tokio::spawn(async move { waiter_feed.notified().await });
    tokio::task::yield_now().await;
    assert!(
        !waiter.is_finished(),
        "old publication permit must not satisfy next wait"
    );
    let published = test_boundary(2, CursorCaptureMode::Embedded, 4);
    sender.send_boundary(published);
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("boundary notification timeout")
        .expect("boundary waiter task");
    assert_eq!(feed.drain_up_to(4), vec![published]);
}

#[test]
fn rapid_a_b_a_reversal_skips_unemitted_b_and_publishes_only_fresh_r2() {
    let (host, capturer, _) = support::spawn_runner(CursorCaptureMode::Excluded, false, false);
    support::drain_encoded(&host);
    let feed = host.cursor_boundary_feed();
    assert_eq!(feed.latest().revision, 0);

    assert_eq!(
        host.set_cursor_capture_mode(CursorCaptureMode::Embedded)
            .expect("apply B"),
        CursorCaptureMode::Embedded
    );
    assert_eq!(
        host.applied_cursor_capture_state(),
        (1, CursorCaptureMode::Embedded)
    );
    assert_eq!(
        feed.latest().revision,
        0,
        "applied B is not a presented boundary"
    );

    assert_eq!(
        host.set_cursor_capture_mode(CursorCaptureMode::Excluded)
            .expect("reverse to A"),
        CursorCaptureMode::Excluded
    );
    assert_eq!(
        host.applied_cursor_capture_state(),
        (2, CursorCaptureMode::Excluded)
    );
    assert_eq!(
        feed.latest().revision,
        0,
        "unemitted B must not collapse into feed"
    );

    // Old frames may already be encoding before the command is confirmed; the baseline is set from
    // the sequence after R2 confirms, so old frames are not mistaken for new ones.
    support::drain_encoded(&host);
    let baseline_seq = host.next_frame_seq();
    support::assert_no_packet_at_or_after(&host, baseline_seq, Duration::from_millis(50));
    support::release_frame(&capturer);
    let packet = host
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("fresh post-R2 frame");
    assert_eq!(packet.header.frame_seq, baseline_seq);
    let boundaries = feed.drain_up_to(packet.header.frame_seq);
    assert_eq!(boundaries.len(), 1, "stale B boundary was published");
    assert_eq!(boundaries[0].revision, 2);
    assert_eq!(boundaries[0].capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(
        boundaries[0].first_runner_frame_seq, packet.header.frame_seq,
        "feed must be populated before video receive"
    );
    assert!(feed.drain_up_to(u64::MAX).is_empty());
    support::shutdown(host);
}

#[test]
fn sck_indeterminate_state_quarantines_until_fresh_epoch_recovery() {
    let mut state = SckCursorConfigState::new(CursorCaptureMode::Excluded);
    assert!(state.should_short_circuit(CursorCaptureMode::Excluded));
    state.mark_indeterminate();
    assert!(state.is_indeterminate());
    assert!(!state.should_accept_sample());
    assert!(
        !state.should_short_circuit(CursorCaptureMode::Excluded),
        "indeterminate mode must never no-op"
    );

    assert!(
        !state.sync_native(CursorCaptureMode::Excluded, false, 1),
        "recovery without an epoch advance must not clear quarantine"
    );
    assert!(state.is_indeterminate());
    assert!(state.sync_native(CursorCaptureMode::Excluded, false, 2));
    assert!(!state.is_indeterminate());
    assert!(state.should_accept_sample());
    assert!(state.take_recovery_confirmation());
    assert!(!state.take_recovery_confirmation());
    assert_eq!(state.epoch(), 2);
}

#[test]
fn sck_handle_replacement_restarts_epoch_scope_and_signals_media_epoch() {
    let mut state = SckCursorConfigState::new(CursorCaptureMode::Excluded);
    assert_eq!(state.handle_generation(), 1);
    assert_eq!(state.allocate_handle_generation(), 1);
    assert!(state.on_handle_replaced(1, 1, CursorCaptureMode::Excluded));
    assert!(
        !state.take_recovery_confirmation(),
        "initial handle must not manufacture a runtime transition"
    );
    state.sync_native(CursorCaptureMode::Excluded, false, 2);
    state.sync_native(CursorCaptureMode::Excluded, false, 3);
    assert_eq!(state.epoch(), 3);
    state.mark_indeterminate();

    for stale_epoch in [1, 3] {
        assert!(
            !state.sync_native_for_handle(1, CursorCaptureMode::Excluded, false, stale_epoch,),
            "same-handle epoch {stale_epoch} must not clear quarantine at epoch 3"
        );
        assert!(state.is_indeterminate());
        assert!(!state.should_accept_sample());
        assert!(!state.take_recovery_confirmation());
    }

    assert_eq!(state.allocate_handle_generation(), 2);
    assert!(
        state.on_handle_replaced(2, 1, CursorCaptureMode::Excluded),
        "a confirmed replacement handle must signal a fresh media epoch"
    );
    assert_eq!(state.handle_generation(), 2);
    assert_eq!(state.epoch(), 1);
    assert_eq!(state.committed_mode(), CursorCaptureMode::Excluded);
    assert!(!state.is_indeterminate());
    assert!(state.should_accept_sample());
    assert!(
        state.take_recovery_confirmation(),
        "replacement confirmation must reach the media runner exactly once"
    );
    assert!(!state.take_recovery_confirmation());

    state.mark_indeterminate();
    assert!(!state.sync_native_for_handle(2, CursorCaptureMode::Excluded, false, 1));
    assert!(!state.sync_native_for_handle(1, CursorCaptureMode::Excluded, false, 2));
    assert!(state.is_indeterminate());
    assert!(state.sync_native_for_handle(2, CursorCaptureMode::Excluded, false, 2));
    assert!(!state.is_indeterminate());
    assert!(state.should_accept_sample());
}

#[test]
fn rapid_mode_commands_with_slow_first_completion_do_not_cross_acknowledge() {
    let (host, capturer, _) = support::spawn_runner(CursorCaptureMode::Embedded, false, false);
    let host = Arc::new(host);
    let mut second_mode = CursorCaptureMode::Separate;

    for _ in 0..6 {
        support::block_next_mode_change(&capturer);
        let first_host = Arc::clone(&host);
        let first =
            thread::spawn(move || first_host.set_cursor_capture_mode(CursorCaptureMode::Excluded));
        assert!(support::wait_mode_change_entered(&capturer));

        let second_host = Arc::clone(&host);
        let second = thread::spawn(move || second_host.set_cursor_capture_mode(second_mode));
        thread::sleep(Duration::from_millis(50));
        support::release_mode_change(&capturer);

        assert_eq!(
            first
                .join()
                .expect("first command thread")
                .expect("first command"),
            CursorCaptureMode::Excluded
        );
        assert_eq!(
            second
                .join()
                .expect("second command thread")
                .expect("second command"),
            second_mode
        );
        assert_eq!(host.cursor_capture_mode(), second_mode);
        second_mode = if second_mode == CursorCaptureMode::Separate {
            CursorCaptureMode::Embedded
        } else {
            CursorCaptureMode::Separate
        };
    }

    let mut host = Arc::try_unwrap(host).unwrap_or_else(|_| panic!("runner still shared"));
    host.shutdown(nndesk_application::ShutdownDeadline::from_timeout(
        Duration::from_secs(2),
    ))
    .expect("clean rapid-command runner shutdown");
}
