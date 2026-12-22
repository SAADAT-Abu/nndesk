//! Helper stubs for network-switch reconnect replacement and cross-session virtual display slot
//! ownership regression tests (slow black-hole connection, multi-slot virtual display counting
//! probe and single-use dialer).
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, BulkChannelKind, CodecCapabilities, ControlMessage,
    DefaultHostAuthVerifier, DisplayDescriptor, HostSessionConfig, HostSessionOrchestrator,
    HostSessionRecord, ReliableInputEvent, ShutdownDeadline, ViewerConnectRequest,
    ViewerSessionOrchestrator,
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        transport::{
            BulkStream, IncomingVideoFrame, PeerAddress, PeerConnectionStats, PeerTransport,
            RelayPolicy, TransportEndpoint,
        },
    },
};
use nndesk_domain::{AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, StreamProfile};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};

use crate::support::MemoryPeerTransport;

/// Side-effect-free input injection test stub.
#[derive(Default)]
pub struct NoopInjector;

impl InputInjector for NoopInjector {
    /// Receives reliable keyboard or clipboard shortcut events.
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    /// Receives normalized absolute mouse movement events.
    fn inject_mouse_move(&mut self, _d: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// Receives relative mouse delta events.
    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    /// Fallback release of every modifier.
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// Deterministic test stub recording every active virtual display slot and historical detach token.
#[derive(Default)]
pub struct SpyVirtualDisplayPort {
    pub fail_restore: std::sync::atomic::AtomicBool,
    next_id: AtomicU16,
    active_by_id: Mutex<BTreeMap<u16, VirtualDisplaySpec>>,
}

impl SpyVirtualDisplayPort {
    /// Creates a virtual display probe stub starting at `display_id = 100`.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            fail_restore: Default::default(),
            next_id: AtomicU16::new(100),
            active_by_id: Mutex::new(BTreeMap::new()),
        })
    }

    /// Returns the `(display_id -> VirtualDisplaySpec)` mapping of every virtual display still
    /// active.
    pub fn active_specs(&self) -> BTreeMap<u16, VirtualDisplaySpec> {
        self.active_by_id.lock().expect("spy lock").clone()
    }
}

impl VirtualDisplayPort for SpyVirtualDisplayPort {
    /// Creates or activates a virtual display slot with the given spec.
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let token = format!("vdd-{id}-slot{}-{:?}", spec.slot, spec.mode);
        self.active_by_id.lock().expect("spy lock").insert(id, spec);
        Ok(VirtualDisplayHandle::with_slot_mode(
            id, spec.slot, spec.mode, token,
        ))
    }

    /// Allows simulating a driver that refuses to restore, to verify a failed ownership switch
    /// still keeps the original holder.
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        if self.fail_restore.load(Ordering::Relaxed) {
            return Err(AppError::InvalidState("模拟驱动恢复失败".into()));
        }
        self.active_by_id
            .lock()
            .expect("spy lock")
            .remove(&handle.display_id)
            .map(|_| ())
            .ok_or_else(|| AppError::NotFound(format!("missing vdd {}", handle.display_id)))
    }

    /// Clears every activated virtual display.
    fn restore_all(&self) -> Result<(), AppError> {
        self.active_by_id.lock().expect("spy lock").clear();
        Ok(())
    }
}

/// `PeerTransport` wrapper simulating the old UDP path black-holed after a network switch:
/// `close()` hangs for the given time to verify bounded closing and the restore-before-close order.
pub struct SlowClosePeerTransport {
    pub inner: MemoryPeerTransport,
    pub close_delay: Duration,
}

#[async_trait::async_trait]
impl PeerTransport for SlowClosePeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.inner.remote_endpoint_id()
    }

    fn stats(&self) -> PeerConnectionStats {
        self.inner.stats()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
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
        tokio::time::sleep(self.close_delay).await;
        self.inner.close(reason, deadline).await
    }
}

/// Single-use dialer adapter: lets `ViewerSessionOrchestrator` use a pre-paired client transport
/// instance.
struct SingleShotViewerEndpoint {
    local_id: EndpointIdentity,
    slot: Mutex<Option<Box<dyn PeerTransport>>>,
}

#[async_trait::async_trait]
impl TransportEndpoint for SingleShotViewerEndpoint {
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
            .ok_or_else(|| AppError::Transport("viewer slot exhausted".to_owned()))
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        Err(AppError::Transport("viewer does not accept".to_owned()))
    }

    async fn shutdown(&self, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// Builds a deterministic test `EndpointIdentity`.
pub fn endpoint_id(tag: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_reconnect_{tag}_0123456789")).expect("valid endpoint")
}

/// Builds a single physical display descriptor.
pub fn physical_display(id: u16, is_primary: bool) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: format!("Physical-{id}"),
        model_name: None,
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: i32::from(id) * 1920,
        y: 0,
        is_primary,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// Builds a `HostSessionOrchestrator` with virtual display support and a single physical primary
/// display.
pub fn build_host(vdd: Arc<SpyVirtualDisplayPort>) -> Arc<HostSessionOrchestrator> {
    let mut caps = CodecCapabilities::baseline();
    caps.supports_virtual_display = true;
    caps.max_width = 3840;
    caps.max_height = 2400;
    caps.max_fps = 144;
    Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "desk-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: caps,
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(vdd),
        )
        .expect("build host")
        .with_interactive_desktop(|| true),
    )
}

/// Runs the viewer dial and the host inbound handshake in parallel on the given client/server
/// transport pair.
pub async fn connect_pair_with_host_transport(
    host: &Arc<HostSessionOrchestrator>,
    viewer_id: EndpointIdentity,
    host_id: EndpointIdentity,
    viewer_transport: Box<dyn PeerTransport>,
    host_transport: Box<dyn PeerTransport>,
    pin: &str,
    caps: CodecCapabilities,
) -> (
    ViewerSessionOrchestrator,
    Result<HostSessionRecord, AppError>,
) {
    let now = Utc::now();
    let host_clone = Arc::clone(host);
    let host_task = tokio::spawn(async move {
        host_clone
            .handle_incoming_peer(
                host_transport,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
    });

    let ep: Arc<dyn TransportEndpoint> = Arc::new(SingleShotViewerEndpoint {
        local_id: viewer_id,
        slot: Mutex::new(Some(viewer_transport)),
    });
    let viewer = ViewerSessionOrchestrator::new(
        ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");

    let _ = viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.as_bytes().to_vec(),
                capabilities: caps,
                client_name: "MobileController".to_owned(),
                client_os: DeviceOs::Unknown,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await;

    let host_res = host_task.await.expect("join host handshake");
    (viewer, host_res)
}
