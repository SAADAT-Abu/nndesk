//! Regression tests for file transfer error boundaries, the port mapping default stream ID and the
//! host's full ViewOnly gate / expired PIN filtering.
//!
//! @author kongweiguang

mod support;

use std::{sync::Arc, time::Duration};

use chrono::{Duration as ChronoDuration, Utc};
use nndesk_application::{
    AppError, AuthMethod, BulkFrame, ClipboardPayload, CodecCapabilities, ControlMessage,
    DefaultHostAuthVerifier, DisplayDescriptor, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, PortForwardService, ReliableInputEvent, RemotePowerAction,
    ShutdownDeadline, ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::{
        media::InputInjector,
        transport::{BulkStream, PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, PortForwardDirection, PortMappingRule,
    PortProtocol, StreamProfile, TransferId, TransferState,
};
use nndesk_protocol::{FileTransferFrame, PortForwardFrame, bulk::compute_blake3};
use support::{MemoryBulkStream, MemoryEndpoint};
use uuid::Uuid;

struct NoopInjector;
impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(&mut self, _display_id: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

#[tokio::test]
async fn file_transfer_rejects_blake3_tamper_oversized_chunk_and_premature_eof() {
    // 1. After a tampered chunk, both receiver and sender must be marked Failed (never faking a
    //    sender Completed)
    let (sender_stream, receiver_stream) = MemoryBulkStream::pair();
    let receiver_svc = Arc::new(FileTransferService::new());
    let receiver_svc_clone = Arc::clone(&receiver_svc);
    let recv_task = tokio::spawn(async move {
        receiver_svc_clone
            .receive_bytes(&receiver_stream, "D:\\tampered.bin".to_owned())
            .await
    });

    let tid = TransferId::new();
    let good_data = b"authentic-payload";
    let expected_hash = compute_blake3(good_data);
    sender_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: tid,
            file_name: "tampered.bin".to_owned(),
            remote_path: "/tmp/tampered.bin".to_owned(),
            total_bytes: good_data.len() as u64,
            chunk_size: 64,
            blake3_hash: expected_hash,
        }))
        .await
        .expect("offer");
    assert!(matches!(
        sender_stream.recv_frame().await.expect("accept"),
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept { .. }))
    ));
    // Send tampered data that does not match the expected digest
    sender_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
            transfer_id: tid,
            offset: 0,
            data: b"CORRUPTED-payload".to_vec(),
        }))
        .await
        .expect("chunk");
    sender_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: tid,
            blake3_hash: expected_hash,
        }))
        .await
        .expect("complete");

    // The receiver must reply with Reject and be marked Failed
    assert!(matches!(
        sender_stream.recv_frame().await.expect("reject"),
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { .. }))
    ));
    assert!(recv_task.await.expect("join").is_err());
    assert_eq!(
        receiver_svc.get_task(tid).expect("task recorded").state,
        TransferState::Failed
    );

    // 2. A malicious oversized chunk must be blocked before copying, and the task enters Failed
    let (tx2, rx2) = MemoryBulkStream::pair();
    let svc2 = Arc::new(FileTransferService::new());
    let svc2_clone = Arc::clone(&svc2);
    let recv2 = tokio::spawn(async move {
        svc2_clone
            .receive_bytes(&rx2, "D:\\overflow.bin".to_owned())
            .await
    });
    let tid2 = TransferId::new();
    tx2.send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
        transfer_id: tid2,
        file_name: "overflow.bin".to_owned(),
        remote_path: "/tmp/overflow.bin".to_owned(),
        total_bytes: 8,
        chunk_size: 64,
        blake3_hash: [0u8; 32],
    }))
    .await
    .expect("offer");
    let _ = tx2.recv_frame().await;
    tx2.send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
        transfer_id: tid2,
        offset: 0,
        data: vec![0xFFu8; 32],
    }))
    .await
    .expect("oversized chunk");
    assert!(recv2.await.expect("join2").is_err());
    assert_eq!(
        svc2.get_task(tid2).expect("task2 recorded").state,
        TransferState::Failed
    );

    // 3. If the peer drops the stream while the sender waits for final confirmation, the sender
    //    task must enter Failed rather than a zombie Verifying
    let (tx3, rx3) = MemoryBulkStream::pair();
    drop(rx3);
    let svc3 = FileTransferService::new();
    let send_err = svc3
        .send_bytes(
            &tx3,
            "eof.bin".to_owned(),
            "C:\\eof.bin".to_owned(),
            "/tmp/eof.bin".to_owned(),
            b"hello",
            Some(16),
        )
        .await;
    assert!(send_err.is_err());
    assert_eq!(svc3.list_tasks()[0].state, TransferState::Failed);
}

#[tokio::test]
async fn port_forward_default_starts_stream_id_at_one_and_checks_ack_stream_id() {
    let pf = PortForwardService::default();
    let rule = PortMappingRule {
        id: Uuid::new_v4(),
        name: "API".to_owned(),
        protocol: PortProtocol::Tcp,
        direction: PortForwardDirection::LocalToRemote,
        bind_host: "127.0.0.1".to_owned(),
        bind_port: 9000,
        target_host: "127.0.0.1".to_owned(),
        target_port: 9000,
        enabled: true,
    };
    let rule_id = rule.id;
    pf.upsert_rule(rule).expect("upsert");

    let (client, server) = MemoryBulkStream::pair();
    let server_task = tokio::spawn(async move {
        let frame = server.recv_frame().await.expect("recv").expect("open");
        let stream_id = match frame {
            BulkFrame::PortForward(PortForwardFrame::Open { stream_id, .. }) => stream_id,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(stream_id, 1);
        server
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::OpenAck {
                stream_id: 999,
                accepted: false,
                reason: Some("wrong stream".to_owned()),
            }))
            .await
            .expect("send mismatched ack");
    });

    let err = pf
        .open_tunnel(rule_id, &client)
        .await
        .expect_err("mismatched stream_id ack must be rejected as unexpected");
    assert!(matches!(err, AppError::Transport(msg) if msg.contains("unexpected frame")));
    server_task.await.expect("server done");
}

#[tokio::test]
async fn host_filters_expired_pin_and_blocks_all_view_only_mutations() {
    let viewer_id = EndpointIdentity::parse("nndesk_edge_viewer_0123456789").expect("valid");
    let host_id = EndpointIdentity::parse("nndesk_edge_host_0123456789").expect("valid");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let policy = AccessPolicy {
        default_access_mode: AccessMode::ViewOnly,
        ..AccessPolicy::default()
    };
    let host = Arc::new(
        HostSessionOrchestrator::new(
            policy,
            HostSessionConfig {
                host_name: "edge-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::baseline(),
                displays: vec![DisplayDescriptor {
                    id: 0,
                    name: "Primary".to_owned(),
                    model_name: None,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    x: 0,
                    y: 0,
                    is_primary: true,
                    is_virtual: false,
                    scale_percent: 100,
                    dpi_scale_percent: 100,
                }],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host"),
    );

    // 1. An expired PIN must never appear in AuthChallenge.methods
    let t0 = Utc::now();
    let expired_pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], t0, 10, false)
        .expect("pin");
    let host_c1 = Arc::clone(&host);
    let ep_c1 = Arc::clone(&host_ep);
    let t_after_expiry = t0 + ChronoDuration::seconds(30);
    let expired_task = tokio::spawn(async move {
        let incoming = ep_c1.accept().await.expect("accept");
        let _ = host_c1
            .handle_incoming_peer(
                incoming,
                t_after_expiry,
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
    });
    let viewer_expired = ViewerSessionOrchestrator::new(
        viewer_ep.clone(),
        host_id.clone(),
        None,
        AccessMode::ViewOnly,
        StreamProfile::balanced(),
    )
    .expect("viewer");
    let err = viewer_expired
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id.clone()),
                device_id: None,
                access_mode: AccessMode::ViewOnly,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: expired_pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "V".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await
        .expect_err("expired pin must not be offered");
    assert!(matches!(
        err,
        AppError::AuthFailed(msg) if msg == "The host currently has no available external verification method"
    ));
    expired_task.await.expect("expired task");

    // 2. After a valid PIN connects into ViewOnly, every host-modifying command must return
    //    PermissionDenied
    let fresh_pin = host
        .rotate_temporary_pin([8, 7, 6, 5, 4, 3, 2, 1], t_after_expiry, 300, false)
        .expect("fresh pin");
    let host_c2 = Arc::clone(&host);
    let ep_c2 = Arc::clone(&host_ep);
    let host_task = tokio::spawn(async move {
        let incoming = ep_c2.accept().await.expect("accept");
        host_c2
            .handle_incoming_peer(
                incoming,
                t_after_expiry,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("connected")
    });
    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::ViewOnly,
        StreamProfile::balanced(),
    )
    .expect("viewer");
    viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::ViewOnly,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: fresh_pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "RO".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer connected");
    let record = host_task.await.expect("record");

    let mut injector = NoopInjector;
    let forbidden_msgs = [
        ControlMessage::InputReliable(ReliableInputEvent::ReleaseAllModifiers),
        ControlMessage::RequestVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: true,
        },
        ControlMessage::RestoreDisplays,
        ControlMessage::PrivacyScreen { enabled: true },
        ControlMessage::LockRemoteInput { locked: true },
        ControlMessage::MuteHostAudio { muted: true },
        ControlMessage::SetMicPassthrough { enabled: true },
        ControlMessage::SetVoiceIntercom { enabled: true },
        ControlMessage::PowerAction(RemotePowerAction::LockScreen),
        ControlMessage::ClipboardUpdate(ClipboardPayload::Text("blocked".to_owned())),
    ];
    for msg in forbidden_msgs {
        let res = host.handle_control_message(record.session_id, &msg, &mut injector);
        assert!(
            matches!(res, Err(AppError::PermissionDenied(_))),
            "ViewOnly must reject {msg:?}, got {res:?}"
        );
    }

    // Verify single-session disconnect_session cleanup
    assert!(
        host.disconnect_session(
            record.session_id,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2))
        )
        .await
        .expect("disconnect ok")
    );
    assert!(host.active_sessions().is_empty());
}

#[tokio::test]
async fn host_allows_mute_host_audio_for_full_control_session() {
    let viewer_id = EndpointIdentity::parse("nndesk_mute_viewer_0123456789").expect("valid");
    let host_id = EndpointIdentity::parse("nndesk_mute_host_0123456789").expect("valid");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "mute-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::baseline(),
                displays: vec![DisplayDescriptor {
                    id: 0,
                    name: "Primary".to_owned(),
                    model_name: None,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    x: 0,
                    y: 0,
                    is_primary: true,
                    is_virtual: false,
                    scale_percent: 100,
                    dpi_scale_percent: 100,
                }],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host"),
    );

    let now = Utc::now();
    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], now, 300, false)
        .expect("pin");
    let host_c = Arc::clone(&host);
    let ep_c = Arc::clone(&host_ep);
    let host_task = tokio::spawn(async move {
        let incoming = ep_c.accept().await.expect("accept");
        host_c
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("connected")
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");
    viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "FC".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer connected");
    let record = host_task.await.expect("record");

    let mut injector = NoopInjector;
    host.handle_control_message(
        record.session_id,
        &ControlMessage::MuteHostAudio { muted: true },
        &mut injector,
    )
    .expect("FullControl must allow MuteHostAudio(true)");
    host.handle_control_message(
        record.session_id,
        &ControlMessage::MuteHostAudio { muted: false },
        &mut injector,
    )
    .expect("FullControl must allow MuteHostAudio(false)");

    let _ = host
        .disconnect_session(
            record.session_id,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
}
