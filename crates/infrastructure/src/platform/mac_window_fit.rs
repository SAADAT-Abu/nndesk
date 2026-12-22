//! macOS backend for in-place adaptation of active windows on the original physical displays
//! (`ApplicationServices` `AXUIElement` FFI).
//!
//! Constraints and trade-offs:
//! - before any operation on macOS, `AXIsProcessTrusted()` must be checked first, and a `0.15s`
//!   `AXUIElementSetMessagingTimeout` set on every `AXUIElement`, so unresponsive processes cannot
//!   block the host;
//! - window handles are encoded exactly as `((pid as u32 as u64) << 32) | u64::from(cg_window_id)`,
//!   forbidding a degradation to the first window when there is no ID;
//! - non-macOS platforms keep the same-named types and pure coding functions, with backend write
//!   operations returning `Unsupported`.
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
mod ax_ffi;

use crate::{
    error::InfraError,
    platform::viewport_ledger::{WindowFitBackend, WindowRect, WindowState},
};

/// Unified timeout (seconds) of macOS `AXUIElementSetMessagingTimeout`: 150ms is enough to finish
/// local IPC without hanging the main flow.
pub const MAC_AX_MESSAGING_TIMEOUT_SECS: f32 = 0.15;

/// Encodes a macOS process `pid` and `CGWindowID` into the `u64` handle the cross-platform
/// `WindowFitBackend` uses.
///
/// Constraint: `pid` must be greater than 0 and `cg_window_id` non-zero, refusing ambiguous handles
/// so other windows of multi-window apps are not moved by mistake.
pub const fn encode_mac_window_id(pid: i32, cg_window_id: u32) -> Option<u64> {
    if pid <= 0 || cg_window_id == 0 {
        return None;
    }
    Some(((pid as u32 as u64) << 32) | (cg_window_id as u64))
}

/// Restores a `u64` handle into `(pid, cg_window_id)`; returns `None` for illegal or empty handles.
pub const fn decode_mac_window_id(window_id: u64) -> Option<(i32, u32)> {
    let pid = (window_id >> 32) as i32;
    let wid = (window_id & 0xFFFF_FFFF) as u32;
    if pid <= 0 || wid == 0 {
        return None;
    }
    Some((pid, wid))
}

/// macOS `AXUIElement` window in-place adaptation backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacWindowFitBackend;

impl MacWindowFitBackend {
    /// Builds a macOS window backend instance (stateless and zero cost).
    pub const fn new() -> Self {
        Self
    }

    /// Unified unavailable error on non-macOS platforms.
    #[cfg(not(target_os = "macos"))]
    fn unsupported() -> InfraError {
        InfraError::Unsupported {
            feature: "mac_window_fit",
            reason: "MacWindowFitBackend is only available on macOS".to_owned(),
        }
    }

    /// Checks the accessibility permission and resolves the target window's `(app_ax, win_ax)` from
    /// the encoded handle.
    #[cfg(target_os = "macos")]
    fn resolve_live_window(
        window_id: u64,
        action: &'static str,
    ) -> Result<(ax_ffi::CfOwned, ax_ffi::CfOwned), InfraError> {
        ax_ffi::ensure_accessibility_trusted()?;
        let (pid, wid) = decode_mac_window_id(window_id).ok_or_else(|| {
            InfraError::invalid_input("window_id", "Invalid macOS window handle encoding")
        })?;
        ax_ffi::find_window_element(pid, wid).ok_or_else(|| InfraError::SystemControl {
            action,
            reason: format!("The target macOS window was not found (pid={pid}, wid={wid})"),
        })
    }
}

#[cfg(target_os = "macos")]
impl WindowFitBackend for MacWindowFitBackend {
    /// Reads the focused window handle of the foreground app; returns `PermissionDenied` when the
    /// accessibility permission is not granted.
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        let Some((pid, wid)) = ax_ffi::foreground_window_pid_and_id()? else {
            return Ok(None);
        };
        Ok(encode_mac_window_id(pid, wid))
    }

    /// Reads a window's global point coordinates and minimized and full-screen state; returns
    /// `Ok(None)` when the window has closed.
    fn window_state(&self, window_id: u64) -> Result<Option<WindowState>, InfraError> {
        ax_ffi::ensure_accessibility_trusted()?;
        let Some((pid, wid)) = decode_mac_window_id(window_id) else {
            return Ok(None);
        };
        let Some((_app, win)) = ax_ffi::find_window_element(pid, wid) else {
            return Ok(None);
        };
        let Some(rect) = ax_ffi::read_window_rect(win.as_ptr()) else {
            return Ok(None);
        };
        let minimized = ax_ffi::read_bool_attr(win.as_ptr(), "AXMinimized");
        let maximized = ax_ffi::read_bool_attr(win.as_ptr(), "AXFullScreen");
        Ok(Some(WindowState {
            pid: pid as u32,
            rect,
            maximized,
            minimized,
        }))
    }

    /// Adjusts a window's position and size (internally running the three steps `AXSize` ->
    /// `AXPosition` -> `AXSize` to avoid cross-screen clamping).
    fn set_rect(&self, window_id: u64, rect: WindowRect) -> Result<(), InfraError> {
        let (_app, win) = Self::resolve_live_window(window_id, "mac_set_rect")?;
        ax_ffi::set_window_rect(win.as_ptr(), rect)
    }

    /// Restores a window to the normal state: unminimizes it, and exits full screen if it is in
    /// native full screen.
    fn restore_normal(&self, window_id: u64) -> Result<(), InfraError> {
        let (_app, win) = Self::resolve_live_window(window_id, "mac_restore_normal")?;
        if ax_ffi::read_bool_attr(win.as_ptr(), "AXMinimized") {
            ax_ffi::set_bool_attr(win.as_ptr(), "AXMinimized", false, "mac_restore_normal")?;
        }
        if ax_ffi::read_bool_attr(win.as_ptr(), "AXFullScreen") {
            ax_ffi::set_bool_attr(win.as_ptr(), "AXFullScreen", false, "mac_restore_normal")?;
        }
        Ok(())
    }

    /// Restores a window to the macOS native full-screen state (matching the ledger's
    /// `was_maximized`).
    fn set_maximized(&self, window_id: u64) -> Result<(), InfraError> {
        let (_app, win) = Self::resolve_live_window(window_id, "mac_set_maximized")?;
        ax_ffi::set_bool_attr(win.as_ptr(), "AXFullScreen", true, "mac_set_maximized")
    }

    /// Restores a window to the minimized state.
    fn set_minimized(&self, window_id: u64) -> Result<(), InfraError> {
        let (_app, win) = Self::resolve_live_window(window_id, "mac_set_minimized")?;
        ax_ffi::set_bool_attr(win.as_ptr(), "AXMinimized", true, "mac_set_minimized")
    }

    /// Sends `Cmd+=` / `Cmd+-` font size keys to the target window.
    fn send_zoom_steps(&self, window_id: u64, steps: i32) -> Result<(), InfraError> {
        if steps == 0 {
            return Ok(());
        }
        let (app, win) = Self::resolve_live_window(window_id, "mac_send_zoom_steps")?;
        ax_ffi::send_cmd_zoom_steps(app.as_ptr(), win.as_ptr(), steps)
    }
}

#[cfg(not(target_os = "macos"))]
impl WindowFitBackend for MacWindowFitBackend {
    /// Non-macOS platforms have no AX foreground window, returning `Ok(None)`.
    fn foreground_window(&self) -> Result<Option<u64>, InfraError> {
        Ok(None)
    }

    /// Non-macOS platforms have no AX window state, returning `Ok(None)`.
    fn window_state(&self, _window_id: u64) -> Result<Option<WindowState>, InfraError> {
        Ok(None)
    }

    /// Non-macOS platforms refuse macOS window changes.
    fn set_rect(&self, _window_id: u64, _rect: WindowRect) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// Non-macOS platforms refuse macOS restores.
    fn restore_normal(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// Non-macOS platforms refuse macOS full-screen restores.
    fn set_maximized(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// Non-macOS platforms refuse macOS minimize restores.
    fn set_minimized(&self, _window_id: u64) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }

    /// Non-macOS platforms refuse macOS font size injection.
    fn send_zoom_steps(&self, _window_id: u64, _steps: i32) -> Result<(), InfraError> {
        Err(Self::unsupported())
    }
}
