//! Issue #24 等待首帧覆盖层三态递进与恢复动作分派回归测试：
//! 验证平静等待（0~8s）→ 延迟恢复引导（>8s）→ 首帧到达立即清除的确定性转换，
//! 以及「重新请求画面」「重新连接」「启用高权限控制」「断开连接」到会话桥接的动作接线。
//!
//! @author kongweiguang

use std::{sync::Mutex, time::Duration};

use nndesk_application::{IdrReason, RemotePowerAction, ports::media::VirtualDisplaySpec};
use nndesk_domain::{DeviceOs, SessionPhase, StreamProfile};
use nndesk_ui::{
    SessionCommandBridge,
    gpui_kit::{Keystroke, Modifiers},
    session::{
        RECONNECT_UI_GUARD_TIMEOUT, WAITING_FIRST_FRAME_CALM_COPY, WAITING_FIRST_FRAME_COPY,
        WAITING_FIRST_FRAME_DELAYED_AFTER, WAITING_FIRST_FRAME_DISCONNECT_REASON,
        WAITING_FIRST_FRAME_GUIDANCE, WAITING_RECONNECT_LABEL, WAITING_RECONNECT_PENDING_LABEL,
        WAITING_REFRESH_COOLDOWN, WAITING_REQUEST_ELEVATION_PENDING_LABEL,
        WAITING_REQUEST_FRAME_LABEL, WAITING_REQUEST_FRAME_PENDING_LABEL, WaitingFrameOverlayModel,
        WaitingFrameRecoveryAction, WaitingFrameStage, WaitingOverlayKeyAction,
        apply_reconnect_bridge_feedback,
        capture_policy::{
            OverlayKeyDecision, is_waiting_first_frame_blocking_input, resolve_overlay_key_decision,
        },
        dispatch_waiting_frame_recovery_action, resolve_waiting_overlay_key_action,
        should_clear_frame_store_for_snapshot, should_finish_reconnect_guard,
        should_reset_waiting_refresh_cooldown, should_show_waiting_frame_elevation_button,
    },
};

/// 构造指定修饰键与键名的测试按键事件。
fn make_keystroke(key: &str, modifiers: Modifiers) -> Keystroke {
    Keystroke {
        modifiers,
        key: key.to_owned(),
        key_char: None,
    }
}

/// 记录所有等待首帧覆盖层动作派发的内存桥接桩。
#[derive(Default)]
struct RecordingState {
    idr_reasons: Vec<IdrReason>,
    reconnect_calls: usize,
    disconnect_reasons: Vec<String>,
    elevation_calls: usize,
}

#[derive(Default)]
struct RecordingBridge {
    state: Mutex<RecordingState>,
}

macro_rules! stub_ok_methods {
    ($(fn $name:ident(&self $(, $arg:ident : $ty:ty)*) -> $ret:ty = $val:expr;)*) => {
        $(fn $name(&self $(, $arg : $ty)*) -> $ret { $val })*
    };
}

impl SessionCommandBridge for RecordingBridge {
    stub_ok_methods! {
        fn send_reliable_input(&self, _e: nndesk_application::ReliableInputEvent) -> Result<(), String> = Ok(());
        fn send_mouse_move(&self, _d: u16, _x: u16, _y: u16) -> Result<(), String> = Ok(());
        fn send_mouse_relative(&self, _dx: i16, _dy: i16) -> Result<(), String> = Ok(());
        fn release_all_modifiers(&self) -> Result<(), String> = Ok(());
        fn switch_display(&self, _id: u16) -> Result<(), String> = Ok(());
        fn request_virtual_display(&self, _s: VirtualDisplaySpec) -> Result<(), String> = Ok(());
        fn restore_physical_displays(&self) -> Result<(), String> = Ok(());
        fn update_profile(&self, _p: StreamProfile) -> Result<(), String> = Ok(());
        fn set_privacy_screen(&self, _e: bool) -> Result<(), String> = Ok(());
        fn set_lock_remote_input(&self, _l: bool) -> Result<(), String> = Ok(());
        fn set_host_muted(&self, _m: bool) -> Result<(), String> = Ok(());
        fn set_mic_passthrough(&self, _e: bool) -> Result<(), String> = Ok(());
        fn set_always_on_top(&self, _e: bool) -> Result<(), String> = Ok(());
        fn send_power_action(&self, _a: RemotePowerAction) -> Result<(), String> = Ok(());
        fn capture_screenshot(&self) -> Result<String, String> = Ok(String::new());
        fn export_diagnostics(&self) -> Result<String, String> = Ok(String::new());
        fn upload_dropped_files(&self, _p: Vec<String>) -> Result<(), String> = Ok(());
        fn open_file_transfer(&self) -> Result<(), String> = Ok(());
        fn open_port_forward(&self) -> Result<(), String> = Ok(());
    }

    fn request_idr(&self, reason: IdrReason) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .idr_reasons
            .push(reason);
        Ok(())
    }

    fn reconnect(&self) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reconnect_calls += 1;
        Ok(())
    }

    fn disconnect(&self, reason: &str) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .disconnect_reasons
            .push(reason.to_owned());
        Ok(())
    }

    fn request_input_elevation(&self) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .elevation_calls += 1;
        Ok(())
    }
}

/// 回归测试：等待首帧覆盖层严格经历平静等待 → 延迟恢复 → 首帧到达清除三态，
/// 且离开推流阶段同样立即隐藏，绝不在首帧已出或会话关闭后残留延迟引导。
#[test]
fn waiting_overlay_transitions_calm_to_delayed_and_clears_on_first_frame() {
    assert_eq!(WAITING_FIRST_FRAME_DELAYED_AFTER, Duration::from_secs(8));

    let calm = WaitingFrameOverlayModel::resolve(
        SessionPhase::Streaming,
        false,
        Duration::from_millis(7_999),
    );
    assert_eq!(calm.stage, WaitingFrameStage::Calm);
    assert!(calm.is_visible());
    assert!(!calm.is_delayed());

    let delayed =
        WaitingFrameOverlayModel::resolve(SessionPhase::Streaming, false, Duration::from_secs(8));
    assert_eq!(delayed.stage, WaitingFrameStage::Delayed);
    assert!(delayed.is_visible());
    assert!(delayed.is_delayed());

    let cleared =
        WaitingFrameOverlayModel::resolve(SessionPhase::Streaming, true, Duration::from_secs(30));
    assert_eq!(cleared.stage, WaitingFrameStage::Hidden);
    assert!(!cleared.is_visible());
    assert!(!cleared.is_delayed());

    let closed =
        WaitingFrameOverlayModel::resolve(SessionPhase::Closed, false, Duration::from_secs(30));
    assert_eq!(closed.stage, WaitingFrameStage::Hidden);
    assert!(!closed.is_visible());
}

/// 回归测试：平静态主文案与延迟引导文案分别覆盖等待提示和锁屏/息屏/后台服务排障指引。
#[test]
fn waiting_overlay_copy_and_recovery_labels_match_user_guidance() {
    assert_eq!(
        WAITING_FIRST_FRAME_CALM_COPY,
        "Waiting for the remote video…"
    );
    assert!(
        WAITING_FIRST_FRAME_COPY.contains("lock screen"),
        "{}",
        WAITING_FIRST_FRAME_COPY
    );
    assert!(WAITING_FIRST_FRAME_COPY.contains("video appears automatically after unlocking"));
    assert!(WAITING_FIRST_FRAME_COPY.contains("Background system service"));
    assert!(!WAITING_FIRST_FRAME_COPY.contains("8 seconds"));
    assert_eq!(WAITING_FIRST_FRAME_GUIDANCE.len(), 2);
    assert_eq!(
        WAITING_FIRST_FRAME_GUIDANCE[0],
        "When the remote is locked, screen-off or on the secure desktop, video appears automatically after unlocking"
    );
    assert_eq!(
        WAITING_FIRST_FRAME_GUIDANCE[1],
        "Windows lock screen control requires enabling the “Background system service” in “Settings → General” on the host"
    );
    assert_eq!(WAITING_REQUEST_FRAME_LABEL, "Request video again");
    assert_eq!(WAITING_REQUEST_FRAME_PENDING_LABEL, "Requesting video…");
    assert_eq!(WAITING_RECONNECT_LABEL, "Reconnect");
    assert_eq!(WAITING_RECONNECT_PENDING_LABEL, "Reconnecting…");
    assert_eq!(WAITING_REQUEST_ELEVATION_PENDING_LABEL, "Requesting…");
    assert!(WAITING_REFRESH_COOLDOWN > Duration::ZERO);
    assert!(WAITING_REFRESH_COOLDOWN < WAITING_FIRST_FRAME_DELAYED_AFTER);

    assert!(should_show_waiting_frame_elevation_button(
        Some(DeviceOs::Windows),
        nndesk_domain::AccessMode::FullControl,
        false
    ));
    // 提权请求在途时按钮保留占位并展示禁用加载态，不再消失造成布局跳动。
    assert!(should_show_waiting_frame_elevation_button(
        Some(DeviceOs::Windows),
        nndesk_domain::AccessMode::FullControl,
        true
    ));
    assert!(!should_show_waiting_frame_elevation_button(
        Some(DeviceOs::Windows),
        nndesk_domain::AccessMode::ViewOnly,
        false
    ));
    assert!(!should_show_waiting_frame_elevation_button(
        Some(DeviceOs::MacOs),
        nndesk_domain::AccessMode::FullControl,
        false
    ));
}

/// 回归测试：刷新按钮冷却回调只能在代次匹配且仍在途时复位标记；
/// 帧缓存清理策略在 `Reconnecting` 保留最后一帧，并在离开重连态或新连接进入 `Streaming` 时清空旧帧。
#[test]
fn waiting_refresh_cooldown_and_reconnecting_frame_retention_rules_are_generation_safe() {
    assert!(should_reset_waiting_refresh_cooldown(true, true));
    assert!(!should_reset_waiting_refresh_cooldown(true, false));
    assert!(!should_reset_waiting_refresh_cooldown(false, true));
    assert!(!should_reset_waiting_refresh_cooldown(false, false));

    let reconnecting = SessionPhase::Reconnecting { attempt: 1 };
    assert!(!should_clear_frame_store_for_snapshot(
        true,
        SessionPhase::Streaming,
        reconnecting
    ));
    assert!(!should_clear_frame_store_for_snapshot(
        false,
        SessionPhase::Streaming,
        reconnecting
    ));
    assert!(should_clear_frame_store_for_snapshot(
        false,
        reconnecting,
        SessionPhase::Streaming
    ));
    assert!(should_clear_frame_store_for_snapshot(
        true,
        SessionPhase::Streaming,
        SessionPhase::Streaming
    ));
    assert!(!should_clear_frame_store_for_snapshot(
        false,
        SessionPhase::Streaming,
        SessionPhase::Streaming
    ));
    assert!(!should_clear_frame_store_for_snapshot(
        false,
        reconnecting,
        SessionPhase::Failed
    ));
    assert!(!should_clear_frame_store_for_snapshot(
        false,
        reconnecting,
        SessionPhase::ConnectingTransport
    ));

    // 重连完整进度链必须一路保留最后一帧，仅在重回 Streaming 时清旧残帧。
    let mut previous = reconnecting;
    for next in [
        SessionPhase::ConnectingTransport,
        SessionPhase::Authenticating,
        SessionPhase::NegotiatingStream,
        SessionPhase::Streaming,
    ] {
        let expected_clear = matches!(next, SessionPhase::Streaming);
        assert_eq!(
            should_clear_frame_store_for_snapshot(false, previous, next),
            expected_clear,
            "重连链 {previous:?} -> {next:?} 清理决策不符"
        );
        previous = next;
    }

    // 新流首帧必须按「先应用快照（可能清旧帧）→ 再推入新解码帧」顺序落槽，
    // 验证按此顺序执行后新鲜帧仍存活且不会误触发等待首帧状态。
    let mut store = nndesk_ui::VideoFrameStore::default();
    store
        .push_decoded_frame(&nndesk_application::ports::media::DecodedFrame {
            frame_seq: 1,
            capture_timestamp_us: 1,
            decode_time_us: 1,
            width: 2,
            height: 2,
            stride: 8,
            pixel_format: nndesk_application::ports::media::PixelFormat::Bgra8,
            data: vec![1; 16],
        })
        .expect("push old frame");
    assert!(!store.current_image().is_none());
    assert!(should_clear_frame_store_for_snapshot(
        false,
        SessionPhase::NegotiatingStream,
        SessionPhase::Streaming
    ));
    store.clear();
    store
        .push_decoded_frame_owned(nndesk_application::ports::media::DecodedFrame {
            frame_seq: 2,
            capture_timestamp_us: 2,
            decode_time_us: 1,
            width: 2,
            height: 2,
            stride: 8,
            pixel_format: nndesk_application::ports::media::PixelFormat::Bgra8,
            data: vec![2; 16],
        })
        .expect("push fresh frame after snapshot clear");
    assert_eq!(store.last_frame_seq(), 2);
    assert!(store.current_image().is_some());
}

/// 回归测试：延迟恢复操作必须正确分派到 `SessionCommandBridge`；
/// 「重新请求画面」仅补发 `ManualRefresh` IDR，不触发重连或断开副作用。
#[test]
fn waiting_overlay_actions_dispatch_to_session_bridge_without_unexpected_teardown() {
    let bridge = RecordingBridge::default();

    dispatch_waiting_frame_recovery_action(WaitingFrameRecoveryAction::RequestFrame, &bridge)
        .expect("request frame dispatch");
    {
        let state = bridge.state.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(state.idr_reasons.len(), 1);
        assert!(matches!(state.idr_reasons[0], IdrReason::ManualRefresh));
        assert_eq!(state.reconnect_calls, 0);
        assert!(state.disconnect_reasons.is_empty());
    }

    dispatch_waiting_frame_recovery_action(WaitingFrameRecoveryAction::Reconnect, &bridge)
        .expect("reconnect dispatch");
    dispatch_waiting_frame_recovery_action(WaitingFrameRecoveryAction::RequestElevation, &bridge)
        .expect("elevation dispatch");
    dispatch_waiting_frame_recovery_action(WaitingFrameRecoveryAction::Disconnect, &bridge)
        .expect("disconnect dispatch");
    {
        let state = bridge.state.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(state.reconnect_calls, 1);
        assert_eq!(state.elevation_calls, 1);
        assert_eq!(
            state.disconnect_reasons,
            vec![WAITING_FIRST_FRAME_DISCONNECT_REASON.to_owned()]
        );
        assert_eq!(state.idr_reasons.len(), 1);
    }
}

/// 回归测试：等待首帧覆盖层可见期间必须视同阻断浮层隔离远端键盘；
/// 本地支持 Esc 统一原因断开、延迟态 Enter 重新请求画面、Tab 交给焦点遍历，其余按键全部阻断。
#[test]
fn waiting_overlay_blocks_remote_keyboard_and_maps_local_escape_enter_tab() {
    // 推流中无首帧即等待覆盖层可见，必须阻断远端输入；有首帧或离开推流后解除阻断。
    assert!(is_waiting_first_frame_blocking_input(true, false));
    assert!(!is_waiting_first_frame_blocking_input(true, true));
    assert!(!is_waiting_first_frame_blocking_input(false, false));

    let none = Modifiers::none();
    let shift = Modifiers {
        shift: true,
        ..Modifiers::none()
    };
    let ctrl = Modifiers {
        control: true,
        ..Modifiers::none()
    };

    // Esc：无论平静还是延迟态都映射为本地统一断开动作。
    for stage in [WaitingFrameStage::Calm, WaitingFrameStage::Delayed] {
        assert_eq!(
            resolve_waiting_overlay_key_action(stage, &make_keystroke("escape", none), false),
            WaitingOverlayKeyAction::Disconnect
        );
    }
    // Enter：仅在延迟恢复态触发「重新请求画面」，平静态与长按均阻断。
    assert_eq!(
        resolve_waiting_overlay_key_action(
            WaitingFrameStage::Delayed,
            &make_keystroke("enter", none),
            false
        ),
        WaitingOverlayKeyAction::RequestFrame
    );
    assert_eq!(
        resolve_waiting_overlay_key_action(
            WaitingFrameStage::Calm,
            &make_keystroke("enter", none),
            false
        ),
        WaitingOverlayKeyAction::BlockRemote
    );
    assert_eq!(
        resolve_waiting_overlay_key_action(
            WaitingFrameStage::Delayed,
            &make_keystroke("enter", none),
            true
        ),
        WaitingOverlayKeyAction::BlockRemote
    );
    // Tab / Shift+Tab：放行 GPUI 焦点遍历，不偷回隐藏画布。
    assert_eq!(
        resolve_waiting_overlay_key_action(
            WaitingFrameStage::Delayed,
            &make_keystroke("tab", none),
            false
        ),
        WaitingOverlayKeyAction::AllowFocusTraversal
    );
    assert_eq!(
        resolve_waiting_overlay_key_action(
            WaitingFrameStage::Delayed,
            &make_keystroke("tab", shift),
            false
        ),
        WaitingOverlayKeyAction::AllowFocusTraversal
    );
    // 普通字符、Ctrl+Tab、带修饰键 Esc 等一律阻断，绝不透传远端锁屏。
    for keystroke in [
        make_keystroke("a", none),
        make_keystroke("tab", ctrl),
        make_keystroke("escape", ctrl),
    ] {
        assert_eq!(
            resolve_waiting_overlay_key_action(WaitingFrameStage::Delayed, &keystroke, false),
            WaitingOverlayKeyAction::BlockRemote
        );
    }
    // 阻断浮层真值下，普通按键与远端组合键都不得进入远端转发分支。
    assert_eq!(
        resolve_overlay_key_decision(&make_keystroke("a", none), true, false),
        OverlayKeyDecision::BlockRemoteInOverlay
    );

    // 本地动作分派与视图接线一致：Esc 断开使用统一原因，Enter 仅补发 ManualRefresh IDR。
    let bridge = RecordingBridge::default();
    let esc_action = resolve_waiting_overlay_key_action(
        WaitingFrameStage::Delayed,
        &make_keystroke("escape", none),
        false,
    );
    if esc_action == WaitingOverlayKeyAction::Disconnect {
        dispatch_waiting_frame_recovery_action(WaitingFrameRecoveryAction::Disconnect, &bridge)
            .expect("esc disconnect dispatch");
    }
    let enter_action = resolve_waiting_overlay_key_action(
        WaitingFrameStage::Delayed,
        &make_keystroke("enter", none),
        false,
    );
    if enter_action == WaitingOverlayKeyAction::RequestFrame {
        dispatch_waiting_frame_recovery_action(WaitingFrameRecoveryAction::RequestFrame, &bridge)
            .expect("enter refresh dispatch");
    }
    let state = bridge.state.lock().unwrap_or_else(|p| p.into_inner());
    assert_eq!(
        state.disconnect_reasons,
        vec![WAITING_FIRST_FRAME_DISCONNECT_REASON.to_owned()]
    );
    assert_eq!(state.idr_reasons, vec![IdrReason::ManualRefresh]);
    assert_eq!(state.reconnect_calls, 0);
}

/// 回归测试：桥接侧异步重连早期失败必须清除在途标志并透出错误横幅，
/// 且 UI 保险丝具备足够大的有界超时与尝试/代次守卫，按钮绝不会永久停留在加载态。
#[test]
fn early_reconnect_failure_resets_in_flight_and_surfaces_error() {
    let mut in_flight = true;
    let error = apply_reconnect_bridge_feedback(
        &mut in_flight,
        Some("本机尚未连上中继服务器，暂时无法切换安全中转".to_owned()),
    );
    assert!(!in_flight, "早期重连失败必须立即清除在途加载态");
    assert_eq!(
        error.as_deref(),
        Some("本机尚未连上中继服务器，暂时无法切换安全中转")
    );

    let mut still_in_flight = true;
    assert!(apply_reconnect_bridge_feedback(&mut still_in_flight, None).is_none());
    assert!(still_in_flight, "无错误回执时不得误清在途态");

    // 有界 UI 保险丝：仅当前尝试与代次且仍在途时生效，晚到旧任务不得清除新重连。
    assert!(should_finish_reconnect_guard(true, true, true));
    assert!(!should_finish_reconnect_guard(false, true, true));
    assert!(!should_finish_reconnect_guard(true, false, true));
    assert!(!should_finish_reconnect_guard(true, true, false));
    assert!(RECONNECT_UI_GUARD_TIMEOUT > Duration::from_secs(25));
}
