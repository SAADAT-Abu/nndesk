//! Unified strongly typed error definitions of the infrastructure layer and the boundary conversion
//! to the application layer `AppError`.
//!
//! @author kongweiguang

use nndesk_application::AppError;
use thiserror::Error;

/// Unified error type of the NNDesk infrastructure adapter layer, so low-level driver or file
/// details do not pass straight through as bare strings.
#[derive(Debug, Error)]
pub enum InfraError {
    /// A parameter or domain constraint failed validation at the adapter layer boundary.
    #[error("Invalid infrastructure parameter ({field}): {reason}")]
    InvalidInput { field: &'static str, reason: String },

    /// File system or atomic replacement I/O failure.
    #[error("Storage I/O failed ({context}): {source}")]
    StorageIo {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },

    /// SQLite database operation, transaction or data integrity failure.
    #[error("SQLite device database error ({context}): {detail}")]
    Database {
        context: &'static str,
        detail: String,
    },

    /// The config file is corrupt or cannot be parsed; it has entered the safe recovery error state
    /// without overwriting the original file.
    #[error(
        "The config file is corrupted ({path}): {reason}. The original file was kept; fix it or back it up and retry"
    )]
    CorruptConfiguration { path: String, reason: String },

    /// The storage file or database schema version is above the maximum this client supports, so a
    /// downgrade overwrite is refused.
    #[error(
        "{target} uses an unknown future schema version v{found} (highest supported is v{supported}); refused to overwrite the original data"
    )]
    UnsupportedSchemaVersion {
        target: &'static str,
        found: u32,
        supported: u32,
    },

    /// Optimistic concurrency `revision` mismatch or unique key conflict.
    #[error("Concurrent write conflict: {reason}")]
    Conflict { reason: String },

    /// Encryption, decryption, random source or key derivation failure.
    #[error("Cryptographic security operation failed: {reason}")]
    Crypto { reason: String },

    /// System keyring (Credential Manager / Keychain / Secret Service) access failure.
    #[error("System keyring access failed: {reason}")]
    Keyring { reason: String },

    /// The local encrypted Vault file is corrupt or structurally abnormal, so a silent overwrite is
    /// refused.
    #[error("Encrypted vault data is abnormal: {reason}; the original file was kept")]
    VaultCorrupt { reason: String },

    /// The current master key cannot decrypt existing Vault entries, or the AAD check failed.
    #[error(
        "The encrypted vault master key does not match or the ciphertext was tampered with: {reason}"
    )]
    VaultKeyMismatch { reason: String },

    /// System clipboard read/write or image conversion failure.
    #[error("Clipboard operation failed: {reason}")]
    Clipboard { reason: String },

    /// Wake-on-LAN magic packet construction or UDP broadcast send failure.
    #[error("Wake-on-LAN failed: {reason}")]
    WakeOnLan { reason: String },

    /// Virtual display (super display) probing or lifecycle management failure.
    #[error("Virtual display operation failed: {reason}")]
    VirtualDisplay { reason: String },

    /// The operation would remove the host's only active display output, so the anti-black-screen
    /// protection refused it.
    #[error("Display black-screen protection refused: {reason}")]
    WouldBlackout { reason: String },

    /// System power, lock screen, input lock or privacy black screen control failed.
    #[error("System control operation failed ({action}): {reason}")]
    SystemControl {
        action: &'static str,
        reason: String,
    },

    /// The current process lacks the system permission or elevation context needed for a privileged
    /// system control action.
    #[error("Insufficient permission for system control ({action}): {reason}")]
    PermissionDenied {
        action: &'static str,
        reason: String,
    },

    /// The current platform or backend does not support this infrastructure capability.
    #[error("This platform or backend does not support the capability ({feature}): {reason}")]
    Unsupported {
        feature: &'static str,
        reason: String,
    },

    /// In-app self-update check, signature verification, download or install replacement failed.
    #[error("App update failed: {reason}")]
    Update { reason: String },

    /// A Tokio blocking thread pool task aborted abnormally.
    #[error("The background storage task terminated abnormally: {reason}")]
    TaskJoin { reason: String },
}

impl InfraError {
    /// Builds a parameter error with the field name and reason, unifying the adapter layer's
    /// precheck convention.
    pub fn invalid_input(field: &'static str, reason: impl Into<String>) -> Self {
        Self::InvalidInput {
            field,
            reason: reason.into(),
        }
    }

    /// Builds a storage I/O error with semantic context.
    pub fn storage_io(context: &'static str, source: std::io::Error) -> Self {
        Self::StorageIo { context, source }
    }

    /// Builds a database error with semantic context.
    pub fn database(context: &'static str, detail: impl Into<String>) -> Self {
        Self::Database {
            context,
            detail: detail.into(),
        }
    }
}

impl From<InfraError> for AppError {
    /// Maps strongly typed infrastructure errors into application layer semantic errors, keeping
    /// concurrency conflicts and media faults precisely distinguishable.
    fn from(error: InfraError) -> Self {
        match error {
            InfraError::Conflict { reason } => AppError::Conflict(reason),
            InfraError::InvalidInput { .. } => AppError::InvalidState(error.to_string()),
            InfraError::VirtualDisplay { .. } => AppError::Media(error.to_string()),
            InfraError::WouldBlackout { reason } => AppError::Conflict(reason),
            InfraError::PermissionDenied { .. } => AppError::PermissionDenied(error.to_string()),
            InfraError::Unsupported { .. } => AppError::InvalidState(error.to_string()),
            InfraError::SystemControl { .. } => AppError::Internal(error.to_string()),
            InfraError::Update { .. } => AppError::Internal(error.to_string()),
            InfraError::StorageIo { .. }
            | InfraError::Database { .. }
            | InfraError::CorruptConfiguration { .. }
            | InfraError::UnsupportedSchemaVersion { .. }
            | InfraError::Crypto { .. }
            | InfraError::Keyring { .. }
            | InfraError::VaultCorrupt { .. }
            | InfraError::VaultKeyMismatch { .. }
            | InfraError::Clipboard { .. }
            | InfraError::WakeOnLan { .. } => AppError::Storage(error.to_string()),
            InfraError::TaskJoin { .. } => AppError::Internal(error.to_string()),
        }
    }
}
