//! 独立应用观看端纯状态归约与桥接意图回归。
//! @author kongweiguang

use super::*;
use nndesk_ui::{
    AppWindowControlState as Control, AppWindowInputBlock as Block, AppWindowInputEvent as UiInput,
    StandaloneAppWindowBridge, StandaloneAppWindowSnapshot as Snapshot,
    StandaloneAppWindowStatus as Status,
};
use tokio::sync::mpsc;

fn streaming_snapshot() -> Snapshot {
    Snapshot {
        status: Status::Streaming,
        window_id: 7,
        stream_slot: Some(3),
        generation: 9,
        control_state: Control::Ready,
        ..Snapshot::default()
    }
}

fn descriptor(generation: u64, focused: bool) -> nndesk_protocol::RemoteAppWindowDescriptor {
    nndesk_protocol::RemoteAppWindowDescriptor {
        window_id: 7,
        parent_window_id: None,
        app_id: "app".into(),
        title: "标题".into(),
        kind: nndesk_protocol::RemoteAppWindowKind::Main,
        x: 0,
        y: 0,
        width: 800,
        height: 600,
        dpi_scale_percent: 100,
        minimized: false,
        maximized: false,
        focused,
        stream_slot: Some(3),
        generation,
        state: nndesk_protocol::RemoteAppWindowState::Streaming,
    }
}

/// 软暂停保持 Streaming/槽位/代次不动，只撤销 Ready 输入资格；目录未聚焦更新不能误清阻塞。
#[test]
fn streaming_to_occluded_and_focus_preserves_binding_and_block() {
    let mut snapshot = streaming_snapshot();
    let binding = (
        snapshot.window_id,
        snapshot.stream_slot,
        snapshot.generation,
    );
    assert!(state::apply_soft_pause(
        &mut snapshot,
        9,
        nndesk_protocol::AppWindowPauseReason::Occluded,
        false
    ));
    assert_eq!(snapshot.status, Status::Streaming);
    assert_eq!(
        (
            snapshot.window_id,
            snapshot.stream_slot,
            snapshot.generation
        ),
        binding
    );
    assert_eq!(snapshot.control_state, Control::Blocked(Block::Occluded));
    assert!(!state::input_allowed(&snapshot, true, false));
    state::reconcile_catalog_control(&mut snapshot, &descriptor(9, false), false);
    assert_eq!(snapshot.control_state, Control::Blocked(Block::Occluded));
    assert_eq!(snapshot.status, Status::Streaming);
    state::reconcile_catalog_control(&mut snapshot, &descriptor(9, true), false);
    assert_eq!(snapshot.control_state, Control::Ready);
    assert!(state::input_allowed(&snapshot, true, false));
}

/// 激活失败仍遮挡时升级为持久遮挡提示，旧代次软提示不得生效。
#[test]
fn activation_failure_upgrades_obstruction_and_rejects_old_generation() {
    let mut snapshot = streaming_snapshot();
    assert!(!state::apply_soft_pause(
        &mut snapshot,
        8,
        nndesk_protocol::AppWindowPauseReason::Occluded,
        true
    ));
    assert!(state::apply_soft_pause(
        &mut snapshot,
        9,
        nndesk_protocol::AppWindowPauseReason::Occluded,
        true
    ));
    assert_eq!(
        snapshot.control_state,
        Control::Blocked(Block::ObstructionPersistent)
    );
}

/// 软提示在 StreamBound 之前到达时保持阻塞控制态，绑定完成不会伪造 Ready。
#[test]
fn soft_notice_before_stream_bound_survives_binding() {
    let mut snapshot = Snapshot {
        status: Status::Launching {
            app_name: "app".into(),
            can_cancel: false,
        },
        window_id: 7,
        stream_slot: Some(3),
        generation: 9,
        control_state: Control::Background,
        ..Snapshot::default()
    };
    assert!(state::apply_soft_pause(
        &mut snapshot,
        9,
        nndesk_protocol::AppWindowPauseReason::FocusLost,
        false
    ));
    snapshot.status = Status::Streaming;
    state::reconcile_catalog_control(&mut snapshot, &descriptor(9, false), false);
    assert_eq!(snapshot.status, Status::Streaming);
    assert_eq!(snapshot.control_state, Control::Blocked(Block::FocusLost));
    assert!(!state::input_allowed(&snapshot, true, false));
}

/// 硬屏障具体安全原因跨 PausedBlocked 目录保留，旧代次或未知原因回退捕获失败。
#[test]
fn hard_pause_preserves_specific_security_reason_across_catalog() {
    assert_eq!(
        state::hard_pause_reason(Some((9, nndesk_protocol::AppWindowPauseReason::Locked)), 9),
        nndesk_ui::AppWindowPauseReason::Locked
    );
    assert_eq!(
        state::hard_pause_reason(
            Some((9, nndesk_protocol::AppWindowPauseReason::UacOrSecureDesktop)),
            9
        ),
        nndesk_ui::AppWindowPauseReason::UacOrSecureDesktop
    );
    assert_eq!(
        state::hard_pause_reason(Some((8, nndesk_protocol::AppWindowPauseReason::Locked)), 9),
        nndesk_ui::AppWindowPauseReason::CaptureError
    );
}

/// 旧代次目录不能覆盖新代次状态，硬暂停后的旧槽绑定仍被判定过期。
#[test]
fn older_generation_never_overwrites_newer_state() {
    assert!(state::generation_not_older(9, 9));
    assert!(state::generation_not_older(9, 10));
    assert!(!state::generation_not_older(9, 8));
    assert!(super::policy::paused_slot_is_stale(Some(3), Some(3)));
    assert!(!super::policy::paused_slot_is_stale(Some(3), Some(4)));
}

/// 撤销控制后排队普通输入丢弃，但 ReleaseAll 释放屏障始终放行，本地激活超时可退出。
#[test]
fn revoked_control_drops_queued_input_except_release_all_and_expires_activation() {
    let mut snapshot = streaming_snapshot();
    snapshot.control_state = Control::Activating;
    assert!(!state::input_allowed(&snapshot, true, false));
    assert!(state::input_allowed(&snapshot, true, true));
    assert!(!state::expire_activation_control(&mut snapshot, 8));
    assert!(state::expire_activation_control(&mut snapshot, 9));
    assert_eq!(snapshot.control_state, Control::Blocked(Block::FocusLost));
    assert!(!state::input_allowed(&snapshot, true, false));
    assert!(state::input_allowed(&snapshot, true, true));
    assert!(!state::expire_activation_control(&mut snapshot, 9));
}

/// 普通焦点请求只发送 Focus；首帧重试显式发送 RequestIdr 而不附带激活命令。
#[test]
fn focus_sends_zero_idr_and_keyframe_request_is_exclusive() {
    let shell = nndesk_domain::SessionId::new();
    let ticket = Ticket {
        connection_generation: 1,
        window_id: 7,
        generation: 3,
        stream_slot: Some(4),
        input_epoch: 1,
    };
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let bridge = Bridge::new(shell, Some(ticket), None, None, sender);
    bridge.request_focus();
    let focus_intent = receiver.try_recv().unwrap();
    assert!(matches!(
        focus_intent,
        Intent::Command(_, _, nndesk_protocol::RemoteAppWindowCommand::Focus)
    ));
    assert!(receiver.try_recv().is_err());
    bridge.request_keyframe();
    let keyframe_intent = receiver.try_recv().unwrap();
    assert!(matches!(keyframe_intent, Intent::RequestIdr(_, Some(t)) if t == ticket));
    assert!(receiver.try_recv().is_err());
    // 释放屏障本身仍可被构造为输入意图，不混入激活路径。
    bridge.send_input(UiInput::ReleaseAllModifiers);
    assert!(matches!(
        receiver.try_recv().unwrap(),
        Intent::Input {
            event: UiInput::ReleaseAllModifiers,
            ..
        }
    ));
}
