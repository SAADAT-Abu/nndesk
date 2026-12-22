//! Unified application-layer error type, bridging domain errors, protocol errors and outbound port
//! adapter failures.
//!
//! @author kongweiguang

use nndesk_domain::DomainError;
use nndesk_protocol::ProtocolError;
use thiserror::Error;

/// Errors from NNDesk application use cases and port calls.
#[derive(Debug, Error)]
pub enum AppError {
    /// Passes through domain state machine and invariant errors.
    #[error(transparent)]
    Domain(#[from] DomainError),

    /// Passes through wire protocol codec and boundary errors.
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    /// The peer failed authentication or its credential was refused.
    #[error("Authentication failed: {0}")]
    AuthFailed(String),

    /// Transport connect, send/receive or close failure.
    #[error("Transport error: {0}")]
    Transport(String),

    /// Capture, codec, audio, input injection or virtual display failure.
    #[error("Media pipeline error: {0}")]
    Media(String),

    /// Read/write failure of the device book, settings file or secret vault.
    #[error("Storage error: {0}")]
    Storage(String),

    /// The target device, session or rule does not exist.
    #[error("Target resource not found: {0}")]
    NotFound(String),

    /// Optimistic concurrency revision conflict or unique key conflict.
    #[error("Resource conflict: {0}")]
    Conflict(String),

    /// Insufficient permission (e.g. input is forbidden in view mode, or non-service mode cannot
    /// get through the UAC secure desktop).
    #[error("Permission limited: {0}")]
    PermissionDenied(String),

    /// The operation exceeded its bounded deadline.
    #[error("Operation timed out: {0}")]
    Timeout(String),

    /// The operation was cancelled by the user or by a newer-generation session.
    #[error("Operation cancelled: {0}")]
    Cancelled(String),

    /// Illegal use case invocation state.
    #[error("The current state does not allow this operation: {0}")]
    InvalidState(String),

    /// Unexpected internal failure.
    #[error("Internal error: {0}")]
    Internal(String),
}

/// Returns whether the error text is a permission denial caused by the Windows lock screen, UAC
/// secure desktop or a non-interactive session (`0x80070005`).
pub fn is_windows_access_denied_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("0x80070005")
        || lower.contains("e_accessdenied")
        || lower.contains("accessdenied")
        || lower.contains("access_denied")
        || lower.contains("access is denied")
        || lower.contains("uac")
        || lower.contains("secure desktop")
        || reason.contains("拒绝访问")
        || reason.contains("安全桌面")
}

/// Returns whether the error text is a capture failure caused by an unsupported D3D11 / DXGI
/// graphics interface or feature level (`0x887A0004`).
pub fn is_graphics_capture_unsupported_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("0x887a0004")
        || lower.contains("dxgi_error_unsupported")
        || lower.contains("d3d11createdevice")
        || lower.contains("feature level is not supported")
        || lower.contains("device interface or feature level")
}

/// Repeatedly strips duplicated media error prefixes, so users never see nested text like "Host
/// media pipeline failed to start: media pipeline error: ...".
pub fn strip_redundant_media_error_prefix(raw: &str) -> &str {
    const PREFIXES: &[&str] = &[
        "The host media pipeline failed to start:",
        "Media pipeline error:",
        "被控端媒体管线启动失败：",
        "被控端媒体管线启动失败:",
        "媒体管线错误：",
        "媒体管线错误:",
    ];
    let mut current = raw.trim();
    loop {
        let mut stripped = false;
        for prefix in PREFIXES {
            if let Some(rest) = current.strip_prefix(prefix) {
                current = rest.trim();
                stripped = true;
                break;
            }
        }
        if !stripped {
            return current;
        }
    }
}

/// Converts a host media pipeline startup failure into a single source of truth, user-readable
/// diagnostic message.
///
/// Design: the desktop embedded host (`nndesk-desktop`) and the headless system service
/// (`nndesk-host`) share the same classification rules,
/// preventing drift between two hand-written copies, double error prefixes, and raw English COM
/// exceptions shown to ordinary users.
pub fn format_host_media_start_failure(err: &AppError) -> String {
    let raw = err.to_string();
    let clean = strip_redundant_media_error_prefix(&raw);
    if is_windows_access_denied_reason(clean) {
        "The host screen capture was denied by the system (0x80070005): the remote may be on a screen-off lock screen, the UAC secure desktop or a non-interactive session. Enable the “Background system service” in “Settings → General” on the host and retry".to_owned()
    } else if is_graphics_capture_unsupported_reason(clean) {
        "The host graphics environment or graphics driver does not support hardware desktop capture (0x887A0004). Check the host graphics driver, avoid running inside a restricted nested remote desktop session, or update to the latest version and retry".to_owned()
    } else if clean.contains("No active desktop detected")
        || clean.contains("No active DXGI display output available")
        || clean.contains("No usable Windows display detected")
        || clean.contains("未检测到任何活跃的桌面")
        || clean.contains("无可用活跃 DXGI 显示输出")
        || clean.contains("未检测到任何可用的 Windows 显示器")
    {
        "The host detected no usable display output (it may be screen-off or have no display). Light up the remote screen or enable a virtual display on the host and retry".to_owned()
    } else {
        format!("The host media pipeline failed to start: {clean}")
    }
}
