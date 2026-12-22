//! 查看方单光标渲染裁决测试：验证领域层 `resolve_viewer_cursor_decision` 在各种
//! 采集形态、呈现模式、原生隐藏失败与连接代次切换下的单光标不变量。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{CursorBitmap, resolve_viewer_cursor_decision};
use nndesk_domain::{
    CursorCaptureMode, CursorFallbackReason, CursorMode, CursorOverlayPlacement,
    CursorPresentation, ViewerCursorDecisionInput,
};
use nndesk_ui::bridge::ViewerCursorSnapshot;
use nndesk_ui::session::cursor_presentation::{
    LocalCursorContext, decision_has_overlay, decision_hides_native, format_cursor_fallback_note,
    resolve_cursor_decision,
};

/// 构造一个所有者本地上下文均处于「可渲染自定义光标」的基准状态。
fn base_local() -> LocalCursorContext {
    LocalCursorContext {
        is_streaming: true,
        window_active: true,
        pointer_in_video: true,
        pointer_over_local_ui: false,
        view_only: false,
        requested_mode: CursorMode::DesktopLocal,
        native_hide_supported: true,
        native_hide_failed: false,
        pointer_lock_active: false,
    }
}

/// 构造携带有效位图的 Separate 主机快照。
fn separate_snapshot_with_shape() -> ViewerCursorSnapshot {
    ViewerCursorSnapshot {
        capture_mode: CursorCaptureMode::Separate,
        confirmed_presentation: CursorPresentation::LocalOverlay,
        remote_visible: Some(true),
        remote_position_norm: Some((32768, 32768)),
        active_shape: Some(Arc::new(CursorBitmap {
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_pixels: vec![0xFF; 16],
        })),
        fallback_reason: None,
        generation: 1,
    }
}

#[test]
fn embedded_capture_hides_native_without_overlay_regardless_of_shape() {
    // Embedded 采集形态（macOS SCK / Wayland PipeWire）：即使存在形状缓存也绝不叠加，
    // hide_native=true 且 overlay=None，从源头杜绝「画面内烘焙 + 自定义叠加」双光标。
    let mut remote = separate_snapshot_with_shape();
    remote.capture_mode = CursorCaptureMode::Embedded;
    remote.confirmed_presentation = CursorPresentation::EmbeddedVideo;

    let decision = resolve_cursor_decision(&base_local(), &remote);
    assert_eq!(
        decision.presentation,
        CursorPresentation::EmbeddedVideo,
        "Embedded 采集必须呈现为 EmbeddedVideo"
    );
    assert!(decision.hide_native, "Embedded 采集必须隐藏本地原生光标");
    assert!(
        decision.overlay.is_none(),
        "Embedded 采集绝不允许自定义叠加，与形状缓存无关"
    );

    // 无形状缓存时行为完全一致，不依赖 has_active_shape。
    remote.active_shape = None;
    let decision_no_shape = resolve_cursor_decision(&base_local(), &remote);
    assert_eq!(decision_no_shape, decision);
}

#[test]
fn game_relative_locked_hides_native_without_overlay() {
    let mut local = base_local();
    local.requested_mode = CursorMode::GameRelativeLocked;
    let decision = resolve_cursor_decision(&local, &separate_snapshot_with_shape());
    assert_eq!(decision.presentation, CursorPresentation::Hidden);
    assert!(decision.hide_native);
    assert!(decision.overlay.is_none());

    // 指针锁激活时同样强制隐藏，与请求模式无关。
    let mut local_locked = base_local();
    local_locked.pointer_lock_active = true;
    let decision_locked = resolve_cursor_decision(&local_locked, &separate_snapshot_with_shape());
    assert_eq!(decision_locked.presentation, CursorPresentation::Hidden);
    assert!(decision_locked.hide_native);
    assert!(decision_locked.overlay.is_none());
}

#[test]
fn separate_host_explicit_invisible_never_pops_native_cursor() {
    // Separate 主机明确上报 remote_visible=false：隐藏原生光标且不叠加，
    // 绝不把本地 OS 光标重新弹出。
    let mut remote = separate_snapshot_with_shape();
    remote.remote_visible = Some(false);

    let decision = resolve_cursor_decision(&base_local(), &remote);
    assert_eq!(decision.presentation, CursorPresentation::Hidden);
    assert!(decision.hide_native);
    assert!(decision.overlay.is_none());
}

#[test]
fn remote_rendered_uses_authoritative_normalized_position() {
    // RemoteRendered + Separate + 权威归一化坐标：RemoteOverlay 于映射坐标绘制。
    let mut local = base_local();
    local.requested_mode = CursorMode::RemoteRendered;

    let decision = resolve_cursor_decision(&local, &separate_snapshot_with_shape());
    assert_eq!(decision.presentation, CursorPresentation::RemoteOverlay);
    assert!(decision.hide_native);
    assert_eq!(
        decision.overlay,
        Some(CursorOverlayPlacement::RemoteNormalized {
            x_norm: 32768,
            y_norm: 32768,
        })
    );

    // 无权威坐标时回退为 LocalPointer 叠加。
    let mut remote_no_pos = separate_snapshot_with_shape();
    remote_no_pos.remote_position_norm = None;
    let decision_no_pos = resolve_cursor_decision(&local, &remote_no_pos);
    assert_eq!(
        decision_no_pos.presentation,
        CursorPresentation::LocalOverlay
    );
    assert_eq!(
        decision_no_pos.overlay,
        Some(CursorOverlayPlacement::LocalPointer)
    );
}

#[test]
fn native_hide_failed_forbids_every_custom_overlay() {
    // 原生隐藏已确认失败：任何请求模式都不得返回自定义叠加，干净回退 NativeLocal。
    let mut local = base_local();
    local.native_hide_failed = true;

    for mode in [
        CursorMode::DesktopLocal,
        CursorMode::Smart,
        CursorMode::RemoteRendered,
    ] {
        local.requested_mode = mode;
        let decision = resolve_cursor_decision(&local, &separate_snapshot_with_shape());
        assert_eq!(
            decision.presentation,
            CursorPresentation::NativeLocal,
            "native_hide_failed 时 {mode:?} 必须回退 NativeLocal"
        );
        assert!(!decision.hide_native);
        assert!(decision.overlay.is_none());
    }
}

#[test]
fn native_hide_unsupported_forbids_overlay() {
    let mut local = base_local();
    local.native_hide_supported = false;
    local.requested_mode = CursorMode::RemoteRendered;

    let decision = resolve_cursor_decision(&local, &separate_snapshot_with_shape());
    assert_eq!(decision.presentation, CursorPresentation::NativeLocal);
    assert!(!decision.hide_native);
    assert!(decision.overlay.is_none());
}

#[test]
fn local_ui_and_inactive_window_always_restore_native() {
    let remote = separate_snapshot_with_shape();

    // 指针悬停本地 UI 浮层：恢复原生光标。
    let mut local_ui = base_local();
    local_ui.pointer_over_local_ui = true;
    let decision_ui = resolve_cursor_decision(&local_ui, &remote);
    assert_eq!(decision_ui.presentation, CursorPresentation::NativeLocal);
    assert!(!decision_ui.hide_native);

    // 窗口失活：恢复原生光标。
    let mut local_inactive = base_local();
    local_inactive.window_active = false;
    let decision_inactive = resolve_cursor_decision(&local_inactive, &remote);
    assert_eq!(
        decision_inactive.presentation,
        CursorPresentation::NativeLocal
    );

    // 非推流阶段：恢复原生光标。
    let mut local_idle = base_local();
    local_idle.is_streaming = false;
    let decision_idle = resolve_cursor_decision(&local_idle, &remote);
    assert_eq!(decision_idle.presentation, CursorPresentation::NativeLocal);

    // 指针移出视频区域且未锁鼠：恢复原生光标。
    let mut local_outside = base_local();
    local_outside.pointer_in_video = false;
    let decision_outside = resolve_cursor_decision(&local_outside, &remote);
    assert_eq!(
        decision_outside.presentation,
        CursorPresentation::NativeLocal
    );
}

#[test]
fn excluded_capture_uses_native_local_even_with_stale_shape() {
    // Excluded 采集形态：即使残留旧形状缓存也必须使用原生本地光标。
    let mut remote = separate_snapshot_with_shape();
    remote.capture_mode = CursorCaptureMode::Excluded;
    remote.confirmed_presentation = CursorPresentation::NativeLocal;

    let decision = resolve_cursor_decision(&base_local(), &remote);
    assert_eq!(decision.presentation, CursorPresentation::NativeLocal);
    assert!(!decision.hide_native);
    assert!(decision.overlay.is_none());
}

#[test]
fn domain_layer_final_gate_rejects_overlay_when_hide_not_confirmed() {
    // 直接调用领域层函数验证最后一道不变量闸门：
    // 任何 future 分支修改都不能绕过「隐藏失败/未隐藏时禁止叠加」。
    let input = ViewerCursorDecisionInput {
        is_streaming: true,
        window_active: true,
        pointer_in_video: true,
        pointer_over_local_ui: false,
        view_only: false,
        requested_mode: CursorMode::RemoteRendered,
        effective_capture_mode: CursorCaptureMode::Separate,
        remote_cursor_visible: Some(true),
        has_active_shape: true,
        remote_position_norm: Some((1000, 1000)),
        native_hide_supported: true,
        native_hide_failed: true,
        pointer_lock_active: false,
    };
    let decision = resolve_viewer_cursor_decision(input);
    assert!(
        decision.overlay.is_none(),
        "native_hide_failed=true 时领域层绝不返回叠加"
    );
    assert!(!decision.hide_native);
}

#[test]
fn fallback_note_surfaces_backend_embedded_only_for_local_request() {
    // 用户请求本地光标但后端仅支持嵌入式： surfaces 简洁中文提示。
    let note = format_cursor_fallback_note(
        CursorMode::DesktopLocal,
        Some(CursorFallbackReason::BackendEmbeddedOnly),
        CursorCaptureMode::Embedded,
    );
    assert_eq!(
        note,
        Some("This host only supports an in-video cursor; the remote cursor is used automatically")
    );

    // 请求远端光标时不提示（符合预期）。
    assert_eq!(
        format_cursor_fallback_note(
            CursorMode::RemoteRendered,
            Some(CursorFallbackReason::BackendEmbeddedOnly),
            CursorCaptureMode::Embedded,
        ),
        None
    );

    // 无降级原因时不提示。
    assert_eq!(
        format_cursor_fallback_note(CursorMode::DesktopLocal, None, CursorCaptureMode::Separate,),
        None
    );
}

#[test]
fn decision_helper_predicates_are_consistent() {
    let local = base_local();
    let remote = separate_snapshot_with_shape();
    let decision = resolve_cursor_decision(&local, &remote);

    // DesktopLocal + Separate + 有形状 + 可隐藏 → LocalOverlay。
    assert_eq!(decision.presentation, CursorPresentation::LocalOverlay);
    assert!(decision_hides_native(&decision));
    assert!(decision_has_overlay(&decision));

    // 辅助判定与决策字段严格一致。
    assert_eq!(decision_hides_native(&decision), decision.hide_native);
    assert_eq!(decision_has_overlay(&decision), decision.overlay.is_some());
}

#[test]
fn generation_change_snapshot_default_is_safe() {
    // 新连接代次的默认快照必须是安全的：Excluded + NativeLocal，任何缺失状态回退原生指针。
    let default_snapshot = ViewerCursorSnapshot::default();
    assert_eq!(default_snapshot.capture_mode, CursorCaptureMode::Excluded);
    assert_eq!(
        default_snapshot.confirmed_presentation,
        CursorPresentation::NativeLocal
    );
    assert!(default_snapshot.active_shape.is_none());
    assert_eq!(default_snapshot.generation, 0);

    let decision = resolve_cursor_decision(&base_local(), &default_snapshot);
    assert_eq!(decision.presentation, CursorPresentation::NativeLocal);
    assert!(!decision.hide_native);
    assert!(decision.overlay.is_none());
}

/// P1-11 回归测试：view-only + 窗口真实激活 + Separate 主机时，
/// 领域层（Stage 2A）以内置观察语义在宿主权威归一化坐标渲染 RemoteOverlay，
/// 且 hide_native=false（原生指针保留用于本地导航），即使没有 FullControl。
#[test]
fn view_only_focused_window_renders_authoritative_remote_overlay() {
    let mut local = base_local();
    local.view_only = true;
    local.window_active = true; // 真实 OS 窗口激活，与 FullControl 无关

    let mut remote = separate_snapshot_with_shape();
    remote.remote_position_norm = Some((12345, 54321));

    let decision = resolve_cursor_decision(&local, &remote);
    assert_eq!(
        decision.presentation,
        CursorPresentation::RemoteOverlay,
        "view-only + 聚焦窗口 + Separate 主机必须渲染权威远端叠加"
    );
    assert!(
        !decision.hide_native,
        "view-only 观察语义下原生指针保留用于本地导航，hide_native 必须为 false"
    );
    assert_eq!(
        decision.overlay,
        Some(CursorOverlayPlacement::RemoteNormalized {
            x_norm: 12345,
            y_norm: 54321,
        }),
        "必须使用宿主权威归一化坐标而非本地指针位置"
    );

    // 窗口失活时不得渲染叠加，回退原生光标（领域层首道守卫）。
    local.window_active = false;
    let decision_inactive = resolve_cursor_decision(&local, &remote);
    assert_eq!(
        decision_inactive.presentation,
        CursorPresentation::NativeLocal,
        "窗口失活时 view-only 也必须回退原生光标"
    );
    assert!(decision_inactive.overlay.is_none());

    // view-only 下 native_hide_failed 不影响观察叠加（hide_native=false 无需隐藏原生指针）。
    local.window_active = true;
    local.native_hide_failed = true;
    let decision_hide_failed = resolve_cursor_decision(&local, &remote);
    assert_eq!(
        decision_hide_failed.presentation,
        CursorPresentation::RemoteOverlay,
        "view-only 观察语义不依赖原生隐藏，native_hide_failed 不得阻止权威坐标叠加"
    );
    assert!(!decision_hide_failed.hide_native);

    // 本地 UI 遮挡时回退原生光标。
    local.native_hide_failed = false;
    local.pointer_over_local_ui = true;
    let decision_ui = resolve_cursor_decision(&local, &remote);
    assert_eq!(
        decision_ui.presentation,
        CursorPresentation::NativeLocal,
        "本地 UI 遮挡时 view-only 必须回退原生光标"
    );
}

/// P1-11 附加：view-only 下远端不可见（remote_visible=false）时领域层返回 Hidden，
/// 且 hide_native=false（不弹出本地光标，也不绘制叠加）。
#[test]
fn view_only_remote_invisible_never_overlays() {
    let mut local = base_local();
    local.view_only = true;

    let mut remote = separate_snapshot_with_shape();
    remote.remote_visible = Some(false);

    let decision = resolve_cursor_decision(&local, &remote);
    assert!(
        decision.overlay.is_none(),
        "远端光标不可见时 view-only 绝不渲染叠加"
    );
    assert_eq!(
        decision.presentation,
        CursorPresentation::Hidden,
        "远端不可见时 view-only 呈现 Hidden"
    );
    assert!(
        !decision.hide_native,
        "view-only 下 hide_native 始终为 false"
    );
}

/// P2-04 回归测试：重复同步同一 Arc<CursorBitmap> 时 RenderImage 重建次数必须为 1，
/// 不随渲染帧数线性增长。
#[test]
fn same_arc_bitmap_preserves_render_image_no_rebuild_per_frame() {
    use nndesk_ui::session::video_canvas::CursorOverlayStore;

    let bitmap = Arc::new(CursorBitmap {
        width: 2,
        height: 2,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![0xFF; 16],
    });

    let mut store = CursorOverlayStore::default();

    // 首次应用：重建计数 = 1。
    store
        .apply_bitmap(1, 100, Arc::clone(&bitmap))
        .expect("first apply");
    assert_eq!(store.rebuild_count(), 1, "首次应用必须重建一次纹理");

    // 重复应用同一个 Arc 100 次：重建计数必须保持 1（Arc::ptr_eq 命中）。
    for _ in 0..100 {
        store
            .apply_bitmap(1, 100, Arc::clone(&bitmap))
            .expect("repeated apply");
    }
    assert_eq!(
        store.rebuild_count(),
        1,
        "同一 Arc 位图重复应用不得触发纹理重建"
    );

    // 不同 Arc 但内容完全相同 + 相同 (binding_generation, shape_id)：也不重建。
    let same_content = Arc::new(CursorBitmap {
        width: 2,
        height: 2,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![0xFF; 16],
    });
    assert!(!Arc::ptr_eq(&bitmap, &same_content));
    store
        .apply_bitmap(1, 100, Arc::clone(&same_content))
        .expect("same content apply");
    assert_eq!(
        store.rebuild_count(),
        1,
        "内容相同且缓存键一致时不得重建纹理"
    );

    // 内容变化：必须重建。
    let different = Arc::new(CursorBitmap {
        width: 2,
        height: 2,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![0x00; 16],
    });
    store
        .apply_bitmap(1, 101, different)
        .expect("different content apply");
    assert_eq!(store.rebuild_count(), 2, "内容变化必须触发纹理重建");

    // binding_generation 变化（切屏重绑）：即使内容相同也必须重建。
    store
        .apply_bitmap(2, 101, Arc::clone(&same_content))
        .expect("generation change apply");
    assert_eq!(
        store.rebuild_count(),
        3,
        "binding_generation 变化必须触发纹理重建"
    );
}
