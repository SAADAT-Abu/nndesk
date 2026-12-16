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
    session::{
        WAITING_FIRST_FRAME_CALM_COPY, WAITING_FIRST_FRAME_COPY, WAITING_FIRST_FRAME_DELAYED_AFTER,
        WAITING_FIRST_FRAME_DISCONNECT_REASON, WAITING_FIRST_FRAME_GUIDANCE,
        WAITING_RECONNECT_LABEL, WAITING_REFRESH_COOLDOWN, WAITING_REQUEST_ELEVATION_PENDING_LABEL,
        WAITING_REQUEST_FRAME_LABEL, WaitingFrameOverlayModel, WaitingFrameRecoveryAction,
        WaitingFrameStage, dispatch_waiting_frame_recovery_action,
        should_clear_frame_store_for_snapshot, should_reset_waiting_refresh_cooldown,
        should_show_waiting_frame_elevation_button,
    },
};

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
    assert!(calm.show_spinner);
    assert!(!calm.show_guidance);
    assert!(!calm.show_recovery_actions);

    let delayed =
        WaitingFrameOverlayModel::resolve(SessionPhase::Streaming, false, Duration::from_secs(8));
    assert_eq!(delayed.stage, WaitingFrameStage::Delayed);
    assert!(!delayed.show_spinner);
    assert!(delayed.show_guidance);
    assert!(delayed.show_recovery_actions);

    let cleared =
        WaitingFrameOverlayModel::resolve(SessionPhase::Streaming, true, Duration::from_secs(30));
    assert_eq!(cleared.stage, WaitingFrameStage::Hidden);
    assert!(!cleared.show_spinner);
    assert!(!cleared.show_guidance);
    assert!(!cleared.show_recovery_actions);

    let closed =
        WaitingFrameOverlayModel::resolve(SessionPhase::Closed, false, Duration::from_secs(30));
    assert_eq!(closed.stage, WaitingFrameStage::Hidden);
}

/// 回归测试：平静态主文案与延迟引导文案分别覆盖等待提示和锁屏/息屏/后台服务排障指引。
#[test]
fn waiting_overlay_copy_and_recovery_labels_match_user_guidance() {
    assert_eq!(WAITING_FIRST_FRAME_CALM_COPY, "正在等待远端画面…");
    assert!(WAITING_FIRST_FRAME_COPY.contains("锁屏"));
    assert!(WAITING_FIRST_FRAME_COPY.contains("解锁后将自动出画"));
    assert!(WAITING_FIRST_FRAME_COPY.contains("后台系统服务"));
    assert!(!WAITING_FIRST_FRAME_COPY.contains("8 秒"));
    assert_eq!(WAITING_FIRST_FRAME_GUIDANCE.len(), 3);
    assert!(
        WAITING_FIRST_FRAME_GUIDANCE
            .iter()
            .all(|line| !line.is_empty())
    );
    assert_eq!(WAITING_REQUEST_FRAME_LABEL, "重新请求画面");
    assert_eq!(WAITING_RECONNECT_LABEL, "重新连接");
    assert_eq!(WAITING_REQUEST_ELEVATION_PENDING_LABEL, "正在请求高权限…");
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
