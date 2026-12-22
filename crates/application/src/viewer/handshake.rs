//! Challenge-response digest and bounded control channel send/receive helpers shared by viewer and
//! host.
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

/// Sends a control message within the shared absolute deadline, returning `AppError::Timeout`
/// immediately on timeout.
pub async fn send_control_with_deadline(
    transport: &Arc<dyn PeerTransport>,
    message: &ControlMessage,
    deadline: ShutdownDeadline,
) -> Result<(), AppError> {
    let remaining = deadline.remaining();
    if remaining.is_zero() {
        return Err(AppError::Timeout(
            "The deadline was reached before sending the control message".to_owned(),
        ));
    }
    tokio::time::timeout(remaining, transport.send_control(message))
        .await
        .map_err(|_| AppError::Timeout("Timed out sending the control message".to_owned()))?
}

/// Reads the next control message within the shared absolute deadline, returning
/// `AppError::Transport` if the peer disconnects early.
pub async fn recv_control_with_deadline(
    transport: &Arc<dyn PeerTransport>,
    deadline: ShutdownDeadline,
) -> Result<ControlMessage, AppError> {
    let remaining = deadline.remaining();
    if remaining.is_zero() {
        return Err(AppError::Timeout(
            "The deadline was reached before waiting for the control message".to_owned(),
        ));
    }
    let received = tokio::time::timeout(remaining, transport.recv_control())
        .await
        .map_err(|_| AppError::Timeout("Timed out waiting for the control message".to_owned()))??;
    received
        .ok_or_else(|| AppError::Transport("The peer closed the control channel early".to_owned()))
}

/// Maps the wire authentication enum to a user-facing localized name, so Rust internal identifiers
/// never leak into the failure overlay.
///
/// `Debug` formatting is deliberately not used here: adding an authentication method must add
/// localized text explicitly to pass the exhaustiveness check.
fn auth_method_label(method: AuthMethod) -> &'static str {
    match method {
        AuthMethod::TrustedPeerKey => "Trusted device passwordless access",
        AuthMethod::TemporaryPin => "Temporary PIN",
        AuthMethod::UnattendedPassword => "Unattended password",
    }
}

/// Runs the viewer's `Hello` -> `AuthChallenge` -> `AuthResponse` -> `AuthResult` authentication
/// sub-flow.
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
                reason.unwrap_or_else(|| "The peer refused access".to_owned()),
            ));
        }
        other => {
            return Err(AppError::Transport(format!(
                "Received an unexpected control message during the handshake: {other:?}"
            )));
        }
    };

    if !allowed_methods.contains(&request.auth_method) {
        return Err(AppError::AuthFailed(format!(
            "The host has not enabled the selected authentication method: {}",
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
        } => {
            Err(AppError::AuthFailed(reason.unwrap_or_else(|| {
                "The peer refused authentication".to_owned()
            })))
        }
        other => Err(AppError::Transport(format!(
            "Received an unexpected control message during authentication: {other:?}"
        ))),
    }
}

/// Initial session bootstrap data received by the viewer during stream negotiation (with optional
/// `HostInfo`, the remote real hostname, display topology and negotiated stream parameters).
#[derive(Clone, Debug)]
pub struct NegotiatedSessionBootstrap {
    pub displays: Vec<DisplayDescriptor>,
    pub negotiated: StreamNegotiation,
    pub remote_os: Option<DeviceOs>,
    pub remote_host_name: Option<String>,
    pub remote_capabilities: Option<HostPlatformCapabilities>,
    pub remote_capabilities_ext: Option<PeerCapabilitiesExtInfo>,
}

/// Passing credentials does not mean the interactive desktop is held; the negotiation stage must
/// pass conflict reasons through to the caller.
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
                let reason = reason.unwrap_or_else(|| "The host refused the session".into());
                return Err(if reason.contains("SessionConflict") {
                    AppError::Conflict(reason)
                } else {
                    AppError::PermissionDenied(reason)
                });
            }
            ControlMessage::NegotiateStream(negotiation) => break negotiation,
            ControlMessage::SessionClosing { reason } => {
                return Err(AppError::Transport(format!(
                    "The peer closed the negotiation: {reason}"
                )));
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
