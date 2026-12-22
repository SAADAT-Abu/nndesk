//! Cursor negotiation and coordinator regression tests: covers the modern/legacy dual paths, frame
//! gating and rebind isolation.
//!
//! @author kongweiguang

#[path = "support/mod.rs"]
mod support;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::ports::{
    media::{
        CaptureOutcome, CursorObservation, DisplayInfo, InputInjector, ScreenCapturer,
        normalize_cursor_coord,
    },
    transport::{PeerAddress, TransportEndpoint},
};
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, CommittedCursorPresentation,
    ConfirmedCursorPresentationIdentity, ControlMessage, CursorBackendCapabilities,
    CursorCaptureMode, CursorFallbackReason, CursorMode, CursorOverlayPlacement,
    CursorPresentation, DefaultHostAuthVerifier, DisplayDescriptor, HostCursorCoordinator,
    HostSessionConfig, HostSessionOrchestrator, HostSessionRecord, ShutdownDeadline,
    ViewerConnectRequest, ViewerCursorCoordinator, ViewerDecisionContext,
    ViewerSessionOrchestrator,
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, DeviceOs, EndpointIdentity,
    StreamProfile, VideoCodecKind,
};
use nndesk_protocol::{
    CursorBitmap, CursorPresentationUpdate, CursorShapeUpdate, CursorStateUpdate,
    CursorStreamScope, ReliableInputEvent,
};
use support::MemoryEndpoint;

type SharedControlLog = Arc<Mutex<Vec<ControlMessage>>>;
type ProfileSession = (
    Arc<HostSessionOrchestrator>,
    HostSessionRecord,
    ViewerSessionOrchestrator,
    SharedControlLog,
);

/// Side-effect-free input port used by the profile rollback tests.
#[derive(Default)]
struct NoopInjector;

impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_move(&mut self, _display_id: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// Builds a valid endpoint identity for the profile rollback tests.
fn endpoint_id(tag: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_cursor_{tag}_0123456789")).expect("valid endpoint")
}

/// Counts `UpdateProfile` messages in the in-memory transport, to prove reconcile produces no wire
/// messages.
fn profile_update_count(log: &SharedControlLog) -> usize {
    log.lock()
        .expect("control log mutex poisoned")
        .iter()
        .filter(|message| matches!(message, ControlMessage::UpdateProfile(_)))
        .count()
}

/// Builds a test display Scope.
fn scope(generation: u64) -> CursorStreamScope {
    CursorStreamScope::Display {
        display_id: 0,
        binding_generation: generation,
    }
}

/// Builds a two-pixel test bitmap with a marker byte, to tell shapes of different epochs apart.
fn marked_bitmap(marker: u8) -> CursorBitmap {
    CursorBitmap {
        width: 2,
        height: 1,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![marker; 8],
    }
}

/// Builds the default test bitmap.
fn bitmap() -> CursorBitmap {
    marked_bitmap(255)
}

/// Builds a full cursor observation; the shape may be omitted to test the incremental path.
fn observation(shape_id: u64, visible: bool, x: u16, with_shape: bool) -> CursorObservation {
    CursorObservation {
        x_norm: x,
        y_norm: 200,
        visible,
        shape_id,
        shape: with_shape.then(|| Arc::new(bitmap())),
        capture_mode: None,
    }
}

/// Builds a viewer presentation migration.
fn presentation(
    epoch: u64,
    frame: u64,
    capture: CursorCaptureMode,
    effective: CursorPresentation,
) -> CursorPresentationUpdate {
    CursorPresentationUpdate {
        stream: scope(1),
        epoch,
        requested_mode: CursorMode::RemoteRendered,
        capture_mode: capture,
        effective_mode: effective,
        effective_from_frame_seq: frame,
        fallback_reason: None,
    }
}

/// Builds a modern cursor state.
fn state(epoch: u64, sequence: u64, visible: bool, with_shape: bool) -> CursorStateUpdate {
    CursorStateUpdate {
        stream: scope(1),
        epoch,
        sequence,
        visible,
        x_norm: 1234,
        y_norm: 5678,
        shape_id: 77,
        shape: with_shape.then(bitmap),
    }
}

/// Builds a state with its own coordinates, shape ID and pixel marker, for out-of-order epoch
/// regressions.
fn marked_state(
    epoch: u64,
    sequence: u64,
    visible: bool,
    position: (u16, u16),
    shape_id: u64,
    marker: u8,
) -> CursorStateUpdate {
    CursorStateUpdate {
        stream: scope(1),
        epoch,
        sequence,
        visible,
        x_norm: position.0,
        y_norm: position.1,
        shape_id,
        shape: Some(marked_bitmap(marker)),
    }
}

/// Builds a viewer local context that has entered the canvas.
fn active_context(mode: CursorMode) -> ViewerDecisionContext {
    ViewerDecisionContext {
        is_streaming: true,
        window_active: true,
        pointer_in_video: true,
        requested_mode: mode,
        native_hide_supported: true,
        ..ViewerDecisionContext::default()
    }
}

/// Builds a host coordinator with the given actual capture mode committed.
fn host_for_capture(capture: CursorCaptureMode, peer_modern: bool) -> HostCursorCoordinator {
    let mut host = HostCursorCoordinator::new(
        scope(1),
        CursorMode::DesktopLocal,
        CursorBackendCapabilities::for_backend_label("DXGI"),
        false,
    );
    host.set_peer_supports_cursor_presentation(peer_modern);
    let _ = host.commit_capture_mode(CursorMode::RemoteRendered, capture, 100, false);
    host
}

/// Coordinate normalization must match the existing reverse input mapping and clamp all bounds.
#[test]
fn normalized_coordinate_clamps_and_roundtrips_pixel_extremes() {
    assert_eq!(normalize_cursor_coord(-1, 1920), 0);
    assert_eq!(normalize_cursor_coord(0, 1920), 0);
    assert_eq!(normalize_cursor_coord(1919, 1920), u16::MAX);
    assert_eq!(normalize_cursor_coord(5000, 1920), u16::MAX);
    assert_eq!(normalize_cursor_coord(100, 0), 0);
    assert_eq!(normalize_cursor_coord(100, 1), 0);
    assert_eq!(normalize_cursor_coord(1, 3), 32768);
    assert_eq!(normalize_cursor_coord(i32::MAX, u32::MAX), 32768);
    assert_eq!(normalize_cursor_coord(i32::MAX, i32::MAX as u32), u16::MAX);
}

/// Old `ScreenCapturer` implementations need no new methods; default capabilities stay conservative
/// and still compile.
#[test]
fn legacy_capturer_defaults_remain_backward_compatible() {
    struct LegacyCapturer;
    impl ScreenCapturer for LegacyCapturer {
        fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
            Ok(Vec::new())
        }

        fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
            Ok(())
        }

        fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
            Ok(CaptureOutcome::Unchanged)
        }
    }

    let mut capturer = LegacyCapturer;
    assert_eq!(capturer.cursor_capture_mode(), CursorCaptureMode::Excluded);
    assert_eq!(
        capturer
            .set_cursor_capture_mode(CursorCaptureMode::Separate)
            .expect("legacy default is infallible"),
        CursorCaptureMode::Excluded
    );
}

/// The host modern path dedupes by position/visibility/shape, and visibility and cached shapes
/// still recover when falling back to a legacy peer.
#[test]
fn host_coordinator_negotiates_and_downgrades_without_losing_visibility() {
    let caps = CursorBackendCapabilities::for_backend_label("DXGI");
    let mut host = HostCursorCoordinator::new(scope(1), CursorMode::DesktopLocal, caps, false);
    let plan = host.plan_capture_mode(CursorMode::DesktopLocal, false);
    assert_eq!(plan.capture_mode, CursorCaptureMode::Separate);
    assert_eq!(plan.presentation, CursorPresentation::LocalOverlay);

    host.set_peer_supports_cursor_presentation(true);
    let update = host
        .commit_capture_mode(
            CursorMode::RemoteRendered,
            CursorCaptureMode::Separate,
            100,
            false,
        )
        .expect("modern peer receives presentation");
    assert_eq!(update.epoch, 1);
    assert_eq!(update.effective_from_frame_seq, 100);
    assert_eq!(update.effective_mode, CursorPresentation::RemoteOverlay);
    assert_eq!(
        update.fallback_reason,
        Some(CursorFallbackReason::BackendSeparateOnly)
    );

    let first = observation(77, true, 100, true);
    let (modern, legacy) = host.build_state_update(&first, false);
    let modern = modern.expect("first modern snapshot");
    assert!(legacy.is_none());
    assert_eq!((modern.epoch, modern.sequence), (1, 1));
    assert!(modern.shape.is_some());
    assert!(host.build_state_update(&first, false).0.is_none());

    let moved = observation(77, true, 101, false);
    let (modern, _) = host.build_state_update(&moved, false);
    let modern = modern.expect("position delta");
    assert_eq!(modern.sequence, 2);
    assert!(modern.shape.is_none());
    assert!(
        host.build_state_update(&moved, true)
            .0
            .is_some_and(|snapshot| snapshot.sequence == 3)
    );

    host.set_peer_supports_cursor_presentation(false);
    let (modern, legacy) = host.build_state_update(&moved, false);
    assert!(modern.is_none());
    let legacy = legacy.expect("legacy shape is replayed after capability change");
    assert!(legacy.visible && legacy.width == 2 && legacy.rgba_pixels.len() == 8);

    let hidden = observation(77, false, 101, false);
    let legacy = host
        .build_state_update(&hidden, false)
        .1
        .expect("legacy hide");
    assert!(!legacy.visible);
    assert_eq!((legacy.width, legacy.height), (0, 0));
    assert!(legacy.rgba_pixels.is_empty());

    let visible = host
        .build_state_update(&moved, false)
        .1
        .expect("legacy visible shape replay");
    assert!(visible.visible && visible.width == 2);
}

/// The viewer caches future state before the given video frame without rendering it, confirming and
/// outputting the remote overlay only when due.
#[test]
fn viewer_commits_presentation_and_state_on_the_same_epoch() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.set_peer_capabilities(true, None);
    assert!(viewer.on_presentation_update(
        presentation(
            2,
            100,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        50,
    ));
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Excluded
    );
    assert!(viewer.on_cursor_state(state(2, 1, true, true)));
    assert_eq!(viewer.remote_visibility(0), None);
    assert!(viewer.current_shape(0).is_none());

    assert!(!viewer.on_frame_presented(0, 99));
    assert!(viewer.on_frame_presented(0, 100));
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Separate
    );
    assert_eq!(
        viewer.confirmed_presentation(0),
        CursorPresentation::RemoteOverlay
    );
    assert_eq!(viewer.remote_visibility(0), Some(true));
    assert_eq!(viewer.remote_position_norm(0), Some((1234, 5678)));
    assert!(viewer.current_shape(0).is_some());

    let decision = viewer.decide(0, active_context(CursorMode::RemoteRendered));
    assert_eq!(decision.presentation, CursorPresentation::RemoteOverlay);
    assert_eq!(
        decision.overlay,
        Some(CursorOverlayPlacement::RemoteNormalized {
            x_norm: 1234,
            y_norm: 5678,
        })
    );

    assert!(!viewer.on_cursor_state(state(2, 1, true, true)));
    assert!(!viewer.on_cursor_state(state(1, 9, true, true)));
    assert!(viewer.on_cursor_state(state(2, 2, false, false)));
    let hidden = viewer.decide(0, active_context(CursorMode::RemoteRendered));
    assert_eq!(hidden.presentation, CursorPresentation::Hidden);
    assert_eq!(hidden.overlay, None);

    assert!(viewer.on_cursor_state(state(2, 3, true, false)));
    let failed = viewer.decide(
        0,
        ViewerDecisionContext {
            native_hide_failed: true,
            ..active_context(CursorMode::RemoteRendered)
        },
    );
    assert_eq!(failed.presentation, CursorPresentation::NativeLocal);
    assert!(!failed.hide_native);
    assert_eq!(failed.overlay, None);

    let local_ui = viewer.decide(
        0,
        ViewerDecisionContext {
            pointer_over_local_ui: true,
            ..active_context(CursorMode::RemoteRendered)
        },
    );
    assert_eq!(local_ui.presentation, CursorPresentation::NativeLocal);
    assert!(!local_ui.hide_native);
}

/// With several migrations due on the same frame only the highest epoch is committed, and later
/// higher epochs stay pending for later frames.
#[test]
fn frame_gate_commits_highest_eligible_epoch_only() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.set_peer_capabilities(true, None);
    for update in [
        presentation(
            5,
            100,
            CursorCaptureMode::Embedded,
            CursorPresentation::EmbeddedVideo,
        ),
        presentation(
            7,
            200,
            CursorCaptureMode::Excluded,
            CursorPresentation::NativeLocal,
        ),
        presentation(
            6,
            100,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
    ] {
        assert!(viewer.on_presentation_update(update, 0));
    }
    assert!(viewer.on_frame_presented(0, 100));
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Separate
    );
    assert!(!viewer.on_frame_presented(0, 199));
    assert!(viewer.on_frame_presented(0, 200));
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Excluded
    );
}

/// Legacy peers infer the capture mode from the backend label; modern capability switches and
/// reconnects clear all old caches.
#[test]
fn legacy_backend_inference_and_connection_reset_prevent_ghost_state() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.set_peer_capabilities(false, Some("SCK"));
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Embedded
    );
    let legacy = CursorShapeUpdate {
        shape_id: 77,
        visible: true,
        width: 2,
        height: 1,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![255; 8],
    };
    assert!(viewer.on_legacy_cursor_shape(0, legacy.clone()));
    assert!(viewer.current_shape(0).is_some());
    assert_eq!(
        viewer
            .decide(0, active_context(CursorMode::DesktopLocal))
            .presentation,
        CursorPresentation::EmbeddedVideo
    );

    viewer.set_peer_capabilities(false, Some("DXGI"));
    assert!(viewer.current_shape(0).is_none());
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Separate
    );
    assert!(viewer.on_legacy_cursor_shape(0, legacy.clone()));
    assert_eq!(
        viewer
            .decide(0, active_context(CursorMode::DesktopLocal))
            .presentation,
        CursorPresentation::LocalOverlay
    );

    viewer.set_peer_capabilities(true, Some("DXGI"));
    assert!(!viewer.on_legacy_cursor_shape(0, legacy));
    assert!(viewer.current_shape(0).is_none());
    viewer.reset_for_connection(42);
    assert_eq!(viewer.connection_generation(), 42);
    assert_eq!(viewer.remote_visibility(0), None);
    assert_eq!(viewer.remote_position_norm(0), None);
    viewer.clear_display(0);
}

/// A lower binding generation and a different Scope at the same generation are both refused, while
/// a rebind at a higher generation starts again from a blank epoch.
#[test]
fn stream_binding_generation_rejects_stale_and_cross_scope_updates() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.set_peer_capabilities(true, None);
    assert!(viewer.on_presentation_update(
        presentation(
            5,
            0,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        0,
    ));

    let mut stale = presentation(
        9,
        0,
        CursorCaptureMode::Embedded,
        CursorPresentation::EmbeddedVideo,
    );
    stale.stream = scope(0);
    assert!(!viewer.on_presentation_update(stale, 0));

    let mut cross_scope = presentation(
        9,
        0,
        CursorCaptureMode::Embedded,
        CursorPresentation::EmbeddedVideo,
    );
    cross_scope.stream = CursorStreamScope::AppWindow {
        window_id: 99,
        stream_slot: 0,
        generation: 1,
    };
    assert!(!viewer.on_presentation_update(cross_scope, 0));

    let mut rebound = presentation(
        1,
        0,
        CursorCaptureMode::Excluded,
        CursorPresentation::NativeLocal,
    );
    rebound.stream = CursorStreamScope::AppWindow {
        window_id: 99,
        stream_slot: 0,
        generation: 2,
    };
    assert!(viewer.on_presentation_update(rebound, 0));
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Excluded
    );
}

/// An early future epoch must not overwrite the current picture; later updates of the current epoch
/// stay effective, and promotion is atomic only at the frame boundary.
#[test]
fn future_epoch_state_is_buffered_until_atomic_promotion() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.set_peer_capabilities(true, None);
    assert!(viewer.on_presentation_update(
        presentation(
            5,
            0,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        0,
    ));
    assert!(viewer.on_cursor_state(marked_state(5, 1, true, (100, 100), 50, 10,)));
    assert!(viewer.on_presentation_update(
        presentation(
            6,
            100,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        0,
    ));
    assert!(viewer.on_cursor_state(marked_state(6, 1, true, (600, 600), 60, 60,)));

    // Epoch 6 is cached, but epoch 5's I-beam and later updates must keep the current rendering
    // state.
    assert_eq!(viewer.remote_position_norm(0), Some((100, 100)));
    assert_eq!(
        viewer.current_shape(0).expect("epoch 5 shape").rgba_pixels[0],
        10
    );
    assert!(viewer.on_cursor_state(marked_state(5, 2, true, (150, 150), 51, 11,)));
    assert_eq!(viewer.remote_position_norm(0), Some((150, 150)));
    assert_eq!(
        viewer
            .current_shape(0)
            .expect("updated epoch 5 shape")
            .rgba_pixels[0],
        11
    );
    assert!(!viewer.on_frame_presented(0, 99));
    assert_eq!(viewer.remote_position_norm(0), Some((150, 150)));

    assert!(viewer.on_frame_presented(0, 100));
    assert_eq!(viewer.remote_position_norm(0), Some((600, 600)));
    assert_eq!(viewer.remote_visibility(0), Some(true));
    assert_eq!(
        viewer.current_shape(0).expect("epoch 6 shape").rgba_pixels[0],
        60
    );
    assert!(!viewer.on_cursor_state(marked_state(5, 3, true, (999, 999), 99, 99,)));

    // Immediate presentation and on_frame_presented share the same atomic promotion path.
    assert!(viewer.on_cursor_state(marked_state(7, 1, true, (700, 700), 70, 70,)));
    assert!(viewer.on_presentation_update(
        presentation(
            7,
            0,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        0,
    ));
    assert_eq!(viewer.remote_position_norm(0), Some((700, 700)));
    assert_eq!(
        viewer.current_shape(0).expect("epoch 7 shape").rgba_pixels[0],
        70
    );
}

/// A reconnect clears not only display state but also the old connection's capability bits and
/// backend label, waiting for a brand-new handshake.
#[test]
fn reconnect_clears_peer_capabilities_and_legacy_backend_label() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.set_peer_capabilities(true, Some("DXGI"));
    viewer.reset_for_connection(42);
    assert_eq!(viewer.connection_generation(), 42);
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Excluded
    );

    // A leftover old modern flag would refuse legacy messages; a leftover old DXGI label would
    // wrongly infer Separate.
    assert!(viewer.on_legacy_cursor_shape(
        0,
        CursorShapeUpdate {
            shape_id: 1,
            visible: true,
            width: 2,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_pixels: vec![255; 8],
        },
    ));
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Excluded
    );
}

/// Embedded/Excluded have no reliable separate metadata, so both modern and legacy publishing paths
/// must be fully suppressed.
#[test]
fn non_separate_capture_suppresses_all_cursor_publication() {
    for peer_modern in [false, true] {
        for capture in [CursorCaptureMode::Embedded, CursorCaptureMode::Excluded] {
            let mut host = host_for_capture(capture, peer_modern);
            let obs = observation(77, false, 100, true);
            assert!(host.prepare_state_update(&obs, true).is_none());
            let (modern, legacy) = host.build_state_update(&obs, true);
            assert!(modern.is_none());
            assert!(legacy.is_none());
        }
    }
}

/// prepare is repeatable and does not advance the sequence; only a successful receipt commits the
/// cursor, and an expired receipt cannot pollute a new epoch.
#[test]
fn prepared_state_update_commits_only_after_outbound_ack() {
    let mut host = host_for_capture(CursorCaptureMode::Separate, true);
    let first = observation(77, true, 100, true);
    let abandoned = host
        .prepare_state_update(&first, false)
        .expect("first prepared update");
    assert_eq!(abandoned.modern().expect("modern update").sequence, 1);
    let repeated = host
        .prepare_state_update(&first, false)
        .expect("non-destructive repeated prepare");
    assert_eq!(repeated.modern().expect("modern update").sequence, 1);
    drop((abandoned, repeated)); // 模拟出站入队失败：故意不提交回执。

    let mut acknowledged = host
        .prepare_state_update(&first, false)
        .expect("retry must reuse sequence");
    assert_eq!(
        acknowledged.modern().expect("modern update").sequence,
        1,
        "失败重试不得消耗 sequence"
    );
    let (modern, legacy) = acknowledged.take_messages();
    assert_eq!(modern.expect("modern message").sequence, 1);
    assert!(legacy.is_none());
    assert!(host.commit_state_update(&acknowledged));
    assert!(host.prepare_state_update(&first, false).is_none());

    let moved = observation(77, true, 101, false);
    let stale = host
        .prepare_state_update(&moved, false)
        .expect("next prepared update");
    assert_eq!(stale.modern().expect("modern update").sequence, 2);
    let _ = host.commit_capture_mode(
        CursorMode::RemoteRendered,
        CursorCaptureMode::Separate,
        200,
        false,
    );
    assert!(!host.commit_state_update(&stale));
    let current = host
        .prepare_state_update(&moved, false)
        .expect("new epoch update");
    let modern = current.modern().expect("modern update");
    assert_eq!(modern.epoch, 2);
    assert_eq!(modern.sequence, 2, "过期回执不得推进全局序列");
}

/// When several prepares of the same epoch are confirmed out of order, an older receipt must not
/// roll back the newer committed state.
#[test]
fn out_of_order_receipts_cannot_regress_last_sent_state() {
    let mut host = host_for_capture(CursorCaptureMode::Separate, true);
    let older_obs = observation(77, true, 100, true);
    let newer_obs = observation(77, true, 200, true);
    let older = host
        .prepare_state_update(&older_obs, false)
        .expect("older prepared update");
    let newer = host
        .prepare_state_update(&newer_obs, false)
        .expect("newer prepared update");
    assert_eq!(older.modern().expect("older modern").sequence, 1);
    assert_eq!(newer.modern().expect("newer modern").sequence, 1);

    assert!(host.commit_state_update(&newer));
    assert!(host.commit_state_update(&newer), "相同回执重复确认应幂等");
    assert!(!host.commit_state_update(&older));
    let next = host
        .prepare_state_update(&older_obs, false)
        .expect("older position is a new delta after newer ack");
    let modern = next.modern().expect("next modern update");
    assert_eq!(modern.sequence, 2);
    assert_eq!(modern.x_norm, 100);
}

/// The legacy two-phase publish likewise stays retryable before a successful receipt and dedupes
/// only after success.
#[test]
fn prepared_legacy_update_waits_for_outbound_ack() {
    let mut host = host_for_capture(CursorCaptureMode::Separate, false);
    let obs = observation(77, true, 100, true);
    let abandoned = host
        .prepare_state_update(&obs, false)
        .expect("legacy prepared update");
    assert!(abandoned.legacy().expect("legacy update").visible);
    drop(abandoned);

    let mut retry = host
        .prepare_state_update(&obs, false)
        .expect("legacy retry");
    let (modern, legacy) = retry.take_messages();
    assert!(modern.is_none());
    assert!(legacy.expect("legacy message").visible);
    assert!(host.commit_state_update(&retry));
    assert!(host.prepare_state_update(&obs, false).is_none());
}

/// A confirmed Hidden/RemoteOverlay takes priority over the optimistic requested_mode, while
/// view-only keeps the native navigation pointer.
#[test]
fn confirmed_presentation_overrides_optimistic_requested_mode() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.set_peer_capabilities(true, None);
    assert!(viewer.on_presentation_update(
        presentation(
            1,
            0,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        0,
    ));
    assert!(viewer.on_cursor_state(marked_state(1, 1, true, (100, 200), 11, 11,)));
    let remote = viewer.decide(0, active_context(CursorMode::DesktopLocal));
    assert_eq!(remote.presentation, CursorPresentation::RemoteOverlay);
    assert!(remote.hide_native);
    assert_eq!(
        remote.overlay,
        Some(CursorOverlayPlacement::RemoteNormalized {
            x_norm: 100,
            y_norm: 200,
        })
    );

    assert!(viewer.on_presentation_update(
        presentation(
            2,
            0,
            CursorCaptureMode::Separate,
            CursorPresentation::Hidden,
        ),
        0,
    ));
    assert!(viewer.on_cursor_state(marked_state(2, 1, true, (300, 400), 22, 22,)));
    let hidden = viewer.decide(0, active_context(CursorMode::RemoteRendered));
    assert_eq!(hidden.presentation, CursorPresentation::Hidden);
    assert!(hidden.hide_native);
    assert_eq!(hidden.overlay, None);
    let local_ui = viewer.decide(
        0,
        ViewerDecisionContext {
            pointer_over_local_ui: true,
            ..active_context(CursorMode::RemoteRendered)
        },
    );
    assert_eq!(local_ui.presentation, CursorPresentation::NativeLocal);
    assert!(!local_ui.hide_native);

    assert!(viewer.on_presentation_update(
        presentation(
            3,
            0,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        0,
    ));
    assert!(viewer.on_cursor_state(marked_state(3, 1, true, (500, 600), 33, 33,)));
    let observation = viewer.decide(
        0,
        ViewerDecisionContext {
            view_only: true,
            pointer_in_video: false,
            native_hide_failed: true,
            ..active_context(CursorMode::DesktopLocal)
        },
    );
    assert_eq!(observation.presentation, CursorPresentation::RemoteOverlay);
    assert!(!observation.hide_native);
    assert_eq!(
        observation.overlay,
        Some(CursorOverlayPlacement::RemoteNormalized {
            x_norm: 500,
            y_norm: 600,
        })
    );
}

/// Sets up a profile test session with the default cursor mode through a real in-memory handshake.
async fn establish_profile_session(tag: &str) -> ProfileSession {
    establish_profile_session_with_cursor(tag, CursorMode::DesktopLocal).await
}

/// Sets up a session with the given cursor mode through a real in-memory handshake, returning the
/// viewer and the outbound control log.
async fn establish_profile_session_with_cursor(
    tag: &str,
    cursor_mode: CursorMode,
) -> ProfileSession {
    let mut initial_profile = StreamProfile::balanced();
    initial_profile.cursor_mode = cursor_mode;
    establish_profile_session_with_profile(tag, initial_profile).await
}

/// Sets up a session with an explicit initial profile through a real in-memory handshake, for codec
/// candidate isolation tests.
async fn establish_profile_session_with_profile(
    tag: &str,
    initial_profile: StreamProfile,
) -> ProfileSession {
    let viewer_id = endpoint_id(&format!("{tag}-viewer"));
    let host_id = endpoint_id(&format!("{tag}-host"));
    let (viewer_endpoint, host_endpoint) = MemoryEndpoint::pair(viewer_id, host_id.clone());
    let control_log = Arc::clone(&viewer_endpoint.sent_control_messages);
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "cursor-profile-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::baseline(),
                displays: vec![DisplayDescriptor::default()],
                default_profile: initial_profile.clone(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host orchestrator"),
    );
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], Utc::now(), 600, false)
        .expect("rotate pin");
    let host_clone = Arc::clone(&host);
    let host_task = tokio::spawn(async move {
        let incoming = host_endpoint.accept().await.expect("accept incoming");
        host_clone
            .handle_incoming_peer(
                incoming,
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
    });
    let viewer = ViewerSessionOrchestrator::new(
        viewer_endpoint,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        initial_profile.clone(),
    )
    .expect("viewer orchestrator");
    let _ = viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: initial_profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "cursor-profile-test".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await;
    let record = host_task
        .await
        .expect("join host handshake")
        .expect("host handshake");
    (host, record, viewer, control_log)
}

/// Profile rollback only takes effect while current_profile still points at the failed config, and
/// restores subscriptions and negotiation together.
#[tokio::test]
async fn profile_rollback_is_conditional_and_restores_subscription() {
    let (host, record, _, _) = establish_profile_session("profile").await;
    let session_id = record.session_id;
    let active_display_id = record.active_display_id;
    let original_codec = record.negotiated.selected_codec;
    let restore: StreamProfile = record.current_profile.clone();
    let mut failed = restore.clone();
    failed.preferred_codec = VideoCodecKind::H264;
    failed.cursor_mode = CursorMode::RemoteRendered;
    let mut injector = NoopInjector;
    host.handle_control_message(
        session_id,
        &ControlMessage::UpdateProfile(failed.clone()),
        &mut injector,
    )
    .expect("apply failed profile");

    assert!(host.rollback_profile_if_unchanged(session_id, &failed, restore.clone()));
    let rolled_back = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("rolled back session");
    assert_eq!(rolled_back.current_profile, restore);
    assert_eq!(
        rolled_back.subscribed_displays.get(&active_display_id),
        Some(&restore)
    );
    assert_eq!(rolled_back.negotiated.selected_codec, original_codec);

    let mut newer = failed.clone();
    newer.cursor_mode = CursorMode::Smart;
    host.handle_control_message(
        session_id,
        &ControlMessage::UpdateProfile(newer.clone()),
        &mut injector,
    )
    .expect("apply newer profile");
    assert!(!host.rollback_profile_if_unchanged(session_id, &failed, restore.clone()));
    let current = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("current session");
    assert_eq!(current.current_profile, newer);
    assert_eq!(
        current.subscribed_displays.get(&active_display_id),
        Some(&newer)
    );
    assert!(
        !host.rollback_profile_if_unchanged(nndesk_domain::SessionId::new(), &failed, restore,)
    );
}

/// The confirmed shape_id and bitmap must flip together, and an early future epoch must not pollute
/// the mobile cache.
#[test]
fn confirmed_shape_id_and_bitmap_flip_atomically() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.set_peer_capabilities(true, None);
    assert!(viewer.on_presentation_changed(
        presentation(
            5,
            0,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        Some(0),
    ));
    assert!(viewer.on_cursor_state(marked_state(5, 1, true, (100, 100), 10, 10,)));
    assert_eq!(viewer.confirmed_shape_id(0), Some(10));
    assert_eq!(
        viewer.current_shape(0).expect("arrow bitmap").rgba_pixels[0],
        10
    );

    assert!(viewer.on_presentation_changed(
        presentation(
            6,
            10,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        Some(0),
    ));
    assert!(viewer.on_cursor_state(marked_state(6, 1, true, (600, 600), 20, 20,)));
    assert_eq!(viewer.confirmed_shape_id(0), Some(10));
    assert_eq!(
        viewer
            .current_shape(0)
            .expect("arrow stays visible")
            .rgba_pixels[0],
        10,
        "early ibeam must not replace the confirmed arrow"
    );

    assert!(!viewer.on_frame_presented(0, 9));
    assert_eq!(viewer.confirmed_shape_id(0), Some(10));
    assert!(viewer.on_frame_presented(0, 10));
    assert_eq!(viewer.confirmed_shape_id(0), Some(20));
    assert_eq!(
        viewer.current_shape(0).expect("ibeam bitmap").rgba_pixels[0],
        20
    );

    viewer.reset_for_connection(9);
    assert_eq!(viewer.confirmed_shape_id(0), None);
    assert!(viewer.current_shape(0).is_none());
}

/// When the UI presents frame 10 first and the control message arrives later, None can still use
/// the coordinator's internal watermark to promote immediately, and older frame numbers cannot roll
/// it back.
#[test]
fn presentation_uses_internal_frame_seq_without_lost_wakeup() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.set_peer_capabilities(true, None);
    let _ = viewer.on_frame_presented(0, 10);
    let _ = viewer.on_frame_presented(0, 5);

    assert!(viewer.on_presentation_changed(
        presentation(
            6,
            10,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        None,
    ));
    assert_eq!(
        viewer.confirmed_presentation(0),
        CursorPresentation::RemoteOverlay,
        "internally tracked frame 10 must satisfy effective_from=10"
    );

    viewer.reset_for_connection(2);
    assert!(viewer.on_presentation_changed(
        presentation(
            7,
            10,
            CursorCaptureMode::Separate,
            CursorPresentation::RemoteOverlay,
        ),
        None,
    ));
    assert_eq!(
        viewer.confirmed_presentation(0),
        CursorPresentation::NativeLocal,
        "reset must clear the old frame watermark"
    );
    assert!(!viewer.on_frame_presented(0, 9));
    assert!(viewer.on_frame_presented(0, 10));
    assert_eq!(
        viewer.confirmed_presentation(0),
        CursorPresentation::RemoteOverlay
    );
}

/// A full media rollback restores the existing fallback, and refuses the old snapshot when a newer
/// UpdateProfile has advanced the revision.
#[tokio::test]
async fn media_profile_rollback_restores_fallback_and_rejects_newer_revision() {
    let (host, record, _, _) = establish_profile_session("media-rollback").await;
    let session_id = record.session_id;
    let mut fallback_negotiation = record.negotiated.clone();
    fallback_negotiation.selected_codec = VideoCodecKind::H264;
    fallback_negotiation.chroma = ChromaSubsampling::Yuv420;
    fallback_negotiation.color_depth = ColorDepth::Bit8;
    fallback_negotiation.adjustment_reasons = vec!["pre-existing fallback".to_owned()];
    host.commit_effective_stream(session_id, record.session_generation, fallback_negotiation)
        .expect("establish runtime fallback");

    let snapshot = host
        .committed_host_media_profile(session_id)
        .expect("committed media snapshot");
    let fallback = snapshot
        .effective_fallback
        .clone()
        .expect("pre-existing fallback");
    let mut candidate = snapshot.profile.clone();
    candidate.preferred_codec = VideoCodecKind::Hevc;
    candidate.chroma = ChromaSubsampling::Yuv444;
    candidate.color_depth = ColorDepth::Bit10;
    candidate.cursor_mode = CursorMode::RemoteRendered;
    let mut injector = NoopInjector;
    host.handle_control_message(
        session_id,
        &ControlMessage::UpdateProfile(candidate.clone()),
        &mut injector,
    )
    .expect("apply candidate profile");
    let during = host
        .committed_host_media_profile(session_id)
        .expect("candidate media snapshot");
    assert_eq!(during.profile, snapshot.profile);
    assert_eq!(during.effective_fallback, Some(fallback.clone()));
    assert_eq!(during.revision, snapshot.revision + 1);
    let candidate_record = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("candidate session");
    assert_eq!(candidate_record.current_profile, candidate);
    assert_eq!(candidate_record.last_committed_profile, snapshot.profile);

    assert!(host.rollback_host_media_profile(session_id, &snapshot, &candidate));
    let restored = host
        .committed_host_media_profile(session_id)
        .expect("restored media snapshot");
    assert_eq!(restored.profile, snapshot.profile);
    assert_eq!(restored.effective_fallback, Some(fallback.clone()));
    assert_eq!(restored.revision, snapshot.revision + 2);
    let restored_negotiation = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("restored session")
        .negotiated;
    assert_eq!(restored_negotiation.selected_codec, fallback.codec);
    assert_eq!(restored_negotiation.chroma, fallback.chroma);
    assert_eq!(restored_negotiation.color_depth, fallback.color_depth);
    assert!(
        restored_negotiation
            .adjustment_reasons
            .iter()
            .any(|reason| reason.contains("pre-existing fallback"))
    );

    // After two newer UpdateProfiles arrive in turn, the old snapshot must not restore the profile
    // or fallback.
    let before_newer = restored.clone();
    let mut second = candidate.clone();
    second.cursor_mode = CursorMode::DesktopLocal;
    host.handle_control_message(
        session_id,
        &ControlMessage::UpdateProfile(second.clone()),
        &mut injector,
    )
    .expect("apply second profile");
    let mut third = second.clone();
    third.cursor_mode = CursorMode::Smart;
    host.handle_control_message(
        session_id,
        &ControlMessage::UpdateProfile(third.clone()),
        &mut injector,
    )
    .expect("apply newer profile");

    assert!(!host.rollback_host_media_profile(session_id, &before_newer, &second));
    let current = host
        .committed_host_media_profile(session_id)
        .expect("current media snapshot");
    assert_eq!(current.profile, before_newer.profile);
    assert_eq!(current.revision, before_newer.revision + 2);
    assert_eq!(current.effective_fallback, Some(fallback.clone()));
    let current_record = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("current candidate session");
    assert_eq!(current_record.current_profile, third);
    assert_eq!(current_record.last_committed_profile, before_newer.profile);
    assert!(
        !host.rollback_profile_if_unchanged(session_id, &second, before_newer.profile.clone(),)
    );
}

/// Merely recording a presented frame must not overwrite the legacy SCK/PipeWire Embedded inference
/// with the default Excluded.
#[test]
fn frame_tracking_preserves_legacy_embedded_inference() {
    for backend in ["SCK", "PipeWire"] {
        let mut viewer = ViewerCursorCoordinator::new();
        viewer.set_peer_capabilities(false, Some(backend));
        for frame_seq in 1..=5 {
            let _ = viewer.on_frame_presented(0, frame_seq);
            assert_eq!(
                viewer.effective_capture_mode(0),
                CursorCaptureMode::Embedded,
                "{backend} frame {frame_seq} must retain legacy Embedded inference"
            );
            assert_eq!(viewer.confirmed_presentation_epoch(0), None);
        }
    }
}

/// The first modern presentation must leave an explicit committed epoch even if its semantic values
/// equal the defaults.
#[test]
fn first_modern_presentation_commit_exposes_epoch() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.set_peer_capabilities(true, Some("SCK"));
    let _ = viewer.on_frame_presented(0, 1);
    assert_eq!(viewer.confirmed_presentation_epoch(0), None);
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Embedded
    );
    assert_eq!(
        viewer
            .decide(0, active_context(CursorMode::DesktopLocal))
            .presentation,
        CursorPresentation::EmbeddedVideo
    );

    assert!(viewer.on_presentation_changed(
        presentation(
            42,
            1,
            CursorCaptureMode::Excluded,
            CursorPresentation::NativeLocal,
        ),
        None,
    ));
    assert_eq!(viewer.confirmed_presentation_epoch(0), Some(42));
    assert_eq!(
        viewer.effective_capture_mode(0),
        CursorCaptureMode::Excluded
    );
}

/// When the capability message arrives after the first frame the watermark is kept, and the epoch=1
/// presentation commits immediately without a second frame.
#[test]
fn capability_refresh_preserves_watermark_and_commits_without_second_frame() {
    let mut viewer = ViewerCursorCoordinator::new();
    assert_eq!(viewer.confirmed_presentation_epoch(0), None);
    assert!(!viewer.on_frame_presented(0, 1));

    viewer.set_peer_capabilities(true, Some("SCK"));
    let (accepted, committed) = viewer.on_presentation_changed_committed(
        presentation(
            1,
            1,
            CursorCaptureMode::Excluded,
            CursorPresentation::NativeLocal,
        ),
        None,
    );

    assert!(accepted);
    assert_eq!(
        committed,
        Some(CommittedCursorPresentation {
            display_id: 0,
            connection_generation: 0,
            stream_binding_generation: 1,
            epoch: 1,
            requested_mode: CursorMode::RemoteRendered,
            capture_mode: CursorCaptureMode::Excluded,
            presentation: CursorPresentation::NativeLocal,
        })
    );
    assert_eq!(viewer.confirmed_presentation_epoch(0), Some(1));
}

/// The confirmed presentation identity must carry connection/display/binding and epoch in the same
/// state read.
#[test]
fn confirmed_presentation_identity_flips_across_binding_advance() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.reset_for_connection(7);
    viewer.set_peer_capabilities(true, None);
    let mut binding_10 = presentation(
        1,
        5,
        CursorCaptureMode::Separate,
        CursorPresentation::RemoteOverlay,
    );
    binding_10.stream = CursorStreamScope::Display {
        display_id: 2,
        binding_generation: 10,
    };

    let (accepted, committed) = viewer.on_presentation_changed_committed(binding_10, None);
    assert!(accepted);
    assert_eq!(committed, None);
    assert_eq!(viewer.confirmed_presentation_identity(2), None);
    assert_eq!(viewer.confirmed_presentation_epoch(2), None);

    let promoted = viewer
        .on_frame_presented_committed(2, 5)
        .expect("frame 5 must promote epoch 1");
    assert_eq!(promoted.stream_binding_generation, 10);
    assert_eq!(
        viewer.confirmed_presentation_identity(2),
        Some(ConfirmedCursorPresentationIdentity {
            connection_generation: 7,
            display_id: 2,
            stream_binding_generation: 10,
            epoch: 1,
        })
    );

    let mut binding_11 = presentation(
        1,
        5,
        CursorCaptureMode::Separate,
        CursorPresentation::RemoteOverlay,
    );
    binding_11.stream = CursorStreamScope::Display {
        display_id: 2,
        binding_generation: 11,
    };
    let (accepted, committed) = viewer.on_presentation_changed_committed(binding_11, None);
    assert!(accepted);
    assert!(committed.is_some());
    assert_eq!(
        viewer.confirmed_presentation_identity(2),
        Some(ConfirmedCursorPresentationIdentity {
            connection_generation: 7,
            display_id: 2,
            stream_binding_generation: 11,
            epoch: 1,
        })
    );
}

/// Acceptance is not commitment: a future frame returns None first, and the frame that really
/// promotes returns the complete exact migration of that update.
#[test]
fn committed_transition_is_returned_only_by_actual_frame_gate_promotion() {
    let mut viewer = ViewerCursorCoordinator::new();
    viewer.reset_for_connection(7);
    viewer.set_peer_capabilities(true, None);
    let mut update = presentation(
        9,
        100,
        CursorCaptureMode::Separate,
        CursorPresentation::RemoteOverlay,
    );
    update.requested_mode = CursorMode::Smart;

    let (accepted, committed) = viewer.on_presentation_changed_committed(update, None);
    assert!(accepted);
    assert_eq!(committed, None);
    assert_eq!(viewer.confirmed_presentation_epoch(0), None);
    assert_eq!(viewer.on_frame_presented_committed(0, 99), None);

    assert_eq!(
        viewer.on_frame_presented_committed(0, 100),
        Some(CommittedCursorPresentation {
            display_id: 0,
            connection_generation: 7,
            stream_binding_generation: 1,
            epoch: 9,
            requested_mode: CursorMode::Smart,
            capture_mode: CursorCaptureMode::Separate,
            presentation: CursorPresentation::RemoteOverlay,
        })
    );
    assert!(
        !viewer.on_frame_presented(0, 101),
        "already confirmed transition must not be returned again"
    );
}

/// reconcile only changes the confirmed cursor mode in the live session; the snapshot updates
/// persistently and no wire UpdateProfile is produced.
#[tokio::test]
async fn reconcile_confirmed_cursor_mode_updates_live_profile_without_wire_update() {
    let (_host, _record, viewer, control_log) =
        establish_profile_session_with_cursor("reconcile", CursorMode::GameRelativeLocked).await;
    assert!(viewer.active_transport().is_some());
    assert_eq!(
        viewer.snapshot().profile.cursor_mode,
        CursorMode::GameRelativeLocked
    );
    let updates_before = profile_update_count(&control_log);

    assert!(viewer.reconcile_confirmed_cursor_mode(CursorMode::DesktopLocal));
    assert_eq!(
        viewer.snapshot().profile.cursor_mode,
        CursorMode::DesktopLocal
    );
    assert_eq!(profile_update_count(&control_log), updates_before);

    assert!(!viewer.reconcile_confirmed_cursor_mode(CursorMode::DesktopLocal));
    assert_eq!(
        viewer.snapshot().profile.cursor_mode,
        CursorMode::DesktopLocal,
        "reconciled mode must remain durable in later snapshots"
    );
    assert_eq!(profile_update_count(&control_log), updates_before);
}

/// A->B->C overlapping candidates must fence late commits, and after C fails only the last
/// successfully committed A/F may be restored, never the uncommitted B.
#[tokio::test]
async fn overlapping_media_candidates_fence_late_commit_and_rollback() {
    let (host, record, _, _) = establish_profile_session("overlap").await;
    let session_id = record.session_id;
    let mut negotiation_a = record.negotiated.clone();
    negotiation_a.selected_codec = VideoCodecKind::H264;
    negotiation_a.chroma = ChromaSubsampling::Yuv420;
    negotiation_a.color_depth = ColorDepth::Bit8;
    negotiation_a.adjustment_reasons = vec!["committed A fallback".to_owned()];
    host.commit_effective_stream_for_revision(
        session_id,
        record.session_generation,
        0,
        negotiation_a,
    )
    .expect("commit initial A/F");

    let snapshot_a = host
        .committed_host_media_profile(session_id)
        .expect("initial committed A/F");
    let profile_a = snapshot_a.profile.clone();
    let fallback_a = snapshot_a
        .effective_fallback
        .clone()
        .expect("committed A fallback");
    assert_eq!(snapshot_a.revision, 0);

    let snapshot_b = host
        .committed_host_media_profile(session_id)
        .expect("snapshot before B");
    let mut profile_b = profile_a.clone();
    profile_b.preferred_codec = VideoCodecKind::Hevc;
    profile_b.chroma = ChromaSubsampling::Yuv444;
    profile_b.color_depth = ColorDepth::Bit10;
    profile_b.cursor_mode = CursorMode::RemoteRendered;
    let mut injector = NoopInjector;
    host.handle_control_message(
        session_id,
        &ControlMessage::UpdateProfile(profile_b.clone()),
        &mut injector,
    )
    .expect("apply B");

    let snapshot_c = host
        .committed_host_media_profile(session_id)
        .expect("snapshot before C");
    assert_eq!(snapshot_c.profile, profile_a);
    assert_eq!(snapshot_c.effective_fallback, Some(fallback_a.clone()));
    assert_eq!(snapshot_c.revision, 1);
    let mut profile_c = profile_b.clone();
    profile_c.cursor_mode = CursorMode::Smart;
    host.handle_control_message(
        session_id,
        &ControlMessage::UpdateProfile(profile_c.clone()),
        &mut injector,
    )
    .expect("apply C");

    // B has already expired: rollback, profile commit and effective-stream commit must all refuse.
    assert!(!host.rollback_host_media_profile(session_id, &snapshot_b, &profile_b));
    assert!(!host.commit_host_media_profile(session_id, 1, Some(fallback_a.clone()),));
    let mut late_b_negotiation = record.negotiated.clone();
    late_b_negotiation.adjustment_reasons = vec!["late B".to_owned()];
    assert!(
        host.commit_effective_stream_for_revision(
            session_id,
            record.session_generation,
            1,
            late_b_negotiation,
        )
        .is_err()
    );

    // C is the latest candidate, so its failure rollback is allowed, but the restored content comes
    // only from last-committed A/F.
    assert!(host.rollback_host_media_profile(session_id, &snapshot_c, &profile_c));
    let restored = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("restored A session");
    assert_eq!(restored.current_profile, profile_a);
    assert_eq!(restored.last_committed_profile, profile_a);
    assert_eq!(
        restored.last_committed_effective_fallback,
        Some(fallback_a.clone())
    );
    assert_eq!(restored.negotiated.selected_codec, fallback_a.codec);
    assert_eq!(restored.negotiated.chroma, fallback_a.chroma);
    assert_eq!(restored.negotiated.color_depth, fallback_a.color_depth);
    assert!(
        restored
            .negotiated
            .adjustment_reasons
            .iter()
            .any(|reason| reason.contains("committed A fallback"))
    );

    let restored_snapshot = host
        .committed_host_media_profile(session_id)
        .expect("restored committed snapshot");
    assert_eq!(restored_snapshot.profile, profile_a);
    assert_eq!(
        restored_snapshot.effective_fallback,
        Some(fallback_a.clone())
    );
    assert_eq!(restored_snapshot.revision, snapshot_c.revision + 2);
    assert!(!host.commit_host_media_profile(session_id, 2, None));
}

/// When C follows right after B's rollback, the atomic transaction must give revision 3 directly;
/// both commit and rollback branches use that exact value.
#[tokio::test]
async fn atomic_profile_transaction_survives_interleaved_rollback() {
    for (tag, commit_c) in [
        ("transaction-commit", true),
        ("transaction-rollback", false),
    ] {
        let (host, record, _, _) = establish_profile_session(tag).await;
        let session_id = record.session_id;
        let profile_a = record.current_profile.clone();
        let mut profile_b = profile_a.clone();
        profile_b.cursor_mode = CursorMode::RemoteRendered;

        let tx_b = host
            .handle_profile_update_control(session_id, &profile_b)
            .expect("atomically install B");
        assert_eq!(tx_b.candidate_revision, 1);
        assert_eq!(tx_b.snapshot.revision, 0);
        assert_eq!(tx_b.snapshot.profile, profile_a);
        assert!(host.rollback_host_media_profile_transaction(session_id, &tx_b));
        assert_eq!(
            host.committed_host_media_profile(session_id)
                .expect("post-B rollback snapshot")
                .revision,
            2
        );

        let mut profile_c = profile_b.clone();
        profile_c.cursor_mode = CursorMode::Smart;
        let tx_c = host
            .handle_profile_update_control(session_id, &profile_c)
            .expect("atomically install C immediately after B rollback");
        assert_eq!(tx_c.candidate_revision, 3);
        assert_eq!(tx_c.snapshot.revision, 2);
        assert_eq!(tx_c.snapshot.profile, profile_a);
        assert_eq!(tx_c.candidate_profile, profile_c);
        assert!(
            !host.rollback_host_media_profile_transaction(session_id, &tx_b),
            "B transaction must be stale at C revision 3"
        );

        if commit_c {
            assert!(host.commit_host_media_profile(session_id, tx_c.candidate_revision, None,));
            let committed = host
                .active_sessions()
                .into_iter()
                .find(|record| record.session_id == session_id)
                .expect("committed C session");
            assert_eq!(committed.current_profile, profile_c);
            assert_eq!(committed.last_committed_profile, profile_c);
            assert_eq!(
                host.committed_host_media_profile(session_id)
                    .expect("C committed snapshot")
                    .revision,
                3
            );
        } else {
            assert!(host.rollback_host_media_profile_transaction(session_id, &tx_c));
            let restored = host
                .active_sessions()
                .into_iter()
                .find(|record| record.session_id == session_id)
                .expect("restored A session");
            assert_eq!(restored.current_profile, profile_a);
            assert_eq!(restored.last_committed_profile, profile_a);
            assert_eq!(
                host.committed_host_media_profile(session_id)
                    .expect("post-C rollback snapshot")
                    .revision,
                4
            );
            assert!(
                !host.commit_host_media_profile(session_id, tx_c.candidate_revision, None),
                "rollback must invalidate C late commit at exact revision 3"
            );
        }
    }
}

/// A's H.264 restore must not overwrite B's candidate HEVC negotiation; only after B's failure
/// rollback are A and its H.264 fallback restored.
#[tokio::test]
async fn candidate_negotiation_survives_committed_a_recovery() {
    let mut profile_a = StreamProfile::balanced();
    profile_a.preferred_codec = VideoCodecKind::H264;
    profile_a.chroma = ChromaSubsampling::Yuv420;
    profile_a.color_depth = ColorDepth::Bit8;
    let (host, record, _, _) =
        establish_profile_session_with_profile("candidate-isolation", profile_a.clone()).await;
    let session_id = record.session_id;
    assert_eq!(record.negotiated.selected_codec, VideoCodecKind::H264);

    let mut recovery_a = record.negotiated.clone();
    recovery_a.selected_codec = VideoCodecKind::H264;
    recovery_a.adjustment_reasons = vec!["A H264 encoder recovery".to_owned()];
    let mut profile_b = profile_a.clone();
    profile_b.preferred_codec = VideoCodecKind::Hevc;
    profile_b.cursor_mode = CursorMode::RemoteRendered;

    let tx_b = host
        .handle_profile_update_control(session_id, &profile_b)
        .expect("install HEVC candidate B");
    assert_eq!(
        tx_b.candidate_negotiation.selected_codec,
        VideoCodecKind::Hevc
    );
    assert_eq!(
        tx_b.candidate_profile.cursor_mode,
        CursorMode::RemoteRendered
    );

    host.update_effective_stream_without_promoting_profile(
        session_id,
        record.session_generation,
        &profile_a,
        recovery_a,
    )
    .expect("commit committed A H264 recovery while B is pending");

    assert_eq!(
        tx_b.candidate_negotiation.selected_codec,
        VideoCodecKind::Hevc,
        "A recovery must not rewrite the transaction's candidate snapshot"
    );
    let during = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("candidate B session during A recovery");
    assert_eq!(during.current_profile, profile_b);
    assert_eq!(during.last_committed_profile, profile_a);
    assert_eq!(
        during.negotiated.selected_codec,
        VideoCodecKind::Hevc,
        "A H264 recovery must not clobber pending B HEVC negotiation"
    );
    assert!(
        !during
            .negotiated
            .adjustment_reasons
            .iter()
            .any(|reason| reason.contains("A H264 encoder recovery")),
        "A recovery reasons must stay out of B candidate negotiation"
    );
    assert_eq!(
        during
            .last_committed_effective_fallback
            .as_ref()
            .map(|fallback| fallback.codec),
        Some(VideoCodecKind::H264)
    );

    assert!(host.rollback_host_media_profile_transaction(session_id, &tx_b));
    let restored = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("restored A after B failure");
    assert_eq!(restored.current_profile, profile_a);
    assert_eq!(restored.last_committed_profile, profile_a);
    assert_eq!(restored.negotiated.selected_codec, VideoCodecKind::H264);
    let restored_fallback = restored
        .last_committed_effective_fallback
        .expect("A H264 fallback after B rollback");
    assert_eq!(restored_fallback.codec, VideoCodecKind::H264);
    assert!(
        restored_fallback
            .reasons
            .iter()
            .any(|reason| reason.contains("A H264 encoder recovery"))
    );
}

/// A's hardware/restore format may commit while B is pending, but must never promote B to the
/// committed profile or clear B's rollback snapshot.
#[tokio::test]
async fn effective_format_recovery_never_promotes_pending_profile() {
    let (host, record, _, _) = establish_profile_session("effective-recovery").await;
    let session_id = record.session_id;
    let profile_a = record.current_profile.clone();

    // The recovery is prepared for A before B arrives and deliberately committed only after B is
    // pending, reproducing the hardware switch / encoder restore overlap.
    let mut recovery = record.negotiated.clone();
    recovery.selected_codec = VideoCodecKind::H264;
    recovery.chroma = ChromaSubsampling::Yuv420;
    recovery.color_depth = ColorDepth::Bit8;
    recovery.adjustment_reasons = vec!["A hardware recovery".to_owned()];
    let mut profile_b = profile_a.clone();
    profile_b.preferred_codec = VideoCodecKind::Hevc;
    profile_b.chroma = ChromaSubsampling::Yuv444;
    profile_b.color_depth = ColorDepth::Bit10;
    profile_b.cursor_mode = CursorMode::RemoteRendered;
    let tx_b = host
        .handle_profile_update_control(session_id, &profile_b)
        .expect("install pending B");
    assert_eq!(tx_b.candidate_revision, 1);

    host.update_effective_stream_without_promoting_profile(
        session_id,
        record.session_generation,
        &profile_a,
        recovery.clone(),
    )
    .expect("commit A recovery while B is pending");
    let during = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("session during A recovery");
    assert_eq!(during.current_profile, profile_b);
    assert_eq!(during.last_committed_profile, profile_a);
    assert_eq!(
        during
            .last_committed_effective_fallback
            .as_ref()
            .map(|fallback| fallback.codec),
        Some(VideoCodecKind::H264)
    );

    // The old unfenced API is likewise not allowed, in the same pending window, to promote B,
    // overwrite A's committed fallback or clear the snapshot.
    let mut legacy = during.negotiated.clone();
    legacy.selected_codec = VideoCodecKind::Av1;
    legacy.chroma = ChromaSubsampling::Yuv444;
    legacy.color_depth = ColorDepth::Bit10;
    legacy
        .adjustment_reasons
        .push("legacy pending toggle".to_owned());
    host.commit_effective_stream(session_id, record.session_generation, legacy)
        .expect("legacy effective update remains accepted");
    let after_legacy = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("session after legacy effective update");
    assert_eq!(after_legacy.current_profile, profile_b);
    assert_eq!(after_legacy.last_committed_profile, profile_a);
    assert_eq!(
        after_legacy
            .last_committed_effective_fallback
            .as_ref()
            .map(|fallback| fallback.codec),
        Some(VideoCodecKind::H264)
    );

    // The old rollback relies on rollback_snapshot; its success alone proves neither kind of
    // effective update cleared B's transaction snapshot.
    assert!(host.rollback_profile_if_unchanged(session_id, &profile_b, profile_a.clone(),));
    let restored = host
        .active_sessions()
        .into_iter()
        .find(|record| record.session_id == session_id)
        .expect("restored committed A");
    assert_eq!(restored.current_profile, profile_a);
    assert_eq!(restored.last_committed_profile, profile_a);
    assert_eq!(restored.negotiated.selected_codec, VideoCodecKind::H264);
    let restored_fallback = restored
        .last_committed_effective_fallback
        .expect("A recovery fallback must survive B rollback");
    assert_eq!(restored_fallback.codec, VideoCodecKind::H264);
    assert!(
        restored_fallback
            .reasons
            .iter()
            .any(|reason| reason.contains("A hardware recovery"))
    );

    assert!(
        host.update_effective_stream_without_promoting_profile(
            session_id,
            record.session_generation,
            &profile_b,
            recovery,
        )
        .is_err(),
        "B was never committed, so it cannot authorize an effective-format update"
    );
}
