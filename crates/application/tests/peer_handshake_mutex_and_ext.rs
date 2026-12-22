//! Regression tests for the host's per-`peer_id` async handshake mutex preventing the dual active
//! video session race, plus v3 extended control routing and port default methods.
//!
//! @author kongweiguang

#[path = "suites/early_peer_capabilities.rs"]
mod early_peer_capabilities;
mod support;

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, BulkChannelKind, CodecCapabilities, ControlMessage,
    DefaultHostAuthVerifier, DisplayDescriptor, FEAT_APPS_CATALOG_V2, FEAT_DIAG_PROBE,
    HostPlatformCapabilities, HostSessionConfig, HostSessionOrchestrator, InstalledAppDescriptor,
    MobileViewportFitParams, PeerCapabilitiesExtInfo, ReliableInputEvent, RemotePowerAction,
    ShutdownDeadline, ViewerConnectRequest, ViewerSessionOrchestrator, WebRtcSignalKind,
    ports::{
        media::InputInjector,
        system::HostPowerControlPort,
        transport::{
            BulkStream, IncomingVideoFrame, PeerAddress, PeerConnectionStats, PeerTransport,
            RelayPolicy, TransportEndpoint,
        },
    },
};
use nndesk_domain::{AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, StreamProfile};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};
use support::{MemoryEndpoint, MemoryPeerTransport};

fn endpoint_id(tag: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_mutex_{tag}_0123456789")).expect("valid endpoint")
}

struct NoopInjector;

impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(&mut self, _d: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// Single-use pre-paired client dialing endpoint.
struct OneShotEndpoint {
    local_id: EndpointIdentity,
    slot: Mutex<Option<Box<dyn PeerTransport>>>,
}

impl OneShotEndpoint {
    fn new(local_id: EndpointIdentity, transport: Box<dyn PeerTransport>) -> Arc<Self> {
        Arc::new(Self {
            local_id,
            slot: Mutex::new(Some(transport)),
        })
    }
}

#[async_trait::async_trait]
impl TransportEndpoint for OneShotEndpoint {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.local_id.clone()
    }
    async fn apply_relay_policy(&self, _policy: RelayPolicy) -> Result<(), AppError> {
        Ok(())
    }
    async fn connect(
        &self,
        _target: PeerAddress,
        _deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        self.slot
            .lock()
            .expect("slot lock")
            .take()
            .ok_or_else(|| AppError::Transport("slot exhausted".to_owned()))
    }
    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        Err(AppError::Transport("viewer does not accept".to_owned()))
    }
    async fn shutdown(&self, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// Host transport wrapper that deliberately pauses for `delay` when sending `HostInfo`, precisely
/// reproducing the concurrent reconnect window "after authentication, before writing to
/// `sessions`".
struct DelayedHostInfoTransport {
    inner: MemoryPeerTransport,
    delay: Duration,
}

#[async_trait::async_trait]
impl PeerTransport for DelayedHostInfoTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.inner.remote_endpoint_id()
    }
    fn stats(&self) -> PeerConnectionStats {
        self.inner.stats()
    }
    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        if matches!(message, ControlMessage::HostInfo { .. }) {
            tokio::time::sleep(self.delay).await;
        }
        self.inner.send_control(message).await
    }
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        self.inner.recv_control().await
    }
    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        self.inner.send_datagram(packet).await
    }
    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        self.inner.recv_datagram().await
    }
    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.inner.send_video_frame(header, payload).await
    }
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        self.inner.recv_video_frame().await
    }
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        self.inner.open_bulk_stream(kind).await
    }
    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        self.inner.accept_bulk_stream().await
    }
    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError> {
        self.inner.close(reason, deadline).await
    }
}

/// A second video session from the same device cannot take over, while video-free tools from other
/// devices need not wait for the interactive slot.
#[tokio::test]
async fn per_peer_handshake_mutex_prevents_concurrent_reconnect_dual_active_video_sessions() {
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "race-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::baseline(),
                displays: vec![DisplayDescriptor::default()],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("create host"),
    );
    let pin = host
        .rotate_temporary_pin([5, 5, 6, 6, 7, 7, 8, 8], Utc::now(), 600, false)
        .expect("pin");
    let same_peer = endpoint_id("racing_mobile_peer");
    let other_peer = endpoint_id("independent_second_peer");
    let host_id = endpoint_id("racing_host_node");

    let (v1_trans, h1_raw) = MemoryPeerTransport::pair(same_peer.clone(), host_id.clone());
    let (v2_trans, h2_trans) = MemoryPeerTransport::pair(same_peer.clone(), host_id.clone());
    let (v3_trans, h3_trans) = MemoryPeerTransport::pair(other_peer.clone(), host_id.clone());

    let h1_delayed: Box<dyn PeerTransport> = Box::new(DelayedHostInfoTransport {
        inner: h1_raw,
        delay: Duration::from_millis(180),
    });

    let spawn_client =
        |transport: MemoryPeerTransport, peer: EndpointIdentity, code: String, tool: bool| {
            let ep: Arc<dyn TransportEndpoint> = OneShotEndpoint::new(peer, Box::new(transport));
            let host_target = host_id.clone();
            tokio::spawn(async move {
                let viewer = ViewerSessionOrchestrator::new(
                    ep,
                    host_target.clone(),
                    None,
                    AccessMode::FullControl,
                    StreamProfile::balanced(),
                )
                .expect("viewer");
                let mut capabilities = CodecCapabilities::baseline();
                if tool {
                    capabilities.supported_codecs.clear();
                }
                viewer
                    .connect(
                        ViewerConnectRequest {
                            target: PeerAddress::from_endpoint(host_target),
                            device_id: None,
                            access_mode: AccessMode::FullControl,
                            profile: StreamProfile::balanced(),
                            auth_method: AuthMethod::TemporaryPin,
                            credential: code.into_bytes(),
                            capabilities,
                            client_name: "RaceClient".to_owned(),
                            client_os: DeviceOs::Linux,
                        },
                        ShutdownDeadline::from_timeout(Duration::from_secs(5)),
                    )
                    .await
            })
        };

    let c1 = spawn_client(v1_trans, same_peer.clone(), pin.code().to_owned(), false);
    let h_task_1 = {
        let host = Arc::clone(&host);
        tokio::spawn(async move {
            host.handle_incoming_peer(
                h1_delayed,
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("h1 handshake")
        })
    };

    // After 25ms C1 is inside the `HostInfo` send delay window (authenticated but not yet inserted
    // into `sessions`):
    // now the same peer concurrently starts C2 and a different peer concurrently starts C3.
    tokio::time::sleep(Duration::from_millis(25)).await;
    let c3_started = Instant::now();
    let c2 = spawn_client(v2_trans, same_peer.clone(), pin.code().to_owned(), false);
    let c3 = spawn_client(v3_trans, other_peer, pin.code().to_owned(), true);

    let h_task_2 = {
        let host = Arc::clone(&host);
        tokio::spawn(async move {
            host.handle_incoming_peer(
                Box::new(h2_trans),
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
        })
    };
    let h_task_3 = {
        let host = Arc::clone(&host);
        tokio::spawn(async move {
            host.handle_incoming_peer(
                Box::new(h3_trans),
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("h3 handshake")
        })
    };

    let rec3 = h_task_3.await.expect("join h3");
    assert!(
        c3_started.elapsed() < Duration::from_millis(120),
        "不同 peer_id 的握手绝不能被同锁阻塞，实测 {:?}",
        c3_started.elapsed()
    );
    c3.await.expect("join c3").expect("tool connected");

    let rec1 = h_task_1.await.expect("join h1");
    let rec2 = h_task_2.await.expect("join h2");
    c1.await.expect("join c1").expect("first connected");
    assert!(matches!(
        c2.await.expect("join c2"),
        Err(AppError::Conflict(_))
    ));
    assert!(matches!(rec2, Err(AppError::Conflict(_))));

    let active = host.active_sessions();
    let same_peer_sessions: Vec<_> = active
        .iter()
        .filter(|s| s.peer_endpoint == same_peer)
        .collect();
    assert_eq!(same_peer_sessions.len(), 1);
    assert_eq!(same_peer_sessions[0].session_id, rec1.session_id);
    assert!(active.iter().any(|s| s.session_id == rec3.session_id));
}

struct LegacyOnlyPowerPort;

impl HostPowerControlPort for LegacyOnlyPowerPort {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities::default()
    }
    fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(vec![InstalledAppDescriptor {
            name: "终端".to_owned(),
            executable_path: "wt.exe".to_owned(),
            icon_key: None,
        }])
    }
}

#[tokio::test]
async fn extension_control_routing_enforces_view_only_and_port_defaults_fallback() {
    let port = LegacyOnlyPowerPort;
    let v2 = port.list_apps_catalog_v2().expect("v2 fallback");
    assert_eq!(v2.len(), 1);
    assert_eq!(v2[0].name, "终端");
    assert!(!v2[0].is_running);
    let fit_outcome = port
        .apply_mobile_viewport_fit(MobileViewportFitParams::default())
        .expect("fit default");
    assert!(!fit_outcome.active);

    let viewer_id = endpoint_id("viewer_ext_ro");
    let host_id = endpoint_id("host_ext_ro");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy {
                default_access_mode: AccessMode::ViewOnly,
                ..AccessPolicy::default()
            },
            HostSessionConfig {
                host_name: "ro-host".to_owned(),
                host_os: DeviceOs::MacOs,
                capabilities: CodecCapabilities::baseline(),
                displays: vec![DisplayDescriptor::default()],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("host"),
    );
    let pin = host
        .rotate_temporary_pin([3, 1, 4, 1, 5, 9, 2, 6], Utc::now(), 600, false)
        .expect("pin");
    let h_task = {
        let host = Arc::clone(&host);
        tokio::spawn(async move {
            let incoming = host_ep.accept().await.expect("accept ro");
            host.handle_incoming_peer(
                incoming,
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("host ro accept")
        })
    };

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
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "RoClient".to_owned(),
                client_os: DeviceOs::MacOs,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("ro connect");
    let rec = h_task.await.expect("ro record");

    assert!(matches!(
        viewer
            .send_mobile_viewport_fit(MobileViewportFitParams {
                enabled: true,
                ..MobileViewportFitParams::default()
            })
            .await,
        Err(AppError::PermissionDenied(_))
    ));
    viewer
        .send_peer_capabilities_ext(PeerCapabilitiesExtInfo {
            feature_bits: FEAT_DIAG_PROBE | FEAT_APPS_CATALOG_V2,
            hw_encode: false,
            capture_backend: String::new(),
        })
        .await
        .expect("send ext caps");
    viewer
        .send_webrtc_signal(WebRtcSignalKind::Offer, "v=0".to_owned(), None, None)
        .await
        .expect("send webrtc signal");

    let mut inj = NoopInjector;
    host.handle_control_message(
        rec.session_id,
        &ControlMessage::PeerCapabilitiesExt {
            feature_bits: FEAT_DIAG_PROBE,
            hw_encode: false,
            capture_backend: String::new(),
        },
        &mut inj,
    )
    .expect("host stores peer ext caps");
    assert_eq!(
        host.peer_capabilities_ext(rec.session_id)
            .expect("ext caps stored")
            .feature_bits,
        FEAT_DIAG_PROBE
    );
    assert!(matches!(
        host.handle_control_message(
            rec.session_id,
            &MobileViewportFitParams::default().to_message(),
            &mut inj,
        ),
        Err(AppError::PermissionDenied(_))
    ));
    assert!(matches!(
        host.handle_control_message(
            rec.session_id,
            &ControlMessage::RemoteFilesOffered {
                offer_id: 1,
                files: Vec::new(),
            },
            &mut inj,
        ),
        Err(AppError::PermissionDenied(_))
    ));
    assert!(
        host.handle_control_message(rec.session_id, &ControlMessage::ListAppsCatalogV2, &mut inj)
            .is_ok()
    );
    assert!(matches!(
        host.handle_control_message(
            rec.session_id,
            &ControlMessage::InputReliable(ReliableInputEvent::ReleaseAllModifiers),
            &mut inj,
        ),
        Err(AppError::PermissionDenied(_))
    ));
}
