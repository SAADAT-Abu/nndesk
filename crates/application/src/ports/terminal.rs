//! Outbound port trait for the named persistent PTY terminal session pool (implemented by
//! `nndesk-infrastructure` on top of `portable-pty`).
//!
//! @author kongweiguang

use nndesk_domain::TerminalSessionInfo;

use crate::error::AppError;

/// A single output block or exit notification pulled non-blockingly from a persistent PTY session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalOutputChunk {
    /// Merged stdout/stderr byte stream (`is_replay = true` means the `1MB` ring history replay on
    /// reattach).
    Stdout {
        session_id: String,
        is_replay: bool,
        data: Vec<u8>,
    },
    /// Notification that the underlying shell child process exited.
    Exited {
        session_id: String,
        exit_code: i32,
        reason: Option<String>,
    },
}

/// Host named persistent PTY session management port (hard cap `MAX_PERSISTENT_TERMINAL_SESSIONS =
/// 5`).
pub trait PersistentTerminalPort: Send + Sync {
    /// Lists every active or pending-reclaim persistent terminal session under the current user
    /// session.
    fn list_sessions(&self) -> Result<Vec<TerminalSessionInfo>, AppError>;

    /// Creates a named persistent PTY session; must return `AppError::InvalidState` once the active
    /// session count reaches the cap of 5.
    fn open_session(
        &self,
        session_id: String,
        name: String,
        shell: Option<String>,
        rows: u16,
        cols: u16,
    ) -> Result<TerminalSessionInfo, AppError>;

    /// Attaches to an existing persistent terminal session, returning the latest session info and
    /// ring history replay bytes, and triggering a resize redraw.
    fn attach_session(
        &self,
        session_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(TerminalSessionInfo, Vec<u8>), AppError>;

    /// Renames the label of a persistent terminal session.
    fn rename_session(&self, session_id: &str, new_name: String) -> Result<(), AppError>;

    /// Writes UTF-8 text or control byte sequences to a terminal session's stdin.
    fn write_stdin(&self, session_id: &str, data: &[u8]) -> Result<(), AppError>;

    /// Dynamically resizes a terminal session's pseudo-terminal rows and columns.
    fn resize_session(&self, session_id: &str, rows: u16, cols: u16) -> Result<(), AppError>;

    /// Non-blockingly pulls new output blocks and exit events accumulated for a session.
    fn drain_output(&self, session_id: &str) -> Result<Vec<TerminalOutputChunk>, AppError>;

    /// Explicitly terminates and destroys a single terminal session in a deadlock-free order.
    fn kill_session(&self, session_id: &str) -> Result<(), AppError>;

    /// Destroys every persistent terminal session when the user signs out or the host service
    /// exits.
    fn kill_all_sessions(&self) -> Result<(), AppError>;
}
