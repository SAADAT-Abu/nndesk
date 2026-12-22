//! Standalone app TLS purpose isolation regression. @author kongweiguang

use nndesk_application::ports::transport::{ConnectionPurpose, TransportEndpoint};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use std::time::{Duration, Instant};

/// Old endpoints must be refused before streams are set up; not even a PeerTransport able to read
/// desktop frames may be created.
#[tokio::test]
async fn app_dial_never_falls_back() {
    let host = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .unwrap();
    let client = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    tokio::select! {
        result = client.connect_with_purpose(host.local_peer_address().unwrap(), ConnectionPurpose::StandaloneApp, deadline) => {
            assert!(matches!(result, Err(nndesk_application::AppError::Transport(_))));
        }
        _ = host.accept() => panic!("legacy host accepted app ALPN"),
    }
}

/// A real two-sided handshake must classify by each side's negotiated result, and control messages
/// cannot change the purpose.
#[tokio::test]
async fn dual_alpn_classifies_both_ends() {
    let mut config = EndpointConfig::loopback();
    config.accept_standalone_app = true;
    let host = IrohTransportEndpoint::bind(config).await.unwrap();
    let client = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .unwrap();
    for purpose in [ConnectionPurpose::StandaloneApp, ConnectionPurpose::Desktop] {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (outgoing, incoming) = tokio::time::timeout(Duration::from_secs(6), async {
            tokio::join!(
                client.connect_with_purpose(host.local_peer_address().unwrap(), purpose, deadline),
                host.accept()
            )
        })
        .await
        .unwrap();
        assert_eq!(outgoing.unwrap().connection_purpose(), purpose);
        assert_eq!(incoming.unwrap().connection_purpose(), purpose);
    }
}
