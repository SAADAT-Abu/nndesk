//! Regression tests for the separate 200ms micro-timeout of `ReleaseAllModifiers` on the old
//! connection in viewer `reconnect` / `disconnect`.
//!
//! Verifies that when the old QUIC connection enters a network black hole at the moment of a
//! network switch, releasing modifiers and closing the old connection never exhaust the outer
//! reconnect handshake or total close budget.
//!
//! @author kongweiguang

mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, BulkChannelKind, CodecCapabilities, ControlMessage,
    DefaultHostAuthVerifier, DisplayDescriptor, HostSessionConfig, HostSessionOrchestrator,
    OLD_TRANSPORT_MICRO_TIMEOUT, ShutdownDeadline, ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::transport::{
        BulkStream, IncomingVideoFrame, PeerAddress, PeerConnectionStats, PeerTransport,
        RelayPolicy, TransportEndpoint,
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, SessionPhase, StreamProfile,
};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};

use support::MemoryEndpoint;

fn endpoint_id(tag: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_micro_{tag}_0123456789")).expect("valid endpoint")
}

/// `PeerTransport` simulating the old connection black-holed at the moment of a network switch:
/// once `blackholed == true`, both `send_control` and `close` hang for 5s.
struct BlackholeSwitchTransport {
    inner: Box<dyn PeerTransport>,
    blackholed: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl PeerTransport for BlackholeSwitchTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.inner.remote_endpoint_id()
    }

    fn stats(&self) -> PeerConnectionStats {
        self.inner.stats()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        if self.blackholed.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_secs(5)).await;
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
        if self.blackholed.load(Ordering::SeqCst) {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(5));
            tokio::time::sleep(wait).await;
        }
        self.inner.close(reason, deadline).await
    }
}

/// Wraps the first outbound connection as a test endpoint that can enter the black hole state at
/// any time, while the second reconnect connection uses a normal in-memory channel.
struct FirstConnBlackholeEndpoint {
    inner: Arc<MemoryEndpoint>,
    first_flag: Arc<AtomicBool>,
    used_first: AtomicBool,
}

#[async_trait::async_trait]
impl TransportEndpoint for FirstConnBlackholeEndpoint {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.inner.local_endpoint_id()
    }

    async fn apply_relay_policy(&self, policy: RelayPolicy) -> Result<(), AppError> {
        self.inner.apply_relay_policy(policy).await
    }

    async fn connect(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        let raw = self.inner.connect(target, deadline).await?;
        if !self.used_first.swap(true, Ordering::SeqCst) {
            Ok(Box::new(BlackholeSwitchTransport {
                inner: raw,
                blackholed: Arc::clone(&self.first_flag),
            }))
        } else {
            Ok(raw)
        }
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        self.inner.accept().await
    }

    async fn shutdown(&self, deadline: Instant) -> Result<(), AppError> {
        self.inner.shutdown(deadline).await
    }
}

fn build_simple_host() -> Arc<HostSessionOrchestrator> {
    Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "diag-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::baseline(),
                displays: vec![DisplayDescriptor::default()],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("create host"),
    )
}

#[tokio::test]
async fn viewer_reconnect_bounds_modifier_release_and_old_close_to_200ms_micro_timeout() {
    assert_eq!(OLD_TRANSPORT_MICRO_TIMEOUT, Duration::from_millis(200));

    let viewer_id = endpoint_id("viewer_micro_timeout");
    let host_id = endpoint_id("host_micro_timeout");
    let (viewer_raw_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());
    let blackhole_flag = Arc::new(AtomicBool::new(false));
    let viewer_ep: Arc<dyn TransportEndpoint> = Arc::new(FirstConnBlackholeEndpoint {
        inner: viewer_raw_ep,
        first_flag: Arc::clone(&blackhole_flag),
        used_first: AtomicBool::new(false),
    });

    let host = build_simple_host();
    let pin = host
        .rotate_temporary_pin([4, 3, 2, 1, 8, 7, 6, 5], Utc::now(), 600, false)
        .expect("pin");

    let host_accept = {
        let host = Arc::clone(&host);
        let host_ep = Arc::clone(&host_ep);
        tokio::spawn(async move {
            for _ in 0..2 {
                let incoming = host_ep.accept().await.expect("accept");
                host.handle_incoming_peer(
                    incoming,
                    Utc::now(),
                    ShutdownDeadline::from_timeout(Duration::from_secs(5)),
                )
                .await
                .expect("host handshake");
            }
        })
    };

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");
    let req = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(host_id),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TemporaryPin,
        credential: pin.code().as_bytes().to_vec(),
        capabilities: CodecCapabilities::baseline(),
        client_name: "MicroTimeoutViewer".to_owned(),
        client_os: DeviceOs::Windows,
    };

    viewer
        .connect(
            req.clone(),
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("initial connect");

    // Enter the network black hole: if `ReleaseAllModifiers` wrongly used `deadline.remaining()`
    // (3s), the reconnect would time out!
    blackhole_flag.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let snap = viewer
        .reconnect(
            "wifi blackholed",
            req,
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("reconnect must survive blackholed old transport");
    assert_eq!(snap.phase, SessionPhase::Streaming);
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "旧连接微超时总开销必须受限于 ~400ms，实测 {:?}",
        started.elapsed()
    );

    host_accept.await.expect("accept loop done");
}

#[tokio::test]
async fn viewer_disconnect_with_blackholed_send_control_completes_via_micro_timeout() {
    let viewer_id = endpoint_id("viewer_disc_bh");
    let host_id = endpoint_id("host_disc_bh");
    let (viewer_raw_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());
    let blackhole_flag = Arc::new(AtomicBool::new(false));
    let viewer_ep: Arc<dyn TransportEndpoint> = Arc::new(FirstConnBlackholeEndpoint {
        inner: viewer_raw_ep,
        first_flag: Arc::clone(&blackhole_flag),
        used_first: AtomicBool::new(false),
    });

    let host = build_simple_host();
    let pin = host
        .rotate_temporary_pin([7, 7, 7, 7, 1, 1, 1, 1], Utc::now(), 600, false)
        .expect("pin");
    let host_task = {
        let host = Arc::clone(&host);
        tokio::spawn(async move {
            let incoming = host_ep.accept().await.expect("accept");
            host.handle_incoming_peer(
                incoming,
                Utc::now(),
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("host handshake");
        })
    };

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
                client_name: "DiscViewer".to_owned(),
                client_os: DeviceOs::MacOs,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("connected");
    host_task.await.expect("host accepted");

    blackhole_flag.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let closed = viewer
        .disconnect(
            "user closed dead link",
            ShutdownDeadline::from_timeout(Duration::from_millis(900)),
        )
        .await
        .expect("disconnect ok");
    assert_eq!(closed.phase, SessionPhase::Closed);
    assert!(started.elapsed() < Duration::from_millis(1100));
}
