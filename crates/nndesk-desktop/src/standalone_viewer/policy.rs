//! 单应用入口共享的能力判断与请求构造策略。
//! @author kongweiguang

use nndesk_application::ControlMessage;
use nndesk_domain::QuickLaunchApp;

/// 暂停后旧槽不得重新授权，等待宿主公布新的绑定才能恢复输入。
pub(crate) fn paused_slot_is_stale(paused_slot: Option<u16>, incoming_slot: Option<u16>) -> bool {
    paused_slot.is_some() && paused_slot == incoming_slot
}

/// 关闭最后一个壳或撤销消息写入失败时必须断开原连接。
pub(crate) fn close_requires_disconnect(write_failed: bool, has_remaining: bool) -> bool {
    write_failed || !has_remaining
}

/// 限制控制消息写入时间，避免拥塞时阻塞窗口关闭和会话回收。
pub(crate) async fn bounded_control_write<F>(
    write: F,
    timeout: std::time::Duration,
) -> Result<(), nndesk_application::AppError>
where
    F: std::future::Future<Output = Result<(), nndesk_application::AppError>>,
{
    tokio::time::timeout(timeout, write)
        .await
        .map_err(|_| nndesk_application::AppError::Timeout("发送控制消息超时".into()))?
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Capability {
    Supported,
    UpgradeRequired,
    Unknown,
}

/// 未收到能力通告可能是链路异常，不能把不确定结果误报为旧版本。
pub(crate) fn capability(bits: Option<u64>) -> Capability {
    match bits {
        Some(value) if value & nndesk_protocol::FEAT_STANDALONE_APP != 0 => Capability::Supported,
        Some(_) => Capability::UpgradeRequired,
        None => Capability::Unknown,
    }
}

/// 重连只允许寻找现有应用，避免网络抖动后意外重复启动远端进程。
pub(crate) fn request(
    id: u64,
    app: &QuickLaunchApp,
    target: Option<u64>,
    reattach: bool,
) -> ControlMessage {
    let app_id = app.app_id.clone().unwrap_or_default();
    if reattach {
        ControlMessage::AppReattach {
            request_id: id,
            app_id,
            executable_path: app.executable_path.clone(),
        }
    } else {
        ControlMessage::AppLaunchOrAttach {
            request_id: id,
            app_id,
            executable_path: app.executable_path.clone(),
            args: app.args.clone(),
            target_window_id: target,
        }
    }
}

/// 仅接受本轮响应中的候选编号，禁止窗口回调伪造远端目标。
pub(crate) fn candidate_allowed(candidates: &[u64], target: u64) -> bool {
    candidates.contains(&target)
}

/// 逻辑身份跨连接稳定，代次递增交给宿主阻断旧连接回放。
pub(crate) fn reconnect_claim(id: nndesk_domain::SessionId, generation: u64) -> ControlMessage {
    ControlMessage::SessionReconnectClaim {
        logical_session_id: id.0,
        session_generation: generation,
    }
}

/// 冲突必须明确展示，避免用户误以为桌面会话已经被抢占。
pub(crate) fn conflict_status(reason: String) -> nndesk_ui::StandaloneAppWindowStatus {
    nndesk_ui::StandaloneAppWindowStatus::Conflict { message: reason }
}

/// 视频先断时等待控制通道给出撤权原因，统一截止时间防止无关消息延长等待。
pub(crate) async fn video_disconnect_reason<F, Fut>(
    mut receive: F,
    wait: std::time::Duration,
) -> Option<String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<ControlMessage>, nndesk_application::AppError>>,
{
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, receive()).await {
            Ok(Ok(Some(ControlMessage::SessionClosing { reason }))) => return Some(reason),
            Ok(Ok(Some(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }))) => {
                return Some(reason.unwrap_or_else(|| "远端拒绝授权".into()));
            }
            Ok(Err(
                error @ (nndesk_application::AppError::AuthFailed(_)
                | nndesk_application::AppError::PermissionDenied(_)),
            )) => return Some(error.to_string()),
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => return None,
        }
    }
}
