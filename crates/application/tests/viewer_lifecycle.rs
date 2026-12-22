//! Viewer-host end-to-end session lifecycle tests: handshake authentication, 4:4:4 fallback
//! negotiation, quality hot switching, view mode gate, reconnect and bounded disconnect.
//!
//! @author kongweiguang

mod support;

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, CodecCapabilities, DefaultHostAuthVerifier, DisplayDescriptor,
    HostSessionConfig, HostSessionOrchestrator, KeyState, ModifierFlags, ReliableInputEvent,
    ShutdownDeadline, ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::transport::{PeerAddress, TransportEndpoint},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, DeviceOs, EndpointIdentity,
    SessionPhase, StreamProfile, VideoCodecKind,
};
use support::MemoryEndpoint;

fn make_endpoint_id(label: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_node_{label}_0123456789")).expect("valid endpoint")
}

fn sample_displays() -> Vec<DisplayDescriptor> {
    vec![
        DisplayDescriptor {
            id: 0,
            name: "主显示器 4K".to_owned(),
            model_name: Some("LG-27GP95R".to_owned()),
            width: 3840,
            height: 2160,
            refresh_hz: 144,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 150,
            dpi_scale_percent: 150,
        },
        DisplayDescriptor {
            id: 1,
            name: "副屏 1080P".to_owned(),
            model_name: Some("DELL-U2422H".to_owned()),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 3840,
            y: 0,
            is_primary: false,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
    ]
}

#[tokio::test]
async fn viewer_and_host_complete_handshake_fallback_hot_profile_reconnect_and_disconnect() {
    let viewer_id = make_endpoint_id("viewer");
    let host_id = make_endpoint_id("host");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let host_config = HostSessionConfig {
        host_name: "bwy-bjb".to_owned(),
        host_os: DeviceOs::Windows,
        capabilities: CodecCapabilities {
            supported_codecs: vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
            // Simulates a host that does not yet support 4:4:4 and HDR10, verifying graceful
            // downgrade
            supports_yuv444: false,
            supports_hdr10: false,
            max_width: 2560,
            max_height: 1440,
            max_fps: 120,
            supports_virtual_display: true,
            supports_opus_audio: true,
            prefers_constrained_baseline: false,
            ..CodecCapabilities::baseline()
        },
        displays: sample_displays(),
        default_profile: StreamProfile::balanced(),
    };

    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            host_config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host created"),
    );
    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 300, false)
        .expect("pin rotated");

    let host_for_accept = Arc::clone(&host);
    let host_ep_for_accept = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        // Accepts two connections in a row: the initial connection + a reconnect
        for _ in 0..2 {
            let incoming = host_ep_for_accept.accept().await.expect("accept peer");
            host_for_accept
                .handle_incoming_peer(
                    incoming,
                    Utc::now(),
                    ShutdownDeadline::from_timeout(Duration::from_secs(5)),
                )
                .await
                .expect("host handshake succeeds");
        }
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::office_true_color(),
    )
    .expect("viewer created");

    let mut client_caps = CodecCapabilities::baseline();
    client_caps.supports_yuv444 = true;
    client_caps.supports_hdr10 = true;
    client_caps.max_width = 3840;
    client_caps.max_height = 2160;
    client_caps.max_fps = 144;

    let req = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(host_id),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::office_true_color(),
        auth_method: AuthMethod::TemporaryPin,
        credential: pin.code().as_bytes().to_vec(),
        capabilities: client_caps,
        client_name: "Desktop-Viewer".to_owned(),
        client_os: DeviceOs::Windows,
    };

    let connected = viewer
        .connect(
            req.clone(),
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("viewer connect succeeds");

    assert_eq!(connected.phase, SessionPhase::Streaming);
    assert_eq!(connected.displays.len(), 2);
    let negotiated = connected.negotiated.expect("negotiated present");
    assert_eq!(negotiated.selected_codec, VideoCodecKind::Hevc);
    // When the viewer requests 4:4:4 but the host does not support it, it must fall back gracefully
    // to 4:2:0
    assert_eq!(negotiated.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(negotiated.color_depth, ColorDepth::Bit8);
    assert_eq!(negotiated.width, 2560);
    assert_eq!(negotiated.height, 1440);

    // While streaming, quality hot switching and reliable/unreliable input all go through normally
    viewer
        .update_profile_hot(StreamProfile::high_refresh_game())
        .await
        .expect("hot profile update");
    viewer
        .send_reliable_input(ReliableInputEvent::Key {
            scancode: 0x1E,
            hid_usage: Some(0x04),
            state: KeyState::Pressed,
            modifiers: ModifierFlags::default(),
        })
        .await
        .expect("key sent");
    viewer
        .send_mouse_move(0, 32_768, 32_768)
        .await
        .expect("mouse move sent");
    viewer.switch_display(1).await.expect("switch display");
    assert_eq!(viewer.snapshot().active_display_id, Some(1));

    // Reconnect should increment the generation and return to Streaming
    let gen_before = viewer.snapshot().generation;
    let reconnected = viewer
        .reconnect(
            "link migrated",
            req,
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("reconnect succeeds");
    assert_eq!(reconnected.phase, SessionPhase::Streaming);
    assert!(reconnected.generation > gen_before);

    // Bounded disconnect should advance the generation and enter Closed
    let gen_before_close = viewer.snapshot().generation;
    let closed = viewer
        .disconnect(
            "user exit",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await
        .expect("disconnect succeeds");
    assert_eq!(closed.phase, SessionPhase::Closed);
    assert!(closed.generation > gen_before_close);
    assert!(viewer.active_transport().is_none());

    accept_task.await.expect("accept task done");
    host.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await
        .expect("host shutdown");
}

#[tokio::test]
async fn view_only_mode_blocks_input_on_viewer_side() {
    let viewer_id = make_endpoint_id("viewer_ro");
    let host_id = make_endpoint_id("host_ro");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let host_policy = AccessPolicy {
        default_access_mode: AccessMode::ViewOnly,
        ..AccessPolicy::default()
    };
    let host = Arc::new(
        HostSessionOrchestrator::new(
            host_policy,
            HostSessionConfig {
                host_name: "office-pc".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::baseline(),
                displays: sample_displays(),
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host"),
    );
    let pin = host
        .rotate_temporary_pin([1, 1, 2, 2, 3, 3, 4, 4], Utc::now(), 300, true)
        .expect("pin");

    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("host auth");
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");

    let snapshot = viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "Viewer".to_owned(),
                client_os: DeviceOs::MacOs,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("connected");

    // Even if the client requests FullControl, when host policy limits it to ViewOnly it must
    // downgrade and block all input
    assert_eq!(snapshot.access_mode, AccessMode::ViewOnly);
    let err = viewer
        .send_reliable_input(ReliableInputEvent::ReleaseAllModifiers)
        .await
        .expect_err("view-only must reject reliable input");
    assert!(matches!(err, AppError::PermissionDenied(_)));
    let move_err = viewer
        .send_mouse_move(0, 100, 100)
        .await
        .expect_err("view-only must reject mouse move");
    assert!(matches!(move_err, AppError::PermissionDenied(_)));

    accept_task.await.expect("host done");
}

#[tokio::test]
async fn viewer_can_reconnect_after_failed_and_closed_and_disconnect_is_idempotent() {
    let viewer_id = make_endpoint_id("viewer_retry");
    let host_id = make_endpoint_id("host_retry");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "retry-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::baseline(),
                displays: sample_displays(),
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host"),
    );
    let pin = host
        .rotate_temporary_pin([2, 3, 4, 5, 6, 7, 8, 9], Utc::now(), 300, false)
        .expect("pin");

    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        // 1st: a wrong PIN leads to Failed; 2nd: recovers from Failed successfully; 3rd: reconnects
        // successfully from Closed
        for index in 0..3 {
            let incoming = host_ep_clone.accept().await.expect("accept");
            let res = host_clone
                .handle_incoming_peer(
                    incoming,
                    Utc::now(),
                    ShutdownDeadline::from_timeout(Duration::from_secs(5)),
                )
                .await;
            if index == 0 {
                assert!(matches!(res, Err(AppError::AuthFailed(_))));
            } else {
                res.expect("valid pin succeeds");
            }
        }
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");

    let mut req = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(host_id),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TemporaryPin,
        credential: b"000000".to_vec(),
        capabilities: CodecCapabilities::baseline(),
        client_name: "RetryViewer".to_owned(),
        client_os: DeviceOs::Windows,
    };

    // 1. Authentication failure enters Failed
    let err = viewer
        .connect(
            req.clone(),
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect_err("wrong pin must fail");
    assert!(matches!(err, AppError::AuthFailed(_)));
    let failed_snap = viewer.snapshot();
    assert_eq!(failed_snap.phase, SessionPhase::Failed);

    // 2. Calling connect() again from Failed and switching to a new tier must succeed with a
    //    strictly increasing generation
    req.credential = pin.code().as_bytes().to_vec();
    req.profile = StreamProfile::high_refresh_game();
    let recovered = viewer
        .connect(
            req.clone(),
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("connect after Failed must succeed");
    assert_eq!(recovered.phase, SessionPhase::Streaming);
    assert!(recovered.generation > failed_snap.generation);
    assert_eq!(recovered.profile, StreamProfile::high_refresh_game());

    // 3. Calling disconnect() repeatedly stays idempotent
    let closed_once = viewer
        .disconnect(
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await
        .expect("first disconnect");
    assert_eq!(closed_once.phase, SessionPhase::Closed);
    let closed_twice = viewer
        .disconnect(
            "done again",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await
        .expect("second disconnect idempotent");
    assert_eq!(closed_twice.phase, SessionPhase::Closed);

    // 4. Calling connect() again from Closed must succeed and the generation keeps increasing
    let reopened = viewer
        .connect(req, ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("connect after Closed must succeed");
    assert_eq!(reopened.phase, SessionPhase::Streaming);
    assert!(reopened.generation > closed_once.generation);

    accept_task.await.expect("accept task done");
}
