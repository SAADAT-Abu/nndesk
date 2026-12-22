//! Domain contract and quota constants for persistent remote terminal sessions, shared by the
//! protocol, application and infrastructure layers.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::error::DomainError;

/// Hard cap on named persistent terminal sessions kept alive concurrently for one user session on
/// the host.
pub const MAX_PERSISTENT_TERMINAL_SESSIONS: usize = 5;
/// Minimum legal terminal columns, preventing tiny or zero values from crashing the PTY layout with
/// a division by zero.
pub const MIN_TERMINAL_COLS: u16 = 2;
/// Minimum legal terminal rows.
pub const MIN_TERMINAL_ROWS: u16 = 1;
/// Maximum legal terminal columns.
pub const MAX_TERMINAL_COLS: u16 = 1_000;
/// Maximum legal terminal rows.
pub const MAX_TERMINAL_ROWS: u16 = 500;

/// Summary metadata of a named persistent remote terminal session.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalSessionInfo {
    pub session_id: String,
    pub name: String,
    pub shell: String,
    pub rows: u16,
    pub cols: u16,
    pub created_at_unix_secs: i64,
    pub alive: bool,
}

impl TerminalSessionInfo {
    /// Validates the persistent terminal session ID, display name and row/column bounds, so illegal
    /// sizes are never injected into the underlying PTY.
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.session_id.trim().is_empty() {
            return Err(DomainError::invalid_argument(
                "session_id",
                "The terminal session identifier cannot be empty",
            ));
        }
        if self.name.trim().is_empty() {
            return Err(DomainError::invalid_argument(
                "name",
                "The terminal session name cannot be empty",
            ));
        }
        validate_terminal_dimensions(self.rows, self.cols)
    }
}

/// Validates that the terminal viewport rows and columns are within the safe range, shared by open,
/// attach and resize commands.
pub fn validate_terminal_dimensions(rows: u16, cols: u16) -> Result<(), DomainError> {
    if !(MIN_TERMINAL_ROWS..=MAX_TERMINAL_ROWS).contains(&rows) {
        return Err(DomainError::invalid_argument(
            "rows",
            format!(
                "The terminal row count must be within {MIN_TERMINAL_ROWS}..={MAX_TERMINAL_ROWS}"
            ),
        ));
    }
    if !(MIN_TERMINAL_COLS..=MAX_TERMINAL_COLS).contains(&cols) {
        return Err(DomainError::invalid_argument(
            "cols",
            format!(
                "The terminal column count must be within {MIN_TERMINAL_COLS}..={MAX_TERMINAL_COLS}"
            ),
        ));
    }
    Ok(())
}
