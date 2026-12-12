//! 独立应用 TLS 用途隔离回归。@author kongweiguang

use nndesk_application::ports::transport::{ConnectionPurpose, TransportEndpoint};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use std::time::{Duration, Instant};

/// 旧端点必须在建流前拒绝，连可读取桌面帧的 PeerTransport 都不能创建。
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

/// 真实双端握手必须按各自协商结果分类，不能通过控制消息更改用途。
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
