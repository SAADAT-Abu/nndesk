//! 查看方光标协调器生命周期测试：验证连接代次重置、旧端后端推断、
//! 帧门限呈现迁移提交、显示器退订清理与原生隐藏确认标志的跨代隔离。
//!
//! @author kongweiguang

use nndesk_application::{ViewerCursorCoordinator, ViewerDecisionContext};
use nndesk_domain::{CursorCaptureMode, CursorFallbackReason, CursorMode, CursorPresentation};
use nndesk_protocol::{
    CursorBitmap, CursorPresentationUpdate, CursorShapeUpdate, CursorStateUpdate, CursorStreamScope,
};

/// 构造指定显示器的流 Scope。
fn display_scope(display_id: u16, binding_generation: u64) -> CursorStreamScope {
    CursorStreamScope::Display {
        display_id,
        binding_generation,
    }
}

/// 构造一个有效的 2x2 RGBA 光标位图。
fn make_bitmap() -> CursorBitmap {
    CursorBitmap {
        width: 2,
        height: 2,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![0xFF; 16],
    }
}

/// 构造本地决策上下文：推流中、窗口激活、指针在视频内、支持原生隐藏。
fn active_context() -> ViewerDecisionContext {
    ViewerDecisionContext {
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

#[test]
fn connection_reset_clears_all_display_state_and_shape_cache() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.set_peer_capabilities(true, Some("DXGI"));

    // 在代次 1 下喂入呈现迁移与状态。
    coord.reset_for_connection(1);
    let update = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::RemoteRendered,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::RemoteOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_update(update, 0));
    let state = CursorStateUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        sequence: 1,
        visible: true,
        x_norm: 100,
        y_norm: 200,
        shape_id: 42,
        shape: Some(make_bitmap()),
    };
    assert!(coord.on_cursor_state(state));
    assert!(coord.current_shape(0).is_some());
    assert_eq!(coord.effective_capture_mode(0), CursorCaptureMode::Separate);

    // 重连到代次 2：所有流状态、待迁移队列与形状缓存必须清空。
    coord.reset_for_connection(2);
    assert_eq!(coord.connection_generation(), 2);
    assert!(
        coord.current_shape(0).is_none(),
        "重连后旧代次形状缓存不得残留"
    );
    assert_eq!(
        coord.remote_visibility(0),
        None,
        "重连后旧代次可见性不得残留"
    );
    assert_eq!(
        coord.remote_position_norm(0),
        None,
        "重连后旧代次坐标不得残留"
    );
    // 现代协议已协商但无确认状态时，采集形态回退 Excluded。
    assert_eq!(coord.effective_capture_mode(0), CursorCaptureMode::Excluded);
}

#[test]
fn legacy_backend_inference_enables_embedded_for_sck_and_pipewire() {
    // <= v0.1.30 macOS "SCK" 主机：旧端无现代能力位，按后端标签推断 Embedded。
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(false, Some("SCK"));
    assert_eq!(
        coord.effective_capture_mode(0),
        CursorCaptureMode::Embedded,
        "SCK 旧端必须推断为 Embedded 采集形态"
    );

    // Linux "PipeWire" 旧端同样推断 Embedded。
    let mut coord_pw = ViewerCursorCoordinator::new();
    coord_pw.reset_for_connection(1);
    coord_pw.set_peer_capabilities(false, Some("PipeWire"));
    assert_eq!(
        coord_pw.effective_capture_mode(0),
        CursorCaptureMode::Embedded,
        "PipeWire 旧端必须推断为 Embedded 采集形态"
    );

    // Windows "DXGI" 旧端推断 Separate。
    let mut coord_dxgi = ViewerCursorCoordinator::new();
    coord_dxgi.reset_for_connection(1);
    coord_dxgi.set_peer_capabilities(false, Some("DXGI"));
    assert_eq!(
        coord_dxgi.effective_capture_mode(0),
        CursorCaptureMode::Separate
    );

    // 未知后端标签保守返回 Excluded。
    let mut coord_unknown = ViewerCursorCoordinator::new();
    coord_unknown.reset_for_connection(1);
    coord_unknown.set_peer_capabilities(false, Some("UnknownBackend"));
    assert_eq!(
        coord_unknown.effective_capture_mode(0),
        CursorCaptureMode::Excluded
    );
}

#[test]
fn legacy_cursor_shape_feeds_coordinator_when_modern_not_negotiated() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(false, Some("DXGI"));

    let shape = CursorShapeUpdate {
        shape_id: 7,
        visible: true,
        width: 2,
        height: 2,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![0xFF; 16],
    };
    assert!(
        coord.on_legacy_cursor_shape(0, shape),
        "旧端形状消息必须被协调器接受"
    );
    assert!(coord.current_shape(0).is_some());
    assert_eq!(coord.remote_visibility(0), Some(true));
    assert_eq!(coord.effective_capture_mode(0), CursorCaptureMode::Separate);

    // 现代协议已协商时拒绝旧版形状消息混入，避免双 Ownership。
    let mut coord_modern = ViewerCursorCoordinator::new();
    coord_modern.reset_for_connection(1);
    coord_modern.set_peer_capabilities(true, Some("DXGI"));
    let shape2 = CursorShapeUpdate {
        shape_id: 8,
        visible: true,
        width: 2,
        height: 2,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_pixels: vec![0xFF; 16],
    };
    assert!(
        !coord_modern.on_legacy_cursor_shape(0, shape2),
        "现代协议协商后必须拒绝旧版形状消息"
    );
}

#[test]
fn presentation_update_waits_for_frame_boundary_before_commit() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    // 呈现迁移要求在帧 100 生效，当前已呈现帧为 50：必须入队等待。
    let update = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::RemoteRendered,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::RemoteOverlay,
        effective_from_frame_seq: 100,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_update(update, 50));
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::NativeLocal,
        "未到帧门限时不得提前提交呈现迁移"
    );

    // 帧 99 呈现：仍未到门限。
    assert!(!coord.on_frame_presented(0, 99));
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::NativeLocal
    );

    // 帧 100 呈现：恰好到达门限，提交迁移。
    assert!(coord.on_frame_presented(0, 100));
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::RemoteOverlay
    );
    assert_eq!(coord.effective_capture_mode(0), CursorCaptureMode::Separate);
}

#[test]
fn clear_display_removes_all_cursor_state_for_that_display() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    let update = CursorPresentationUpdate {
        stream: display_scope(1, 0),
        epoch: 1,
        requested_mode: CursorMode::RemoteRendered,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::RemoteOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_update(update, 0));
    let state = CursorStateUpdate {
        stream: display_scope(1, 0),
        epoch: 1,
        sequence: 1,
        visible: true,
        x_norm: 100,
        y_norm: 200,
        shape_id: 42,
        shape: Some(make_bitmap()),
    };
    assert!(coord.on_cursor_state(state));
    assert!(coord.current_shape(1).is_some());

    // 退订显示器 1：该显示器的全部光标状态必须清空，但不影响其他显示器。
    coord.clear_display(1);
    assert!(coord.current_shape(1).is_none());
    assert_eq!(coord.remote_visibility(1), None);
    assert_eq!(
        coord.confirmed_presentation(1),
        CursorPresentation::NativeLocal
    );
}

#[test]
fn coordinator_decide_combines_local_context_with_confirmed_remote_state() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    let update = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_update(update, 0));
    let state = CursorStateUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        sequence: 1,
        visible: true,
        x_norm: 100,
        y_norm: 200,
        shape_id: 42,
        shape: Some(make_bitmap()),
    };
    assert!(coord.on_cursor_state(state));

    // 活跃上下文 + Separate + 有形状 + 可隐藏 → LocalOverlay。
    let decision = coord.decide(0, active_context());
    assert_eq!(decision.presentation, CursorPresentation::LocalOverlay);
    assert!(decision.hide_native);
    assert!(decision.overlay.is_some());

    // 原生隐藏失败 → 回退 NativeLocal，绝不叠加。
    let mut failed_ctx = active_context();
    failed_ctx.native_hide_failed = true;
    let decision_failed = coord.decide(0, failed_ctx);
    assert_eq!(
        decision_failed.presentation,
        CursorPresentation::NativeLocal
    );
    assert!(decision_failed.overlay.is_none());

    // 窗口失活 → 回退 NativeLocal。
    let mut inactive_ctx = active_context();
    inactive_ctx.window_active = false;
    let decision_inactive = coord.decide(0, inactive_ctx);
    assert_eq!(
        decision_inactive.presentation,
        CursorPresentation::NativeLocal
    );
}

#[test]
fn fallback_reason_is_exposed_for_ui_status_note() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("SCK"));

    let update = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Embedded,
        effective_mode: CursorPresentation::EmbeddedVideo,
        effective_from_frame_seq: 0,
        fallback_reason: Some(CursorFallbackReason::BackendEmbeddedOnly),
    };
    assert!(coord.on_presentation_update(update, 0));
    assert_eq!(
        coord.fallback_reason(0),
        Some(CursorFallbackReason::BackendEmbeddedOnly),
        "降级原因必须透传供 UI 展示状态提示"
    );
}

#[test]
fn stale_epoch_updates_are_rejected_after_newer_commit() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    // 先提交 epoch=2 的迁移。
    let update_v2 = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 2,
        requested_mode: CursorMode::RemoteRendered,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::RemoteOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_update(update_v2, 0));

    // 迟到的 epoch=1 迁移必须被拒绝。
    let update_v1 = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Embedded,
        effective_mode: CursorPresentation::EmbeddedVideo,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(
        !coord.on_presentation_update(update_v1, 0),
        "低 epoch 迁移不得覆盖已确认的新 epoch"
    );
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::RemoteOverlay
    );
}

#[test]
fn binding_generation_change_replaces_display_state() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    // binding_generation=0 的旧流状态。
    let update_old = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_update(update_old, 0));

    // binding_generation=1 的新流（切屏重绑）：必须替换旧状态。
    let update_new = CursorPresentationUpdate {
        stream: display_scope(0, 1),
        epoch: 1,
        requested_mode: CursorMode::RemoteRendered,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::RemoteOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(
        coord.on_presentation_update(update_new, 0),
        "更高 binding_generation 必须替换旧流状态"
    );
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::RemoteOverlay
    );

    // 迟到的旧 binding_generation=0 消息必须被拒绝。
    let update_stale = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 2,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Embedded,
        effective_mode: CursorPresentation::EmbeddedVideo,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(
        !coord.on_presentation_update(update_stale, 0),
        "低 binding_generation 的迟到消息必须被拒绝"
    );
}

/// P2-01 回归测试：代次 1 已呈现到帧 50,000，重连到代次 2 后，
/// 新代次迁移的 `effective_from_frame_seq = 1` 绝不能被旧代次的大帧号提前满足。
///
/// 验证点：`reset_for_connection` 后协调器不保留任何帧序号状态；
/// 调用方（`LiveViewerSession::reset_cursor_coordinator_for_connection`）必须同步清空
/// `per_display_presented_frame_seqs`，使新代次的 `current_presented_frame_seq` 从 0 起算。
#[test]
fn generation_reset_prevents_stale_frame_seq_premature_commit() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.set_peer_capabilities(true, Some("DXGI"));

    // ===== 代次 1：已呈现到帧 50,000 =====
    coord.reset_for_connection(1);
    let update_gen1 = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    // 代次 1 中 current_presented_frame_seq = 50,000，迁移立即提交。
    assert!(coord.on_presentation_update(update_gen1, 50_000));
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::LocalOverlay
    );

    // ===== 重连到代次 2：协调器状态全部清空 =====
    coord.reset_for_connection(2);
    assert_eq!(coord.connection_generation(), 2);
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::NativeLocal,
        "重连后确认呈现必须重置为 NativeLocal"
    );

    // 代次 2 的新迁移要求在帧 1 生效。
    // 关键：调用方清空 per_display_presented_frame_seqs 后，
    // current_presented_frame_seq 应为 0（而非旧代次的 50,000）。
    let current_frame_seq_gen2 = 0u64; // 模拟清空后的状态
    let update_gen2 = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::RemoteRendered,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::RemoteOverlay,
        effective_from_frame_seq: 1,
        fallback_reason: None,
    };
    // current=0 < effective_from=1：必须入队等待，不得立即提交。
    assert!(coord.on_presentation_update(update_gen2, current_frame_seq_gen2));
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::NativeLocal,
        "新代次帧 0 不得提前满足 effective_from_frame_seq=1 的门限"
    );

    // 如果错误地残留了旧代次的 50,000，上面的断言就会失败（会立即提交）。
    // 现在模拟新代次首帧呈现（frame_seq=1）：门限满足，迁移提交。
    assert!(coord.on_frame_presented(0, 1));
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::RemoteOverlay,
        "新代次帧 1 呈现后必须提交迁移"
    );
}

/// P1-06 回归测试：Windows `ShowCursor` 精确算术还原（生产函数注入模拟计数器）。
///
/// 通过 `run_show_cursor_visibility_op` 注入模拟的 Win32 显示计数器，
/// 验证 100 次连续 hide/restore 循环后计数零漂移，且恢复时绝不多余调用一次 `ShowCursor(TRUE)`。
#[test]
fn windows_show_cursor_exact_arithmetic_zero_drift_over_100_cycles() {
    use nndesk_desktop::session_bridge::run_show_cursor_visibility_op;
    use std::cell::Cell;

    // 模拟 Win32 显示计数器：ShowCursor(TRUE) 返回递增后的值，ShowCursor(FALSE) 返回递减后的值。
    let counter = Cell::new(0i32);
    let mut show_cursor = |b_show: bool| -> i32 {
        let current = counter.get();
        let next = if b_show { current + 1 } else { current - 1 };
        counter.set(next);
        next
    };

    // 场景 1：初始 +2 → 隐藏需 3 次递减到 -1 → 恢复精确 3 次递增回 +2（零漂移）。
    counter.set(2);
    let (decrements, hidden) = run_show_cursor_visibility_op(false, 0, 64, &mut show_cursor);
    assert!(hidden, "初始 +2 时必须成功隐藏");
    assert_eq!(decrements, 3, "初始 +2 需精确 3 次递减");
    assert_eq!(counter.get(), -1, "隐藏后计数必须为 -1");

    let (_, restored) = run_show_cursor_visibility_op(true, decrements, 64, &mut show_cursor);
    assert!(restored, "恢复必须确认成功");
    assert_eq!(counter.get(), 2, "恢复后必须精确回到 +2，零漂移");

    // 场景 2：owned <= 0 时恢复不得调用 ShowCursor（避免 +1 漂移）。
    counter.set(5);
    let calls_before = Cell::new(0u32);
    let mut counting_show = |b_show: bool| -> i32 {
        calls_before.set(calls_before.get() + 1);
        show_cursor(b_show)
    };
    let (increments, restored2) = run_show_cursor_visibility_op(true, 0, 64, &mut counting_show);
    assert!(restored2);
    assert_eq!(increments, 0, "owned=0 时不得执行任何递增");
    assert_eq!(calls_before.get(), 0, "owned<=0 时绝不调用 ShowCursor");
    assert_eq!(counter.get(), 5, "owned<=0 时计数不得变化");

    // 场景 3：100 次连续 hide/restore 循环，计数必须零漂移。
    // 注意：初始计数为负（已隐藏）时 restore 返回 false（光标仍隐藏）
    // 但计数仍must零漂移——我们的债务已精确清偿。
    for initial in [0i32, 1, 5, -3] {
        counter.set(initial);
        for _ in 0..100 {
            let (dec, hid) = run_show_cursor_visibility_op(false, 0, 64, &mut show_cursor);
            assert!(hid, "初始 {initial} 时隐藏必须成功");
            let (_, _res) = run_show_cursor_visibility_op(true, dec, 64, &mut show_cursor);
            // 无论 restore 是否确认可见（初始已隐藏时返回 false），
            // 计数都必须精确回到初始值，零漂移。
            assert_eq!(
                counter.get(),
                initial,
                "初始 {initial} 经过 hide/restore 后必须零漂移"
            );
        }
    }

    // 场景 4：达到迭代上限仍未隐藏 → 返回失败且回滚本次递减。
    counter.set(i32::MAX);
    let (dec4, hidden4) = run_show_cursor_visibility_op(false, 0, 2, &mut show_cursor);
    assert!(!hidden4, "计数极大时达到上限必须返回失败");
    assert_eq!(dec4, 0, "失败时返回 0（已回滚）");
    assert_eq!(counter.get(), i32::MAX, "失败回滚后计数必须恢复原值");
}

/// P1-08 回归测试：macOS 深度状态机（生产函数注入模拟 CGError）。
///
/// 覆盖：失败 hide → 重试成功；失败 show → 保持隐藏 → 重试精确清偿剩余深度，零未匹配 show。
#[test]
fn macos_cursor_depth_state_machine_failed_hide_show_recovery() {
    use nndesk_desktop::session_bridge::run_macos_cursor_depth_op;
    use std::cell::Cell;

    // 场景 1：hide 失败 → 深度不变，返回 false；重试成功 → 深度 +1。
    let hide_calls = Cell::new(0u32);
    let mut hide_fail_once = || -> i32 {
        hide_calls.set(hide_calls.get() + 1);
        if hide_calls.get() == 1 { 1 } else { 0 } // 第一次失败，之后成功
    };
    let mut show_ok = || -> i32 { 0 };

    let (depth, ok) = run_macos_cursor_depth_op(false, 0, &mut hide_fail_once, &mut show_ok);
    assert!(!ok, "第一次 hide 失败必须返回 false");
    assert_eq!(depth, 0, "hide 失败不得增加深度");

    let (depth2, ok2) = run_macos_cursor_depth_op(false, depth, &mut hide_fail_once, &mut show_ok);
    assert!(ok2, "重试 hide 必须成功");
    assert_eq!(depth2, 1, "hide 成功后深度必须为 1");

    // 场景 2：show 第一次失败 → 保留深度返回 false；重试成功 → 深度归零。
    let show_calls = Cell::new(0u32);
    let mut show_fail_once = || -> i32 {
        show_calls.set(show_calls.get() + 1);
        if show_calls.get() == 1 { 1 } else { 0 }
    };
    let mut hide_ok = || -> i32 { 0 };

    let (depth3, ok3) = run_macos_cursor_depth_op(true, depth2, &mut hide_ok, &mut show_fail_once);
    assert!(!ok3, "第一次 show 失败必须返回 false");
    assert_eq!(depth3, 1, "show 失败必须保留剩余深度");

    let (depth4, ok4) = run_macos_cursor_depth_op(true, depth3, &mut hide_ok, &mut show_fail_once);
    assert!(ok4, "重试 show 必须成功");
    assert_eq!(depth4, 0, "重试后深度必须归零");

    // 场景 3：多层深度下部分 show 失败 → 精确保留剩余深度。
    // 深度 3，前 2 次 show 成功、第 3 次失败 → 剩余深度 1。
    let show_remaining = Cell::new(3u32);
    let mut show_fail_third = || -> i32 {
        let remaining = show_remaining.get();
        show_remaining.set(remaining.saturating_sub(1));
        if remaining == 1 { 1 } else { 0 } // 最后一次失败
    };
    let (depth5, ok5) = run_macos_cursor_depth_op(true, 3, &mut hide_ok, &mut show_fail_third);
    assert!(!ok5, "部分 show 失败必须返回 false");
    assert_eq!(depth5, 1, "必须精确保留未清偿的剩余深度 1");

    // 重试清偿剩余深度 1。
    let mut show_always_ok = || -> i32 { 0 };
    let (depth6, ok6) = run_macos_cursor_depth_op(true, depth5, &mut hide_ok, &mut show_always_ok);
    assert!(ok6);
    assert_eq!(depth6, 0, "重试后必须精确清偿至零，零未匹配 show");

    // 场景 4：深度为 0 时 show 直接成功，不调用 show_fn。
    let show_call_count = Cell::new(0u32);
    let mut show_counting = || -> i32 {
        show_call_count.set(show_call_count.get() + 1);
        0
    };
    let (depth7, ok7) = run_macos_cursor_depth_op(true, 0, &mut hide_ok, &mut show_counting);
    assert!(ok7);
    assert_eq!(depth7, 0);
    assert_eq!(show_call_count.get(), 0, "深度已为 0 时不得调用 show_fn");
}

/// P2-02 回归测试：UI 呈现帧 N 后，控制泵以 `None` 帧号应用
/// `CursorPresentationUpdate { effective_from_frame_seq: N }`，
/// 迁移必须在静态桌面（无帧 N+1）上立即生效——依赖协调器内部帧水位而非独立 mutex。
#[test]
fn presentation_uses_internal_frame_watermark_without_lost_wakeup() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    // UI 先呈现帧 N=100（通过 on_frame_presented 推进协调器内部水位）。
    // 此时尚无任何.pending 迁移，on_frame_presented 返回 false 但水位已记录。
    assert!(!coord.on_frame_presented(0, 100));

    // 控制泵随后收到迁移，effective_from_frame_seq = 100，传 None 帧号。
    // 协调器内部水位已是 100，迁移必须立即提交（静态桌面无需等待帧 101）。
    let update = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::RemoteRendered,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::RemoteOverlay,
        effective_from_frame_seq: 100,
        fallback_reason: None,
    };
    assert!(
        coord.on_presentation_changed(update, None),
        "迁移必须被接受"
    );
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::RemoteOverlay,
        "内部帧水位已满足门限，迁移必须立即提交，不得出现 lost wakeup"
    );

    // 反向场景：迁移先到（帧门限 200），UI 尚未呈现到 200。
    let update2 = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 2,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Embedded,
        effective_mode: CursorPresentation::EmbeddedVideo,
        effective_from_frame_seq: 200,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_changed(update2, None));
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::RemoteOverlay,
        "帧水位 100 < 门限 200，迁移必须入队等待"
    );

    // UI 呈现帧 200：内部水位推进，迁移立即提交。
    assert!(coord.on_frame_presented(0, 200));
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::EmbeddedVideo,
        "帧 200 呈现后迁移必须立即提交"
    );
}

/// P1-09 回归测试：宿主回滚拒绝 GameRelativeLocked 时，
/// 查看方必须将 profile.cursor_mode 调和回宿主确认的 DesktopLocal。
///
/// 由于 LiveViewerSession 需要完整传输环境，此处验证协调器层面的前置条件：
/// 宿主重发的 CursorPresentationUpdate 携带保留的 requested_mode，
/// 且 epoch 单调递增，协调器接受后 confirmed_presentation 反映宿主权威状态。
#[test]
fn host_rollback_reannouncement_with_retained_requested_mode() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    // 宿主初始确认 DesktopLocal（epoch 1）。
    let initial = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_changed(initial, Some(0)));
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::LocalOverlay
    );

    // 查看方乐观请求 GameRelativeLocked，宿主候选重建失败后回滚：
    // 重发 CursorPresentationUpdate携带保留的 requested_mode = DesktopLocal（epoch 2 更新）。
    let rollback = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 2,
        requested_mode: CursorMode::DesktopLocal, // 宿主保留的模式（拒绝了 GameRelativeLocked）
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: Some(CursorFallbackReason::ShapeUnavailable),
    };
    assert!(
        coord.on_presentation_changed(rollback, Some(0)),
        "宿主回滚重发必须被接受"
    );
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::LocalOverlay,
        "回滚后确认呈现必须仍为 LocalOverlay"
    );
    assert_eq!(
        coord.fallback_reason(0),
        Some(CursorFallbackReason::ShapeUnavailable),
        "回滚原因必须透传供 UI 展示"
    );

    // 验证协调器接受宿主回滚重发，confirmed 状态与降级原因正确更新。
    // 注意：P1-09 的实际修复在 LiveViewerSession::reconcile_cursor_mode_from_host
    // （更新 request.profile.cursor_mode），而非协调器 decide()——
    // decide() 对 LocalOverlay 不覆盖乐观 requested_mode 属于领域层既有语义。
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::LocalOverlay,
        "回滚后确认呈现必须仍为 LocalOverlay"
    );
}

/// P1-01 桌面回归测试：旧版 PeerCapabilitiesExt("SCK")/("PipeWire") 后，
/// 即使连续 5 次帧呈现且零光标元数据，effective_capture_mode 必须保持 Embedded，
/// 且 decide() 必须保持 hide_native = true（画面内烘焙光标 + 隐藏原生光标，零双光标）。
#[test]
fn legacy_sck_pipewire_embedded_persists_across_frames_without_metadata() {
    for backend in ["SCK", "PipeWire"] {
        let mut coord = ViewerCursorCoordinator::new();
        coord.reset_for_connection(1);
        // 旧端不支持现代光标协议，按后端标签推断采集形态。
        coord.set_peer_capabilities(false, Some(backend));

        assert_eq!(
            coord.effective_capture_mode(0),
            CursorCaptureMode::Embedded,
            "{backend} 旧端必须推断为 Embedded"
        );

        // 连续 5 次帧呈现，零光标元数据（无 CursorState / CursorShape）。
        for frame_seq in 1..=5u64 {
            coord.on_frame_presented(0, frame_seq);
            assert_eq!(
                coord.effective_capture_mode(0),
                CursorCaptureMode::Embedded,
                "{backend} 第 {frame_seq} 帧后采集形态必须保持 Embedded"
            );

            // decide() 必须保持 hide_native = true：画面内已有烘焙光标，
            // 隐藏原生光标防止双光标。
            let decision = coord.decide(0, active_context());
            assert!(
                decision.hide_native,
                "{backend} 第 {frame_seq} 帧 decide() 必须 hide_native = true"
            );
            assert!(
                decision.overlay.is_none(),
                "{backend} Embedded 采集绝不允许自定义叠加"
            );
        }
    }
}

/// P1-03 回归测试 A：副屏公告 DesktopLocal 不得覆盖主屏的 GameRelativeLocked。
///
/// 验证点：confirmed_presentation_epoch 按 display_id 隔离，
/// 副屏（display_id=1）的提交 epoch 不影响主屏（display_id=0）的调和门禁。
#[test]
fn secondary_display_announcement_does_not_overwrite_primary_mode() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    // 主屏（display 0）确认 GameRelativeLocked 对应的 Hidden 呈现（epoch 1）。
    let primary = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::GameRelativeLocked,
        capture_mode: CursorCaptureMode::Excluded,
        effective_mode: CursorPresentation::Hidden,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_changed(primary, Some(0)));
    assert_eq!(
        coord.confirmed_presentation_epoch(0),
        Some(1),
        "主屏必须有已提交 epoch"
    );

    // 副屏（display 1）公告 DesktopLocal（epoch 1，独立流）。
    let secondary = CursorPresentationUpdate {
        stream: display_scope(1, 0),
        epoch: 1,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_changed(secondary, Some(0)));

    // 主屏的 confirmed epoch 不受副屏影响。
    assert_eq!(
        coord.confirmed_presentation_epoch(0),
        Some(1),
        "副屏公告不得改变主屏的 confirmed epoch"
    );
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::Hidden,
        "副屏公告不得覆盖主屏的确认呈现"
    );
    // 副屏有自己独立的 confirmed epoch。
    assert_eq!(coord.confirmed_presentation_epoch(1), Some(1));
}

/// P1-03 回归测试 B：挂起的未来帧主屏更新在帧真正提交前不得触发调和。
///
/// 验证点：on_presentation_changed 将更新入队（effective_from_frame_seq 未来），
/// 此时 confirmed_presentation_epoch 仍为旧值（或 None），调和门禁不得放行。
#[test]
fn pending_future_frame_primary_update_does_not_commit_until_frame_arrives() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    // 主屏初始确认 LocalOverlay（epoch 1，帧 0 立即提交）。
    let initial = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_changed(initial, Some(0)));
    assert_eq!(coord.confirmed_presentation_epoch(0), Some(1));

    // 新迁移要求在帧 100 生效（当前水位 0）：入队等待，不立即提交。
    let pending = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 2,
        requested_mode: CursorMode::DesktopLocal, // 宿主回滚保留模式
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 100,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_changed(pending, None));
    // 关键：更新已接受但尚未提交，confirmed epoch 仍为 1（不是 2）。
    assert_eq!(
        coord.confirmed_presentation_epoch(0),
        Some(1),
        "挂起的未来帧更新不得提前推进 confirmed epoch"
    );
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::LocalOverlay,
        "挂起期间确认呈现不得变化"
    );

    // 帧 100 呈现后，挂起迁移提升提交。
    assert!(coord.on_frame_presented(0, 100));
    assert_eq!(
        coord.confirmed_presentation_epoch(0),
        Some(2),
        "帧 100 呈现后 confirmed epoch 必须推进到 2"
    );
}

/// P1-03 回归测试 C：请求前的迟到公告（epoch <= floor）不得回退进行中的用户请求，
/// 而严格更新的已提交 epoch（宿主回滚）必须触发调和。
///
/// 验证点：confirmed_presentation_epoch 的单调性保证旧 epoch 更新被协调器拒绝，
/// 因而「迟到公告」在协调器层面已被过滤；epoch floor 门禁在 LiveViewerSession 层
/// 提供第二道防线（本测试验证协调器层面的 epoch 单调性前置条件）。
#[test]
fn stale_epoch_announcement_rejected_before_reconciliation_gate() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    // 主屏确认 epoch 5（模拟用户请求 GameRelativeLocked 后宿主接受）。
    let committed = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 5,
        requested_mode: CursorMode::GameRelativeLocked,
        capture_mode: CursorCaptureMode::Excluded,
        effective_mode: CursorPresentation::Hidden,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(coord.on_presentation_changed(committed, Some(0)));
    assert_eq!(coord.confirmed_presentation_epoch(0), Some(5));

    // 迟到的旧公告（epoch 3，请求前的状态）：协调器必须拒绝。
    let stale = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 3,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    assert!(
        !coord.on_presentation_changed(stale, Some(0)),
        "低 epoch 的迟到公告必须被协调器拒绝"
    );
    assert_eq!(
        coord.confirmed_presentation_epoch(0),
        Some(5),
        "迟到公告不得回退 confirmed epoch"
    );
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::Hidden,
        "迟到公告不得覆盖确认呈现"
    );

    // 严格更新的宿主回滚（epoch 6 > floor 5）：必须接受并提交。
    let rollback = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 6,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: Some(CursorFallbackReason::ShapeUnavailable),
    };
    assert!(
        coord.on_presentation_changed(rollback, Some(0)),
        "严格更新的回滚公告必须被接受"
    );
    assert_eq!(coord.confirmed_presentation_epoch(0), Some(6));
    assert_eq!(
        coord.confirmed_presentation(0),
        CursorPresentation::LocalOverlay,
        "回滚后确认呈现必须更新为 LocalOverlay"
    );
}

/// P1-01 Mandatory 回归测试：Wave 5A `.._committed` API 的精确提交流程。
///
/// 场景：Epoch 1 提交 DesktopLocal → 用户请求 GameRelativeLocked（floor=1）→
/// 宿主拒绝并发送 Epoch 2（DesktopLocal，effective_from_frame_seq=100）→
/// 在帧 100 到达前（pending）不得调和 → 帧 100 呈现后提交 Epoch 2 并返回精确的
/// CommittedCursorPresentation → 调和 profile.cursor_mode 耐久翻回 DesktopLocal。
#[test]
fn committed_presentation_drives_reconciliation_on_both_paths() {
    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(1);
    coord.set_peer_capabilities(true, Some("DXGI"));

    // ===== 步骤 1：Epoch 1 提交 DesktopLocal =====
    let epoch1 = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    let (accepted, committed) = coord.on_presentation_changed_committed(epoch1, Some(0));
    assert!(accepted);
    let committed1 = committed.expect("Epoch 1 立即提交必须返回 CommittedCursorPresentation");
    assert_eq!(committed1.display_id, 0);
    assert_eq!(committed1.epoch, 1);
    assert_eq!(committed1.requested_mode, CursorMode::DesktopLocal);

    // ===== 步骤 2：用户请求 GameRelativeLocked（floor = 1）=====
    // （floor 由 LiveViewerSession::remember_profile 记录，此处模拟门禁语义）
    let request_floor: u64 = committed1.epoch; // = 1

    // ===== 步骤 3：宿主拒绝，发送 Epoch 2（DesktopLocal，effective_from_frame_seq=100）=====
    // 帧 100 尚未到达 → Pending，on_presentation_changed_committed 返回 (true, None)。
    let epoch2_pending = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 2,
        requested_mode: CursorMode::DesktopLocal, // 宿主保留模式（拒绝 GameRelativeLocked）
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 100,
        fallback_reason: Some(CursorFallbackReason::ShapeUnavailable),
    };
    let (accepted2, committed2) = coord.on_presentation_changed_committed(epoch2_pending, None);
    assert!(accepted2, "Epoch 2 必须被受理");
    assert!(
        committed2.is_none(),
        "帧 100 未到达时 Epoch 2 必须 Pending，不得返回 CommittedCursorPresentation"
    );
    // 此时 confirmed epoch 仍为 1，调和门禁（epoch 2 > floor 1 但未提交）不得放行。
    assert_eq!(coord.confirmed_presentation_epoch(0), Some(1));

    // ===== 步骤 4：帧 100 呈现 → Epoch 2 提交，返回精确的 CommittedCursorPresentation =====
    let committed_at_frame = coord.on_frame_presented_committed(0, 100);
    let committed2 = committed_at_frame.expect("帧 100 呈现后 Epoch 2 必须提交并返回精确迁移");
    assert_eq!(committed2.display_id, 0);
    assert_eq!(committed2.epoch, 2);
    assert_eq!(
        committed2.requested_mode,
        CursorMode::DesktopLocal,
        "提交的迁移必须携带宿主保留的 requested_mode"
    );
    // 调和门禁检查：committed.epoch (2) > floor (1) → 放行调和。
    assert!(
        committed2.epoch > request_floor,
        "已提交 epoch 必须严格大于请求基线才能触发调和"
    );
    assert_eq!(coord.confirmed_presentation_epoch(0), Some(2));

    // ===== 附加验证：无请求基线时，Pending 的未来帧公告不得提前应用 =====
    let mut coord_no_floor = ViewerCursorCoordinator::new();
    coord_no_floor.reset_for_connection(1);
    coord_no_floor.set_peer_capabilities(true, Some("DXGI"));

    let initial = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 1,
        requested_mode: CursorMode::DesktopLocal,
        capture_mode: CursorCaptureMode::Separate,
        effective_mode: CursorPresentation::LocalOverlay,
        effective_from_frame_seq: 0,
        fallback_reason: None,
    };
    let (_, committed_initial) = coord_no_floor.on_presentation_changed_committed(initial, Some(0));
    assert!(committed_initial.is_some());

    // 未来帧公告（epoch 2，frame 50）：Pending，不得提前返回 committed。
    let future = CursorPresentationUpdate {
        stream: display_scope(0, 0),
        epoch: 2,
        requested_mode: CursorMode::GameRelativeLocked,
        capture_mode: CursorCaptureMode::Excluded,
        effective_mode: CursorPresentation::Hidden,
        effective_from_frame_seq: 50,
        fallback_reason: None,
    };
    let (accepted_future, committed_future) =
        coord_no_floor.on_presentation_changed_committed(future, None);
    assert!(accepted_future);
    assert!(
        committed_future.is_none(),
        "无请求基线时 Pending 的未来帧公告也不得提前返回 committed"
    );
    assert_eq!(
        coord_no_floor.confirmed_presentation(0),
        CursorPresentation::LocalOverlay,
        "Pending 期间确认呈现不得变化"
    );
}

/// P1-05 强制回归测试：真实 `LiveViewerSession` 上乱序迟到的旧 epoch 已提交迁移必须被拒绝。
///
/// 确定性交错：
/// 1. 协调器提升 epoch 2（`GameRelativeLocked`）并捕获其精确 `CommittedCursorPresentation`；
/// 2. 协调器再提升 epoch 3（`DesktopLocal`），先调用生产
///    `LiveViewerSession::reconcile_committed_cursor_presentation(&committed3)` 调和；
/// 3. 再把迟到的 epoch 2 `CommittedCursorPresentation` 传入同一生产调和入口：
///    必须因 `epoch <= last_reconciled.epoch` 被拒绝，活会话 profile 保持 `DesktopLocal`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_superseded_committed_presentation_rejected_on_live_session() {
    use nndesk_application::{
        AuthMethod, CodecCapabilities, FileTransferService, ViewerConnectRequest,
        ports::transport::TransportEndpoint,
    };
    use nndesk_desktop::{
        shared_peer::current_device_os,
        viewer_session::{LiveViewerSession, ViewerSessionInit},
    };
    use nndesk_domain::{AccessMode, StreamProfile, VideoCodecKind};

    let temp = tempfile::TempDir::new().expect("temp dir");
    let endpoint = std::sync::Arc::new(
        nndesk_transport::IrohTransportEndpoint::bind(nndesk_transport::EndpointConfig::loopback())
            .await
            .expect("loopback endpoint"),
    );
    let peer_addr = endpoint.local_peer_address().expect("peer addr");
    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "p1-05-reconcile".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: std::sync::Arc::clone(&endpoint) as std::sync::Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: peer_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile {
                cursor_mode: CursorMode::GameRelativeLocked,
                ..StreamProfile::balanced()
            },
            auth_method: AuthMethod::TrustedPeerKey,
            credential: b"test".to_vec(),
            capabilities: CodecCapabilities {
                supported_codecs: vec![VideoCodecKind::H264],
                supports_yuv444: false,
                supports_hdr10: false,
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
                supports_virtual_display: false,
                supports_opus_audio: false,
                prefers_constrained_baseline: true,
                ..CodecCapabilities::default()
            },
            client_name: "p1-05-reconcile".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: std::sync::Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create live viewer session");

    let mut coord = ViewerCursorCoordinator::new();
    coord.reset_for_connection(0);
    coord.set_peer_capabilities(true, Some("DXGI"));

    // ===== 步骤 1：提升 epoch 2（GameRelativeLocked）并捕获其精确迁移 =====
    let (accepted2, committed2) = coord.on_presentation_changed_committed(
        CursorPresentationUpdate {
            stream: display_scope(0, 0),
            epoch: 2,
            requested_mode: CursorMode::GameRelativeLocked,
            capture_mode: CursorCaptureMode::Excluded,
            effective_mode: CursorPresentation::Hidden,
            effective_from_frame_seq: 0,
            fallback_reason: None,
        },
        Some(0),
    );
    assert!(accepted2);
    let committed2 = committed2.expect("epoch 2 必须立即提交");

    // ===== 步骤 2：提升 epoch 3（DesktopLocal）并先调和 epoch 3 =====
    let (accepted3, committed3) = coord.on_presentation_changed_committed(
        CursorPresentationUpdate {
            stream: display_scope(0, 0),
            epoch: 3,
            requested_mode: CursorMode::DesktopLocal,
            capture_mode: CursorCaptureMode::Separate,
            effective_mode: CursorPresentation::LocalOverlay,
            effective_from_frame_seq: 0,
            fallback_reason: None,
        },
        Some(0),
    );
    assert!(accepted3);
    let committed3 = committed3.expect("epoch 3 必须立即提交");

    assert!(
        session.reconcile_committed_cursor_presentation(&committed3),
        "epoch 3 必须被生产调和入口接受并耐久调和 profile"
    );
    assert_eq!(
        session.current_profile().cursor_mode,
        CursorMode::DesktopLocal,
        "epoch 3 调和后请求 profile 必须为 DesktopLocal"
    );
    assert_eq!(
        session.snapshot().profile.cursor_mode,
        CursorMode::DesktopLocal,
        "epoch 3 调和后活会话快照 profile 必须为 DesktopLocal"
    );

    // ===== 步骤 3：乱序迟到的 epoch 2 传入同一生产调和入口 → 必须被拒绝 =====
    assert!(
        !session.reconcile_committed_cursor_presentation(&committed2),
        "迟到的被超越 epoch 2 必须被生产调和入口拒绝"
    );
    assert_eq!(
        session.current_profile().cursor_mode,
        CursorMode::DesktopLocal,
        "被拒绝的 epoch 2 绝不得把 profile 覆写回 GameRelativeLocked"
    );
    assert_eq!(
        session.snapshot().profile.cursor_mode,
        CursorMode::DesktopLocal,
        "被拒绝的 epoch 2 绝不得把活会话快照 profile 覆写回 GameRelativeLocked"
    );
}

/// P2-01 测试适配器捕获的单个重试任务记录。
#[derive(Clone)]
struct MockRetryJob {
    generation: u64,
    cancel: tokio_util::sync::CancellationToken,
    min_result_seq: u64,
}

/// P2-01 可控原生光标运行环境：模拟直执/GUI 派发、持有者计数、隐藏失败状态与结果槽。
struct MockCursorRuntime {
    state: std::sync::Mutex<MockCursorRuntimeState>,
    retry_jobs: std::sync::Mutex<Vec<MockRetryJob>>,
}

struct MockCursorRuntimeState {
    owners: usize,
    applied_hidden: bool,
    hide_failed: bool,
    last_result: Option<(bool, bool, u64)>,
    /// 测试回放槽：`Some` 时 `last_result` 直接返回该值（验证过期成功结果被序号门禁拒绝）。
    replay_result: Option<(bool, bool, u64)>,
    sequence: u64,
    direct_thread: bool,
    direct_script: std::collections::VecDeque<bool>,
    gui_script: std::collections::VecDeque<bool>,
    gui_pending: usize,
    direct_executions: u32,
    gui_dispatches: u32,
    gui_executions: u32,
}

impl MockCursorRuntime {
    /// 构造初始全部成功、直执线程的模拟环境。
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            state: std::sync::Mutex::new(MockCursorRuntimeState {
                owners: 0,
                applied_hidden: false,
                hide_failed: false,
                last_result: None,
                replay_result: None,
                sequence: 0,
                direct_thread: true,
                direct_script: std::collections::VecDeque::new(),
                gui_script: std::collections::VecDeque::new(),
                gui_pending: 0,
                direct_executions: 0,
                gui_dispatches: 0,
                gui_executions: 0,
            }),
            retry_jobs: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// 模拟一次真实原生可见性同步：更新已应用隐藏态/失败态，并分配单调序号记录结果。
    fn apply_sync(state: &mut MockCursorRuntimeState, scripted: bool) -> bool {
        let should_hide = state.owners > 0;
        let succeeded = if state.applied_hidden == should_hide {
            !should_hide || !state.hide_failed
        } else {
            let confirmed = scripted;
            if confirmed {
                state.applied_hidden = should_hide;
            }
            state.hide_failed = should_hide && !confirmed;
            confirmed
        };
        state.sequence += 1;
        state.last_result = Some((should_hide, succeeded, state.sequence));
        succeeded
    }

    /// 向直接同步执行队列推入下一个脚本结果。
    fn push_direct_script(&self, outcome: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .direct_script
            .push_back(outcome);
    }

    /// 模拟 GUI 主线程消费并执行一条待处理同步命令。
    fn run_gui_thread_once(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        assert!(st.gui_pending > 0, "GUI 队列必须已有待执行的同步命令");
        st.gui_pending -= 1;
        st.gui_executions += 1;
        let scripted = st.gui_script.pop_front().unwrap_or(true);
        Self::apply_sync(&mut st, scripted);
    }

    /// 设置/清除结果槽回放覆盖（验证序号门禁拒绝过期结果）。
    fn replay_result(&self, result: Option<(bool, bool, u64)>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replay_result = result;
    }

    /// 取出最早未消费的重试任务记录（FIFO）。
    fn take_retry_job(&self) -> Option<MockRetryJob> {
        let mut jobs = self.retry_jobs.lock().unwrap_or_else(|p| p.into_inner());
        if jobs.is_empty() {
            None
        } else {
            Some(jobs.remove(0))
        }
    }

    /// 当前未消费的重试任务记录数。
    fn retry_job_count(&self) -> usize {
        self.retry_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// 读取当前结果槽（含回放覆盖）。
    fn last_result(&self) -> Option<(bool, bool, u64)> {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.replay_result.or(st.last_result)
    }

    /// 当前持有者计数。
    fn owners(&self) -> usize {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).owners
    }

    /// GUI 派发次数。
    fn gui_dispatches(&self) -> u32 {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .gui_dispatches
    }

    /// GUI 实际执行次数。
    fn gui_executions(&self) -> u32 {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .gui_executions
    }

    /// 当前模拟 OS 已应用的隐藏态（`true` = 隐藏，`false` = 可见）。
    fn applied_hidden(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .applied_hidden
    }
}

impl nndesk_desktop::session_bridge::NativeCursorRestoreRuntime for MockCursorRuntime {
    fn is_direct_thread(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .direct_thread
    }

    fn increment_owners(&self) -> usize {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let prev = st.owners;
        st.owners += 1;
        prev
    }

    fn decrement_owners(&self) -> usize {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let prev = st.owners;
        st.owners = st.owners.saturating_sub(1);
        prev
    }

    fn owner_count(&self) -> usize {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).owners
    }

    fn hide_failed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .hide_failed
    }

    fn execute_sync_direct(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let scripted = st.direct_script.pop_front().unwrap_or(true);
        st.direct_executions += 1;
        Self::apply_sync(&mut st, scripted)
    }

    fn dispatch_gui_sync(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.gui_dispatches += 1;
        st.gui_pending += 1;
        true
    }

    fn last_result(&self) -> Option<(bool, bool, u64)> {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.replay_result.or(st.last_result)
    }

    fn next_sequence(&self) -> u64 {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.sequence += 1;
        st.sequence
    }

    fn spawn_restore_retry(
        &self,
        _coordinator: std::sync::Arc<
            nndesk_desktop::session_bridge::SharedNativeCursorRestoreCoordinator,
        >,
        generation: u64,
        cancel: tokio_util::sync::CancellationToken,
        min_result_seq: u64,
    ) {
        self.retry_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(MockRetryJob {
                generation,
                cancel,
                min_result_seq,
            });
    }
}

/// P2-01 强制回归测试：两轮独立 hide/show 周期经由生产状态机 + 可注入适配器完整驱动。
///
/// 验证：
/// 1. Cycle 1 恢复同步失败 → 置位挂起并调度重试；重试派发新的 GUI 恢复，
///    仅在 GUI 成功结果 `seq > min_result_seq` 到达后清除挂起，RAII 守卫清理槽位；
/// 2. Cycle 2 再次 hide 成功、恢复同步失败；重复 `set_local_cursor_hidden(false)`
///    命中生产入口时必须返回 `false`（不得经 `prev == hidden` 相等 fast-path 绕过挂起门禁）；
/// 3. Cycle 2 重试任务必须忽略所有 `seq <= min_result_seq` 的旧结果（含 Cycle 1 的成功 `seq1`），
///    派发新的 GUI 恢复，且仅在 Cycle 2 的新成功 `seq2 > min_result_seq` 到达后清除挂起。
#[test]
fn native_cursor_restore_retry_state_machine_two_cycles_rejects_stale_results() {
    use nndesk_desktop::session_bridge::{
        NativeCursorRestoreRuntime, NativeCursorVisibilityState, NativeRestoreRetrySlotGuard,
        RestoreRetryStep,
    };
    use std::sync::Arc;

    let mock = MockCursorRuntime::new();
    let runtime: Arc<dyn NativeCursorRestoreRuntime> = mock.clone();
    let state = NativeCursorVisibilityState::new(runtime);

    // ===== Cycle 1：隐藏成功，恢复同步失败 =====
    mock.push_direct_script(true);
    assert!(state.set_local_cursor_hidden(true));
    assert!(state.is_local_cursor_hidden());
    assert_eq!(mock.owners(), 1);

    mock.push_direct_script(false);
    assert!(
        !state.set_local_cursor_hidden(false),
        "恢复失败必须真实返回 false"
    );
    assert!(!state.is_local_cursor_hidden());
    assert!(
        state.has_pending_native_cursor_restore(),
        "恢复失败必须置位挂起标志"
    );
    assert!(state.has_active_retry_slot(), "恢复失败必须占用重试槽位");

    let job1 = mock.take_retry_job().expect("Cycle 1 必须调度重试任务");
    let failed_seq1 = mock.last_result().expect("必须记录失败结果").2;
    assert!(
        failed_seq1 <= job1.min_result_seq,
        "min_result_seq 必须在失败同步恢复之后捕获"
    );
    let guard1 = NativeRestoreRetrySlotGuard::new(Arc::clone(&state), job1.generation);

    // 重试第 0 步：无新于基线的成功结果 → 必须派发新的 GUI 同步，不得清除挂起。
    assert_eq!(
        state.retry_step(job1.min_result_seq, job1.generation, &job1.cancel, 0),
        RestoreRetryStep::Dispatched
    );
    assert!(state.has_pending_native_cursor_restore());
    assert_eq!(mock.gui_dispatches(), 1);

    // 模拟 GUI 线程异步执行成功 → 记录 (false, true, seq1 > min_result_seq)。
    mock.run_gui_thread_once();
    let (should_hide1, succeeded1, seq1) = mock.last_result().expect("GUI 执行必须记录结果");
    assert!(!should_hide1 && succeeded1);
    assert!(seq1 > job1.min_result_seq);
    assert_eq!(
        state.retry_step(job1.min_result_seq, job1.generation, &job1.cancel, 1),
        RestoreRetryStep::Restored
    );
    assert!(
        !state.has_pending_native_cursor_restore(),
        "接受新于基线的结果后必须清除挂起"
    );
    // 任务退出：RAII 守卫清理槽位。
    drop(guard1);
    assert!(!state.has_active_retry_slot(), "RAII 守卫必须清理重试槽位");

    // ===== Cycle 2：再次隐藏成功，恢复同步再次失败 =====
    mock.push_direct_script(true);
    assert!(state.set_local_cursor_hidden(true));
    assert!(state.is_local_cursor_hidden());
    assert_eq!(mock.owners(), 1);

    mock.push_direct_script(false);
    assert!(!state.set_local_cursor_hidden(false));
    assert!(!state.is_local_cursor_hidden());
    assert!(state.has_pending_native_cursor_restore());
    assert!(state.has_active_retry_slot());

    let job2 = mock.take_retry_job().expect("Cycle 2 必须调度全新重试任务");
    let failed_seq2 = mock.last_result().expect("必须记录 Cycle 2 失败结果").2;
    assert!(
        failed_seq2 <= job2.min_result_seq,
        "min_result_seq 必须在失败同步恢复之后捕获"
    );
    assert!(
        seq1 <= job2.min_result_seq,
        "Cycle 1 的成功结果 seq1 必须早于 Cycle 2 的重试基线"
    );
    assert!(job2.generation > job1.generation);

    // 退役的 Cycle 1 守卫绝不能清理 Cycle 2 的槽位。
    drop(NativeRestoreRetrySlotGuard::new(
        Arc::clone(&state),
        job1.generation,
    ));
    assert!(
        state.has_active_retry_slot(),
        "退役代次守卫不得清理新任务槽位"
    );
    let guard2 = NativeRestoreRetrySlotGuard::new(Arc::clone(&state), job2.generation);

    // Bug A：重复 set_local_cursor_hidden(false) 时 local_cursor_hidden 已为 false，
    // 必须走挂起恢复优先门禁（再次尝试仍失败）并返回 false，
    // 绝不能命中 prev == hidden 相等 fast-path 返回 true。
    mock.push_direct_script(false);
    assert!(
        !state.set_local_cursor_hidden(false),
        "挂起恢复未成功时重复释放必须返回 false，不得经相等 fast-path 谎报成功"
    );
    assert!(state.has_pending_native_cursor_restore());
    assert_eq!(
        mock.gui_dispatches(),
        1,
        "直执线程下的重复恢复尝试不额外派发 GUI 命令"
    );
    assert_eq!(
        mock.retry_job_count(),
        0,
        "槽位占用期间不得重复调度第二个重试任务"
    );

    // Bug B：序号门禁——即使结果槽回放 Cycle 1 的成功结果 (false, true, seq1)，
    // 因 seq1 <= min_result_seq，生产完成判定必须拒绝且不得清除挂起。
    mock.replay_result(Some((false, true, seq1)));
    assert!(
        !state.poll_restore_completion(job2.min_result_seq),
        "seq <= min_result_seq 的旧成功结果绝不得被接受"
    );
    assert!(
        state.has_pending_native_cursor_restore(),
        "旧成功结果绝不得清除 Cycle 2 的挂起标志"
    );
    mock.replay_result(None);

    // Cycle 2 重试第 0 步：必须忽略旧结果并派发一次全新的 GUI 恢复。
    assert_eq!(
        state.retry_step(job2.min_result_seq, job2.generation, &job2.cancel, 0),
        RestoreRetryStep::Dispatched
    );
    assert!(state.has_pending_native_cursor_restore());
    assert_eq!(mock.gui_dispatches(), 2, "Cycle 2 必须派发新的 GUI 恢复");

    // 模拟 Cycle 2 的 GUI 恢复成功 → 记录 (false, true, seq2 > min_result_seq)。
    mock.run_gui_thread_once();
    let (should_hide2, succeeded2, seq2) = mock.last_result().expect("GUI 执行必须记录结果");
    assert!(!should_hide2 && succeeded2);
    assert!(
        seq2 > job2.min_result_seq && seq2 > seq1,
        "Cycle 2 的新成功结果必须严格新于基线与 Cycle 1 旧结果"
    );
    assert_eq!(mock.gui_executions(), 2);
    assert_eq!(
        state.retry_step(job2.min_result_seq, job2.generation, &job2.cancel, 1),
        RestoreRetryStep::Restored
    );
    assert!(
        !state.has_pending_native_cursor_restore(),
        "Cycle 2 必须仅在新的 GUI 恢复成功后清除挂起"
    );
    drop(guard2);
    assert!(
        !state.has_active_retry_slot(),
        "Cycle 2 的 RAII 守卫必须清理槽位"
    );
}

/// P1-04 强制 live-session 回归：旧显示器/旧绑定的请求基线不得误拒新绑定回滚。
///
/// 场景：Display A（binding gen 10, epoch 12）已提交 → 用户请求 `GameRelativeLocked`
/// （记录完整转换身份基线 `(conn, A, 10, 12)`）→ 主显示器切换到 Display B
/// （binding gen 11）→ 宿主在 `(conn, B, 11, epoch 2)` 确认保留 `DesktopLocal`：
/// 旧基线被新绑定超越而失效，必须接受 epoch 2 调和并恢复快照 `DesktopLocal`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn display_switch_superseded_floor_accepts_new_binding_epoch_two_rollback() {
    use nndesk_application::{
        AuthMethod, CodecCapabilities, FileTransferService, ViewerConnectRequest,
        ports::transport::TransportEndpoint,
    };
    use nndesk_desktop::{
        shared_peer::current_device_os,
        viewer_session::{LiveViewerSession, ViewerSessionInit},
    };
    use nndesk_domain::{AccessMode, ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};
    use nndesk_protocol::StreamNegotiation;

    let temp = tempfile::TempDir::new().expect("temp dir");
    let endpoint = std::sync::Arc::new(
        nndesk_transport::IrohTransportEndpoint::bind(nndesk_transport::EndpointConfig::loopback())
            .await
            .expect("loopback endpoint"),
    );
    let peer_addr = endpoint.local_peer_address().expect("peer addr");
    let make_negotiation = |display_id: u16| StreamNegotiation {
        selected_codec: VideoCodecKind::H264,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        width: 1920,
        height: 1080,
        target_fps: 60,
        initial_bitrate_kbps: 4000,
        display_id,
        audio_enabled: false,
        true_opus_enabled: false,
        adjustment_reasons: Vec::new(),
    };
    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "p1-04-floor-scope".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: std::sync::Arc::clone(&endpoint) as std::sync::Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: peer_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile {
                cursor_mode: CursorMode::DesktopLocal,
                ..StreamProfile::balanced()
            },
            auth_method: AuthMethod::TrustedPeerKey,
            credential: b"test".to_vec(),
            capabilities: CodecCapabilities {
                supported_codecs: vec![VideoCodecKind::H264],
                supports_yuv444: false,
                supports_hdr10: false,
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
                supports_virtual_display: false,
                supports_opus_audio: false,
                prefers_constrained_baseline: true,
                ..CodecCapabilities::default()
            },
            client_name: "p1-04-floor-scope".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: std::sync::Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create live viewer session");

    // 初始主显示器为 Display A（id 0）。
    session.apply_negotiated_stream(make_negotiation(0));
    assert_eq!(session.snapshot().active_display_id, Some(0));

    // ===== 1. Display A（binding gen 10, epoch 12）提交 =====
    assert!(
        !session.apply_cursor_presentation_update(CursorPresentationUpdate {
            stream: display_scope(0, 10),
            epoch: 12,
            requested_mode: CursorMode::DesktopLocal,
            capture_mode: CursorCaptureMode::Separate,
            effective_mode: CursorPresentation::LocalOverlay,
            effective_from_frame_seq: 0,
            fallback_reason: None,
        }),
        "A 的 DesktopLocal 提交与当前模式一致，不触发模式调和"
    );

    // ===== 2. 用户请求 GameRelativeLocked：记录完整基线 (conn, A, 10, 12) =====
    session.remember_profile(StreamProfile {
        cursor_mode: CursorMode::GameRelativeLocked,
        ..session.current_profile()
    });
    assert_eq!(
        session.current_profile().cursor_mode,
        CursorMode::GameRelativeLocked
    );
    assert!(
        session.has_cursor_mode_request_floor(),
        "用户请求 cursor_mode 后必须记录完整转换身份基线"
    );

    // ===== 3. 主显示器切换到 Display B（binding gen 11）=====
    session.apply_negotiated_stream(make_negotiation(1));
    assert_eq!(
        session.snapshot().active_display_id,
        Some(1),
        "切换后活跃主显示器必须为 Display B"
    );

    // ===== 4. 宿主在 (conn, B, 11, epoch 2) 确认保留 DesktopLocal =====
    assert!(
        session.apply_cursor_presentation_update(CursorPresentationUpdate {
            stream: display_scope(1, 11),
            epoch: 2,
            requested_mode: CursorMode::DesktopLocal,
            capture_mode: CursorCaptureMode::Separate,
            effective_mode: CursorPresentation::LocalOverlay,
            effective_from_frame_seq: 0,
            fallback_reason: None,
        }),
        "新绑定 (B, 11) 的 epoch 2 回滚必须被接受并触发调和，绝不被旧绑定的 12 误拒"
    );
    assert_eq!(
        session.snapshot().profile.cursor_mode,
        CursorMode::DesktopLocal,
        "调和后活会话快照 profile 必须恢复为 DesktopLocal"
    );
    assert_eq!(
        session.current_profile().cursor_mode,
        CursorMode::DesktopLocal
    );
    assert!(
        !session.has_cursor_mode_request_floor(),
        "被新绑定超越的旧请求基线必须已清除"
    );
}

/// P2-01 强制重叠回归：重新隐藏必须先作废挂起恢复，释放必须先退役活动声明再恢复。
///
/// 驱动实际生产 `NativeCursorVisibilityState`：
/// `hide (owner=1) -> release 原生 show 失败 (owner=0, pending=true, retry 已调度)
///  -> retry 完成前重新 hide（取消旧重试、清除 pending、owner=1）
///  -> 旧重试 tick 不得揭开光标 -> release 原生 show 成功（先退声明 owner=0、
///     原生 show 执行并成功、pending=false）`。
/// 最终断言 `owner_count == 0`、`local_cursor_hidden == false`、`pending == false`
/// 且原生可见性已确认恢复。
#[test]
fn hide_overlap_supersedes_pending_restore_and_release_retires_claim_first() {
    use nndesk_desktop::session_bridge::{
        NativeCursorRestoreRuntime, NativeCursorVisibilityState, NativeRestoreRetrySlotGuard,
        RestoreRetryStep,
    };
    use std::sync::Arc;

    let mock = MockCursorRuntime::new();
    let runtime: Arc<dyn NativeCursorRestoreRuntime> = mock.clone();
    let state = NativeCursorVisibilityState::new(runtime);

    // ===== 1. hide（owner=1，OS 已隐藏）=====
    mock.push_direct_script(true);
    assert!(state.set_local_cursor_hidden(true));
    assert_eq!(mock.owners(), 1);
    assert!(state.is_local_cursor_hidden());
    assert!(mock.applied_hidden());

    // ===== 2. release 原生 show 失败：owner=0, pending=true, retry 已调度 =====
    mock.push_direct_script(false);
    assert!(!state.set_local_cursor_hidden(false));
    assert_eq!(mock.owners(), 0, "释放必须先归还全部所有权计数");
    assert!(!state.is_local_cursor_hidden());
    assert!(state.has_pending_native_cursor_restore());
    assert!(state.has_active_retry_slot());
    let stale_job = mock.take_retry_job().expect("释放失败必须调度重试");
    let _stale_guard = NativeRestoreRetrySlotGuard::new(Arc::clone(&state), stale_job.generation);

    // ===== 3. retry 完成前重新 hide：取消旧重试、清 pending、恰好获取一个声明 =====
    mock.push_direct_script(true);
    assert!(
        state.set_local_cursor_hidden(true),
        "挂起恢复未完成时重新隐藏必须成功并建立新声明"
    );
    assert_eq!(mock.owners(), 1, "重新隐藏必须恰好增加一个所有权计数");
    assert!(state.is_local_cursor_hidden());
    assert!(
        !state.has_pending_native_cursor_restore(),
        "重新隐藏必须先清除挂起恢复标志"
    );
    assert!(
        !state.has_active_retry_slot(),
        "重新隐藏必须先取消并清空旧重试槽位"
    );
    assert!(stale_job.cancel.is_cancelled(), "旧重试令牌必须已被取消");

    // ===== 4. 旧重试 tick 不得揭开光标 =====
    let dispatches_before = mock.gui_dispatches();
    let seq_before = mock.last_result().map(|result| result.2);
    assert_eq!(
        state.retry_step(
            stale_job.min_result_seq,
            stale_job.generation,
            &stale_job.cancel,
            0
        ),
        RestoreRetryStep::Stop,
        "被新隐藏声明超越的旧重试任务必须立即停止"
    );
    assert_eq!(
        mock.gui_dispatches(),
        dispatches_before,
        "旧重试不得派发新的 GUI 恢复命令"
    );
    assert_eq!(
        mock.last_result().map(|result| result.2),
        seq_before,
        "旧重试不得执行任何原生同步"
    );
    assert!(
        mock.applied_hidden(),
        "旧重试停止后原生光标必须保持隐藏，绝不得揭开"
    );
    assert_eq!(mock.owners(), 1);
    assert!(state.is_local_cursor_hidden());

    // ===== 5. release 原生 show 成功：先退役声明 owner=0，再执行恢复并确认可见 =====
    mock.push_direct_script(true);
    assert!(
        state.set_local_cursor_hidden(false),
        "原生 show 成功时释放必须返回 true"
    );
    assert_eq!(mock.owners(), 0, "释放必须先退役活动声明使计数归零");
    assert!(!state.is_local_cursor_hidden());
    assert!(!state.has_pending_native_cursor_restore());
    assert!(!mock.applied_hidden(), "最终原生可见性必须确认恢复可见");
    let (should_hide, succeeded, _seq) = mock.last_result().expect("必须记录原生执行结果");
    assert!(
        !should_hide && succeeded,
        "最终原生结果必须为已确认的可见状态"
    );
}

/// P2-01 强制 live-session 回归：副屏（即使带新绑定代次）公告不得清除主屏请求基线。
///
/// 确定性交错：
/// 1. 主显示器 A（id 0, binding 10）先调和 epoch 11；
/// 2. A 的 epoch 12 已在协调器提升（`commit_cursor_presentation_update`），但调和回调延迟；
/// 3. 用户请求 `GameRelativeLocked`，记录 A 的 confirmed epoch 12 作为 `request_floor`；
/// 4. 副屏 B（id 1, binding 11）新绑定公告 `DesktopLocal`：主显示器门禁先于基线检查，
///    返回 `false` 且绝不删除 A 的 `request_floor`；
/// 5. 延迟的 A epoch-12 回调恢复：被仍完整的 A 基线按 `epoch <= floor.epoch` 拒绝，
///    profile 保持 `GameRelativeLocked`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subordinate_display_announcement_must_not_clear_primary_request_floor() {
    use nndesk_application::{
        AuthMethod, CodecCapabilities, FileTransferService, ViewerConnectRequest,
        ports::transport::TransportEndpoint,
    };
    use nndesk_desktop::{
        shared_peer::current_device_os,
        viewer_session::{LiveViewerSession, ViewerSessionInit},
    };
    use nndesk_domain::{AccessMode, ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};
    use nndesk_protocol::StreamNegotiation;

    let temp = tempfile::TempDir::new().expect("temp dir");
    let endpoint = std::sync::Arc::new(
        nndesk_transport::IrohTransportEndpoint::bind(nndesk_transport::EndpointConfig::loopback())
            .await
            .expect("loopback endpoint"),
    );
    let peer_addr = endpoint.local_peer_address().expect("peer addr");
    let make_negotiation = |display_id: u16| StreamNegotiation {
        selected_codec: VideoCodecKind::H264,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        width: 1920,
        height: 1080,
        target_fps: 60,
        initial_bitrate_kbps: 4000,
        display_id,
        audio_enabled: false,
        true_opus_enabled: false,
        adjustment_reasons: Vec::new(),
    };
    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "p2-01-floor-primary-gate".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: std::sync::Arc::clone(&endpoint) as std::sync::Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: peer_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile {
                cursor_mode: CursorMode::DesktopLocal,
                ..StreamProfile::balanced()
            },
            auth_method: AuthMethod::TrustedPeerKey,
            credential: b"test".to_vec(),
            capabilities: CodecCapabilities {
                supported_codecs: vec![VideoCodecKind::H264],
                supports_yuv444: false,
                supports_hdr10: false,
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
                supports_virtual_display: false,
                supports_opus_audio: false,
                prefers_constrained_baseline: true,
                ..CodecCapabilities::default()
            },
            client_name: "p2-01-floor-primary-gate".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: std::sync::Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create live viewer session");

    // 初始活跃主显示器为 Display A（id 0）。
    session.apply_negotiated_stream(make_negotiation(0));
    assert_eq!(session.snapshot().active_display_id, Some(0));

    // ===== 1. 主显示器 A（binding 10）调和 epoch 11 =====
    assert!(
        !session.apply_cursor_presentation_update(CursorPresentationUpdate {
            stream: display_scope(0, 10),
            epoch: 11,
            requested_mode: CursorMode::DesktopLocal,
            capture_mode: CursorCaptureMode::Separate,
            effective_mode: CursorPresentation::LocalOverlay,
            effective_from_frame_seq: 0,
            fallback_reason: None,
        }),
        "A 的 epoch 11 与当前模式一致，不触发调和"
    );

    // ===== 2. A 的 epoch 12 已在协调器提升，但调和回调延迟 =====
    let delayed_a12 = session
        .commit_cursor_presentation_update(CursorPresentationUpdate {
            stream: display_scope(0, 10),
            epoch: 12,
            requested_mode: CursorMode::DesktopLocal,
            capture_mode: CursorCaptureMode::Separate,
            effective_mode: CursorPresentation::LocalOverlay,
            effective_from_frame_seq: 0,
            fallback_reason: None,
        })
        .expect("A 的 epoch 12 必须已在协调器提升提交");
    assert_eq!(delayed_a12.display_id, 0);
    assert_eq!(delayed_a12.stream_binding_generation, 10);
    assert_eq!(delayed_a12.epoch, 12);

    // ===== 3. 用户请求 GameRelativeLocked：记录完整基线 (conn, A, 10, 12) =====
    session.remember_profile(StreamProfile {
        cursor_mode: CursorMode::GameRelativeLocked,
        ..session.current_profile()
    });
    assert!(
        session.has_cursor_mode_request_floor(),
        "用户请求 cursor_mode 后必须记录 A 的完整转换身份基线"
    );
    assert_eq!(
        session.current_profile().cursor_mode,
        CursorMode::GameRelativeLocked
    );

    // ===== 4. 副屏 B（id 1, binding 11）新绑定公告 DesktopLocal =====
    let subordinate_reconciled =
        session.apply_cursor_presentation_update(CursorPresentationUpdate {
            stream: display_scope(1, 11),
            epoch: 1,
            requested_mode: CursorMode::DesktopLocal,
            capture_mode: CursorCaptureMode::Separate,
            effective_mode: CursorPresentation::LocalOverlay,
            effective_from_frame_seq: 0,
            fallback_reason: None,
        });
    assert!(!subordinate_reconciled, "副屏公告不得触发主屏会话级调和");
    assert!(
        session.has_cursor_mode_request_floor(),
        "副屏新绑定公告绝不能清除主屏 A 的请求基线"
    );

    // ===== 5. 延迟的 A epoch-12 回调恢复：必须被仍完整的 A 基线拒绝 =====
    assert!(
        !session.reconcile_committed_cursor_presentation(&delayed_a12),
        "迟到 A epoch-12 回调必须被仍完整的 A 基线按 epoch <= floor.epoch 拒绝"
    );
    assert_eq!(
        session.current_profile().cursor_mode,
        CursorMode::GameRelativeLocked
    );
    assert_eq!(
        session.snapshot().profile.cursor_mode,
        CursorMode::GameRelativeLocked,
        "被拒绝的迟到 A 回调绝不得推翻用户 GameRelativeLocked 选择"
    );
    assert!(
        session.has_cursor_mode_request_floor(),
        "被拒绝的迟到回调不得消耗请求基线"
    );
}

/// P2-02 强制生产状态回归：桥接销毁绝不取消进程级挂起恢复重试任务。
///
/// 驱动实际生产 `NativeCursorVisibilityState` + `SharedNativeCursorRestoreCoordinator`：
/// `hide (owner=1) -> release 原生 show 失败 (owner=0, pending=true, retry 已调度)
///  -> 立即 drop(bridge_state) -> 验证协调器重试令牌未被取消、挂起仍保持
///  -> 协调器重试任务下一步针对 MockCursorRuntime 派发并成功恢复可见
///  -> 清除 pending 并确认 OS 光标可见`。
#[test]
fn bridge_drop_does_not_cancel_process_level_pending_native_cursor_restore() {
    use nndesk_desktop::session_bridge::{
        NativeCursorRestoreRuntime, NativeCursorVisibilityState, NativeRestoreRetrySlotGuard,
        RestoreRetryStep, SharedNativeCursorRestoreCoordinator,
    };
    use std::sync::Arc;

    let mock = MockCursorRuntime::new();
    let runtime: Arc<dyn NativeCursorRestoreRuntime> = mock.clone();
    let coordinator = SharedNativeCursorRestoreCoordinator::new(Arc::clone(&runtime));
    let bridge_state = NativeCursorVisibilityState::with_coordinator(
        Arc::clone(&runtime),
        Arc::clone(&coordinator),
    );

    // ===== 1. hide：owner=1，OS 已隐藏 =====
    mock.push_direct_script(true);
    assert!(bridge_state.set_local_cursor_hidden(true));
    assert_eq!(mock.owners(), 1);
    assert!(mock.applied_hidden());

    // ===== 2. release 原生 show 失败：owner=0, pending=true, 协调器重试已调度 =====
    mock.push_direct_script(false);
    assert!(!bridge_state.set_local_cursor_hidden(false));
    assert_eq!(mock.owners(), 0);
    assert!(!bridge_state.is_local_cursor_hidden());
    assert!(coordinator.has_pending_native_cursor_restore());
    assert!(coordinator.has_active_retry_slot());
    let job = mock
        .take_retry_job()
        .expect("失败恢复必须调度协调器重试任务");

    // ===== 3. 立即 drop 桥接状态：协调器的挂起与重试绝不能被取消 =====
    drop(bridge_state);
    assert!(
        coordinator.has_pending_native_cursor_restore(),
        "桥接销毁后进程级挂起恢复必须仍然存在"
    );
    assert!(
        coordinator.has_active_retry_slot(),
        "桥接销毁绝不取消协调器重试任务槽位"
    );
    assert!(!job.cancel.is_cancelled(), "桥接销毁绝不取消协调器重试令牌");
    assert!(
        mock.applied_hidden(),
        "桥接销毁时物理光标仍隐藏，等待协调器重试恢复"
    );

    // ===== 4. 协调器重试任务下一步：派发 GUI 恢复并接受新成功结果 =====
    assert_eq!(
        coordinator.retry_step(job.min_result_seq, job.generation, &job.cancel, 0),
        RestoreRetryStep::Dispatched,
        "桥接销毁后协调器重试任务必须仍可推进并派发恢复"
    );
    assert!(coordinator.has_pending_native_cursor_restore());

    // 模拟 GUI 线程消费并成功执行恢复。
    mock.run_gui_thread_once();
    let (should_hide, succeeded, seq) = mock.last_result().expect("GUI 执行必须记录结果");
    assert!(!should_hide && succeeded);
    assert!(seq > job.min_result_seq);

    assert_eq!(
        coordinator.retry_step(job.min_result_seq, job.generation, &job.cancel, 1),
        RestoreRetryStep::Restored,
        "协调器重试任务必须接受成功结果并清除挂起"
    );
    assert!(
        !coordinator.has_pending_native_cursor_restore(),
        "OS 确认恢复可见后挂起标志必须清除"
    );
    assert!(!mock.applied_hidden(), "最终原生可见性必须确认恢复可见");
    // 任务退出：RAII 守卫清理协调器槽位。
    drop(NativeRestoreRetrySlotGuard::from_coordinator(
        Arc::clone(&coordinator),
        job.generation,
    ));
    assert!(
        !coordinator.has_active_retry_slot(),
        "重试任务退出必须清理协调器槽位"
    );
}

/// P2-01 强制 live-session 回归：`remember_profile` 必须由协调器原子取得完整转换身份。
///
/// 场景：
/// 1. Display A 先前已调和 `(A, binding=10, epoch=12)`（`DesktopLocal`）；
/// 2. 新绑定 `(A, binding=11, epoch=1)`（`DesktopLocal`）经 `commit_cursor_presentation_update`
///    在协调器提升，但调和回调延迟（`observed_bindings` 缓存尚停在 binding 10）；
/// 3. 用户调用 `remember_profile(GameRelativeLocked)`：必须从协调器单次锁调用原子取得
///    完整身份并记录基线 `(A, binding=11, epoch=1)`（绝不能用缓存 binding 10 拼接）；
/// 4. 请求前的延迟回调 `(A, binding=11, epoch=1)` 进入生产调和入口：必须因匹配基线
///    `epoch 1 <= floor 1` 被拒绝，保住 `GameRelativeLocked` 与完整基线。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remember_profile_captures_new_binding_identity_atomically_for_delayed_callback() {
    use nndesk_application::{
        AuthMethod, CodecCapabilities, FileTransferService, ViewerConnectRequest,
        ports::transport::TransportEndpoint,
    };
    use nndesk_desktop::{
        shared_peer::current_device_os,
        viewer_session::{LiveViewerSession, ViewerSessionInit},
    };
    use nndesk_domain::{AccessMode, ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};
    use nndesk_protocol::StreamNegotiation;

    let temp = tempfile::TempDir::new().expect("temp dir");
    let endpoint = std::sync::Arc::new(
        nndesk_transport::IrohTransportEndpoint::bind(nndesk_transport::EndpointConfig::loopback())
            .await
            .expect("loopback endpoint"),
    );
    let peer_addr = endpoint.local_peer_address().expect("peer addr");
    let negotiation = StreamNegotiation {
        selected_codec: VideoCodecKind::H264,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        width: 1920,
        height: 1080,
        target_fps: 60,
        initial_bitrate_kbps: 4000,
        display_id: 0,
        audio_enabled: false,
        true_opus_enabled: false,
        adjustment_reasons: Vec::new(),
    };
    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "p2-01-atomic-floor".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: std::sync::Arc::clone(&endpoint) as std::sync::Arc<dyn TransportEndpoint>,
        request: ViewerConnectRequest {
            target: peer_addr,
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile {
                cursor_mode: CursorMode::DesktopLocal,
                ..StreamProfile::balanced()
            },
            auth_method: AuthMethod::TrustedPeerKey,
            credential: b"test".to_vec(),
            capabilities: CodecCapabilities {
                supported_codecs: vec![VideoCodecKind::H264],
                supports_yuv444: false,
                supports_hdr10: false,
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
                supports_virtual_display: false,
                supports_opus_audio: false,
                prefers_constrained_baseline: true,
                ..CodecCapabilities::default()
            },
            client_name: "p2-01-atomic-floor".to_owned(),
            client_os: current_device_os(),
        },
        file_transfer: std::sync::Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create live viewer session");

    // 活跃主显示器为 Display A（id 0）。
    session.apply_negotiated_stream(negotiation);
    assert_eq!(session.snapshot().active_display_id, Some(0));

    // ===== 1. A 先前已调和 (A, binding=10, epoch=12) DesktopLocal =====
    assert!(
        !session.apply_cursor_presentation_update(CursorPresentationUpdate {
            stream: display_scope(0, 10),
            epoch: 12,
            requested_mode: CursorMode::DesktopLocal,
            capture_mode: CursorCaptureMode::Separate,
            effective_mode: CursorPresentation::LocalOverlay,
            effective_from_frame_seq: 0,
            fallback_reason: None,
        }),
        "A 的 DesktopLocal 提交与当前模式一致，不触发模式调和"
    );

    // ===== 2. 新绑定 (A, binding=11, epoch=1) 已在协调器提升，但调和回调延迟 =====
    let delayed_new_binding = session
        .commit_cursor_presentation_update(CursorPresentationUpdate {
            stream: display_scope(0, 11),
            epoch: 1,
            requested_mode: CursorMode::DesktopLocal,
            capture_mode: CursorCaptureMode::Separate,
            effective_mode: CursorPresentation::LocalOverlay,
            effective_from_frame_seq: 0,
            fallback_reason: None,
        })
        .expect("新绑定 (A, 11, epoch 1) 必须在协调器提升提交");
    assert_eq!(delayed_new_binding.display_id, 0);
    assert_eq!(delayed_new_binding.stream_binding_generation, 11);
    assert_eq!(delayed_new_binding.epoch, 1);

    // ===== 3. 用户请求 GameRelativeLocked：必须原子捕获 (A, binding=11, epoch=1) =====
    session.remember_profile(StreamProfile {
        cursor_mode: CursorMode::GameRelativeLocked,
        ..session.current_profile()
    });
    assert_eq!(
        session.current_profile().cursor_mode,
        CursorMode::GameRelativeLocked
    );
    assert!(
        session.has_cursor_mode_request_floor(),
        "必须由协调器原子记录新绑定 (A, 11, 1) 的完整请求基线"
    );

    // ===== 4. 请求前延迟回调 (A, binding=11, epoch=1) 进入生产调和入口 =====
    assert!(
        !session.reconcile_committed_cursor_presentation(&delayed_new_binding),
        "延迟的请求前 (A, binding=11, epoch=1) 必须被原子捕获的匹配基线 (A, 11, 1) 拒绝"
    );
    assert_eq!(
        session.current_profile().cursor_mode,
        CursorMode::GameRelativeLocked,
        "被拒绝的延迟回调绝不得推翻用户请求的 GameRelativeLocked"
    );
    assert_eq!(
        session.snapshot().profile.cursor_mode,
        CursorMode::GameRelativeLocked,
        "活会话快照 profile 必须保持 GameRelativeLocked"
    );
    assert!(
        session.has_cursor_mode_request_floor(),
        "被拒绝的延迟回调不得消耗完整请求基线"
    );
}
