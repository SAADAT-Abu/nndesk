//! Linux host power control, PulseAudio/PipeWire mute control and **decoupled two-layer sleep
//! inhibition** adapter.
//!
//! Root-cause design points:
//! - **decoupled two-layer sleep inhibition**: the System bus
//!   `org.freedesktop.login1.Manager.Inhibit("idle:sleep")` and
//!   Session bus `org.freedesktop.ScreenSaver` / `org.gnome.SessionManager` /
//!   `org.freedesktop.PowerManagement.Inhibit` run independently without dragging each other down:
//!   one layer failing never blocks the other from taking effect,
//!   and they are also cleaned up independently on release without masking each other;
//! - **a long-lived connection keeps the Session Cookie**: the inhibit cookie of the D-Bus Session
//!   bus `ScreenSaver`/`gnome.SessionManager`
//!   is bound to the caller's unique D-Bus connection name, so a separate background thread keeps
//!   `zbus::Connection::session()` alive,
//!   preventing the screen-off inhibition from failing at once because the connection dropped too
//!   early, and calls `UnInhibit` before disconnecting gracefully on `set_inhibited(false)` or
//!   `Drop`;
//! - **honest capability reporting**: `capabilities()` honestly reports
//!   `supports_privacy_screen = false`,
//!   `supports_lock_input = false`, `supports_ctrl_alt_del = false` and so on, ruling out fake
//!   switches.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use nndesk_application::{
    AppError,
    ports::system::{
        HostPlatformCapabilities, HostPowerControlPort, InstalledAppDescriptor,
        PlatformPermissionPort, RemotePowerAction, SleepInhibitPort,
    },
};

use crate::{
    error::InfraError,
    platform::{
        linux_service::LinuxPermissionChecker,
        win_apps::{MAX_DISCOVERED_APPS, infer_app_icon_key, validate_launch_path},
    },
};

mod audio;

pub use audio::{
    AlsaMuteBaseline, LinuxAudioBackend, LinuxAudioBaseline, parse_amixer_mute_baseline,
    parse_pactl_muted_output, parse_wpctl_inspect_id, parse_wpctl_muted_output,
};

/// Builds the real platform capability declaration of the Linux host (honestly reporting what is
/// currently supported and which permissions are missing).
pub fn linux_host_capabilities(missing_permissions: Vec<String>) -> HostPlatformCapabilities {
    HostPlatformCapabilities {
        supports_privacy_screen: false,
        supports_lock_input: false,
        supports_host_mute: true,
        supports_virtual_display: false,
        supports_ctrl_alt_del: false,
        supports_system_audio: true,
        supports_clipboard: true,
        supports_mic_passthrough: false,
        supports_voice_intercom: false,
        supports_display_mode_switch: false,
        supports_display_scale_switch: false,
        supports_quick_launch: true,
        supports_remote_terminal: true,
        missing_permissions,
    }
}

/// Cleans the readable reason string passed to D-Bus `Inhibit`, providing a clear default for empty
/// strings.
pub fn sanitize_linux_inhibit_reason(reason: &str) -> String {
    let cleaned: String = reason
        .chars()
        .filter(|ch| !ch.is_control())
        .take(128)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "NNDesk remote desktop session active".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Enum of Session bus desktop screen-off inhibition providers (probed and fallen back in priority
/// order).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SessionInhibitProvider {
    /// `org.freedesktop.ScreenSaver` (KDE / XFCE / standard desktop environments).
    FreeDesktopScreenSaver,
    /// `org.gnome.SessionManager` (GNOME / Ubuntu Desktop).
    GnomeSessionManager,
    /// `org.freedesktop.PowerManagement.Inhibit` (MATE / traditional power management services).
    FreeDesktopPowerManagement,
}

/// Snapshot of the current activation state of the decoupled two-layer sleep inhibition, for
/// monitoring and automated tests to verify independently that the two layers do not drag each
/// other down.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DualLayerInhibitStatus {
    pub system_bus_active: bool,
    pub session_bus_active: bool,
    pub session_provider: Option<SessionInhibitProvider>,
}

impl DualLayerInhibitStatus {
    /// As long as either the System bus or Session bus layer is in effect, sleep protection is
    /// considered active.
    pub fn is_any_active(&self) -> bool {
        self.system_bus_active || self.session_bus_active
    }
}

/// Low-level backend abstraction of Linux decoupled two-layer sleep inhibition: production uses the
/// real `zbus` D-Bus implementation, and tests inject a deterministic two-layer stub.
pub trait LinuxSleepInhibitBackend: Send + Sync {
    /// Requests a lock file descriptor on the System bus through
    /// `org.freedesktop.login1.Manager.Inhibit("idle:sleep")`.
    fn acquire_system_inhibit(&self, reason: &str) -> Result<(), InfraError>;

    /// Closes the held System bus `login1` inhibit lock file descriptor.
    fn release_system_inhibit(&self) -> Result<(), InfraError>;

    /// Requests the `ScreenSaver` / `gnome.SessionManager` / `PowerManagement` inhibit cookie on
    /// the Session bus in priority order.
    fn acquire_session_inhibit(&self, reason: &str) -> Result<SessionInhibitProvider, InfraError>;

    /// Releases the held Session bus inhibit cookie and closes the session bus connection
    /// gracefully.
    fn release_session_inhibit(&self) -> Result<(), InfraError>;
}

/// Linux decoupled two-layer sleep inhibition adapter (`SleepInhibitPort` implementation):
/// the System bus and Session bus each request and release independently, and either layer being
/// unavailable does not drag down the other.
pub struct LinuxSleepInhibitor {
    backend: Arc<dyn LinuxSleepInhibitBackend>,
    status: Mutex<DualLayerInhibitStatus>,
}

impl Default for LinuxSleepInhibitor {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxSleepInhibitor {
    /// Builds the default Linux two-layer sleep inhibition adapter (using the real `zbus` backend
    /// on Linux, returning an unsupported error on non-Linux).
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        let backend: Arc<dyn LinuxSleepInhibitBackend> =
            Arc::new(linux_dbus::ZbusDualLayerInhibitBackend::new());
        #[cfg(not(target_os = "linux"))]
        let backend: Arc<dyn LinuxSleepInhibitBackend> = Arc::new(UnsupportedLinuxSleepBackend);
        Self::with_backend(backend)
    }

    /// Injects a custom two-layer backend (for cross-platform offline unit tests verifying
    /// decoupled degradation and Drop cleanup).
    pub fn with_backend(backend: Arc<dyn LinuxSleepInhibitBackend>) -> Self {
        Self {
            backend,
            status: Mutex::new(DualLayerInhibitStatus::default()),
        }
    }

    /// Returns independent activation snapshots of the System bus and Session bus sleep inhibition
    /// layers.
    pub fn layer_status(&self) -> DualLayerInhibitStatus {
        self.status
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl SleepInhibitPort for LinuxSleepInhibitor {
    /// Enables or releases the System bus and Session bus layers independently; enabling succeeds
    /// if either layer succeeds, and only fails when both fail.
    fn set_inhibited(&self, inhibited: bool, reason: &str) -> Result<(), AppError> {
        let mut status = self.status.lock().map_err(|_| {
            AppError::from(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "The Linux sleep-prevention state lock is poisoned".to_owned(),
            })
        })?;

        if inhibited {
            let safe_reason = sanitize_linux_inhibit_reason(reason);
            let mut failures = Vec::new();

            if !status.system_bus_active {
                match self.backend.acquire_system_inhibit(&safe_reason) {
                    Ok(()) => status.system_bus_active = true,
                    Err(err) => failures.push(format!("System bus (login1) failed: {err}")),
                }
            }

            if !status.session_bus_active {
                match self.backend.acquire_session_inhibit(&safe_reason) {
                    Ok(provider) => {
                        status.session_bus_active = true;
                        status.session_provider = Some(provider);
                    }
                    Err(err) => failures.push(format!("Session bus failed: {err}")),
                }
            }

            if status.is_any_active() {
                if !failures.is_empty() {
                    tracing::warn!(
                        system_bus_active = status.system_bus_active,
                        session_bus_active = status.session_bus_active,
                        detail = %failures.join("；"),
                        "Linux 双层防休眠已部分生效，单层不可用未影响另一层运行"
                    );
                }
                return Ok(());
            }

            return Err(AppError::from(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: format!(
                    "Neither the Linux system nor session sleep prevention layer is available: {}",
                    failures.join("; ")
                ),
            }));
        }

        // Release phase: the two layers are released strictly independently, and one layer failing
        // never blocks releasing the other.
        let mut failures = Vec::new();
        if status.system_bus_active {
            match self.backend.release_system_inhibit() {
                Ok(()) => status.system_bus_active = false,
                Err(err) => failures.push(format!("Failed to release System bus (login1): {err}")),
            }
        }
        if status.session_bus_active {
            match self.backend.release_session_inhibit() {
                Ok(()) => {
                    status.session_bus_active = false;
                    status.session_provider = None;
                }
                Err(err) => failures.push(format!("Failed to release Session bus: {err}")),
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::from(InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: failures.join("; "),
            }))
        }
    }

    /// Returns whether at least one sleep inhibition layer is currently active.
    fn is_inhibited(&self) -> bool {
        self.status
            .lock()
            .map(|guard| guard.is_any_active())
            .unwrap_or(false)
    }
}

impl Drop for LinuxSleepInhibitor {
    /// Releases every active System/Session sleep lock automatically on destruction, avoiding
    /// leaked file descriptors or D-Bus cookies.
    fn drop(&mut self) {
        let _ = self.set_inhibited(false, "drop");
    }
}

/// Default sleep inhibition placeholder backend for non-Linux platforms, returning an unsupported
/// error explicitly.
#[cfg(not(target_os = "linux"))]
struct UnsupportedLinuxSleepBackend;

#[cfg(not(target_os = "linux"))]
impl LinuxSleepInhibitBackend for UnsupportedLinuxSleepBackend {
    fn acquire_system_inhibit(&self, _reason: &str) -> Result<(), InfraError> {
        Err(InfraError::Unsupported {
            feature: "linux_sleep_inhibit",
            reason: "This is not Linux, so login1 System bus sleep prevention is not supported"
                .to_owned(),
        })
    }

    fn release_system_inhibit(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn acquire_session_inhibit(&self, _reason: &str) -> Result<SessionInhibitProvider, InfraError> {
        Err(InfraError::Unsupported {
            feature: "linux_sleep_inhibit",
            reason:
                "This is not Linux, so D-Bus Session bus screen-off prevention is not supported"
                    .to_owned(),
        })
    }

    fn release_session_inhibit(&self) -> Result<(), InfraError> {
        Ok(())
    }
}

/// Linux host power and speaker mute control adapter (`login1` D-Bus + PipeWire/PulseAudio).
#[derive(Default)]
pub struct LinuxPowerControl {
    permission_checker: LinuxPermissionChecker,
    audio_controller: audio::AudioMuteController,
}

impl LinuxPowerControl {
    /// Builds the default Linux power and audio control adapter.
    pub fn new() -> Self {
        Self::default()
    }
}

impl HostPowerControlPort for LinuxPowerControl {
    /// Honestly reports the Linux host's supported capabilities and the live list of missing
    /// Portal/session permissions.
    fn capabilities(&self) -> HostPlatformCapabilities {
        let perms = self.permission_checker.check_permissions();
        linux_host_capabilities(perms.missing_permissions)
    }

    /// Locks the screen, logs out, reboots and shuts down through `org.freedesktop.login1`;
    /// `SendCtrlAltDel` honestly returns unsupported.
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError> {
        if matches!(action, RemotePowerAction::SendCtrlAltDel) {
            return Err(AppError::from(InfraError::Unsupported {
                feature: "send_ctrl_alt_del",
                reason: "Linux does not support the Windows Ctrl+Alt+Del secure attention sequence"
                    .to_owned(),
            }));
        }
        #[cfg(target_os = "linux")]
        {
            match action {
                RemotePowerAction::LockScreen => linux_dbus::lock_session(),
                RemotePowerAction::SignOut => linux_dbus::terminate_session(),
                RemotePowerAction::Restart => linux_dbus::reboot_system(),
                RemotePowerAction::Shutdown => linux_dbus::power_off_system(),
                RemotePowerAction::SendCtrlAltDel => unreachable!(),
            }
            .map_err(AppError::from)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "linux_power_action",
                reason: format!(
                    "This is not Linux, so the Linux power action {action:?} cannot run"
                ),
            }))
        }
    }

    /// Linux desktop environments have no unified safe controlled privacy black screen interface,
    /// so it honestly refuses.
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "privacy_screen",
            reason: "Linux does not support host privacy black-screen protection yet".to_owned(),
        }))
    }

    /// Linux has no system-level physical input lock interface common to X11/Wayland, so it
    /// honestly refuses.
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Err(AppError::from(InfraError::Unsupported {
            feature: "lock_remote_input",
            reason:
                "Linux does not support system-level physical keyboard and mouse input locking yet"
                    .to_owned(),
        }))
    }

    /// Toggles default output mute through PipeWire/PulseAudio/ALSA.
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.audio_controller.set_muted(muted)
    }

    /// On disconnect, restores the exact original mute state from the saved backend and sink
    /// identifier.
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.audio_controller.restore()
    }

    /// Explicitly gives up the saved Linux audio baseline, so Drop does not reverse a mute the user
    /// deliberately kept.
    fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        self.audio_controller.discard()
    }

    /// Enumerates common `.desktop` desktop apps in `/usr/share/applications` and
    /// `~/.local/share/applications`.
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        let mut roots = vec![PathBuf::from("/usr/share/applications")];
        if let Some(home) = dirs::home_dir() {
            roots.push(home.join(".local").join("share").join("applications"));
        }
        let mut seen = HashSet::new();
        let mut apps = Vec::new();
        for root in roots {
            let Ok(entries) = fs::read_dir(root) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let is_desktop = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("desktop"));
                if !is_desktop {
                    continue;
                }
                let Ok(content) = fs::read_to_string(&path) else {
                    continue;
                };
                if let Some((name, exec_path)) = parse_linux_desktop_entry(&content)
                    && seen.insert(name.to_ascii_lowercase())
                {
                    let icon_key = infer_app_icon_key(&name, &exec_path);
                    apps.push(InstalledAppDescriptor {
                        name,
                        executable_path: exec_path,
                        icon_key,
                    });
                }
            }
        }
        apps.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });
        apps.truncate(MAX_DISCOVERED_APPS);
        Ok(apps)
    }

    /// Launches the given executable non-blockingly in the Linux desktop session.
    fn launch_remote_app(
        &self,
        name: &str,
        executable_path: &str,
        args: &[String],
    ) -> Result<(), AppError> {
        let trimmed = validate_launch_path(executable_path).map_err(AppError::from)?;
        #[cfg(target_os = "linux")]
        {
            std::process::Command::new(trimmed)
                .args(args)
                .spawn()
                .map(|_| ())
                .map_err(|err| {
                    AppError::from(InfraError::SystemControl {
                        action: "launch_remote_app",
                        reason: format!("Linux failed to launch app {name} ({trimmed}): {err}"),
                    })
                })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (name, trimmed, args);
            Err(AppError::from(InfraError::Unsupported {
                feature: "quick_launch",
                reason: "This is not Linux, so Linux desktop apps cannot be launched".to_owned(),
            }))
        }
    }
}

/// Extracts the readable name and first executable command path from the `[Desktop Entry]` section
/// of an XDG `.desktop` file, skipping hidden entries automatically.
fn parse_linux_desktop_entry(content: &str) -> Option<(String, String)> {
    let mut in_main_section = false;
    let mut name: Option<String> = None;
    let mut exec_raw: Option<String> = None;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_main_section = line == "[Desktop Entry]";
            continue;
        }
        if !in_main_section {
            continue;
        }
        if let Some(val) = line.strip_prefix("NoDisplay=")
            && val.trim().eq_ignore_ascii_case("true")
        {
            return None;
        }
        if let Some(val) = line.strip_prefix("Hidden=")
            && val.trim().eq_ignore_ascii_case("true")
        {
            return None;
        }
        if name.is_none()
            && let Some(val) = line.strip_prefix("Name=")
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                name = Some(trimmed.to_owned());
            }
        }
        if exec_raw.is_none()
            && let Some(val) = line.strip_prefix("Exec=")
        {
            let cleaned = val
                .split_whitespace()
                .find(|token| !token.starts_with('%'))
                .map(|token| token.trim_matches('"'));
            if let Some(cmd) = cleaned
                && !cmd.is_empty()
            {
                exec_raw = Some(cmd.to_owned());
            }
        }
    }
    Some((name?, exec_raw?))
}

#[cfg(target_os = "linux")]
mod linux_dbus {
    use std::{
        future::Future,
        os::fd::OwnedFd,
        process::Command,
        sync::{Mutex, mpsc},
        thread::{self, JoinHandle},
    };

    use zbus::{Connection, zvariant::OwnedObjectPath};

    use super::{LinuxSleepInhibitBackend, SessionInhibitProvider};
    use crate::error::InfraError;

    /// Handle of the long-lived Session bus inhibition thread: keeps `zbus::Connection::session()`
    /// alive and sends `UnInhibit` on release.
    struct SessionInhibitWorker {
        stop_tx: Option<mpsc::Sender<()>>,
        join: Option<JoinHandle<Result<(), InfraError>>>,
    }

    impl SessionInhibitWorker {
        /// Tells the background Session bus inhibition thread to call `UnInhibit` and exit
        /// gracefully.
        fn stop(&mut self) -> Result<(), InfraError> {
            if let Some(tx) = self.stop_tx.take() {
                let _ = tx.send(());
            }
            if let Some(join) = self.join.take() {
                return join.join().map_err(|_| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: "The Session bus screen-off prevention worker thread panicked"
                        .to_owned(),
                })?;
            }
            Ok(())
        }
    }

    /// Decoupled two-layer Linux sleep inhibition backend based on real `zbus`.
    pub(super) struct ZbusDualLayerInhibitBackend {
        system_fd: Mutex<Option<OwnedFd>>,
        session_worker: Mutex<Option<SessionInhibitWorker>>,
    }

    impl ZbusDualLayerInhibitBackend {
        pub(super) fn new() -> Self {
            Self {
                system_fd: Mutex::new(None),
                session_worker: Mutex::new(None),
            }
        }
    }

    impl LinuxSleepInhibitBackend for ZbusDualLayerInhibitBackend {
        /// Gets and holds the inhibit FD through the System bus
        /// `org.freedesktop.login1.Manager.Inhibit("idle:sleep", ...)`.
        fn acquire_system_inhibit(&self, reason: &str) -> Result<(), InfraError> {
            let reason_owned = reason.to_owned();
            let fd = run_dbus_blocking("linux_sleep_inhibit", async move {
                let conn = Connection::system()
                    .await
                    .map_err(|err| InfraError::SystemControl {
                        action: "linux_sleep_inhibit",
                        reason: format!("Failed to connect to the D-Bus System bus: {err}"),
                    })?;
                let reply = conn
                    .call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1",
                        Some("org.freedesktop.login1.Manager"),
                        "Inhibit",
                        &("idle:sleep", "NNDesk", reason_owned.as_str(), "block"),
                    )
                    .await
                    .map_err(|err| InfraError::SystemControl {
                        action: "linux_sleep_inhibit",
                        reason: format!("Calling login1.Manager.Inhibit failed: {err}"),
                    })?;
                let zfd: zbus::zvariant::OwnedFd =
                    reply
                        .body()
                        .deserialize()
                        .map_err(|err| InfraError::SystemControl {
                            action: "linux_sleep_inhibit",
                            reason: format!(
                                "Failed to parse the FD returned by login1.Manager.Inhibit: {err}"
                            ),
                        })?;
                Ok(OwnedFd::from(zfd))
            })?;

            let mut guard = self
                .system_fd
                .lock()
                .map_err(|_| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: "The System bus FD lock is poisoned".to_owned(),
                })?;
            *guard = Some(fd);
            Ok(())
        }

        /// Releases the held `login1` inhibit FD (dropping the `OwnedFd` closes the descriptor with
        /// the kernel immediately and lifts the inhibition).
        fn release_system_inhibit(&self) -> Result<(), InfraError> {
            let mut guard = self
                .system_fd
                .lock()
                .map_err(|_| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: "The System bus FD lock is poisoned".to_owned(),
                })?;
            let _ = guard.take();
            Ok(())
        }

        /// Starts a separate lightweight background thread keeping `zbus::Connection::session()`
        /// alive, requesting the desktop screen-off cookie in priority order.
        fn acquire_session_inhibit(
            &self,
            reason: &str,
        ) -> Result<SessionInhibitProvider, InfraError> {
            let reason_owned = reason.to_owned();
            let (ready_tx, ready_rx) =
                mpsc::channel::<Result<SessionInhibitProvider, InfraError>>();
            let (stop_tx, stop_rx) = mpsc::channel::<()>();

            let join = thread::Builder::new()
                .name("nndesk-dbus-session-inhibit".to_owned())
                .spawn(move || -> Result<(), InfraError> {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|err| InfraError::SystemControl {
                            action: "linux_sleep_inhibit",
                            reason: format!(
                                "Failed to create the D-Bus Session bus runtime: {err}"
                            ),
                        })?;

                    let acquired = rt.block_on(acquire_session_cookie(&reason_owned));
                    let (conn, provider, cookie) = match acquired {
                        Ok(tuple) => {
                            let _ = ready_tx.send(Ok(tuple.1));
                            tuple
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                            return Ok(());
                        }
                    };

                    // Blocks waiting for the release signal; meanwhile `conn` stays open so D-Bus
                    // does not revoke the inhibit cookie automatically.
                    let _ = stop_rx.recv();
                    rt.block_on(release_session_cookie(&conn, provider, cookie))
                })
                .map_err(|err| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: format!(
                        "Failed to start the Session bus screen-off prevention thread: {err}"
                    ),
                })?;

            let provider = ready_rx.recv().map_err(|_| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: "The Session bus screen-off prevention thread exited abnormally before initialization".to_owned(),
            })??;

            let mut guard = self
                .session_worker
                .lock()
                .map_err(|_| InfraError::SystemControl {
                    action: "linux_sleep_inhibit",
                    reason: "The Session bus worker thread lock is poisoned".to_owned(),
                })?;
            *guard = Some(SessionInhibitWorker {
                stop_tx: Some(stop_tx),
                join: Some(join),
            });
            Ok(provider)
        }

        /// Tells the background thread to run `UnInhibit` and reaps the thread.
        fn release_session_inhibit(&self) -> Result<(), InfraError> {
            let mut worker = {
                let mut guard =
                    self.session_worker
                        .lock()
                        .map_err(|_| InfraError::SystemControl {
                            action: "linux_sleep_inhibit",
                            reason: "The Session bus worker thread lock is poisoned".to_owned(),
                        })?;
                guard.take()
            };
            if let Some(ref mut active) = worker {
                active.stop()?;
            }
            Ok(())
        }
    }

    /// Tries `ScreenSaver`, `gnome.SessionManager` and `PowerManagement.Inhibit` in turn to get the
    /// desktop inhibit cookie.
    async fn acquire_session_cookie(
        reason: &str,
    ) -> Result<(Connection, SessionInhibitProvider, u32), InfraError> {
        let conn = Connection::session()
            .await
            .map_err(|err| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: format!("Failed to connect to the D-Bus Session bus: {err}"),
            })?;

        let mut errors = Vec::new();

        // 1. org.freedesktop.ScreenSaver
        match conn
            .call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "Inhibit",
                &("NNDesk", reason),
            )
            .await
        {
            Ok(reply) => {
                if let Ok(cookie) = reply.body().deserialize::<u32>() {
                    return Ok((conn, SessionInhibitProvider::FreeDesktopScreenSaver, cookie));
                }
            }
            Err(err) => errors.push(format!("ScreenSaver: {err}")),
        }

        // 2. org.gnome.SessionManager (flags = 4 suspend | 8 idle = 12)
        match conn
            .call_method(
                Some("org.gnome.SessionManager"),
                "/org/gnome/SessionManager",
                Some("org.gnome.SessionManager"),
                "Inhibit",
                &("com.kongweiguang.nndesk", 0u32, reason, 12u32),
            )
            .await
        {
            Ok(reply) => {
                if let Ok(cookie) = reply.body().deserialize::<u32>() {
                    return Ok((conn, SessionInhibitProvider::GnomeSessionManager, cookie));
                }
            }
            Err(err) => errors.push(format!("gnome.SessionManager: {err}")),
        }

        // 3. org.freedesktop.PowerManagement.Inhibit
        match conn
            .call_method(
                Some("org.freedesktop.PowerManagement.Inhibit"),
                "/org/freedesktop/PowerManagement/Inhibit",
                Some("org.freedesktop.PowerManagement.Inhibit"),
                "Inhibit",
                &("NNDesk", reason),
            )
            .await
        {
            Ok(reply) => {
                if let Ok(cookie) = reply.body().deserialize::<u32>() {
                    return Ok((
                        conn,
                        SessionInhibitProvider::FreeDesktopPowerManagement,
                        cookie,
                    ));
                }
            }
            Err(err) => errors.push(format!("PowerManagement: {err}")),
        }

        Err(InfraError::SystemControl {
            action: "linux_sleep_inhibit",
            reason: format!(
                "None of the Session bus screen-off prevention interfaces are available ({})",
                errors.join("; ")
            ),
        })
    }

    /// Calls the paired `UnInhibit`/`Uninhibit` on the matching Session bus provider to release the
    /// inhibit cookie.
    async fn release_session_cookie(
        conn: &Connection,
        provider: SessionInhibitProvider,
        cookie: u32,
    ) -> Result<(), InfraError> {
        let (dest, path, iface, method) = match provider {
            SessionInhibitProvider::FreeDesktopScreenSaver => (
                "org.freedesktop.ScreenSaver",
                "/org/freedesktop/ScreenSaver",
                "org.freedesktop.ScreenSaver",
                "UnInhibit",
            ),
            SessionInhibitProvider::GnomeSessionManager => (
                "org.gnome.SessionManager",
                "/org/gnome/SessionManager",
                "org.gnome.SessionManager",
                "Uninhibit",
            ),
            SessionInhibitProvider::FreeDesktopPowerManagement => (
                "org.freedesktop.PowerManagement.Inhibit",
                "/org/freedesktop/PowerManagement/Inhibit",
                "org.freedesktop.PowerManagement.Inhibit",
                "UnInhibit",
            ),
        };
        conn.call_method(Some(dest), path, Some(iface), method, &(cookie,))
            .await
            .map(|_| ())
            .map_err(|err| InfraError::SystemControl {
                action: "linux_sleep_inhibit",
                reason: format!("Calling {iface}.{method}({cookie}) failed: {err}"),
            })
    }

    /// Locks the current user's desktop session: prefers `org.freedesktop.login1.Session.Lock`,
    /// falling back to `loginctl lock-session` on failure.
    pub(super) fn lock_session() -> Result<(), InfraError> {
        call_login1_current_session_method("lock_screen", "Lock")
            .or_else(|_| run_command_checked("lock_screen", "loginctl", &["lock-session"]))
    }

    /// Logs out the current user's desktop session: prefers
    /// `org.freedesktop.login1.Session.Terminate`, falling back to `loginctl terminate-session` on
    /// failure.
    pub(super) fn terminate_session() -> Result<(), InfraError> {
        call_login1_current_session_method("sign_out", "Terminate").or_else(|_| {
            let session_id = std::env::var("XDG_SESSION_ID").unwrap_or_default();
            if session_id.trim().is_empty() {
                Err(InfraError::SystemControl {
                    action: "sign_out",
                    reason: "Cannot locate the current Linux session ID (XDG_SESSION_ID is empty and login1 resolution failed)"
                        .to_owned(),
                })
            } else {
                run_command_checked(
                    "sign_out",
                    "loginctl",
                    &["terminate-session", session_id.trim()],
                )
            }
        })
    }

    /// Reboots the host through `org.freedesktop.login1.Manager.Reboot(false)`.
    pub(super) fn reboot_system() -> Result<(), InfraError> {
        run_dbus_blocking("restart", async {
            let conn = Connection::system()
                .await
                .map_err(|err| InfraError::SystemControl {
                    action: "restart",
                    reason: format!("Failed to connect to the D-Bus System bus: {err}"),
                })?;
            conn.call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Reboot",
                &(false,),
            )
            .await
            .map(|_| ())
            .map_err(|err| InfraError::SystemControl {
                action: "restart",
                reason: format!("Calling login1.Manager.Reboot failed: {err}"),
            })
        })
    }

    /// Shuts down the host through `org.freedesktop.login1.Manager.PowerOff(false)`.
    pub(super) fn power_off_system() -> Result<(), InfraError> {
        run_dbus_blocking("shutdown", async {
            let conn = Connection::system()
                .await
                .map_err(|err| InfraError::SystemControl {
                    action: "shutdown",
                    reason: format!("Failed to connect to the D-Bus System bus: {err}"),
                })?;
            conn.call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "PowerOff",
                &(false,),
            )
            .await
            .map(|_| ())
            .map_err(|err| InfraError::SystemControl {
                action: "shutdown",
                reason: format!("Calling login1.Manager.PowerOff failed: {err}"),
            })
        })
    }

    /// Locates the current session object path on `org.freedesktop.login1` and calls the given
    /// session method (`Lock` / `Terminate`).
    fn call_login1_current_session_method(
        action: &'static str,
        method: &'static str,
    ) -> Result<(), InfraError> {
        let session_id = std::env::var("XDG_SESSION_ID")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let pid = std::process::id();

        run_dbus_blocking(action, async move {
            let conn = Connection::system()
                .await
                .map_err(|err| InfraError::SystemControl {
                    action,
                    reason: format!("Failed to connect to the D-Bus System bus: {err}"),
                })?;

            let session_path: OwnedObjectPath = if let Some(ref sid) = session_id {
                let reply = conn
                    .call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1",
                        Some("org.freedesktop.login1.Manager"),
                        "GetSession",
                        &(sid.as_str(),),
                    )
                    .await
                    .map_err(|err| InfraError::SystemControl {
                        action,
                        reason: format!("login1.GetSession({sid}) failed: {err}"),
                    })?;
                reply
                    .body()
                    .deserialize()
                    .map_err(|err| InfraError::SystemControl {
                        action,
                        reason: format!("Failed to parse the login1 session path: {err}"),
                    })?
            } else {
                let reply = conn
                    .call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1",
                        Some("org.freedesktop.login1.Manager"),
                        "GetSessionByPID",
                        &(pid,),
                    )
                    .await
                    .map_err(|err| InfraError::SystemControl {
                        action,
                        reason: format!("login1.GetSessionByPID({pid}) failed: {err}"),
                    })?;
                reply
                    .body()
                    .deserialize()
                    .map_err(|err| InfraError::SystemControl {
                        action,
                        reason: format!("Failed to parse the login1 session path: {err}"),
                    })?
            };

            conn.call_method(
                Some("org.freedesktop.login1"),
                session_path.as_str(),
                Some("org.freedesktop.login1.Session"),
                method,
                &(),
            )
            .await
            .map(|_| ())
            .map_err(|err| InfraError::SystemControl {
                action,
                reason: format!("Calling login1.Session.{method} failed: {err}"),
            })
        })
    }

    /// Runs short D-Bus async calls on a separate single-thread Tokio runtime, avoiding a panic
    /// from calling `block_on` directly inside an existing outer Tokio runtime thread.
    fn run_dbus_blocking<F, T>(action: &'static str, future: F) -> Result<T, InfraError>
    where
        F: Future<Output = Result<T, InfraError>> + Send + 'static,
        T: Send + 'static,
    {
        let join = thread::Builder::new()
            .name("nndesk-dbus-call".to_owned())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| InfraError::SystemControl {
                        action,
                        reason: format!(
                            "Failed to create the temporary Tokio D-Bus runtime: {err}"
                        ),
                    })?;
                rt.block_on(future)
            })
            .map_err(|err| InfraError::SystemControl {
                action,
                reason: format!("Failed to start the D-Bus worker thread: {err}"),
            })?;

        join.join().map_err(|_| InfraError::SystemControl {
            action,
            reason: "The D-Bus worker thread panicked".to_owned(),
        })?
    }

    /// Runs an external system command and checks the exit code.
    pub(super) fn run_command_checked(
        action: &'static str,
        program: &str,
        args: &[&str],
    ) -> Result<(), InfraError> {
        let output =
            Command::new(program)
                .args(args)
                .output()
                .map_err(|err| InfraError::SystemControl {
                    action,
                    reason: format!("Running {program} failed: {err}"),
                })?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(InfraError::SystemControl {
                action,
                reason: format!(
                    "{program} returned a non-zero exit code ({}): {}",
                    output.status,
                    stderr.trim()
                ),
            })
        }
    }
}
