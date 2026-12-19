//! 光标协商与协调器回归测试：覆盖现代/旧端双路径、帧门限及重绑隔离。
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

/// profile 回滚测试使用的零副作用输入端口。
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

/// 构造 profile 回滚测试使用的合法端点标识。
fn endpoint_id(tag: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_cursor_{tag}_0123456789")).expect("valid endpoint")
}

/// 统计内存传输中的 `UpdateProfile` 数量，用于证明 reconcile 不产生线缆消息。
fn profile_update_count(log: &SharedControlLog) -> usize {
    log.lock()
        .expect("control log mutex poisoned")
        .iter()
        .filter(|message| matches!(message, ControlMessage::UpdateProfile(_)))
        .count()
}

/// 构造测试用显示器 Scope。
fn scope(generation: u64) -> CursorStreamScope {
    CursorStreamScope::Display {
        display_id: 0,
        binding_generation: generation,
    }
}

/// 构造带标识字节的两像素测试位图，用于区分不同 epoch 的形状。
fn marked_bitmap(marker: u8) -> CursorBitmap {
    CursorBitmap {
        width: 2,
        height: 1,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![marker; 8],
    }
}

/// 构造默认测试位图。
fn bitmap() -> CursorBitmap {
    marked_bitmap(255)
}

/// 构造完整光标观测，形状可按需省略以验证增量路径。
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

/// 构造查看方呈现迁移。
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

/// 构造现代光标状态。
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

/// 构造具有独立坐标、形状ID和像素标识的状态，供乱序 epoch 回归使用。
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

/// 构造已进入画布的查看方本地上下文。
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

/// 构造已提交指定实际采集形态的宿主协调器。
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

/// 坐标归一化必须与既有输入反向映射一致，并夹紧所有边界。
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

/// 旧 `ScreenCapturer` 实现无需增加新方法，默认能力仍保守且可编译。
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

/// 宿主现代路径按位置/可见性/形状去重，旧端下降时仍能恢复可见性与缓存形状。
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

/// 查看方在指定视频帧前缓存未来状态但不渲染，到期后才确认并输出远端叠加。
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

/// 同一帧到期的多个迁移只提交最高 epoch，后续更高 epoch 仍保留待后续帧提交。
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

/// 旧端按后端标签推断采集形态，现代能力切换及重连会清除所有旧缓存。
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

/// 低绑定代次与同代次不同 Scope 都被拒绝，较高代次重绑则从空白 epoch 重新开始。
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

/// 未来 epoch 早到不得覆盖当前画面；当前 epoch 后续更新仍有效，帧边界才原子提升。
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

    // epoch 6 已缓存，但 epoch 5 的 I-beam 及后续更新必须保持当前渲染状态。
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

    // immediate presentation 与 on_frame_presented 共用同一原子提升路径。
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

/// 重连不仅清空显示状态，还清空旧连接能力位和后端标签，等待全新握手。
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

    // 旧 modern 标志若残留会拒绝旧版消息；旧 DXGI 标签若残留则会错误推断 Separate。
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

/// Embedded/Excluded 没有可靠分离元数据，现代和旧版发布路径都必须完全抑制。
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

/// prepare 可重复且不推进序列；只有成功回执才提交游标，过期回执不能污染新 epoch。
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

/// 同一 epoch 的多个 prepare 乱序确认时，较旧回执不得回退已提交的新状态。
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

/// 旧版两阶段发布同样在成功回执前保持可重试，成功后才去重。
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

/// confirmed Hidden/RemoteOverlay 优先于乐观 requested_mode，view-only 则保留原生导航指针。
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

/// 通过真实内存握手建立默认光标模式的 profile 测试会话。
async fn establish_profile_session(tag: &str) -> ProfileSession {
    establish_profile_session_with_cursor(tag, CursorMode::DesktopLocal).await
}

/// 通过真实内存握手建立指定光标模式的会话，并返回 viewer 与出站控制日志。
async fn establish_profile_session_with_cursor(
    tag: &str,
    cursor_mode: CursorMode,
) -> ProfileSession {
    let mut initial_profile = StreamProfile::balanced();
    initial_profile.cursor_mode = cursor_mode;
    establish_profile_session_with_profile(tag, initial_profile).await
}

/// 通过真实内存握手建立显式初始 profile 的会话，供编解码候选隔离测试使用。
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

/// profile 回滚仅在 current_profile 仍指向失败配置时生效，并同步恢复订阅与协商。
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

/// confirmed shape_id 与 bitmap 必须一起翻转，未来 epoch 早到不得污染移动端缓存。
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

/// UI 先呈现帧 10、控制消息后到时，None 也能使用协调器内部水位立即提升，且旧帧号不能回退。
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

/// 完整媒体回滚恢复既有 fallback，并在 newer UpdateProfile 已推进 revision 时拒绝旧快照。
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

    // 两个更新的 UpdateProfile 先后到达后，旧快照不得恢复 profile 或 fallback。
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

/// 单纯记录呈现帧不得把 legacy SCK/PipeWire 的 Embedded 推断覆盖成默认 Excluded。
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

/// 首个现代 presentation 即使语义值与默认值相同，也必须留下明确的提交 epoch。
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

/// 能力消息晚于首帧到达时保留水位，epoch=1 的 presentation 无需第二帧即可立即提交。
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

/// 已确认呈现身份必须在同一状态读取中携带 connection/display/binding 与 epoch。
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

/// 受理不等于提交：未来帧先返回 None，真正提升的帧返回该次更新的完整精确迁移。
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

/// reconcile 只修改活会话中的确认光标模式，快照持久更新且不产生线缆 UpdateProfile。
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

/// A→B→C 重叠候选必须围栏迟到提交，且 C失败后只能恢复最后成功提交的 A/F，绝不能恢复未提交B。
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

    // B已经过期：rollback、profile commit 和 effective-stream commit 全部必须拒绝。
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

    // C是最新候选，失败回滚允许通过，但恢复内容只来自 last-committed A/F。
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

/// B回滚后紧跟C时，原子事务必须直接给出revision 3；提交与回滚分支都使用该精确值。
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

/// A的H.264恢复不得覆盖B候选的HEVC协商；B失败回滚后才恢复A及其H.264 fallback。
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

/// A的硬件/恢复格式可以在B pending时提交，但绝不能把B提升为已提交profile或清掉B的回滚快照。
#[tokio::test]
async fn effective_format_recovery_never_promotes_pending_profile() {
    let (host, record, _, _) = establish_profile_session("effective-recovery").await;
    let session_id = record.session_id;
    let profile_a = record.current_profile.clone();

    // recovery 在B到达前为A准备；故意延迟到B pending后才提交，复现硬件切换/编码器恢复交叠。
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

    // 旧 unfenced API 在同一 pending 窗口也不允许提升B、覆盖A的已提交fallback或清掉快照。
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

    // 旧回滚依赖rollback_snapshot；成功本身就证明两种 effective 更新都没有清掉B的事务快照。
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
