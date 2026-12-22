//! Remote session aggregate root and explicit state machine: encapsulates the legal transition
//! table, monotonic generations against cross-talk, and permission hot-switch guards.
//!
//! @author kongweiguang

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use crate::stream::{
    AccessMode, ChromaSubsampling, ColorDepth, CursorMode, QualityPreset, StreamProfile,
    TelemetrySnapshot, TransportPathKind, VideoCodecKind,
};
use crate::{
    device::{DeviceId, EndpointIdentity},
    error::DomainError,
};

/// Default cap on automatic reconnect attempts, avoiding endless retries when authentication fails
/// or the peer is permanently offline.
pub const DEFAULT_MAX_RECONNECT_ATTEMPTS: u32 = 10;

/// Unique identifier of a single remote desktop session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct SessionId(pub Uuid);

impl SessionId {
    /// Generates a new unique session identifier.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Monotonically increasing session generation: every async receipt, decoded frame, input event and
/// reconnect callback must check it, so late results cannot overwrite a new session.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
pub struct SessionGeneration(pub u64);

impl SessionGeneration {
    /// Returns the next monotonic generation value, using saturating addition to avoid wraparound
    /// on extreme overflow.
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// Returns whether the given generation exactly matches the current active generation.
    pub fn is_current(self, candidate: Self) -> bool {
        self == candidate
    }
}

/// Explicit lifecycle phases of a remote desktop session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SessionPhase {
    Idle,
    ResolvingPeer,
    ConnectingTransport,
    Authenticating,
    NegotiatingStream,
    Streaming,
    Reconnecting { attempt: u32 },
    Disconnecting,
    Closed,
    Failed,
}

impl SessionPhase {
    /// Returns whether a transition from the current phase to the target is legal; every state
    /// change must go through this single truth table.
    pub fn can_transition_to(self, next: Self) -> bool {
        match (self, next) {
            (Self::Idle, Self::ResolvingPeer | Self::ConnectingTransport | Self::Closed) => true,
            (
                Self::ResolvingPeer,
                Self::ConnectingTransport | Self::Disconnecting | Self::Failed | Self::Closed,
            ) => true,
            (
                Self::ConnectingTransport,
                Self::Authenticating
                | Self::Reconnecting { attempt: 1 }
                | Self::Disconnecting
                | Self::Failed
                | Self::Closed,
            ) => true,
            (
                Self::Authenticating,
                Self::NegotiatingStream | Self::Disconnecting | Self::Failed | Self::Closed,
            ) => true,
            (
                Self::NegotiatingStream,
                Self::Streaming
                | Self::Reconnecting { attempt: 1 }
                | Self::Disconnecting
                | Self::Failed
                | Self::Closed,
            ) => true,
            (
                Self::Streaming,
                Self::Reconnecting { attempt: 1 }
                | Self::Disconnecting
                | Self::Failed
                | Self::Closed,
            ) => true,
            (
                Self::Reconnecting { attempt },
                Self::Reconnecting {
                    attempt: next_attempt,
                },
            ) => next_attempt == attempt.saturating_add(1),
            (
                Self::Reconnecting { .. },
                Self::ResolvingPeer
                | Self::ConnectingTransport
                | Self::Authenticating
                | Self::NegotiatingStream
                | Self::Streaming
                | Self::Disconnecting
                | Self::Failed
                | Self::Closed,
            ) => true,
            (Self::Disconnecting, Self::Closed | Self::Failed) => true,
            (
                Self::Closed | Self::Failed,
                Self::Idle | Self::ResolvingPeer | Self::ConnectingTransport,
            ) => true,
            (Self::Failed, Self::Closed) => true,
            _ => false,
        }
    }

    /// Returns whether the session is in a terminal state (closed or failed).
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Failed)
    }

    /// Returns whether the session is currently in the active streaming phase.
    pub fn is_streaming(self) -> bool {
        matches!(self, Self::Streaming)
    }
}

impl fmt::Display for SessionPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Idle => f.write_str("Idle"),
            Self::ResolvingPeer => f.write_str("ResolvingPeer"),
            Self::ConnectingTransport => f.write_str("ConnectingTransport"),
            Self::Authenticating => f.write_str("Authenticating"),
            Self::NegotiatingStream => f.write_str("NegotiatingStream"),
            Self::Streaming => f.write_str("Streaming"),
            Self::Reconnecting { attempt } => write!(f, "Reconnecting(attempt={attempt})"),
            Self::Disconnecting => f.write_str("Disconnecting"),
            Self::Closed => f.write_str("Closed"),
            Self::Failed => f.write_str("Failed"),
        }
    }
}

/// Record of a legal state transition, for application-layer event publishing and audit logs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionTransition {
    pub from: SessionPhase,
    pub to: SessionPhase,
    pub generation: SessionGeneration,
}

/// Remote desktop session aggregate root, holding the explicit state machine, monotonic generation,
/// permission mode, hot-switchable quality profile and latest telemetry.
#[derive(Clone, Debug)]
pub struct RemoteSession {
    id: SessionId,
    device_id: Option<DeviceId>,
    target_endpoint: EndpointIdentity,
    generation: SessionGeneration,
    phase: SessionPhase,
    access_mode: AccessMode,
    profile: StreamProfile,
    telemetry: TelemetrySnapshot,
    max_reconnect_attempts: u32,
    last_error: Option<String>,
    connected_at: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
}

impl RemoteSession {
    /// Builds a session aggregate in the initial `Idle` state, validating the initial
    /// `StreamProfile` first.
    pub fn new(
        target_endpoint: EndpointIdentity,
        device_id: Option<DeviceId>,
        access_mode: AccessMode,
        profile: StreamProfile,
        now: DateTime<Utc>,
    ) -> Result<Self, DomainError> {
        profile.validate()?;
        Ok(Self {
            id: SessionId::new(),
            device_id,
            target_endpoint,
            generation: SessionGeneration(1),
            phase: SessionPhase::Idle,
            access_mode,
            profile,
            telemetry: TelemetrySnapshot::default(),
            max_reconnect_attempts: DEFAULT_MAX_RECONNECT_ATTEMPTS,
            last_error: None,
            connected_at: None,
            updated_at: now,
        })
    }

    /// Returns the unique session identifier.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// Returns the associated device book primary key (may be empty for temporary assistance
    /// sessions).
    pub fn device_id(&self) -> Option<DeviceId> {
        self.device_id
    }

    /// Returns the target peer node identity.
    pub fn target_endpoint(&self) -> &EndpointIdentity {
        &self.target_endpoint
    }

    /// Returns the current active session generation.
    pub fn generation(&self) -> SessionGeneration {
        self.generation
    }

    /// Returns the current session lifecycle phase.
    pub fn phase(&self) -> SessionPhase {
        self.phase
    }

    /// Returns the effective permission mode (may be downgraded to `ViewOnly` by the host security
    /// policy).
    pub fn access_mode(&self) -> AccessMode {
        self.access_mode
    }

    /// Returns the effective stream quality tier.
    pub fn profile(&self) -> &StreamProfile {
        &self.profile
    }

    /// Returns the latest telemetry snapshot that passed the generation check.
    pub fn telemetry(&self) -> &TelemetrySnapshot {
        &self.telemetry
    }

    /// Returns a summary of the most recent failure reason, if any.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Returns the timestamp of first entering `Streaming`, for the live timer in the session top
    /// bar.
    pub fn connected_at(&self) -> Option<DateTime<Utc>> {
        self.connected_at
    }

    /// Returns the time of the last state update.
    pub fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    /// Returns whether the given generation still belongs to the current active session.
    pub fn is_generation_current(&self, candidate: SessionGeneration) -> bool {
        self.generation.is_current(candidate)
    }

    /// Returns whether keyboard/mouse injection may currently be sent to the remote: only in
    /// `Streaming` with `FullControl`.
    pub fn can_send_input(&self) -> bool {
        self.phase == SessionPhase::Streaming && self.access_mode == AccessMode::FullControl
    }

    /// Configures the maximum automatic reconnect attempts (at least 1), for tests and user policy
    /// customization.
    pub fn set_max_reconnect_attempts(&mut self, max_attempts: u32) -> Result<(), DomainError> {
        if max_attempts == 0 {
            return Err(DomainError::invalid_argument(
                "max_reconnect_attempts",
                "The maximum reconnection attempts must be at least 1",
            ));
        }
        self.max_reconnect_attempts = max_attempts;
        Ok(())
    }

    /// Starts a new connection flow: validates the transition first, then clears past errors and
    /// bumps the generation when restarting from a terminal state.
    pub fn begin_connect(&mut self, now: DateTime<Utc>) -> Result<SessionTransition, DomainError> {
        if !self.phase.can_transition_to(SessionPhase::ResolvingPeer) {
            return Err(DomainError::InvalidStateTransition {
                from: self.phase.to_string(),
                to: SessionPhase::ResolvingPeer.to_string(),
            });
        }
        if self.phase.is_terminal() {
            self.generation = self.generation.next();
        }
        self.last_error = None;
        self.transition_to(SessionPhase::ResolvingPeer, now)
    }

    /// Validates and advances to the next legal lifecycle phase, recording the connection time on
    /// entering `Streaming`.
    pub fn transition_to(
        &mut self,
        next: SessionPhase,
        now: DateTime<Utc>,
    ) -> Result<SessionTransition, DomainError> {
        if !self.phase.can_transition_to(next) {
            return Err(DomainError::InvalidStateTransition {
                from: self.phase.to_string(),
                to: next.to_string(),
            });
        }
        let from = self.phase;
        self.phase = next;
        self.updated_at = now;
        if next == SessionPhase::Streaming && self.connected_at.is_none() {
            self.connected_at = Some(now);
        }
        Ok(SessionTransition {
            from,
            to: next,
            generation: self.generation,
        })
    }

    /// Enters or increments the reconnect phase while advancing `SessionGeneration`, so late frames
    /// from the old connection cannot pollute the new one.
    pub fn enter_reconnecting(
        &mut self,
        reason: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<SessionTransition, DomainError> {
        let next_attempt = match self.phase {
            SessionPhase::Reconnecting { attempt } => attempt.saturating_add(1),
            _ => 1,
        };
        if next_attempt > self.max_reconnect_attempts {
            return Err(DomainError::PolicyDenied {
                reason: format!(
                    "Reached the maximum of {} automatic reconnection attempts",
                    self.max_reconnect_attempts
                ),
            });
        }
        let target = SessionPhase::Reconnecting {
            attempt: next_attempt,
        };
        if !self.phase.can_transition_to(target) {
            return Err(DomainError::InvalidStateTransition {
                from: self.phase.to_string(),
                to: target.to_string(),
            });
        }
        let from = self.phase;
        self.generation = self.generation.next();
        self.phase = target;
        self.last_error = Some(reason.into());
        self.updated_at = now;
        Ok(SessionTransition {
            from,
            to: target,
            generation: self.generation,
        })
    }

    /// Starts a graceful disconnect and bumps the generation immediately, so leftover callbacks and
    /// decoded frames during disconnect are invalidated at once.
    pub fn begin_disconnect(
        &mut self,
        now: DateTime<Utc>,
    ) -> Result<SessionTransition, DomainError> {
        let from = self.phase;
        if !from.can_transition_to(SessionPhase::Disconnecting) {
            return Err(DomainError::InvalidStateTransition {
                from: from.to_string(),
                to: SessionPhase::Disconnecting.to_string(),
            });
        }
        self.generation = self.generation.next();
        self.phase = SessionPhase::Disconnecting;
        self.updated_at = now;
        Ok(SessionTransition {
            from,
            to: SessionPhase::Disconnecting,
            generation: self.generation,
        })
    }

    /// Marks the session closed (terminal) and clears the current connection timer; also bumps the
    /// generation if `Disconnecting` was skipped.
    pub fn mark_closed(&mut self, now: DateTime<Utc>) -> Result<SessionTransition, DomainError> {
        let from = self.phase;
        if !from.can_transition_to(SessionPhase::Closed) {
            return Err(DomainError::InvalidStateTransition {
                from: from.to_string(),
                to: SessionPhase::Closed.to_string(),
            });
        }
        if from != SessionPhase::Disconnecting {
            self.generation = self.generation.next();
        }
        let transition = self.transition_to(SessionPhase::Closed, now)?;
        self.connected_at = None;
        Ok(transition)
    }

    /// Marks the session failed, bumps the generation to block old callbacks and keeps a readable
    /// failure reason; errors are never swallowed.
    pub fn mark_failed(
        &mut self,
        reason: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<SessionTransition, DomainError> {
        let from = self.phase;
        if !from.can_transition_to(SessionPhase::Failed) {
            return Err(DomainError::InvalidStateTransition {
                from: from.to_string(),
                to: SessionPhase::Failed.to_string(),
            });
        }
        self.generation = self.generation.next();
        let transition = self.transition_to(SessionPhase::Failed, now)?;
        self.last_error = Some(reason.into());
        self.connected_at = None;
        Ok(transition)
    }

    /// Updates the finally granted access mode from the host's authentication receipt (e.g.
    /// downgraded from `FullControl` to `ViewOnly`).
    pub fn apply_granted_access_mode(&mut self, granted: AccessMode, now: DateTime<Utc>) {
        self.access_mode = granted;
        self.updated_at = now;
    }

    /// Hot-updates the stream quality profile; terminal sessions cannot be changed; takes effect
    /// during `Streaming` without disconnecting.
    pub fn update_profile(
        &mut self,
        profile: StreamProfile,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if self.phase.is_terminal() {
            return Err(DomainError::InvalidStateTransition {
                from: self.phase.to_string(),
                to: "UpdateProfile".to_owned(),
            });
        }
        profile.validate()?;
        self.profile = profile;
        self.updated_at = now;
        Ok(())
    }

    /// Writes the latest telemetry snapshot; terminal sessions are refused outright and active
    /// sessions strictly check the generation to reject late data from old connections.
    pub fn record_telemetry(
        &mut self,
        generation: SessionGeneration,
        snapshot: TelemetrySnapshot,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if self.phase.is_terminal() {
            return Err(DomainError::InvalidStateTransition {
                from: self.phase.to_string(),
                to: "RecordTelemetry".to_owned(),
            });
        }
        if !self.is_generation_current(generation) {
            return Err(DomainError::StaleGeneration {
                current: self.generation.0,
                received: generation.0,
            });
        }
        self.telemetry = snapshot;
        self.updated_at = now;
        Ok(())
    }
}
