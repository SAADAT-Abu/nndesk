//! OS peripheral interaction port traits: clipboard, Wake-on-LAN, platform permission probes, host
//! power control, launch at login and sleep prevention.
//!
//! @author kongweiguang

use nndesk_domain::{PrivacyScreenMode, WakeOnLanConfig};
pub use nndesk_protocol::{
    AppCatalogEntryV2, ClipboardPayload, ControlMessage, DisplayModeDescriptor,
    HostPlatformCapabilities, InstalledAppDescriptor, MobileViewportFitParams, RemotePowerAction,
};
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// The identifier uses the launch entry rather than the volatile process, title or shortcut target,
/// so both ends of the old protocol can rebuild it independently.
pub fn stable_app_id(path: &str) -> String {
    let normalized = path.trim().replace('/', "\\").to_lowercase();
    let identity = normalized
        .strip_prefix(r"\\?\unc\")
        .map(|rest| format!(r"\\{rest}"))
        .unwrap_or_else(|| normalized.trim_start_matches(r"\\?\").to_owned());
    blake3::hash(identity.as_bytes()).to_hex()[..32].to_owned()
}

/// The application-layer catalog keeps the full V2 information, and the stable identifier does not
/// depend on peer protocol extensions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteAppCatalogEntry {
    pub app_id: String,
    pub name: String,
    pub english_name: Option<String>,
    pub executable_path: String,
    pub icon_key: Option<String>,
    pub is_running: bool,
    pub window_titles: Vec<String>,
}

impl From<AppCatalogEntryV2> for RemoteAppCatalogEntry {
    /// Compatible with original V2 messages without app_id, keeping the window information intact.
    fn from(app: AppCatalogEntryV2) -> Self {
        Self {
            app_id: stable_app_id(&app.executable_path),
            name: app.name,
            english_name: app.english_name,
            executable_path: app.executable_path,
            icon_key: app.icon_key,
            is_running: app.is_running,
            window_titles: app.window_titles,
        }
    }
}

impl From<InstalledAppDescriptor> for RemoteAppCatalogEntry {
    /// Older peers only provide the basic descriptor; windows are not faked when runtime
    /// information is missing.
    fn from(app: InstalledAppDescriptor) -> Self {
        AppCatalogEntryV2 {
            name: app.name,
            executable_path: app.executable_path,
            icon_key: app.icon_key,
            ..Default::default()
        }
        .into()
    }
}

impl From<RemoteAppCatalogEntry> for InstalledAppDescriptor {
    /// Downgrading only produces a display copy for the old UI and does not modify the V2 cache.
    fn from(app: RemoteAppCatalogEntry) -> Self {
        Self {
            name: app.name,
            executable_path: app.executable_path,
            icon_key: app.icon_key,
        }
    }
}

/// Authorization state of a single OS permission (covering macOS TCC, Linux Portal/uinput and
/// Windows UIPI).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PermissionStatus {
    Granted,
    Denied,
    #[default]
    NotDetermined,
    Unsupported,
}

/// Snapshot of the host's cross-platform permission audit, for the UI and the host `HostInfo` to
/// report missing permissions and guidance truthfully.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlatformPermissionState {
    pub screen_capture: PermissionStatus,
    pub input_injection: PermissionStatus,
    pub audio_capture: PermissionStatus,
    pub missing_permissions: Vec<String>,
    pub guidance: Option<String>,
}

impl PlatformPermissionState {
    /// Returns whether the host's core screen capture and input injection permissions are all
    /// ready.
    pub fn is_ready_for_host(&self) -> bool {
        self.screen_capture == PermissionStatus::Granted
            && self.input_injection == PermissionStatus::Granted
            && self.missing_permissions.is_empty()
    }
}

/// Platform permission detection and system settings navigation port (implemented per OS by
/// `nndesk-infrastructure`).
pub trait PlatformPermissionPort: Send + Sync {
    /// Non-blockingly detects the current process's screen capture, keyboard/mouse injection and
    /// system audio permission state.
    fn check_permissions(&self) -> PlatformPermissionState;

    /// Actively triggers the system permission request flow (e.g. macOS screen
    /// recording/accessibility prompts), returning the latest state.
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError>;

    /// Opens the system settings pane for the permission, so the user can grant it manually (empty
    /// by default).
    fn open_permission_settings(&self, _permission: &str) -> Result<(), AppError> {
        Ok(())
    }
}

/// Port for host power, privacy screen, input lock and speaker mute control.
pub trait HostPowerControlPort: Send + Sync {
    /// Declares the system control capabilities and missing permissions the current host platform
    /// really supports, so no fake switches are shown.
    fn capabilities(&self) -> HostPlatformCapabilities;

    /// Performs lock, sign out, restart, shut down or sends the secure attention key combination.
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError>;

    /// Toggles the host's privacy blackout protection.
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError>;

    /// Toggles the host's local physical keyboard/mouse input lock.
    fn set_input_locked(&self, locked: bool) -> Result<(), AppError>;

    /// Toggles the physical keyboard/mouse lock by session ownership, delegating to the ownerless
    /// interface by default for compatibility with existing implementations.
    fn set_input_locked_for_owner(&self, locked: bool, _owner: &str) -> Result<(), AppError> {
        self.set_input_locked(locked)
    }

    /// Owned physical input lock toggle with an explicit generation ticket: the platform must call
    /// `ticket.check()` before producing any real OS side effect.
    fn set_input_locked_for_owner_with_ticket(
        &self,
        locked: bool,
        owner: &str,
        ticket: &crate::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        ticket.check()?;
        self.set_input_locked_for_owner(locked, owner)
    }

    /// Unconditionally releases every physical keyboard/mouse lock responsibility (fallback for
    /// emergency and process exit).
    fn force_release_input_lock(&self) -> Result<(), AppError> {
        self.set_input_locked(false)
    }

    /// Returns the privacy screen mode actually in effect underneath (for reporting real state
    /// instead of trusting the requested target).
    fn effective_privacy_mode(&self) -> PrivacyScreenMode {
        PrivacyScreenMode::Off
    }

    /// Returns whether privacy screen resources are still pending recovery (enable timeout,
    /// revocation or failed recovery).
    fn privacy_recovery_pending(&self) -> bool {
        false
    }

    /// Returns whether the physical keyboard/mouse lock is currently still really held.
    fn input_lock_held(&self) -> bool {
        false
    }

    /// Returns whether the given session owner still really holds the physical keyboard/mouse lock
    /// (defaults to the global query for compatibility with older implementations).
    fn input_lock_held_for_owner(&self, _owner: &str) -> bool {
        self.input_lock_held()
    }

    /// Returns whether the physical input lock is in an unconfirmed release / failed recovery
    /// state.
    fn input_lock_recovery_pending(&self) -> bool {
        false
    }

    /// Returns whether the given session owner itself still has pending recovery responsibility for
    /// a failed input lock release (defaults to the global query for compatibility with older
    /// implementations).
    fn input_lock_recovery_pending_for_owner(&self, _owner: &str) -> bool {
        self.input_lock_recovery_pending()
    }

    /// Fallback cleanup of leftover privacy screen and physical input lock by the actual resource
    /// ledger (ignoring session-level boolean flags).
    fn reconcile_security_resources(&self) -> Result<(), AppError> {
        Ok(())
    }

    /// Toggles mute on the host's physical speakers (does not affect the viewer's listening mute).
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError>;

    /// Fine-grained switch of the host privacy mode (defaults to `set_privacy_screen` for
    /// compatibility with existing implementations and test doubles).
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        self.set_privacy_screen(mode != PrivacyScreenMode::Off)
    }

    /// Privacy mode switch with an explicit generation ticket, validating the current generation
    /// before platform side effects.
    fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &crate::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        ticket.check()?;
        self.set_privacy_mode(mode)
    }

    /// Legacy toggle compatibility entry with an explicit generation ticket, validating the current
    /// generation before platform side effects.
    fn set_privacy_screen_with_ticket(
        &self,
        enabled: bool,
        ticket: &crate::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        ticket.check()?;
        self.set_privacy_screen(enabled)
    }

    /// On disconnect, issues a conditional release ticket bound to the owner, releasing the privacy
    /// screen atomically through the platform serial lock and a recheck right before the real OS
    /// close;
    /// the old ticket is refused and skipped idempotently only when another owner has really
    /// committed OS side effects to take over ownership; an uncommitted registration must not block
    /// the release.
    fn release_privacy_for_owner(&self, owner: &str) -> Result<(), AppError> {
        let ticket = crate::SecurityCommandTicket::conditional_privacy_release(owner);
        match self.set_privacy_mode_with_ticket(PrivacyScreenMode::Off, &ticket) {
            Ok(()) => Ok(()),
            Err(_) if ticket.is_conditional_privacy_release_skipped() => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// On session disconnect, restores the host speakers' pre-session mute state (stays muted if it
    /// was muted before, rather than blindly unmuting).
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.set_host_audio_muted(false)
    }

    /// When the user chooses "don't restore remote audio settings after disconnect", explicitly
    /// discards the saved audio baseline snapshot,
    /// so the platform adapter's `Drop` safety fallback cannot undo a mute the user deliberately
    /// kept (a no-op for implementations without snapshots).
    fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        Ok(())
    }

    /// Queries the selectable resolutions and refresh rates supported by a host display.
    fn list_display_modes(&self, _display_id: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        Ok(Vec::new())
    }

    /// Adjusts the resolution and refresh rate of a host display (should be restorable on
    /// disconnect).
    fn set_display_mode(
        &self,
        _display_id: u16,
        _width: u32,
        _height: u32,
        _refresh_hz: u16,
    ) -> Result<(), AppError> {
        Err(AppError::InvalidState(
            "This platform does not support changing the display resolution dynamically yet"
                .to_owned(),
        ))
    }

    /// Adjusts the system DPI scale of a host display (e.g. 100/125/150/175/200).
    fn set_display_scale(&self, _display_id: u16, _scale_percent: u16) -> Result<(), AppError> {
        Err(AppError::InvalidState(
            "This platform does not support changing the system scaling remotely yet".to_owned(),
        ))
    }

    /// Restores the physical display resolution or scale changed during this session.
    fn restore_display_settings(&self) -> Result<(), AppError> {
        Ok(())
    }

    /// Enumerates the common desktop apps installed on the host, for the viewer's "quick launch"
    /// picker.
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(Vec::new())
    }

    /// Icons are extracted on demand; platforms without support do not generate placeholder images
    /// during catalog enumeration.
    fn extract_app_icon_png(&self, _executable_path: &str) -> Result<Option<Vec<u8>>, AppError> {
        Ok(None)
    }

    /// Launches the given quick-launch app on the host's current interactive desktop.
    fn launch_remote_app(
        &self,
        _name: &str,
        _executable_path: &str,
        _args: &[String],
    ) -> Result<(), AppError> {
        Err(AppError::InvalidState(
            "This platform does not support remote quick launch apps yet".to_owned(),
        ))
    }

    /// Enumerates the enhanced app catalog V2 (with English names, running state and visible
    /// top-level window titles); falls back to converting `list_installed_apps` by default for
    /// zero-breakage compatibility.
    fn list_apps_catalog_v2(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        Ok(self
            .list_installed_apps()?
            .into_iter()
            .map(|app| AppCatalogEntryV2 {
                name: app.name,
                english_name: None,
                executable_path: app.executable_path,
                icon_key: app.icon_key,
                is_running: false,
                window_titles: Vec::new(),
            })
            .collect())
    }

    /// Only platforms with the same launch validation rules may provide a standalone catalog;
    /// refused by default to avoid falsely claiming compatibility.
    fn list_standalone_apps(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        Err(AppError::InvalidState(
            "This platform does not support the single app directory".into(),
        ))
    }

    /// Applies or restores in-place adaptation of the active window to the mobile canvas (returns
    /// not-enabled by default; overridden by desktop platforms with a write-ahead window ledger).
    fn apply_mobile_viewport_fit(
        &self,
        _params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        Ok(MobileViewportFitOutcome {
            active: false,
            user_overridden: false,
            detail: Some(
                "This host platform does not support in-place active window adaptation yet"
                    .to_owned(),
            ),
        })
    }
}

/// Value object for the host's in-place active window adaptation result receipt.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct MobileViewportFitOutcome {
    pub active: bool,
    pub user_overridden: bool,
    pub detail: Option<String>,
}

impl MobileViewportFitOutcome {
    /// Converts to the wire receipt `ControlMessage::MobileViewportFitAck`.
    pub fn into_ack_message(self) -> ControlMessage {
        ControlMessage::MobileViewportFitAck {
            active: self.active,
            user_overridden: self.user_overridden,
            detail: self.detail,
        }
    }
}

/// Minimal platform input lock thread execution port: the composition root injects the dedicated
/// `SendInput` input thread into the physical input lock service,
/// ensuring Win32 `BlockInput(TRUE/FALSE)` and `SendInput` always run on the same OS thread.
pub trait PlatformInputLockExecutor: Send + Sync {
    /// Runs a closure synchronously on the dedicated input thread and returns its result.
    fn execute_on_input_thread(
        &self,
        task: Box<dyn FnOnce() -> Result<(), AppError> + Send>,
    ) -> Result<(), AppError>;
}

/// Launch-at-login config port (Windows Registry/Task, macOS LaunchAgent, Linux XDG Autostart /
/// systemd).
pub trait AutoStartPort: Send + Sync {
    /// Queries whether launch at system login is currently enabled.
    fn is_enabled(&self) -> Result<bool, AppError>;

    /// Turns launch at system login on or off.
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError>;
}

/// Sleep / screen lock prevention port (Windows `SetThreadExecutionState`, macOS `IOPMAssertion`,
/// Linux `org.freedesktop.ScreenSaver`).
pub trait SleepInhibitPort: Send + Sync {
    /// Sets whether to prevent the host from sleeping and blanking the screen, with a readable
    /// reason the OS can display.
    fn set_inhibited(&self, inhibited: bool, reason: &str) -> Result<(), AppError>;

    /// Returns whether sleep prevention is currently active.
    fn is_inhibited(&self) -> bool;
}

/// System clipboard read/write port (implemented by `nndesk-infrastructure` using `arboard`).
#[async_trait::async_trait]
pub trait ClipboardPort: Send + Sync {
    /// Queries the OS clipboard's monotonic change sequence number (Windows
    /// `GetClipboardSequenceNumber` /
    /// macOS `NSPasteboard.changeCount`); `None` means the current platform or test backend does
    /// not support the sequence fast path.
    ///
    /// Design: each concurrent session's polling pump keeps its own `last_polled_seq`, so a
    /// sequence number consumed globally inside the shared single `ClipboardPort`
    /// cannot let the first session to fire starve the clipboard sync of other concurrent sessions.
    fn change_sequence(&self) -> Option<u64> {
        None
    }

    /// Reads the local clipboard's current text or PNG image (only applying shared remote loopback
    /// suppression, without shared local dedup so multiple sessions are not starved),
    /// returning `Ok(None)` when there is no supported content or a remote loopback is detected.
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError>;

    /// Incremental read for single-consumer polling: returns `Ok(None)` directly when the OS
    /// clipboard sequence shows no change;
    /// when multiple concurrent sessions share one instance, combine `change_sequence()` and
    /// `read()` and keep a cursor independently in each session loop.
    async fn poll_changed(&self) -> Result<Option<ClipboardPayload>, AppError> {
        self.read().await
    }

    /// Writes clipboard content synced from the remote into the local clipboard.
    async fn write(&self, payload: &ClipboardPayload) -> Result<(), AppError>;

    /// Writes to the local clipboard under the given write token fence; returns `false` when the
    /// session has retired and the write was abandoned.
    ///
    /// Design: a blocking OS clipboard write cannot be interrupted by async cancellation, so a late
    /// write from a cancelled session must not overwrite the new session's content.
    /// The default implementation has no fence; only the platform layer (`SystemClipboardPort`)
    /// overrides it when it really supports tokens.
    async fn write_fenced(&self, payload: &ClipboardPayload, token: u64) -> Result<bool, AppError> {
        let _ = token;
        self.write(payload).await.map(|()| true)
    }
}

/// LAN magic packet (Wake-on-LAN) send port.
#[async_trait::async_trait]
pub trait WakeOnLanPort: Send + Sync {
    /// Validates the config and sends the 102-byte WoL magic packet to the target broadcast
    /// address.
    async fn send_magic_packet(&self, config: &WakeOnLanConfig) -> Result<(), AppError>;
}
