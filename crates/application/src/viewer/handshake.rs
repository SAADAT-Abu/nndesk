//! 主控端与被控端共享的挑战响应摘要及有界控制通道收发辅助函数。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_domain::{AccessMode, DeviceOs};
pub use nndesk_protocol::compute_auth_proof_digest;
use nndesk_protocol::{
    AuthMethod, AuthProof, ControlMessage, DisplayDescriptor, HandshakeHello,
    HostPlatformCapabilities, PROTOCOL_VERSION, PeerCapabilitiesExtInfo, StreamNegotiation,
};
use uuid::Uuid;

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    ports::{storage::is_placeholder_device_name, transport::PeerTransport},
    viewer::session_orchestrator::ViewerConnectRequest,
};

/// 在共享绝对截止时间内发送控制消息，超时立即返回 `AppError::Timeout`。
pub async fn send_control_with_deadline(
    transport: &Arc<dyn PeerTransport>,
    message: &ControlMessage,
    deadline: ShutdownDeadline,
) -> Result<(), AppError> {
    let remaining = deadline.remaining();
    if remaining.is_zero() {
        return Err(AppError::Timeout("控制消息发送前已到达截止时间".to_owned()));
    }
    tokio::time::timeout(remaining, transport.send_control(message))
        .await
        .map_err(|_| AppError::Timeout("发送控制消息超时".to_owned()))?
}

/// 在共享绝对截止时间内读取下一条控制消息，对端提前断开返回 `AppError::Transport`。
pub async fn recv_control_with_deadline(
    transport: &Arc<dyn PeerTransport>,
    deadline: ShutdownDeadline,
) -> Result<ControlMessage, AppError> {
    let remaining = deadline.remaining();
    if remaining.is_zero() {
        return Err(AppError::Timeout("等待控制消息前已到达截止时间".to_owned()));
    }
    let received = tokio::time::timeout(remaining, transport.recv_control())
        .await
        .map_err(|_| AppError::Timeout("等待控制消息超时".to_owned()))??;
    received.ok_or_else(|| AppError::Transport("对端提前关闭了控制通道".to_owned()))
}

/// 将线缆鉴权枚举映射为面向用户的中文名称，避免把 Rust 内部标识泄漏到失败覆盖层。
///
/// 这里故意不实现 `Debug` 格式化：新增鉴权方式时必须显式补充本地化文案，才能通过穷尽性检查。
fn auth_method_label(method: AuthMethod) -> &'static str {
    match method {
        AuthMethod::TrustedPeerKey => "受信任设备免密接入",
        AuthMethod::TemporaryPin => "临时验证码",
        AuthMethod::UnattendedPassword => "无人值守密码",
    }
}

/// 执行主控端 `Hello` → `AuthChallenge` → `AuthResponse` → `AuthResult` 鉴权子流程。
pub async fn execute_viewer_auth(
    transport: &Arc<dyn PeerTransport>,
    request: &ViewerConnectRequest,
    deadline: ShutdownDeadline,
) -> Result<AccessMode, AppError> {
    let hello = ControlMessage::Hello(HandshakeHello {
        protocol_version: PROTOCOL_VERSION,
        client_name: request.client_name.clone(),
        os: request.client_os,
        capabilities: request.capabilities.clone(),
        requested_mode: request.access_mode,
    });
    send_control_with_deadline(transport, &hello, deadline).await?;

    let (nonce, allowed_methods) = match recv_control_with_deadline(transport, deadline).await? {
        ControlMessage::AuthChallenge { nonce, methods } => (nonce, methods),
        ControlMessage::AuthResult {
            accepted: false,
            reason,
            ..
        } => {
            return Err(AppError::AuthFailed(
                reason.unwrap_or_else(|| "对端拒绝接入".to_owned()),
            ));
        }
        other => {
            return Err(AppError::Transport(format!(
                "握手阶段收到非预期控制消息：{other:?}"
            )));
        }
    };

    if !allowed_methods.contains(&request.auth_method) {
        return Err(AppError::AuthFailed(format!(
            "被控端未启用所选鉴权方式：{}",
            auth_method_label(request.auth_method)
        )));
    }

    let client_nonce = *Uuid::new_v4().as_bytes();
    let proof_bytes = compute_auth_proof_digest(&nonce, &client_nonce, &request.credential);
    let auth_response = ControlMessage::AuthResponse(AuthProof {
        method: request.auth_method,
        proof_bytes,
        client_nonce,
    });
    send_control_with_deadline(transport, &auth_response, deadline).await?;

    match recv_control_with_deadline(transport, deadline).await? {
        ControlMessage::AuthResult {
            accepted: true,
            granted_mode,
            ..
        } => Ok(granted_mode),
        ControlMessage::AuthResult {
            accepted: false,
            reason,
            ..
        } => Err(AppError::AuthFailed(
            reason.unwrap_or_else(|| "对端拒绝认证".to_owned()),
        )),
        other => Err(AppError::Transport(format!(
            "鉴权阶段收到非预期控制消息：{other:?}"
        ))),
    }
}

/// 主控端流协商阶段收到的初始会话引导数据（含可选 `HostInfo`、远端真实主机名、显示器拓扑与协商流参数）。
#[derive(Clone, Debug)]
pub struct NegotiatedSessionBootstrap {
    pub displays: Vec<DisplayDescriptor>,
    pub negotiated: StreamNegotiation,
    pub remote_os: Option<DeviceOs>,
    pub remote_host_name: Option<String>,
    pub remote_capabilities: Option<HostPlatformCapabilities>,
    pub remote_capabilities_ext: Option<PeerCapabilitiesExtInfo>,
}

/// 凭据通过不代表已占有交互桌面，协商期必须向调用方透传冲突原因。
pub async fn execute_viewer_stream_negotiation(
    transport: &Arc<dyn PeerTransport>,
    request: &ViewerConnectRequest,
    deadline: ShutdownDeadline,
) -> Result<NegotiatedSessionBootstrap, AppError> {
    send_control_with_deadline(
        transport,
        &ControlMessage::UpdateProfile(request.profile.clone()),
        deadline,
    )
    .await?;

    let mut displays = Vec::new();
    let mut remote_os = None;
    let mut remote_host_name = None;
    let mut remote_capabilities = None;
    let mut remote_capabilities_ext = None;
    let negotiated = loop {
        match recv_control_with_deadline(transport, deadline).await? {
            ControlMessage::HostInfo {
                host_os,
                host_name,
                capabilities,
            } => {
                remote_os = Some(host_os);
                let trimmed = host_name.trim();
                if !is_placeholder_device_name(trimmed) {
                    remote_host_name = Some(trimmed.chars().take(64).collect());
                }
                remote_capabilities = Some(capabilities);
            }
            ControlMessage::PeerCapabilitiesExt {
                feature_bits,
                hw_encode,
                capture_backend,
            } => {
                transport.configure_p2p_upgrade(feature_bits);
                remote_capabilities_ext = Some(PeerCapabilitiesExtInfo {
                    feature_bits,
                    hw_encode,
                    capture_backend,
                });
            }
            ControlMessage::DisplayTopology(list) => displays = list,
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } => {
                let reason = reason.unwrap_or_else(|| "主机拒绝会话".into());
                return Err(if reason.contains("SessionConflict") {
                    AppError::Conflict(reason)
                } else {
                    AppError::PermissionDenied(reason)
                });
            }
            ControlMessage::NegotiateStream(negotiation) => break negotiation,
            ControlMessage::SessionClosing { reason } => {
                return Err(AppError::Transport(format!("对端关闭协商：{reason}")));
            }
            _ => {}
        }
    };
    Ok(NegotiatedSessionBootstrap {
        displays,
        negotiated,
        remote_os,
        remote_host_name,
        remote_capabilities,
        remote_capabilities_ext,
    })
}
