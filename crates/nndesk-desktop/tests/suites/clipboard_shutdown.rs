//! @author kongweiguang

use super::*;
use crate::viewer_session::{ActiveViewerPipelines, ViewerSessionInit};
use nndesk_application::{
    AuthMethod, CodecCapabilities, FileTransferService, ShutdownDeadline, ViewerConnectRequest,
    ports::transport::PeerAddress, tools::VirtualClipboardShelf,
};
use nndesk_domain::{AccessMode, DeviceOs, EndpointIdentity, StreamProfile};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};

/// 控制泵没有机会运行尾部清理时，断开仍须移除本会话挂载并撤销本地路径授权。
#[tokio::test]
async fn expired_shutdown_unmounts_and_withdraws() {
    let temp = tempfile::tempdir().unwrap();
    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "viewer".into(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: Arc::new(
            IrohTransportEndpoint::bind(EndpointConfig::loopback())
                .await
                .unwrap(),
        ),
        request: ViewerConnectRequest {
            target: PeerAddress::from_endpoint(
                EndpointIdentity::parse("peer-endpoint-id").unwrap(),
            ),
            device_id: None,
            access_mode: AccessMode::FullControl,
            profile: StreamProfile::balanced(),
            auth_method: AuthMethod::TemporaryPin,
            credential: Vec::new(),
            capabilities: CodecCapabilities::baseline(),
            client_name: "viewer".into(),
            client_os: DeviceOs::Windows,
        },
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: temp.path().into(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .unwrap();
    let key = Arc::as_ptr(&session) as usize;
    let shelf = Arc::new(VirtualClipboardShelf::new());
    let path = temp.path().join("sample.txt");
    std::fs::write(&path, b"test").unwrap();
    let snapshot = shelf.offer_paths(&[path]);
    let remote_path = &snapshot.entries[0].remote_path;
    assert!(shelf.authorize_stream_source(remote_path).is_ok());
    viewer_clip_mounts().lock().unwrap().insert(
        key,
        ViewerClipMountSlot {
            owner_token: alloc_virtual_clipboard_owner_token(),
            active_source: None,
        },
    );
    *session.active_pipelines.lock().await = Some(ActiveViewerPipelines {
        local_clip_shelf: Arc::clone(&shelf),
        cancel: Default::default(),
        decoder_runner: Default::default(),
        secondary_decoders: Default::default(),
        tasks: vec![tokio::spawn(std::future::pending())],
    });
    session
        .disconnect_and_stop(
            "test",
            ShutdownDeadline::from_timeout(std::time::Duration::ZERO),
        )
        .await
        .unwrap();
    assert!(!viewer_clip_mounts().lock().unwrap().contains_key(&key));
    assert!(shelf.authorize_stream_source(remote_path).is_err());
}
