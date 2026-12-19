//! 光标领域契约回归测试：覆盖 Issue #31、模式降级及单光标不变量。
//!
//! @author kongweiguang

use nndesk_domain::{
    CursorBackendCapabilities, CursorCaptureMode, CursorFallbackReason, CursorMode,
    CursorOverlayPlacement, CursorPresentation, ViewerCursorDecisionInput,
    resolve_host_cursor_capture, resolve_viewer_cursor_decision,
};

/// 返回已进入远端画布的全控制输入，避免每个用例重复配置无关字段。
fn active_input(mode: CursorMode, capture: CursorCaptureMode) -> ViewerCursorDecisionInput {
    ViewerCursorDecisionInput {
        is_streaming: true,
        window_active: true,
        pointer_in_video: true,
        requested_mode: mode,
        effective_capture_mode: capture,
        native_hide_supported: true,
        ..ViewerCursorDecisionInput::default()
    }
}

/// 锁定各后端能力映射与旧端推断，未知标签不得获得额外能力。
#[test]
fn backend_capabilities_and_legacy_modes_are_conservative() {
    let sck = CursorBackendCapabilities::for_backend_label("SCK");
    assert!(sck.supports_embedded && sck.supports_excluded);
    assert!(!sck.supports_separate_shape);
    assert_eq!(
        CursorBackendCapabilities::legacy_capture_mode_for_backend("PipeWire"),
        Some(CursorCaptureMode::Embedded)
    );
    assert_eq!(
        CursorBackendCapabilities::legacy_capture_mode_for_backend("DXGI"),
        Some(CursorCaptureMode::Separate)
    );
    assert_eq!(
        CursorBackendCapabilities::legacy_capture_mode_for_backend("GDI"),
        Some(CursorCaptureMode::Excluded)
    );
    assert_eq!(
        CursorBackendCapabilities::legacy_capture_mode_for_backend("unknown"),
        None
    );
    assert!(
        CursorBackendCapabilities::for_backend_label("unknown")
            == CursorBackendCapabilities::for_backend_label("Stub")
    );
}

/// macOS SCK 的本地模式必须使用无光标视频加原生指针，根除 Issue #31 双光标。
#[test]
fn sck_desktop_local_uses_excluded_video_and_native_cursor() {
    for mode in [CursorMode::DesktopLocal, CursorMode::Smart] {
        let resolved = resolve_host_cursor_capture(
            mode,
            false,
            CursorBackendCapabilities::for_backend_label("SCK"),
            false,
        );
        assert_eq!(resolved.capture_mode, CursorCaptureMode::Excluded);
        assert_eq!(resolved.presentation, CursorPresentation::NativeLocal);
        assert_eq!(resolved.fallback_reason, None);
    }
}

/// 游戏锁鼠优先无光标采集，只有被迫使用内嵌视频时才记录后端降级。
#[test]
fn game_lock_prefers_cursor_free_capture() {
    let dxgi = CursorBackendCapabilities::for_backend_label("DXGI");
    let separate = resolve_host_cursor_capture(CursorMode::GameRelativeLocked, false, dxgi, false);
    assert_eq!(separate.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(separate.presentation, CursorPresentation::Hidden);

    let embedded_only = CursorBackendCapabilities {
        supports_embedded: true,
        supports_separate_shape: false,
        supports_excluded: false,
    };
    let embedded =
        resolve_host_cursor_capture(CursorMode::GameRelativeLocked, false, embedded_only, false);
    assert_eq!(embedded.capture_mode, CursorCaptureMode::Embedded);
    assert_eq!(embedded.presentation, CursorPresentation::EmbeddedVideo);
    assert_eq!(
        embedded.fallback_reason,
        Some(CursorFallbackReason::BackendEmbeddedOnly)
    );
}

/// 远端渲染与观看模式按能力链降级，原因必须描述真实发生的回退。
#[test]
fn remote_and_view_only_resolution_follow_backend_capabilities() {
    let dxgi = CursorBackendCapabilities::for_backend_label("DXGI");
    let remote = resolve_host_cursor_capture(CursorMode::RemoteRendered, false, dxgi, false);
    assert_eq!(remote.capture_mode, CursorCaptureMode::Separate);
    assert_eq!(remote.presentation, CursorPresentation::RemoteOverlay);
    assert_eq!(
        remote.fallback_reason,
        Some(CursorFallbackReason::BackendSeparateOnly)
    );

    let view = resolve_host_cursor_capture(CursorMode::DesktopLocal, true, dxgi, false);
    assert_eq!(view.capture_mode, CursorCaptureMode::Separate);
    assert_eq!(view.presentation, CursorPresentation::RemoteOverlay);

    let sck = CursorBackendCapabilities::for_backend_label("SCK");
    let view_embedded = resolve_host_cursor_capture(CursorMode::DesktopLocal, true, sck, false);
    assert_eq!(view_embedded.capture_mode, CursorCaptureMode::Embedded);
    assert_eq!(
        view_embedded.fallback_reason,
        Some(CursorFallbackReason::BackendEmbeddedOnly)
    );
}

/// 隐私态仅在真正改用排除采集时记录原因，无替代能力时不破坏交互。
#[test]
fn privacy_reason_is_emitted_only_for_an_actual_fallback() {
    let dxgi = CursorBackendCapabilities::for_backend_label("DXGI");
    let suppressed = resolve_host_cursor_capture(CursorMode::RemoteRendered, false, dxgi, true);
    assert_eq!(suppressed.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(suppressed.presentation, CursorPresentation::NativeLocal);
    assert_eq!(
        suppressed.fallback_reason,
        Some(CursorFallbackReason::PrivacySuppressed)
    );

    let embedded_only = CursorBackendCapabilities {
        supports_embedded: true,
        supports_separate_shape: false,
        supports_excluded: false,
    };
    let unchanged =
        resolve_host_cursor_capture(CursorMode::RemoteRendered, false, embedded_only, true);
    assert_eq!(unchanged.capture_mode, CursorCaptureMode::Embedded);
    assert_ne!(
        unchanged.fallback_reason,
        Some(CursorFallbackReason::PrivacySuppressed)
    );
}

/// 本地 UI、失活窗口和画布外始终恢复原生指针，优先级高于锁鼠与叠加状态。
#[test]
fn local_ui_and_inactive_windows_always_restore_native_cursor() {
    let base = ViewerCursorDecisionInput {
        requested_mode: CursorMode::GameRelativeLocked,
        effective_capture_mode: CursorCaptureMode::Separate,
        has_active_shape: true,
        pointer_lock_active: true,
        ..active_input(CursorMode::GameRelativeLocked, CursorCaptureMode::Separate)
    };
    for input in [
        ViewerCursorDecisionInput {
            is_streaming: false,
            ..base
        },
        ViewerCursorDecisionInput {
            window_active: false,
            ..base
        },
        ViewerCursorDecisionInput {
            pointer_over_local_ui: true,
            ..base
        },
        ViewerCursorDecisionInput {
            pointer_in_video: false,
            pointer_lock_active: false,
            ..base
        },
    ] {
        let decision = resolve_viewer_cursor_decision(input);
        assert_eq!(decision.presentation, CursorPresentation::NativeLocal);
        assert!(!decision.hide_native);
        assert_eq!(decision.overlay, None);
    }
}

/// 内嵌视频在全控制时独立于形状缓存隐藏原生指针；观看模式保留本地原生指针。
#[test]
fn embedded_video_never_depends_on_shape_cache() {
    let full = resolve_viewer_cursor_decision(active_input(
        CursorMode::DesktopLocal,
        CursorCaptureMode::Embedded,
    ));
    assert_eq!(full.presentation, CursorPresentation::EmbeddedVideo);
    assert!(full.hide_native);
    assert_eq!(full.overlay, None);

    let view = resolve_viewer_cursor_decision(ViewerCursorDecisionInput {
        view_only: true,
        ..active_input(CursorMode::DesktopLocal, CursorCaptureMode::Embedded)
    });
    assert_eq!(view.presentation, CursorPresentation::NativeLocal);
    assert!(!view.hide_native);
}

/// 宿主明确隐藏远端光标时不得重新显示或叠加本地自定义光标（RC-10）。
#[test]
fn explicit_remote_hide_never_unhidden_or_overlays() {
    let decision = resolve_viewer_cursor_decision(ViewerCursorDecisionInput {
        remote_cursor_visible: Some(false),
        has_active_shape: true,
        remote_position_norm: Some((100, 200)),
        ..active_input(CursorMode::RemoteRendered, CursorCaptureMode::Separate)
    });
    assert_eq!(decision.presentation, CursorPresentation::Hidden);
    assert!(decision.hide_native);
    assert_eq!(decision.overlay, None);
}

/// 遠端模式优先使用权威归一化坐标；缺坐标时才允许本地指针叠加。
#[test]
fn remote_rendered_uses_authoritative_position_when_available() {
    let remote = resolve_viewer_cursor_decision(ViewerCursorDecisionInput {
        has_active_shape: true,
        remote_position_norm: Some((1234, 5678)),
        ..active_input(CursorMode::RemoteRendered, CursorCaptureMode::Separate)
    });
    assert_eq!(remote.presentation, CursorPresentation::RemoteOverlay);
    assert_eq!(
        remote.overlay,
        Some(CursorOverlayPlacement::RemoteNormalized {
            x_norm: 1234,
            y_norm: 5678,
        })
    );

    let local = resolve_viewer_cursor_decision(ViewerCursorDecisionInput {
        has_active_shape: true,
        ..active_input(CursorMode::RemoteRendered, CursorCaptureMode::Separate)
    });
    assert_eq!(local.presentation, CursorPresentation::LocalOverlay);
    assert_eq!(local.overlay, Some(CursorOverlayPlacement::LocalPointer));
}

/// FullControl 下原生隐藏不支持或明确失败时，所有自定义叠加都必须回退到原生指针。
#[test]
fn native_hide_failure_forbids_every_custom_overlay() {
    for mode in [
        CursorMode::RemoteRendered,
        CursorMode::DesktopLocal,
        CursorMode::Smart,
    ] {
        for (supported, failed) in [(false, false), (true, true)] {
            let decision = resolve_viewer_cursor_decision(ViewerCursorDecisionInput {
                has_active_shape: true,
                remote_position_norm: Some((1, 2)),
                native_hide_supported: supported,
                native_hide_failed: failed,
                ..active_input(mode, CursorCaptureMode::Separate)
            });
            assert_eq!(decision.presentation, CursorPresentation::NativeLocal);
            assert!(!decision.hide_native);
            assert_eq!(decision.overlay, None);
        }
    }
}

/// 排除采集没有可靠形状，本地/智能模式必须使用零延迟原生指针。
#[test]
fn excluded_capture_uses_native_local_even_with_stale_shape() {
    for mode in [
        CursorMode::DesktopLocal,
        CursorMode::Smart,
        CursorMode::RemoteRendered,
    ] {
        let decision = resolve_viewer_cursor_decision(ViewerCursorDecisionInput {
            has_active_shape: true,
            remote_position_norm: Some((10, 20)),
            ..active_input(mode, CursorCaptureMode::Excluded)
        });
        assert_eq!(decision.presentation, CursorPresentation::NativeLocal);
        assert!(!decision.hide_native);
        assert_eq!(decision.overlay, None);
    }
}

/// view-only 是观察叠加：本地导航原生指针保留，远端形状只使用宿主权威坐标。
#[test]
fn view_only_remote_overlay_is_observation_not_pointer_replacement() {
    let observation = ViewerCursorDecisionInput {
        view_only: true,
        pointer_in_video: false,
        has_active_shape: true,
        remote_position_norm: Some((4321, 8765)),
        native_hide_supported: false,
        native_hide_failed: true,
        ..active_input(CursorMode::DesktopLocal, CursorCaptureMode::Separate)
    };
    let decision = resolve_viewer_cursor_decision(observation);
    assert_eq!(decision.presentation, CursorPresentation::RemoteOverlay);
    assert!(!decision.hide_native);
    assert_eq!(
        decision.overlay,
        Some(CursorOverlayPlacement::RemoteNormalized {
            x_norm: 4321,
            y_norm: 8765,
        })
    );

    // 相同输入切回 FullControl 后，原生隐藏失败仍然禁止任何自定义叠加。
    let full_control = resolve_viewer_cursor_decision(ViewerCursorDecisionInput {
        view_only: false,
        pointer_in_video: true,
        ..observation
    });
    assert_eq!(full_control.presentation, CursorPresentation::NativeLocal);
    assert!(!full_control.hide_native);
    assert_eq!(full_control.overlay, None);
}

/// view-only 的本地UI/失活窗口仍独占原生指针，远端隐藏及缺坐标也不得绘制叠加。
#[test]
fn view_only_local_ui_and_unavailable_remote_state_fall_back_safely() {
    let base = ViewerCursorDecisionInput {
        view_only: true,
        has_active_shape: true,
        remote_position_norm: Some((100, 200)),
        ..active_input(CursorMode::RemoteRendered, CursorCaptureMode::Separate)
    };
    for input in [
        ViewerCursorDecisionInput {
            pointer_over_local_ui: true,
            ..base
        },
        ViewerCursorDecisionInput {
            window_active: false,
            ..base
        },
        ViewerCursorDecisionInput {
            is_streaming: false,
            ..base
        },
    ] {
        let decision = resolve_viewer_cursor_decision(input);
        assert_eq!(decision.presentation, CursorPresentation::NativeLocal);
        assert!(!decision.hide_native);
        assert_eq!(decision.overlay, None);
    }

    let hidden = resolve_viewer_cursor_decision(ViewerCursorDecisionInput {
        remote_cursor_visible: Some(false),
        ..base
    });
    assert_eq!(hidden.presentation, CursorPresentation::Hidden);
    assert!(!hidden.hide_native);
    assert_eq!(hidden.overlay, None);

    let no_position = resolve_viewer_cursor_decision(ViewerCursorDecisionInput {
        remote_position_norm: None,
        ..base
    });
    assert_eq!(no_position.presentation, CursorPresentation::NativeLocal);
    assert!(!no_position.hide_native);
    assert_eq!(no_position.overlay, None);
}
