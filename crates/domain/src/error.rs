//! Strongly typed domain-layer errors with stable error codes and readable messages, so bare
//! strings never leak to upper layers.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Domain error category codes, used by the application layer for policy mapping, UI messages and
/// log searches.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DomainErrorCode {
    InvalidArgument,
    InvalidStateTransition,
    StaleGeneration,
    PolicyDenied,
    AuthLockedOut,
    PinInvalidOrExpired,
    IntegrityMismatch,
    RuleConflict,
}

/// Error type for NNDesk domain invariants and state machines.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum DomainError {
    /// An input value violates a domain format or range constraint.
    #[error("{field} is invalid: {reason}")]
    InvalidArgument { field: &'static str, reason: String },

    /// The state machine rejected a transition that is not in the legal transition table.
    #[error("Illegal state transition: cannot move from {from} to {to}")]
    InvalidStateTransition { from: String, to: String },

    /// An async receipt or metric carried a stale session generation and was rejected to keep old
    /// session results out of the new session.
    #[error("Ignoring an expired session generation: current {current}, received {received}")]
    StaleGeneration { current: u64, received: u64 },

    /// The security access policy explicitly refuses this operation or peer.
    #[error("Access policy denied: {reason}")]
    PolicyDenied { reason: String },

    /// Consecutive authentication failures triggered the brute-force backoff lockout; retries are
    /// refused until the deadline.
    #[error("Too many authentication attempts; locked for {retry_after_secs} seconds")]
    AuthLockedOut { retry_after_secs: u64 },

    /// The temporary assistance PIN does not match, has expired, or was already used once.
    #[error("The temporary assistance PIN is invalid or has expired")]
    PinInvalidOrExpired,

    /// The file transfer checksum does not match the expected digest; the corrupt file is not
    /// committed.
    #[error("File integrity check failed: {reason}")]
    IntegrityMismatch { reason: String },

    /// A port mapping or preset configuration conflicts with an existing entry.
    #[error("Rule conflict: {reason}")]
    RuleConflict { reason: String },
}

impl DomainError {
    /// Returns the stable domain error code, so the application and UI layers can branch without
    /// brittle string matching.
    pub fn code(&self) -> DomainErrorCode {
        match self {
            Self::InvalidArgument { .. } => DomainErrorCode::InvalidArgument,
            Self::InvalidStateTransition { .. } => DomainErrorCode::InvalidStateTransition,
            Self::StaleGeneration { .. } => DomainErrorCode::StaleGeneration,
            Self::PolicyDenied { .. } => DomainErrorCode::PolicyDenied,
            Self::AuthLockedOut { .. } => DomainErrorCode::AuthLockedOut,
            Self::PinInvalidOrExpired => DomainErrorCode::PinInvalidOrExpired,
            Self::IntegrityMismatch { .. } => DomainErrorCode::IntegrityMismatch,
            Self::RuleConflict { .. } => DomainErrorCode::RuleConflict,
        }
    }

    /// Builds an argument validation error with a field name, standardizing how domain validation
    /// failures are expressed.
    pub fn invalid_argument(field: &'static str, reason: impl Into<String>) -> Self {
        Self::InvalidArgument {
            field,
            reason: reason.into(),
        }
    }
}
