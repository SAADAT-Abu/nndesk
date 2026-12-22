//! File transfer task state machine and port mapping rule domain models.
//!
//! @author kongweiguang

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::DomainError;

/// Default file transfer chunk size (64 KiB), balancing QUIC bulk stream throughput with prompt
/// cancellation.
pub const DEFAULT_TRANSFER_CHUNK_SIZE: u32 = 64 * 1024;
/// File transfer chunk cap (4 MiB), so a single chunk cannot use too much memory.
pub const MAX_TRANSFER_CHUNK_SIZE: u32 = 4 * 1024 * 1024;

/// Primary key of a file transfer task.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct TransferId(pub Uuid);

impl TransferId {
    /// Generates a new file transfer task primary key.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for TransferId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for TransferId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// File transfer direction (from the viewer's perspective).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum TransferDirection {
    Upload,
    Download,
}

/// Explicit file transfer state machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum TransferState {
    Queued,
    InProgress,
    Paused,
    Verifying,
    Completed,
    Cancelled,
    Failed,
}

impl TransferState {
    /// Validates file transfer state transitions, requiring the `Verifying` digest check before
    /// completion.
    pub fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Queued,
                Self::InProgress | Self::Cancelled | Self::Failed
            ) | (
                Self::InProgress,
                Self::Paused | Self::Verifying | Self::Cancelled | Self::Failed
            ) | (
                Self::Paused,
                Self::InProgress | Self::Cancelled | Self::Failed
            ) | (
                Self::Verifying,
                Self::Completed | Self::Failed | Self::Cancelled
            )
        )
    }
}

impl fmt::Display for TransferState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// File transfer aggregate, enforcing path traversal protection, monotonic progress and final
/// BLAKE3 integrity verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransferTask {
    pub id: TransferId,
    pub direction: TransferDirection,
    pub file_name: String,
    pub local_path: String,
    pub remote_path: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub chunk_size: u32,
    pub expected_blake3: Option<[u8; 32]>,
    pub verified_blake3: Option<[u8; 32]>,
    pub state: TransferState,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Spec parameters for creating a file transfer task, avoiding ambiguity from too many positional
/// arguments.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransferTaskSpec {
    pub direction: TransferDirection,
    pub file_name: String,
    pub local_path: String,
    pub remote_path: String,
    pub total_bytes: u64,
    pub chunk_size: u32,
    pub expected_blake3: Option<[u8; 32]>,
}

impl TransferTask {
    /// Creates a queued file transfer task, validating the file name (no empty names, path
    /// separators or `..` traversal).
    pub fn new(spec: TransferTaskSpec, now: DateTime<Utc>) -> Result<Self, DomainError> {
        let file_name = validate_safe_file_name(spec.file_name)?;
        let local_path = validate_non_empty_path("local_path", spec.local_path)?;
        let remote_path = validate_non_empty_path("remote_path", spec.remote_path)?;
        if spec.chunk_size == 0 || spec.chunk_size > MAX_TRANSFER_CHUNK_SIZE {
            return Err(DomainError::invalid_argument(
                "chunk_size",
                format!("The chunk size must be between 1 and {MAX_TRANSFER_CHUNK_SIZE} bytes"),
            ));
        }
        Ok(Self {
            id: TransferId::new(),
            direction: spec.direction,
            file_name,
            local_path,
            remote_path,
            total_bytes: spec.total_bytes,
            transferred_bytes: 0,
            chunk_size: spec.chunk_size,
            expected_blake3: spec.expected_blake3,
            verified_blake3: None,
            state: TransferState::Queued,
            error_message: None,
            created_at: now,
            updated_at: now,
        })
    }

    /// Advances the file transfer state machine; an illegal transition immediately returns
    /// `InvalidStateTransition`.
    pub fn transition_to(
        &mut self,
        next: TransferState,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if !self.state.can_transition_to(next) {
            return Err(DomainError::InvalidStateTransition {
                from: self.state.to_string(),
                to: next.to_string(),
            });
        }
        self.state = next;
        self.updated_at = now;
        Ok(())
    }

    /// Updates the bytes transferred, keeping progress monotonic and never above the file length.
    pub fn record_progress(
        &mut self,
        transferred: u64,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if self.state != TransferState::InProgress {
            return Err(DomainError::InvalidStateTransition {
                from: self.state.to_string(),
                to: "RecordProgress".to_owned(),
            });
        }
        if transferred < self.transferred_bytes || transferred > self.total_bytes {
            return Err(DomainError::invalid_argument(
                "transferred_bytes",
                "Transfer progress must increase monotonically and not exceed the total file bytes",
            ));
        }
        self.transferred_bytes = transferred;
        self.updated_at = now;
        Ok(())
    }

    /// Checks the BLAKE3 digest in `Verifying`; only a match may enter `Completed`, otherwise the
    /// task is marked `Failed`.
    pub fn finish_verification(
        &mut self,
        actual_blake3: [u8; 32],
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if self.state != TransferState::Verifying {
            return Err(DomainError::InvalidStateTransition {
                from: self.state.to_string(),
                to: TransferState::Completed.to_string(),
            });
        }
        if self.transferred_bytes != self.total_bytes {
            self.state = TransferState::Failed;
            self.error_message = Some(
                "The transferred byte count does not match the expected total length".to_owned(),
            );
            self.updated_at = now;
            return Err(DomainError::IntegrityMismatch {
                reason: "The transferred byte count does not match the expected total length"
                    .to_owned(),
            });
        }
        if let Some(expected) = self.expected_blake3
            && expected != actual_blake3
        {
            self.state = TransferState::Failed;
            self.error_message = Some("BLAKE3 digest mismatch".to_owned());
            self.updated_at = now;
            return Err(DomainError::IntegrityMismatch {
                reason: "BLAKE3 digest mismatch".to_owned(),
            });
        }
        self.verified_blake3 = Some(actual_blake3);
        self.state = TransferState::Completed;
        self.updated_at = now;
        Ok(())
    }

    /// Marks the transfer failed and keeps a readable error description.
    pub fn mark_failed(
        &mut self,
        reason: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        self.transition_to(TransferState::Failed, now)?;
        self.error_message = Some(reason.into());
        Ok(())
    }

    /// Computes progress in `[0.0, 1.0]`; an empty file is `1.0` once complete and `0.0` otherwise.
    pub fn progress_ratio(&self) -> f32 {
        if self.total_bytes == 0 {
            return if self.state == TransferState::Completed {
                1.0
            } else {
                0.0
            };
        }
        (self.transferred_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
    }
}

/// Port mapping transport protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PortProtocol {
    Tcp,
    Udp,
}

/// Port mapping tunnel direction.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PortForwardDirection {
    LocalToRemote,
    RemoteToLocal,
}

/// Port mapping rule entity, ensuring valid listen ports, target ports and host addresses, and
/// detecting bind conflicts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortMappingRule {
    pub id: Uuid,
    pub name: String,
    pub protocol: PortProtocol,
    pub direction: PortForwardDirection,
    pub bind_host: String,
    pub bind_port: u16,
    pub target_host: String,
    pub target_port: u16,
    pub enabled: bool,
}

impl PortMappingRule {
    /// Validates the rule name, bind address/port and target address/port.
    pub fn validate(&self) -> Result<(), DomainError> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            return Err(DomainError::invalid_argument(
                "rule.name",
                "The rule name must be between 1 and 64 characters",
            ));
        }
        if self.bind_host.trim().is_empty() {
            return Err(DomainError::invalid_argument(
                "bind_host",
                "The listening address cannot be empty",
            ));
        }
        if self.target_host.trim().is_empty() {
            return Err(DomainError::invalid_argument(
                "target_host",
                "The target address cannot be empty",
            ));
        }
        if self.bind_port == 0 {
            return Err(DomainError::invalid_argument(
                "bind_port",
                "The listening port cannot be 0",
            ));
        }
        if self.target_port == 0 {
            return Err(DomainError::invalid_argument(
                "target_port",
                "The target port cannot be 0",
            ));
        }
        Ok(())
    }

    /// Returns whether two rules conflict on the same direction, protocol and listen port
    /// (including `0.0.0.0` / `::` wildcard listen conflicts).
    pub fn conflicts_with(&self, other: &Self) -> bool {
        if self.id == other.id
            || self.direction != other.direction
            || self.protocol != other.protocol
            || self.bind_port != other.bind_port
        {
            return false;
        }
        let lhs = self.bind_host.trim();
        let rhs = other.bind_host.trim();
        lhs.eq_ignore_ascii_case(rhs) || is_wildcard_host(lhs) || is_wildcard_host(rhs)
    }
}

/// Validates that a standalone file name has no directory separator or parent directory reference,
/// so the receiver cannot write outside the target directory.
fn validate_safe_file_name(raw: String) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(DomainError::invalid_argument(
            "file_name",
            "The file name cannot be empty and must not contain path separators or directory traversal segments",
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validates that a transfer path is non-empty and contains no NUL byte, avoiding path truncation
/// in platform system calls.
fn validate_non_empty_path(field: &'static str, raw: String) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(DomainError::invalid_argument(
            field,
            "The path cannot be empty and cannot contain null bytes",
        ));
    }
    Ok(trimmed.to_owned())
}

/// Returns whether a host string is a wildcard listen address (`0.0.0.0` or `::`).
fn is_wildcard_host(host: &str) -> bool {
    matches!(host, "0.0.0.0" | "::" | "[::]")
}
