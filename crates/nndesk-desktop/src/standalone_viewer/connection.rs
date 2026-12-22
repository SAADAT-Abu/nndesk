//! 独立 ALPN 会话的能力预检、鉴权与重连认领。
//! @author kongweiguang

use crate::{
    runtime::DesktopRuntime,
    shared_peer::{SharedPeerTransport, current_device_os},
};
use nndesk_application::{
    AppError, ControlMessage, ShutdownDeadline, ViewerConnectRequest,
    ports::transport::{ConnectionPurpose, PeerAddress, PeerTransport},
    viewer::handshake::{
        execute_viewer_auth, execute_viewer_stream_negotiation, send_control_with_deadline,
    },
};
use nndesk_domain::{AccessMode, DeviceId, SessionId};
use nndesk_protocol::{
    FEAT_BIDIR_VIRTUAL_FILE_TREE, FEAT_STANDALONE_APP, FEAT_STANDALONE_INPUT_EPOCH,
    FEAT_STANDALONE_LIVE_PREVIEW, PeerCapabilitiesExtInfo, StreamNegotiation,
};
use nndesk_transport::PeerConnectOptions;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// 观看端握手宣告的能力位；输入 epoch 与独立应用能力必须成对协商。
pub(super) const VIEWER_FEATURE_BITS: u64 = FEAT_STANDALONE_APP
    | FEAT_STANDALONE_INPUT_EPOCH
    | FEAT_STANDALONE_LIVE_PREVIEW
    | FEAT_BIDIR_VIRTUAL_FILE_TREE
    | nndesk_protocol::FEAT_APP_ICONS;

pub(crate) struct Connected {
    pub transport: Arc<dyn PeerTransport>,
    pub negotiated: StreamNegotiation,
    pub peer: Arc<nndesk_transport::IrohPeerTransport>,
    pub remote_capabilities: Option<PeerCapabilitiesExtInfo>,
}

pub(crate) enum ConnectError {
    UpgradeRequired,
    Failure(AppError),
}

/// 仅使用轻量通道的能力通告判断版本；无法建链和明确不支持须分开呈现。
async fn check_capability(
    runtime: &Arc<DesktopRuntime>,
    device: DeviceId,
) -> Result<(), ConnectError> {
    let _lease = runtime.app_resource_lease(device);
    let (endpoint, transport, lightweight) = runtime
        .get_or_connect_file_transport(device)
        .await
        .map_err(|error| ConnectError::Failure(AppError::Transport(error)))?;
    let mut receiver = if lightweight {
        runtime
            .file_transports
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&endpoint)
            .filter(|entry| Arc::ptr_eq(&entry.transport, &transport))
            .map(|entry| entry.catalog.capabilities.subscribe())
    } else {
        runtime
            .find_viewer_session_for_effective_device(device)
            .map(|session| session.catalog.capabilities.subscribe())
    }
    .ok_or_else(|| {
        ConnectError::Failure(AppError::Transport(
            "Capability query connection closed".into(),
        ))
    })?;
    if receiver.borrow().is_none() {
        let _ = tokio::time::timeout(Duration::from_millis(750), receiver.changed()).await;
    }
    let supported = *receiver.borrow();
    match super::policy::capability(supported) {
        super::policy::Capability::Supported => Ok(()),
        super::policy::Capability::UpgradeRequired => Err(ConnectError::UpgradeRequired),
        super::policy::Capability::Unknown => Err(ConnectError::Failure(AppError::Transport(
            "Cannot confirm the remote single app capability. Please check the connection and retry".into(),
        ))),
    }
}

/// 连接用途由 ALPN 固定，重连沿用逻辑会话身份并递增代次，绝不退回桌面。
pub(crate) async fn connect(
    runtime: &Arc<DesktopRuntime>,
    device_id: DeviceId,
    logical_id: SessionId,
    generation: u64,
    profile: nndesk_domain::StreamProfile,
) -> Result<Connected, ConnectError> {
    check_capability(runtime, device_id).await?;
    let device = runtime.resolve_device_record(device_id).ok_or_else(|| {
        ConnectError::Failure(AppError::InvalidState("Device does not exist".into()))
    })?;
    if runtime.is_local_self_endpoint(&device.endpoint_id) {
        return Err(ConnectError::Failure(AppError::InvalidState(
            "Cannot open a separate remote app on this computer".into(),
        )));
    }
    let mut address = PeerAddress::from_endpoint(device.endpoint_id.clone());
    address.direct_addrs = device.lan_addresses.clone();
    let cloud = runtime
        .account_sync
        .peer_address_hint(device.endpoint_id.as_str());
    let mdns = runtime
        .lan_discovery
        .as_ref()
        .and_then(|discovery| {
            discovery
                .discovered_peers_at(Instant::now())
                .into_iter()
                .find(|peer| peer.endpoint_id == device.endpoint_id)
                .map(|peer| peer.addresses)
        })
        .unwrap_or_default();
    crate::shared_peer::enrich_peer_address_with_hints(&mut address, cloud.as_ref(), &mdns);
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(25));
    let peer = runtime
        .endpoint
        .connect_peer_with_purpose(
            address.clone(),
            PeerConnectOptions::new(false),
            ConnectionPurpose::StandaloneApp,
            deadline.as_instant(),
        )
        .await
        .map_err(ConnectError::Failure)?;
    let peer = Arc::new(peer);
    let transport: Arc<dyn PeerTransport> = Arc::new(SharedPeerTransport::new(peer.clone()));
    let (auth_method, _, credential) = crate::runtime::resolve_launch_auth_strategy(None);
    let request = ViewerConnectRequest {
        target: address,
        device_id: Some(device_id),
        access_mode: AccessMode::FullControl,
        profile,
        auth_method,
        credential,
        capabilities: runtime.codec_report().viewer_capabilities(),
        client_name: runtime.cached_settings().device_name,
        client_os: current_device_os(),
    };
    let outcome = async {
        if execute_viewer_auth(&transport, &request, deadline).await? != AccessMode::FullControl {
            return Err(AppError::PermissionDenied(
                "Separate apps require full control permission".into(),
            ));
        }
        send_control_with_deadline(
            &transport,
            &super::policy::reconnect_claim(logical_id, generation),
            deadline,
        )
        .await?;
        send_control_with_deadline(
            &transport,
            &ControlMessage::PeerCapabilitiesExt {
                feature_bits: VIEWER_FEATURE_BITS,
                hw_encode: false,
                capture_backend: String::new(),
            },
            deadline,
        )
        .await?;
        execute_viewer_stream_negotiation(&transport, &request, deadline).await
    }
    .await;
    match outcome {
        Ok(bootstrap) => Ok(Connected {
            transport,
            peer,
            negotiated: bootstrap.negotiated,
            remote_capabilities: bootstrap.remote_capabilities_ext,
        }),
        Err(error) => {
            let _ = transport
                .close("standalone handshake failed", deadline.as_instant())
                .await;
            Err(ConnectError::Failure(error))
        }
    }
}
