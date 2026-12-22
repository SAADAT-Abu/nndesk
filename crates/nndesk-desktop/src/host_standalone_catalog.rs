//! 双宿主共享的单应用目录响应。@author kongweiguang

#[path = "host_standalone_catalog_permission.rs"]
mod permission;

use std::{sync::Arc, time::Duration};

use nndesk_application::{AppError, ControlMessage, ports::system::HostPowerControlPort};
use nndesk_transport::IrohPeerTransport;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::host_ext_handlers::WebRtcSessionSlot;

/// 共用授权和超时处理，确保两个宿主都区分权限拒绝、枚举失败与空目录。
pub(crate) fn spawn_list_standalone_apps_op(
    peer: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    system_control: Arc<dyn HostPowerControlPort>,
    cancel: CancellationToken,
    request_id: u64,
    full_control: bool,
) {
    tokio::spawn(async move {
        let task = tokio::task::spawn_blocking(move || {
            permission::authorized_catalog(full_control, || system_control.list_standalone_apps())
        });
        let result = tokio::select! {
            _ = cancel.cancelled() => return,
            result = tokio::time::timeout(Duration::from_secs(6), task) => result,
        };
        let (apps, error) = match result {
            Ok(Ok(Ok(apps))) => (apps, None),
            Ok(Ok(Err(AppError::PermissionDenied(error)))) if !full_control => {
                (Vec::new(), Some(error))
            }
            _ => (
                Vec::new(),
                Some("Failed to get the remote single app directory. Please retry".to_owned()),
            ),
        };
        let response = ControlMessage::StandaloneApps {
            request_id,
            apps,
            error,
        };
        if let Err(error) = webrtc_slot.send_control_prefer_p2p(&peer, &response).await {
            warn!(%error, request_id, "Failed to send the single app directory response");
        }
    });
}
