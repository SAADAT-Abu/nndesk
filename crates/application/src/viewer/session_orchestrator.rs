//! Viewer session orchestrator: connection setup, authentication, stream negotiation,
//! generation-based cross-talk prevention, multi-display subscription snapshots and bounded
//! disconnect reclamation.
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, atomic::AtomicU32},
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_domain::{
    AccessMode, DeviceId, DeviceOs, EndpointIdentity, RemoteSession, SessionGeneration, SessionId,
    SessionPhase, StreamProfile, TelemetrySnapshot,
};
use nndesk_protocol::{
    AuthMethod, CodecCapabilities, ControlMessage, DisplayDescriptor, HostPlatformCapabilities,
    PeerCapabilitiesExtInfo, ReliableInputEvent, StreamNegotiation,
};

use crate::{
    error::AppError,
    executor::ShutdownDeadline,
    ports::transport::{PeerAddress, PeerTransport, TransportEndpoint},
    viewer::handshake::{execute_viewer_auth, execute_viewer_stream_negotiation},
};

/// Separate micro-timeout (200ms) for releasing modifiers and bounded reclamation of the old
/// connection, so it never exhausts the outer 10s reconnect handshake or total close budget.
pub const OLD_TRANSPORT_MICRO_TIMEOUT: Duration = Duration::from_millis(200);

/// Complete request parameters needed to start a viewer remote desktop connection.
#[derive(Clone, Debug)]
pub struct ViewerConnectRequest {
    pub target: PeerAddress,
    pub device_id: Option<DeviceId>,
    pub access_mode: AccessMode,
    pub profile: StreamProfile,
    pub auth_method: AuthMethod,
    pub credential: Vec<u8>,
    pub capabilities: CodecCapabilities,
    pub client_name: String,
    pub client_os: DeviceOs,
}

/// Read-only session snapshot for the UI rendering layer, so the UI never locks the domain state
/// machine or touches transport handles directly.
#[derive(Clone, Debug)]
pub struct ViewerSessionSnapshot {
    pub session_id: SessionId,
    pub generation: SessionGeneration,
    pub phase: SessionPhase,
    pub target_endpoint: EndpointIdentity,
    pub access_mode: AccessMode,
    pub profile: StreamProfile,
    pub negotiated: Option<StreamNegotiation>,
    pub displays: Vec<DisplayDescriptor>,
    pub active_display_id: Option<u16>,
    pub subscribed_displays: Vec<u16>,
    pub force_relay: bool,
    pub remote_os: Option<DeviceOs>,
    pub remote_host_name: Option<String>,
    pub remote_capabilities: Option<HostPlatformCapabilities>,
    pub telemetry: TelemetrySnapshot,
    pub last_error: Option<String>,
}

pub(crate) struct ViewerRuntimeState {
    pub session: RemoteSession,
    pub transport: Option<Arc<dyn PeerTransport>>,
    pub negotiated: Option<StreamNegotiation>,
    pub displays: Vec<DisplayDescriptor>,
    pub active_display_id: Option<u16>,
    pub subscribed_displays: BTreeSet<u16>,
    pub force_relay: bool,
    pub remote_os: Option<DeviceOs>,
    pub remote_host_name: Option<String>,
    pub remote_capabilities: Option<HostPlatformCapabilities>,
    pub remote_capabilities_ext: Option<PeerCapabilitiesExtInfo>,
}

/// Viewer remote session use case orchestrator, advancing the state machine serially and running
/// the four-plane protocol together with `PeerTransport`.
pub struct ViewerSessionOrchestrator {
    pub(crate) endpoint: Arc<dyn TransportEndpoint>,
    pub(crate) state: Mutex<ViewerRuntimeState>,
    pub(crate) mouse_seq: AtomicU32,
}

impl ViewerSessionOrchestrator {
    /// Creates a session orchestrator in the `Idle` state from the initial target and quality tier.
    pub fn new(
        endpoint: Arc<dyn TransportEndpoint>,
        target_endpoint: EndpointIdentity,
        device_id: Option<DeviceId>,
        access_mode: AccessMode,
        profile: StreamProfile,
    ) -> Result<Self, AppError> {
        let session =
            RemoteSession::new(target_endpoint, device_id, access_mode, profile, Utc::now())?;
        Ok(Self {
            endpoint,
            state: Mutex::new(ViewerRuntimeState {
                session,
                transport: None,
                negotiated: None,
                displays: Vec::new(),
                active_display_id: None,
                subscribed_displays: BTreeSet::new(),
                force_relay: false,
                remote_os: None,
                remote_host_name: None,
                remote_capabilities: None,
                remote_capabilities_ext: None,
            }),
            mouse_seq: AtomicU32::new(1),
        })
    }

    /// Returns the current read-only session snapshot, consumed by the GPUI session window top bar,
    /// control center and HUD.
    pub fn snapshot(&self) -> ViewerSessionSnapshot {
        let guard = self.state.lock().expect("viewer state mutex poisoned");
        self.snapshot_locked(&guard)
    }

    /// Gets a reference to the current active transport connection, for the media decode pipeline
    /// to read Plane 2 video frames and Plane 1 audio packets.
    pub fn active_transport(&self) -> Option<Arc<dyn PeerTransport>> {
        self.state
            .lock()
            .expect("viewer state mutex poisoned")
            .transport
            .clone()
    }

    /// Samples the direct address list the local endpoint has observed, so telemetry can extract
    /// this machine's (viewer's) real IP for the active path domain.
    pub fn local_direct_addrs(&self) -> Vec<String> {
        self.endpoint.local_direct_addrs()
    }

    /// Runs the full connection lifecycle: leaves the terminal state and advances the generation
    /// first, then updates the quality tier, connects, authenticates, negotiates streams and enters
    /// `Streaming`.
    pub async fn connect(
        &self,
        request: ViewerConnectRequest,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        request.profile.validate()?;
        let expected_gen = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let now = Utc::now();
            let transition = guard.session.begin_connect(now)?;
            guard.session.update_profile(request.profile.clone(), now)?;
            guard
                .session
                .transition_to(SessionPhase::ConnectingTransport, now)?;
            transition.generation
        };

        self.run_handshake_pipeline(request, expected_gen, deadline)
            .await
    }

    /// After a disconnect or network switch, advances the session generation, updates the latest
    /// quality tier, makes a best effort to release modifiers and reconnects within bounds.
    pub async fn reconnect(
        &self,
        reason: impl Into<String>,
        request: ViewerConnectRequest,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        request.profile.validate()?;
        let (old_transport, should_release_modifiers, next_gen) = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let now = Utc::now();
            let can_input = guard.session.can_send_input();
            let transition = guard.session.enter_reconnecting(reason, now)?;
            guard.session.update_profile(request.profile.clone(), now)?;
            guard.negotiated = None;
            guard.subscribed_displays.clear();
            guard.remote_os = None;
            guard.remote_host_name = None;
            guard.remote_capabilities = None;
            guard.remote_capabilities_ext = None;
            (guard.transport.take(), can_input, transition.generation)
        };

        if let Some(transport) = old_transport {
            if should_release_modifiers && !deadline.is_expired() {
                let release_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
                let _ = tokio::time::timeout(
                    release_budget,
                    transport.send_control(&ControlMessage::InputReliable(
                        ReliableInputEvent::ReleaseAllModifiers,
                    )),
                )
                .await;
            }
            let close_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
            if !close_budget.is_zero() {
                let close_until = deadline.as_instant().min(Instant::now() + close_budget);
                let _ = tokio::time::timeout(
                    close_budget,
                    transport.close("reconnecting", close_until),
                )
                .await;
            }
        }

        {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            self.ensure_generation(&guard.session, next_gen)?;
            guard
                .session
                .transition_to(SessionPhase::ConnectingTransport, Utc::now())?;
        }

        self.run_handshake_pipeline(request, next_gen, deadline)
            .await
    }

    /// Writes the latest telemetry metrics per session generation, refusing any late telemetry from
    /// earlier connections.
    pub fn record_telemetry(
        &self,
        generation: SessionGeneration,
        snapshot: TelemetrySnapshot,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        guard
            .session
            .record_telemetry(generation, snapshot, Utc::now())?;
        Ok(())
    }

    /// Dynamically updates the latest display topology pushed by the remote per session generation.
    pub fn update_displays(
        &self,
        generation: SessionGeneration,
        displays: Vec<DisplayDescriptor>,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        self.ensure_generation(&guard.session, generation)?;
        if let Some(active_id) = guard.active_display_id
            && !displays.is_empty()
            && !displays.iter().any(|d| d.id == active_id)
        {
            guard.active_display_id = displays
                .iter()
                .find(|d| d.is_primary)
                .or_else(|| displays.first())
                .map(|d| d.id);
        }
        guard
            .subscribed_displays
            .retain(|id| displays.is_empty() || displays.iter().any(|d| d.id == *id));
        guard.displays = displays;
        Ok(())
    }

    /// Dynamically updates the latest stream negotiation parameters after the remote hot-switched
    /// encoder/chroma/resolution, per session generation.
    pub fn update_negotiated(
        &self,
        generation: SessionGeneration,
        negotiated: StreamNegotiation,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        self.ensure_generation(&guard.session, generation)?;
        guard.active_display_id = Some(negotiated.display_id);
        guard.subscribed_displays.insert(negotiated.display_id);
        guard.negotiated = Some(negotiated);
        Ok(())
    }

    /// Bounded graceful disconnect (idempotent for `Disconnecting`/terminal states): increments the
    /// generation, makes a best effort to release modifiers and closes the transport within the
    /// shared deadline.
    pub async fn disconnect(
        &self,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let (transport, should_release_modifiers, already_closing) = {
            let mut guard = self.state.lock().expect("viewer state mutex poisoned");
            let phase = guard.session.phase();
            if phase.is_terminal() {
                return Ok(self.snapshot_locked(&guard));
            }
            if phase == SessionPhase::Idle {
                guard.session.mark_closed(Utc::now())?;
                return Ok(self.snapshot_locked(&guard));
            }
            let can_input = guard.session.can_send_input();
            let already_closing = phase == SessionPhase::Disconnecting;
            if !already_closing {
                guard.session.begin_disconnect(Utc::now())?;
            }
            guard.negotiated = None;
            guard.subscribed_displays.clear();
            guard.force_relay = false;
            (guard.transport.take(), can_input, already_closing)
        };

        if let Some(transport) = transport {
            if should_release_modifiers && !deadline.is_expired() {
                let release_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
                let _ = tokio::time::timeout(
                    release_budget,
                    transport.send_control(&ControlMessage::InputReliable(
                        ReliableInputEvent::ReleaseAllModifiers,
                    )),
                )
                .await;
            }
            if !deadline.is_expired() {
                let closing_budget = OLD_TRANSPORT_MICRO_TIMEOUT.min(deadline.remaining());
                let _ = tokio::time::timeout(
                    closing_budget,
                    transport.send_control(&ControlMessage::SessionClosing {
                        reason: reason.to_owned(),
                    }),
                )
                .await;
            }
            let _ = transport.close(reason, deadline.as_instant()).await;
        }

        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        if !already_closing && guard.session.phase() == SessionPhase::Disconnecting {
            guard.session.mark_closed(Utc::now())?;
        }
        Ok(self.snapshot_locked(&guard))
    }

    /// The logical identity is registered the first time; a reconnect only increments the
    /// generation, and implicit takeover by device identity is forbidden.
    async fn run_handshake_pipeline(
        &self,
        request: ViewerConnectRequest,
        expected_gen: SessionGeneration,
        deadline: ShutdownDeadline,
    ) -> Result<ViewerSessionSnapshot, AppError> {
        let transport: Arc<dyn PeerTransport> = match self
            .endpoint
            .connect(request.target.clone(), deadline.as_instant())
            .await
        {
            Ok(conn) => Arc::from(conn),
            Err(err) => {
                self.mark_failed_if_current(expected_gen, err.to_string());
                return Err(err);
            }
        };

        if let Err(err) = self.transition_if_current(expected_gen, SessionPhase::Authenticating) {
            let _ = transport
                .close("generation superseded", deadline.as_instant())
                .await;
            return Err(err);
        }

        let handshake_result = async {
            let granted_mode = execute_viewer_auth(&transport, &request, deadline).await?;
            self.transition_if_current(expected_gen, SessionPhase::NegotiatingStream)?;
            if !request.capabilities.supported_codecs.is_empty() {
                let logical_session_id = self.snapshot().session_id.0;
                super::handshake::send_control_with_deadline(
                    &transport,
                    &ControlMessage::SessionReconnectClaim {
                        logical_session_id,
                        session_generation: expected_gen.0,
                    },
                    deadline,
                )
                .await?;
            }
            let bootstrap =
                execute_viewer_stream_negotiation(&transport, &request, deadline).await?;
            Ok::<_, AppError>((granted_mode, bootstrap))
        }
        .await;

        match handshake_result {
            Ok((granted_mode, bootstrap)) => {
                let commit_result = {
                    let mut guard = self.state.lock().expect("viewer state mutex poisoned");
                    match self.ensure_generation(&guard.session, expected_gen) {
                        Ok(()) => guard
                            .session
                            .transition_to(SessionPhase::Streaming, Utc::now())
                            .map(|_| {
                                guard
                                    .session
                                    .apply_granted_access_mode(granted_mode, Utc::now());
                                guard.active_display_id = Some(bootstrap.negotiated.display_id);
                                guard.subscribed_displays.clear();
                                guard
                                    .subscribed_displays
                                    .insert(bootstrap.negotiated.display_id);
                                guard.displays = bootstrap.displays;
                                guard.negotiated = Some(bootstrap.negotiated);
                                guard.remote_os = bootstrap.remote_os;
                                guard.remote_host_name = bootstrap.remote_host_name;
                                guard.remote_capabilities = bootstrap.remote_capabilities;
                                guard.remote_capabilities_ext = bootstrap.remote_capabilities_ext;
                                guard.transport = Some(Arc::clone(&transport));
                                self.snapshot_locked(&guard)
                            })
                            .map_err(AppError::from),
                        Err(err) => Err(err),
                    }
                };
                match commit_result {
                    Ok(snapshot) => Ok(snapshot),
                    Err(err) => {
                        let _ = transport
                            .close("generation superseded", deadline.as_instant())
                            .await;
                        Err(err)
                    }
                }
            }
            Err(err) => {
                let _ = transport
                    .close("handshake failed", deadline.as_instant())
                    .await;
                self.mark_failed_if_current(expected_gen, err.to_string());
                Err(err)
            }
        }
    }

    pub(crate) fn require_control_transport(&self) -> Result<Arc<dyn PeerTransport>, AppError> {
        let guard = self.state.lock().expect("viewer state mutex poisoned");
        if guard.session.access_mode() == AccessMode::ViewOnly {
            return Err(AppError::PermissionDenied(
                "View-only mode: control operations on the remote are not allowed".to_owned(),
            ));
        }
        if !guard.session.can_send_input() {
            return Err(AppError::InvalidState(format!(
                "The current phase {:?} does not allow sending remote control commands",
                guard.session.phase()
            )));
        }
        guard.transport.clone().ok_or_else(|| {
            AppError::InvalidState("The active transport connection does not exist".to_owned())
        })
    }

    pub(crate) fn ensure_generation(
        &self,
        session: &RemoteSession,
        expected: SessionGeneration,
    ) -> Result<(), AppError> {
        if !session.is_generation_current(expected) {
            return Err(AppError::Cancelled(format!(
                "The session generation was updated (expected {}, current {})",
                expected.0,
                session.generation().0
            )));
        }
        Ok(())
    }

    fn transition_if_current(
        &self,
        expected: SessionGeneration,
        next: SessionPhase,
    ) -> Result<(), AppError> {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        self.ensure_generation(&guard.session, expected)?;
        guard.session.transition_to(next, Utc::now())?;
        Ok(())
    }

    fn mark_failed_if_current(&self, expected: SessionGeneration, reason: String) {
        let mut guard = self.state.lock().expect("viewer state mutex poisoned");
        if guard.session.is_generation_current(expected) && !guard.session.phase().is_terminal() {
            let _ = guard.session.mark_failed(reason, Utc::now());
        }
    }

    fn snapshot_locked(&self, guard: &ViewerRuntimeState) -> ViewerSessionSnapshot {
        ViewerSessionSnapshot {
            session_id: guard.session.id(),
            generation: guard.session.generation(),
            phase: guard.session.phase(),
            target_endpoint: guard.session.target_endpoint().clone(),
            access_mode: guard.session.access_mode(),
            profile: guard.session.profile().clone(),
            negotiated: guard.negotiated.clone(),
            displays: guard.displays.clone(),
            active_display_id: guard.active_display_id,
            subscribed_displays: guard.subscribed_displays.iter().copied().collect(),
            force_relay: guard.force_relay,
            remote_os: guard.remote_os,
            remote_host_name: guard.remote_host_name.clone(),
            remote_capabilities: guard.remote_capabilities.clone(),
            telemetry: guard.session.telemetry().clone(),
            last_error: guard.session.last_error().map(str::to_owned),
        }
    }
}
