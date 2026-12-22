//! Real dual Iroh Endpoint loopback integration tests: covers four-plane QUIC multiplexing,
//! persistent/ephemeral identities, concurrency isolation and bounded close.
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    executor::ShutdownDeadline,
    host::{DefaultHostAuthVerifier, HostSessionConfig, HostSessionOrchestrator},
    ports::transport::{PeerTransport, TransportEndpoint},
    viewer::{ViewerConnectRequest, ViewerSessionOrchestrator},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, SessionPhase, StreamProfile, TransferId,
    TransportPathKind,
};
use nndesk_protocol::{
    AuthMethod, AuthProof, BulkChannelKind, BulkFrame, CodecCapabilities, ControlMessage,
    DatagramPacket, DisplayDescriptor, FileTransferFrame, FrameFlags, HandshakeHello,
    PROTOCOL_ALPN, PROTOCOL_VERSION, PortForwardFrame, ReliableInputEvent, RemoteTerminalFrame,
    StreamNegotiation, VideoFrameHeader, WireVideoCodec, bulk::compute_blake3,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint, protocol_alpn};
use uuid::Uuid;

/// Helper: builds a pair of real Iroh endpoints bound only to the local loopback interface with the
/// public relay disabled, and sets up a four-plane connection.
async fn connect_loopback_pair() -> Result<
    (
        IrohTransportEndpoint,
        IrohTransportEndpoint,
        Box<dyn PeerTransport>,
        Box<dyn PeerTransport>,
    ),
    Box<dyn std::error::Error>,
> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;
    let deadline = Instant::now() + Duration::from_secs(10);

    let (viewer_res, host_res) =
        tokio::join!(viewer_ep.connect(host_addr, deadline), host_ep.accept());
    let viewer_conn = viewer_res?;
    let host_conn = host_res?;
    Ok((host_ep, viewer_ep, host_conn, viewer_conn))
}

/// Verifies that a persisted Ed25519 private key reproduces exactly the same `EndpointIdentity`,
/// while an ephemeral key generates a brand-new identity on every start.
#[tokio::test]
async fn persistent_and_ephemeral_secret_keys_behave_as_expected()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(protocol_alpn(), PROTOCOL_ALPN);

    let fixed_seed = [0x42u8; 32];
    let ep_first =
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_secret_key(fixed_seed)).await?;
    let first_id = ep_first.local_endpoint_id();
    assert_eq!(ep_first.secret_key_bytes(), fixed_seed);
    ep_first
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;

    let ep_restarted =
        IrohTransportEndpoint::bind(EndpointConfig::loopback().with_secret_key(fixed_seed)).await?;
    assert_eq!(ep_restarted.local_endpoint_id(), first_id);
    ep_restarted
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;

    let ep_temp_a = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let ep_temp_b = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    assert_ne!(ep_temp_a.local_endpoint_id(), ep_temp_b.local_endpoint_id());

    ep_temp_a
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;
    ep_temp_b
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;
    Ok(())
}

/// Verifies the full handshake of the Plane 0 reliable control stream and two-way control
/// messaging, with the peer TLS identity matching exactly.
#[tokio::test]
async fn plane0_control_handshake_roundtrip_over_real_iroh()
-> Result<(), Box<dyn std::error::Error>> {
    let (host_ep, viewer_ep, host_conn, viewer_conn) = connect_loopback_pair().await?;

    assert_eq!(
        viewer_conn.remote_endpoint_id(),
        host_ep.local_endpoint_id()
    );
    assert_eq!(
        host_conn.remote_endpoint_id(),
        viewer_ep.local_endpoint_id()
    );

    let hello = ControlMessage::Hello(HandshakeHello {
        protocol_version: PROTOCOL_VERSION,
        client_name: "Desktop-Viewer".to_owned(),
        os: DeviceOs::Windows,
        capabilities: CodecCapabilities::baseline(),
        requested_mode: AccessMode::FullControl,
    });
    viewer_conn.send_control(&hello).await?;
    assert_eq!(host_conn.recv_control().await?, Some(hello));

    let challenge = ControlMessage::AuthChallenge {
        nonce: [0xAB; 32],
        methods: vec![AuthMethod::TemporaryPin],
    };
    host_conn.send_control(&challenge).await?;
    assert_eq!(viewer_conn.recv_control().await?, Some(challenge));

    let proof = ControlMessage::AuthResponse(AuthProof {
        method: AuthMethod::TemporaryPin,
        proof_bytes: vec![1, 2, 3, 4],
        client_nonce: [0xCD; 16],
    });
    viewer_conn.send_control(&proof).await?;
    assert_eq!(host_conn.recv_control().await?, Some(proof));

    let topology = ControlMessage::DisplayTopology(vec![DisplayDescriptor {
        id: 1,
        name: "主显示器 4K".to_owned(),
        model_name: Some("Q27G2G3R4B".to_owned()),
        width: 3840,
        height: 2160,
        refresh_hz: 120,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 150,
        dpi_scale_percent: 150,
    }]);
    let negotiated = ControlMessage::NegotiateStream(StreamNegotiation {
        selected_codec: nndesk_domain::VideoCodecKind::Hevc,
        chroma: nndesk_domain::ChromaSubsampling::Yuv444,
        color_depth: nndesk_domain::ColorDepth::Bit10,
        width: 3840,
        height: 2160,
        target_fps: 120,
        initial_bitrate_kbps: 50_000,
        display_id: 1,
        audio_enabled: true,
        true_opus_enabled: true,
        adjustment_reasons: Vec::new(),
    });
    host_conn.send_control(&topology).await?;
    host_conn.send_control(&negotiated).await?;
    assert_eq!(viewer_conn.recv_control().await?, Some(topology));
    assert_eq!(viewer_conn.recv_control().await?, Some(negotiated));

    let release_keys = ControlMessage::InputReliable(ReliableInputEvent::ReleaseAllModifiers);
    viewer_conn.send_control(&release_keys).await?;
    assert_eq!(host_conn.recv_control().await?, Some(release_keys));

    let deadline = Instant::now() + Duration::from_secs(5);
    viewer_conn.close("test done", deadline).await?;
    host_conn.close("test done", deadline).await?;
    viewer_ep.shutdown(deadline).await?;
    host_ep.shutdown(deadline).await?;
    Ok(())
}

/// Verifies non-blocking send/receive of Plane 1 QUIC datagrams (mouse moves, Opus audio, RTT
/// probes) on a real loopback connection.
#[tokio::test]
async fn plane1_datagrams_roundtrip_without_blocking_control()
-> Result<(), Box<dyn std::error::Error>> {
    let (host_ep, viewer_ep, host_conn, viewer_conn) = connect_loopback_pair().await?;

    let packets = vec![
        DatagramPacket::MouseMove {
            seq: 1,
            display_id: 1,
            x_norm: 32768,
            y_norm: 16384,
        },
        DatagramPacket::MouseRelative {
            seq: 2,
            dx: -12,
            dy: 24,
        },
        DatagramPacket::OpusAudio {
            seq: 3,
            timestamp_us: 98_765,
            channels: 2,
            frame_ms: 10,
            payload: vec![0x5A; 160],
        },
        DatagramPacket::TelemetryPing {
            seq: 4,
            client_ts_us: 1_000_000,
        },
    ];

    for pkt in &packets {
        viewer_conn.send_datagram(pkt).await?;
    }

    let mut received = Vec::new();
    for _ in 0..packets.len() {
        let got = tokio::time::timeout(Duration::from_secs(3), host_conn.recv_datagram()).await??;
        if let Some(pkt) = got {
            received.push(pkt);
        }
    }
    assert_eq!(received.len(), packets.len());
    for pkt in &packets {
        assert!(received.contains(pkt), "缺失预期 Datagram: {pkt:?}");
    }

    // Verifies that synchronously sent control messages are not blocked at all by the datagram
    // queue.
    let profile_update = ControlMessage::UpdateProfile(StreamProfile::office_true_color());
    viewer_conn.send_control(&profile_update).await?;
    assert_eq!(host_conn.recv_control().await?, Some(profile_update));

    let deadline = Instant::now() + Duration::from_secs(5);
    viewer_conn.close("done", deadline).await?;
    host_conn.close("done", deadline).await?;
    viewer_ep.shutdown(deadline).await?;
    host_ep.shutdown(deadline).await?;
    Ok(())
}

/// Verifies that Plane 2 video frames are sent/received each on its own Uni-Stream, restoring the
/// 24-byte header and large encoded payload exactly.
#[tokio::test]
async fn plane2_video_frames_roundtrip_with_exact_headers_and_payloads()
-> Result<(), Box<dyn std::error::Error>> {
    let (host_ep, viewer_ep, host_conn, viewer_conn) = connect_loopback_pair().await?;

    let keyframe_payload = vec![0xA5u8; 64 * 1024];
    let keyframe_header = VideoFrameHeader::new(
        1,
        1_000_000,
        0,
        WireVideoCodec::Hevc,
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::CHROMA_444)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        keyframe_payload.len() as u32,
    );
    host_conn
        .send_video_frame(&keyframe_header, &keyframe_payload)
        .await?;

    let recv_kf = tokio::time::timeout(Duration::from_secs(5), viewer_conn.recv_video_frame())
        .await??
        .ok_or("未收到预期关键帧")?;
    assert_eq!(recv_kf.header, keyframe_header);
    assert_eq!(recv_kf.payload, keyframe_payload);

    let delta_payload = vec![0x3Cu8; 16 * 1024];
    let delta_header = VideoFrameHeader::new(
        2,
        1_016_666,
        0,
        WireVideoCodec::Hevc,
        FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT),
        delta_payload.len() as u32,
    );
    host_conn
        .send_video_frame(&delta_header, &delta_payload)
        .await?;

    let recv_delta = tokio::time::timeout(Duration::from_secs(5), viewer_conn.recv_video_frame())
        .await??
        .ok_or("未收到预期增量帧")?;
    assert_eq!(recv_delta.header, delta_header);
    assert_eq!(recv_delta.payload, delta_payload);

    let stats = viewer_conn.stats();
    assert_eq!(stats.path_kind, TransportPathKind::DirectLan);

    let deadline = Instant::now() + Duration::from_secs(5);
    viewer_conn.close("done", deadline).await?;
    host_conn.close("done", deadline).await?;
    viewer_ep.shutdown(deadline).await?;
    host_ep.shutdown(deadline).await?;
    Ok(())
}

/// Verifies that concurrent mixed Plane 3 BulkStreams (file transfer/port mapping/terminal) are
/// isolated from Planes 0/1 and do not block each other.
#[tokio::test]
async fn plane3_bulk_streams_concurrent_isolation_with_control_and_datagram()
-> Result<(), Box<dyn std::error::Error>> {
    let (host_ep, viewer_ep, host_conn, viewer_conn) = connect_loopback_pair().await?;

    let file_stream_client = viewer_conn
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    let port_stream_client = viewer_conn
        .open_bulk_stream(BulkChannelKind::PortForward)
        .await?;
    let term_stream_client = viewer_conn
        .open_bulk_stream(BulkChannelKind::RemoteTerminal)
        .await?;

    let (kind_1, stream_1) = host_conn
        .accept_bulk_stream()
        .await?
        .ok_or("未收到第 1 条批量子流")?;
    let (kind_2, stream_2) = host_conn
        .accept_bulk_stream()
        .await?
        .ok_or("未收到第 2 条批量子流")?;
    let (kind_3, stream_3) = host_conn
        .accept_bulk_stream()
        .await?
        .ok_or("未收到第 3 条批量子流")?;

    let mut accepted = vec![(kind_1, stream_1), (kind_2, stream_2), (kind_3, stream_3)];
    let find_stream =
        |items: &mut Vec<(BulkChannelKind, Box<dyn nndesk_transport::BulkStream>)>,
         target: BulkChannelKind|
         -> Result<Box<dyn nndesk_transport::BulkStream>, &'static str> {
            let pos = items
                .iter()
                .position(|(k, _)| *k == target)
                .ok_or("缺少预期 BulkChannelKind")?;
            Ok(items.remove(pos).1)
        };

    let file_stream_host = find_stream(&mut accepted, BulkChannelKind::FileTransfer)?;
    let port_stream_host = find_stream(&mut accepted, BulkChannelKind::PortForward)?;
    let term_stream_host = find_stream(&mut accepted, BulkChannelKind::RemoteTerminal)?;

    let blob = vec![0x7Eu8; 512 * 1024];
    let transfer_id = TransferId(Uuid::new_v4());
    let expected_hash = compute_blake3(&blob);

    let file_send_task = tokio::spawn(async move {
        file_stream_client
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
                transfer_id,
                file_name: "demo.bin".to_owned(),
                remote_path: "C:\\temp\\demo.bin".to_owned(),
                total_bytes: blob.len() as u64,
                chunk_size: 131_072,
                blake3_hash: expected_hash,
            }))
            .await?;
        for (idx, chunk) in blob.chunks(131_072).enumerate() {
            file_stream_client
                .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                    transfer_id,
                    offset: (idx * 131_072) as u64,
                    data: chunk.to_vec(),
                }))
                .await?;
        }
        file_stream_client
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id,
                blake3_hash: expected_hash,
            }))
            .await?;
        file_stream_client.close().await?;
        Ok::<(), nndesk_application::AppError>(())
    });

    // While a large file stream is sending, port mapping, terminal streams, Plane 0 control and
    // Plane 1 datagrams are interleaved.
    let port_open = BulkFrame::PortForward(PortForwardFrame::Open {
        stream_id: 7,
        rule_id: Uuid::new_v4(),
        protocol: nndesk_domain::PortProtocol::Tcp,
        target_host: "127.0.0.1".to_owned(),
        target_port: 8080,
    });
    port_stream_client.send_frame(&port_open).await?;
    assert_eq!(port_stream_host.recv_frame().await?, Some(port_open));

    let term_stdin = BulkFrame::RemoteTerminal(RemoteTerminalFrame::Stdin {
        session_id: "term-9".to_owned(),
        data: b"whoami\n".to_vec(),
    });
    term_stream_client.send_frame(&term_stdin).await?;
    assert_eq!(term_stream_host.recv_frame().await?, Some(term_stdin));

    let ping = ControlMessage::Ping {
        seq: 42,
        client_ts_us: 123_456,
    };
    viewer_conn.send_control(&ping).await?;
    assert_eq!(host_conn.recv_control().await?, Some(ping));

    let mouse = DatagramPacket::MouseMove {
        seq: 99,
        display_id: 1,
        x_norm: 1000,
        y_norm: 2000,
    };
    viewer_conn.send_datagram(&mouse).await?;
    assert_eq!(host_conn.recv_datagram().await?, Some(mouse));

    // Receive the whole large file and check BLAKE3.
    let mut received_blob = Vec::new();
    let mut completed = false;
    while let Some(frame) = file_stream_host.recv_frame().await? {
        match frame {
            BulkFrame::FileTransfer(FileTransferFrame::Chunk { data, .. }) => {
                received_blob.extend_from_slice(&data);
            }
            BulkFrame::FileTransfer(FileTransferFrame::Complete { blake3_hash, .. }) => {
                assert_eq!(blake3_hash, expected_hash);
                completed = true;
                break;
            }
            BulkFrame::FileTransfer(FileTransferFrame::Offer { .. }) => {}
            other => return Err(format!("收到非预期文件帧：{other:?}").into()),
        }
    }
    file_send_task.await??;
    assert!(completed);
    assert_eq!(compute_blake3(&received_blob), expected_hash);

    let deadline = Instant::now() + Duration::from_secs(5);
    viewer_conn.close("done", deadline).await?;
    host_conn.close("done", deadline).await?;
    viewer_ep.shutdown(deadline).await?;
    host_ep.shutdown(deadline).await?;
    Ok(())
}

/// Verifies that connection and endpoint close strictly honour `ShutdownDeadline`, and repeated
/// `shutdown` calls are idempotent without errors.
#[tokio::test]
async fn bounded_shutdown_completes_within_deadline_and_is_idempotent()
-> Result<(), Box<dyn std::error::Error>> {
    let (host_ep, viewer_ep, host_conn, viewer_conn) = connect_loopback_pair().await?;

    let start = Instant::now();
    let deadline = start + Duration::from_secs(3);
    viewer_conn.close("user requested close", deadline).await?;
    host_conn.close("peer closed", deadline).await?;
    viewer_ep.shutdown(deadline).await?;
    host_ep.shutdown(deadline).await?;
    assert!(start.elapsed() < Duration::from_secs(3));

    // Repeated shutdown must succeed idempotently.
    host_ep
        .shutdown(Instant::now() + Duration::from_secs(1))
        .await?;
    assert!(host_ep.is_closed());

    // A closed endpoint must refuse new connections.
    let fake_target = nndesk_transport::PeerAddress::from_endpoint(EndpointIdentity::parse(
        host_ep.local_endpoint_id().as_str(),
    )?);
    let err = viewer_ep
        .connect(fake_target, Instant::now() + Duration::from_secs(1))
        .await;
    assert!(err.is_err());
    Ok(())
}

/// End-to-end integration check: the real `ViewerSessionOrchestrator` and `HostSessionOrchestrator`
/// complete temporary PIN auth, stream negotiation, hot quality switching and bounded disconnect
/// through `IrohTransportEndpoint`.
#[tokio::test]
async fn orchestrators_complete_real_iroh_pin_handshake_and_bounded_disconnect()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let host_addr = host_ep.local_peer_address()?;

    let host_orchestrator = Arc::new(HostSessionOrchestrator::new(
        AccessPolicy::default(),
        HostSessionConfig {
            host_name: "Host-Workstation".to_owned(),
            host_os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            displays: vec![DisplayDescriptor {
                id: 0,
                name: "主显示器".to_owned(),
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
    )?);

    let now = Utc::now();
    let pin = host_orchestrator.rotate_temporary_pin([9u8; 8], now, 300, true)?;
    let pin_code = pin.code().to_owned();

    let viewer_orchestrator = ViewerSessionOrchestrator::new(
        viewer_ep.clone(),
        host_ep.local_endpoint_id(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )?;

    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(10));
    let host_ep_for_accept = Arc::clone(&host_ep);
    let host_orch_for_accept = Arc::clone(&host_orchestrator);
    let host_task = tokio::spawn(async move {
        let incoming = host_ep_for_accept.accept().await?;
        host_orch_for_accept
            .handle_incoming_peer(incoming, now, deadline)
            .await
    });

    let snapshot = viewer_orchestrator
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin_code.into_bytes(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "Viewer-Laptop".to_owned(),
                client_os: DeviceOs::Windows,
            },
            deadline,
        )
        .await?;

    let host_record = host_task.await??;
    assert_eq!(snapshot.phase, SessionPhase::Streaming);
    assert_eq!(host_record.peer_endpoint, viewer_ep.local_endpoint_id());
    assert_eq!(host_record.granted_mode, AccessMode::FullControl);

    // Hot quality switching and sending datagrams during streaming must both succeed.
    viewer_orchestrator
        .update_profile_hot(StreamProfile::office_true_color())
        .await?;
    viewer_orchestrator.send_mouse_move(0, 12345, 54321).await?;

    let close_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
    let closed = viewer_orchestrator
        .disconnect("done", close_deadline)
        .await?;
    assert_eq!(closed.phase, SessionPhase::Closed);
    host_orchestrator.shutdown_all(close_deadline).await?;
    viewer_ep.shutdown(close_deadline.as_instant()).await?;
    host_ep.shutdown(close_deadline.as_instant()).await?;
    Ok(())
}

/// Regression test: when the Plane 3 bulk substream queue is full and nobody pulls from it,
/// `run_bi_stream_router` is still bound by `shutdown` and never blocks `close()`.
#[tokio::test]
async fn saturated_bulk_queue_does_not_block_bounded_close()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;
    let deadline = Instant::now() + Duration::from_secs(5);

    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, deadline),
        host_ep.accept_peer()
    );
    let viewer = viewer_res?;
    let host = host_res?;

    // Opens 36 bulk substreams back to back (beyond the 32-slot queue cap) without the host calling
    // `accept_bulk_stream`, creating router backpressure.
    let mut opened = Vec::new();
    for _ in 0..36 {
        if let Ok(stream) = viewer.open_bulk_stream(BulkChannelKind::FileTransfer).await {
            opened.push(stream);
        }
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    let close_start = Instant::now();
    let close_deadline = close_start + Duration::from_secs(1);
    host.close("shutdown under bulk backpressure", close_deadline)
        .await?;
    assert!(
        close_start.elapsed() < Duration::from_secs(1),
        "满载队列不应拖慢连接有界关闭"
    );

    drop(opened);
    let _ = viewer
        .close("done", Instant::now() + Duration::from_secs(1))
        .await;
    viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(3))
        .await?;
    host_ep
        .shutdown(Instant::now() + Duration::from_secs(3))
        .await?;
    Ok(())
}

/// Regression test: calling `IrohTransportEndpoint::shutdown` with a zero budget returns a timeout
/// error, but must still trigger the underlying endpoint close and never leak the port.
#[tokio::test]
async fn zero_budget_shutdown_still_closes_underlying_endpoint()
-> Result<(), Box<dyn std::error::Error>> {
    let ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let raw_endpoint = ep.current_endpoint()?;
    assert!(!raw_endpoint.is_closed());

    let res = ep.shutdown(Instant::now()).await;
    assert!(
        matches!(res, Err(nndesk_application::AppError::Timeout(_))),
        "零预算关闭应明确返回 Timeout，实际：{res:?}"
    );
    assert!(ep.is_closed());

    // Wait for the background bounded wrap-up task to close the underlying Iroh Endpoint.
    tokio::time::timeout(Duration::from_secs(3), raw_endpoint.closed()).await?;
    assert!(raw_endpoint.is_closed());

    // Calling shutdown again stays idempotent and returns Ok.
    ep.shutdown(Instant::now() + Duration::from_secs(1)).await?;
    Ok(())
}

/// Regression test: after `send_control` followed immediately by `close()`, the last control
/// message (an `AuthResult` rejection reason,
/// `ReleaseAllModifiers`, `SessionClosing`) must reach the peer 100% reliably without being cut off
/// by `CONNECTION_CLOSE`.
#[tokio::test]
async fn close_flushes_final_control_messages_reliably_before_connection_close()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;

    for round in 0..20 {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (viewer_res, host_res) = tokio::join!(
            viewer_ep.connect(host_addr.clone(), deadline),
            host_ep.accept()
        );
        let viewer = viewer_res?;
        let host = host_res?;

        if round % 2 == 0 {
            let rejected = ControlMessage::AuthResult {
                accepted: false,
                reason: Some(format!("凭据错误或临时 PIN 已过期 #{round}")),
                granted_mode: AccessMode::ViewOnly,
            };
            host.send_control(&rejected).await?;
            host.close("auth failed", Instant::now() + Duration::from_secs(2))
                .await?;

            // Simulates the peer application waking up a little later to read the control stream,
            // verifying the data stays intact in the peer's buffer after the FIN flush.
            if round % 4 == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let received = viewer.recv_control().await?;
            assert_eq!(
                received,
                Some(rejected),
                "第 {round} 轮 Host 发送 AuthResult 紧接 close() 后被提前截断"
            );
            assert_eq!(viewer.recv_control().await?, None);
            viewer
                .close("client cleanup", Instant::now() + Duration::from_secs(2))
                .await?;
        } else {
            let release = ControlMessage::InputReliable(ReliableInputEvent::ReleaseAllModifiers);
            let closing = ControlMessage::SessionClosing {
                reason: format!("user disconnect #{round}"),
            };
            viewer.send_control(&release).await?;
            viewer.send_control(&closing).await?;
            viewer
                .close("user disconnect", Instant::now() + Duration::from_secs(2))
                .await?;

            assert_eq!(
                host.recv_control().await?,
                Some(release),
                "第 {round} 轮断开前 ReleaseAllModifiers 被截断"
            );
            assert_eq!(
                host.recv_control().await?,
                Some(closing),
                "第 {round} 轮断开前 SessionClosing 被截断"
            );
            assert_eq!(host.recv_control().await?, None);
            host.close("host cleanup", Instant::now() + Duration::from_secs(2))
                .await?;
        }
    }

    let shutdown_deadline = Instant::now() + Duration::from_secs(5);
    viewer_ep.shutdown(shutdown_deadline).await?;
    host_ep.shutdown(shutdown_deadline).await?;
    Ok(())
}

/// Regression test: with real dual Iroh Endpoints, when `HostSessionOrchestrator` rejects a wrong
/// PIN and closes immediately,
/// `ViewerSessionOrchestrator` must reliably receive a readable Chinese `AppError::AuthFailed`
/// rather than a bare disconnect error.
#[tokio::test]
async fn orchestrators_deliver_auth_rejected_reason_over_real_iroh()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let viewer_ep = Arc::new(IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?);
    let host_addr = host_ep.local_peer_address()?;

    let host_orchestrator = Arc::new(HostSessionOrchestrator::new(
        AccessPolicy::default(),
        HostSessionConfig {
            host_name: "Host-Workstation".to_owned(),
            host_os: DeviceOs::Windows,
            capabilities: CodecCapabilities::baseline(),
            displays: Vec::new(),
            default_profile: StreamProfile::balanced(),
        },
        Arc::new(DefaultHostAuthVerifier),
        None,
    )?);

    let now = Utc::now();
    let _pin = host_orchestrator.rotate_temporary_pin([5u8; 8], now, 300, false)?;

    for attempt in 0..3 {
        let viewer_orchestrator = ViewerSessionOrchestrator::new(
            viewer_ep.clone(),
            host_ep.local_endpoint_id(),
            None,
            AccessMode::FullControl,
            StreamProfile::balanced(),
        )?;
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
        let host_ep_for_accept = Arc::clone(&host_ep);
        let host_orch_for_accept = Arc::clone(&host_orchestrator);
        let host_task = tokio::spawn(async move {
            let incoming = host_ep_for_accept.accept().await?;
            host_orch_for_accept
                .handle_incoming_peer(incoming, now, deadline)
                .await
        });

        let viewer_err = viewer_orchestrator
            .connect(
                ViewerConnectRequest {
                    target: host_addr.clone(),
                    device_id: None,
                    access_mode: AccessMode::FullControl,
                    profile: StreamProfile::balanced(),
                    auth_method: AuthMethod::TemporaryPin,
                    credential: b"000000".to_vec(),
                    capabilities: CodecCapabilities::baseline(),
                    client_name: "Viewer-Laptop".to_owned(),
                    client_os: DeviceOs::Windows,
                },
                deadline,
            )
            .await
            .err()
            .ok_or("错误 PIN 不应鉴权成功")?;

        let host_res = host_task.await?;
        assert!(host_res.is_err());
        match viewer_err {
            nndesk_application::AppError::AuthFailed(reason) => {
                assert!(
                    reason.contains("凭据错误") || reason.contains("PIN"),
                    "第 {attempt} 次拒绝应返回可读中文原因，实际：{reason}"
                );
            }
            other => {
                return Err(format!(
                    "第 {attempt} 次期望 AppError::AuthFailed，实际收到裸错误：{other:?}"
                )
                .into());
            }
        }
    }

    let close_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(5));
    host_orchestrator.shutdown_all(close_deadline).await?;
    viewer_ep.shutdown(close_deadline.as_instant()).await?;
    host_ep.shutdown(close_deadline.as_instant()).await?;
    Ok(())
}
