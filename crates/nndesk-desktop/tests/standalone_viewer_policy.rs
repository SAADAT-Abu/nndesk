//! 单应用请求策略和兼容性边界的回归覆盖。
//! @author kongweiguang

#[path = "../src/standalone_viewer/policy.rs"]
mod policy;

use nndesk_application::ControlMessage;
use nndesk_domain::{QuickAppLaunchMode, QuickLaunchApp};
use policy::Capability;

/// 固定稳定应用标识，验证请求从设备配置传递业务身份。
fn app() -> QuickLaunchApp {
    QuickLaunchApp {
        id: uuid::Uuid::nil(),
        launch_mode: QuickAppLaunchMode::StandaloneApp,
        app_id: Some("app-stable".into()),
        name: "Example".into(),
        executable_path: "C:\\Example.exe".into(),
        args: vec!["--example".into()],
        icon_key: None,
    }
}

#[test]
/// 能力未响应时保留网络故障语义，只有明确不支持才提示升级。
fn old_peer_and_unknown_capability_are_distinct() {
    assert_eq!(policy::capability(None), Capability::Unknown);
    assert_eq!(policy::capability(Some(0)), Capability::UpgradeRequired);
    assert_eq!(
        policy::capability(Some(nndesk_protocol::FEAT_STANDALONE_APP)),
        Capability::Supported
    );
}

#[test]
/// 候选选择必须引用当前候选且使用新请求编号，避免误绑定任意窗口。
fn candidate_selection_produces_new_targeted_request() {
    assert!(policy::candidate_allowed(&[4, 7], 7));
    assert!(!policy::candidate_allowed(&[4, 7], 8));
    assert!(
        matches!(policy::request(2, &app(), Some(7), false), ControlMessage::AppLaunchOrAttach { request_id: 2, app_id, target_window_id: Some(7), .. } if app_id == "app-stable")
    );
}

#[test]
/// 网络重连只查找已运行应用，不携带可导致远端再次启动的参数。
fn reconnect_requests_reattach_without_launching() {
    assert!(
        matches!(policy::request(3, &app(), None, true), ControlMessage::AppReattach { request_id: 3, app_id, .. } if app_id == "app-stable")
    );
}

#[test]
/// 连续认领必须保持同一逻辑会话，并随新连接递增代次。
fn reconnect_claims_keep_identity_and_increase_generation() {
    let logical_id = nndesk_domain::SessionId::new();
    let first = policy::reconnect_claim(logical_id, 1);
    let second = policy::reconnect_claim(logical_id, 2);
    assert!(
        matches!(first, ControlMessage::SessionReconnectClaim { logical_session_id, session_generation: 1 } if logical_session_id == logical_id.0)
    );
    assert!(
        matches!(second, ControlMessage::SessionReconnectClaim { logical_session_id, session_generation: 2 } if logical_session_id == logical_id.0)
    );
}

#[test]
/// 桌面会话冲突保持专门的冲突状态和远端原因，不转换为普通重连错误。
fn desktop_session_conflict_is_visible() {
    assert!(
        matches!(policy::conflict_status("设备已有远程桌面会话".into()), nndesk_ui::StandaloneAppWindowStatus::Conflict { message } if message.contains("远程桌面会话"))
    );
}

#[tokio::test]
/// 视频先断后仍需读取排队中的撤权消息，不能自动重连。
async fn video_disconnect_waits_for_session_closing() {
    let mut messages = std::collections::VecDeque::from([
        Ok(Some(ControlMessage::Ping {
            seq: 1,
            client_ts_us: 0,
        })),
        Ok(Some(ControlMessage::SessionClosing {
            reason: "权限已撤销".into(),
        })),
    ]);
    let reason = policy::video_disconnect_reason(
        || std::future::ready(messages.pop_front().unwrap_or(Ok(None))),
        std::time::Duration::from_millis(100),
    )
    .await;
    assert_eq!(reason.as_deref(), Some("权限已撤销"));
}

#[tokio::test]
/// 认证拒绝需要进入终态，不能因视频通道先断而再次发起认证。
async fn video_disconnect_preserves_auth_rejection() {
    let reason = policy::video_disconnect_reason(
        || {
            std::future::ready(Err(nndesk_application::AppError::PermissionDenied(
                "已撤权".into(),
            )))
        },
        std::time::Duration::from_millis(100),
    )
    .await;
    assert!(reason.is_some_and(|message| message.contains("已撤权")));
}

#[tokio::test]
/// 控制通道正常关闭或等待超时表示普通断线，交给有限重连预算处理。
async fn video_disconnect_eof_and_timeout_allow_reconnect() {
    let eof = policy::video_disconnect_reason(
        || std::future::ready(Ok(None)),
        std::time::Duration::from_millis(100),
    )
    .await;
    assert_eq!(eof, None);
    let timeout = policy::video_disconnect_reason(
        std::future::pending::<Result<Option<ControlMessage>, nndesk_application::AppError>>,
        std::time::Duration::from_millis(1),
    )
    .await;
    assert_eq!(timeout, None);
}

#[tokio::test]
/// 控制通道阻塞时仍须有界退出，避免窗口关闭卡住。
async fn control_write_times_out() {
    let result = policy::bounded_control_write(
        std::future::pending::<Result<(), nndesk_application::AppError>>(),
        std::time::Duration::from_millis(1),
    )
    .await;
    assert!(matches!(
        result,
        Err(nndesk_application::AppError::Timeout(_))
    ));
}

#[test]
/// 软暂停后旧槽快照和绑定都不能恢复输入，只有新槽才允许恢复。
fn paused_window_requires_a_new_slot() {
    assert!(policy::paused_slot_is_stale(Some(7), Some(7)));
    assert!(!policy::paused_slot_is_stale(Some(7), Some(8)));
    assert!(!policy::paused_slot_is_stale(Some(7), None));
    assert!(!policy::paused_slot_is_stale(None, Some(7)));
}

#[test]
/// 撤销写入失败必须回收连接，成功且仍有其他壳时才保持连接。
fn local_close_disconnects_on_write_failure_or_last_shell() {
    assert!(policy::close_requires_disconnect(true, true));
    assert!(policy::close_requires_disconnect(true, false));
    assert!(policy::close_requires_disconnect(false, false));
    assert!(!policy::close_requires_disconnect(false, true));
}

#[test]
/// 断线期间才创建的壳没有投递过请求，必须仍可正常启动应用。
fn reconnect_keeps_new_apps_launchable_and_old_apps_attach_only() {
    assert!(!policy::reconnect_reattach(false, false, false));
    assert!(policy::reconnect_reattach(false, true, false));
    assert!(policy::reconnect_reattach(false, false, true));
    assert!(policy::reconnect_reattach(true, false, false));
    assert!(matches!(
        policy::request(1, &app(), None, false),
        ControlMessage::AppLaunchOrAttach { .. }
    ));
    assert!(matches!(
        policy::request(2, &app(), None, true),
        ControlMessage::AppReattach { .. }
    ));
}

#[test]
/// 新旧连接复用窗口编号时，只有当前候选请求的回调有资格选窗。
fn candidate_request_identity_must_match() {
    assert!(!policy::candidate_request_allowed(Some(11), Some(10)));
    assert!(policy::candidate_request_allowed(Some(11), Some(11)));
    assert!(!policy::candidate_request_allowed(None, None));
}

#[test]
/// 尺寸预览不能开启恢复入口；提交和恢复分别设置相反的状态。
fn restore_bounds_availability_changes_only_for_committed_commands() {
    use nndesk_protocol::RemoteAppWindowCommand as Command;
    assert_eq!(
        policy::restore_bounds_after_command(&Command::Resize {
            width: 640,
            height: 480,
            commit: false
        }),
        None
    );
    assert_eq!(
        policy::restore_bounds_after_command(&Command::Resize {
            width: 640,
            height: 480,
            commit: true
        }),
        Some(true)
    );
    assert_eq!(
        policy::restore_bounds_after_command(&Command::RestoreOriginalBounds),
        Some(false)
    );
}

#[test]
/// 已发现候选后即使选窗失败或过期，用户重试也只能查找已有实例。
fn candidates_permanently_change_retry_to_reattach() {
    let mode = policy::request_mode_after_result(
        false,
        nndesk_protocol::AppLaunchStatus::MultipleCandidates,
    );
    let mode_after_failure =
        policy::request_mode_after_result(mode, nndesk_protocol::AppLaunchStatus::Rejected);
    assert!(matches!(
        policy::request(3, &app(), None, mode_after_failure),
        ControlMessage::AppReattach { .. }
    ));
}

#[test]
/// 连接终止必须保留单窗失败；旧重试事件不能重启处理中或健康的应用。
fn failure_is_preserved_and_only_terminal_apps_can_retry() {
    use nndesk_ui::StandaloneAppWindowStatus as Status;
    let failed = Status::LaunchFailed {
        message: "failed".into(),
    };
    let closed = Status::RemoteClosed {
        app_name: "app".into(),
    };
    let connecting = Status::Connecting {
        stage: "connecting".into(),
    };
    assert!(policy::preserve_launch_failure(&failed));
    assert!(!policy::preserve_launch_failure(&connecting));
    assert!(policy::may_retry_app(&failed, false));
    assert!(policy::may_retry_app(&closed, false));
    assert!(!policy::may_retry_app(&failed, true));
    assert!(!policy::may_retry_app(&connecting, false));
    assert!(!policy::may_retry_app(&Status::Streaming, false));
}

#[test]
/// 首帧超时重试应请求当前流关键帧，软暂停且无槽时不能引用旧流。
fn focus_requests_keyframe_only_for_bound_stream() {
    use nndesk_protocol::RemoteAppWindowCommand as Command;
    assert!(policy::focus_needs_keyframe(&Command::Focus, Some(4)));
    assert!(!policy::focus_needs_keyframe(&Command::Focus, None));
    assert!(!policy::focus_needs_keyframe(&Command::Restore, Some(4)));
}
