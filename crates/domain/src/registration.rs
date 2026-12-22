//! Self-hosted server account registration domain errors: stable categories shared across
//! infrastructure, desktop bridge and UI, so no layer guesses from natural language.
//!
//! @author kongweiguang

use std::fmt;

/// Stable machine-readable category of a registration failure; `Other` keeps the original readable
/// message for the generic error banner.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RegistrationErrorKind {
    /// The invite code is missing, invalid or expired.
    InviteCodeInvalid,
    /// The server has closed new account registration.
    RegistrationClosed,
    /// Network, authentication or other uncategorized failure.
    #[default]
    Other,
}

impl RegistrationErrorKind {
    /// Returns the canonical identifier matching the server's structured error code, for
    /// diagnostics and regression assertions; not used to build UI text.
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::InviteCodeInvalid => "invite_code_invalid",
            Self::RegistrationClosed => "registration_closed",
            Self::Other => "other",
        }
    }
}

/// Registration error passed across layers; known categories are localized by the UI, and `message`
/// is only raw diagnostics and the `Other` fallback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistrationError {
    pub kind: RegistrationErrorKind,
    pub message: String,
    pub retry_after_secs: Option<u64>,
}

impl RegistrationError {
    /// Builds an error with a stable category; callers must never put a plaintext password or
    /// invite code in `message`.
    pub fn new(
        kind: RegistrationErrorKind,
        message: impl Into<String>,
        retry_after_secs: Option<u64>,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_secs,
        }
    }

    /// Wraps an uncategorized local/network error as a generic registration failure.
    pub fn other(message: impl Into<String>) -> Self {
        Self::new(RegistrationErrorKind::Other, message, None)
    }
}

impl From<String> for RegistrationError {
    /// Lets the generic bounded-wait helper convert local failures such as timeouts into a generic
    /// registration error.
    fn from(message: String) -> Self {
        Self::other(message)
    }
}

impl fmt::Display for RegistrationError {
    /// Shows the original readable message; user-facing text for known categories is generated
    /// separately by the UI from `kind`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RegistrationError {}
