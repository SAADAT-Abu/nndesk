//! Regression for the real handshake order and extended capability delivery. @author kongweiguang
use super::support;

use chrono::Utc;
use nndesk_application::{
    ports::transport::{PeerAddress, PeerTransport},
    viewer::handshake::execute_viewer_auth,
    *,
};
use nndesk_domain::{AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, StreamProfile};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

/// Uses a request different from the default tier, so both the early announced capabilities and the
/// next frame's config are handled.
#[tokio::test]
async fn early_capabilities_configure_transport_and_preserve_profile() {
    let host = HostSessionOrchestrator::new(
        AccessPolicy::default(),
        HostSessionConfig {
            host_name: "host".into(),
            host_os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            displays: vec![DisplayDescriptor::default()],
            default_profile: StreamProfile::balanced(),
        },
        Arc::new(DefaultHostAuthVerifier),
        None,
    )
    .unwrap();
    let now = Utc::now();
    let pin = host.rotate_temporary_pin([1; 8], now, 600, false).unwrap();
    let host_id = EndpointIdentity::parse("nndesk_handshake_host_1234").unwrap();
    let (client, server) = support::MemoryPeerTransport::pair(
        EndpointIdentity::parse("nndesk_handshake_viewer_1234").unwrap(),
        host_id.clone(),
    );
    let configured = server.configured_bits.clone();
    let client: Arc<dyn PeerTransport> = Arc::new(client);
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let profile = StreamProfile::high_refresh_game();
    let bits = nndesk_protocol::FEAT_OOB_P2P_UPGRADE;
    let (_, record) = tokio::join!(
        async {
            let request = ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: profile.clone(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "viewer".into(),
                client_os: DeviceOs::Windows,
            };
            execute_viewer_auth(&client, &request, deadline)
                .await
                .unwrap();
            client
                .send_control(&ControlMessage::PeerCapabilitiesExt {
                    feature_bits: bits,
                    hw_encode: true,
                    capture_backend: "capture".into(),
                })
                .await
                .unwrap();
            client
                .send_control(&ControlMessage::UpdateProfile(profile.clone()))
                .await
                .unwrap();
        },
        host.handle_incoming_peer(Box::new(server), now, deadline)
    );
    let record = record.unwrap();
    assert_eq!(record.initial_profile, profile);
    assert_eq!(configured.load(Ordering::Acquire), bits);
    assert_eq!(
        host.peer_capabilities_ext(record.session_id),
        Some(PeerCapabilitiesExtInfo {
            feature_bits: bits,
            hw_encode: true,
            capture_backend: "capture".into()
        })
    );
}
