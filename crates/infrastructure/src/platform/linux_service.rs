//! Linux start at login (XDG Autostart `.desktop`), `systemd --user` unit generation and
//! environment import diagnostics,
//! and the X11/Wayland Portal permission state probe.
//!
//! Design trade-offs:
//! - XDG `.desktop` rendering and argument escaping, `systemd --user` unit rendering, graphics
//!   environment variable import diagnostics and the X11/Wayland
//!   permission decision rules are all extracted into pure functions without `cfg` gates, unit
//!   testable 100% offline locally on Windows;
//! - in Linux desktop environments `systemd --user` services often lack
//!   `WAYLAND_DISPLAY`/`DISPLAY`/`DBUS_SESSION_BUS_ADDRESS`,
//!   making capture or the Portal fail, so explicit environment variable diagnostics and
//!   `systemctl --user import-environment` guidance commands are provided.
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_application::{
    AppError,
    ports::system::{
        AutoStartPort, PermissionStatus, PlatformPermissionPort, PlatformPermissionState,
    },
};

use crate::{error::InfraError, storage::atomic::atomic_write_file};

/// XDG Autostart desktop entry file name (written to `~/.config/autostart/nndesk.desktop`).
pub const LINUX_AUTOSTART_DESKTOP_FILENAME: &str = "nndesk.desktop";

/// File name of the `systemd --user` host user service unit.
pub const LINUX_SYSTEMD_UNIT_FILENAME: &str = "nndesk-host.service";

/// Recommended user-level systemd graphics environment variable import command.
pub const LINUX_SYSTEMD_IMPORT_ENV_COMMAND: &str = "systemctl --user import-environment WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS XDG_CURRENT_DESKTOP XDG_SESSION_TYPE";

/// Computes the XDG Autostart `.desktop` file path: follows a non-empty `XDG_CONFIG_HOME` first,
/// otherwise falls back to `~/.config/autostart/nndesk.desktop`.
pub fn xdg_autostart_desktop_path(xdg_config_home: Option<&Path>, home_dir: &Path) -> PathBuf {
    resolve_xdg_config_root(xdg_config_home, home_dir)
        .join("autostart")
        .join(LINUX_AUTOSTART_DESKTOP_FILENAME)
}

/// Computes the `systemd --user` service unit file path
/// (`~/.config/systemd/user/nndesk-host.service`).
pub fn systemd_user_unit_path(xdg_config_home: Option<&Path>, home_dir: &Path) -> PathBuf {
    resolve_xdg_config_root(xdg_config_home, home_dir)
        .join("systemd")
        .join("user")
        .join(LINUX_SYSTEMD_UNIT_FILENAME)
}

/// Resolves the user config root directory per the XDG Base Directory specification.
fn resolve_xdg_config_root(xdg_config_home: Option<&Path>, home_dir: &Path) -> PathBuf {
    match xdg_config_home {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => home_dir.join(".config"),
    }
}

/// Escapes a single `Exec=` argument per the FreeDesktop Desktop Entry specification, preventing
/// injection of spaces, `%` field codes and shell special characters.
pub fn escape_desktop_exec_arg(arg: &str) -> String {
    let pct_escaped = arg.replace('%', "%%");
    let needs_quoting = pct_escaped.is_empty()
        || pct_escaped.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '\''
                        | '`'
                        | '\\'
                        | '$'
                        | '>'
                        | '<'
                        | '~'
                        | '|'
                        | '&'
                        | ';'
                        | '*'
                        | '?'
                        | '#'
                        | '('
                        | ')'
                )
        });
    if !needs_quoting {
        return pct_escaped;
    }

    let mut quoted = String::with_capacity(pct_escaped.len() + 2);
    quoted.push('"');
    for ch in pct_escaped.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

/// Generates standard XDG Autostart `.desktop` file content.
pub fn render_xdg_autostart_desktop(
    executable_path: &Path,
    args: &[String],
) -> Result<String, InfraError> {
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input(
            "executable_path",
            "The executable path contains non-UTF-8 characters",
        )
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "The executable path cannot be empty",
        ));
    }

    let mut exec_parts = Vec::with_capacity(1 + args.len());
    exec_parts.push(escape_desktop_exec_arg(exe_str));
    for arg in args {
        exec_parts.push(escape_desktop_exec_arg(arg));
    }

    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=NNDesk\n\
         GenericName=Remote Desktop\n\
         Comment=NNDesk cross-platform remote desktop\n\
         Exec={exec}\n\
         Terminal=false\n\
         StartupNotify=false\n\
         Categories=Network;RemoteAccess;\n\
         X-GNOME-Autostart-enabled=true\n",
        exec = exec_parts.join(" ")
    ))
}

/// Escapes a single command line argument per the systemd `ExecStart=` quoting rules.
pub fn escape_systemd_exec_arg(arg: &str) -> String {
    let needs_quoting = arg.is_empty()
        || arg
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\' | '%'));
    if !needs_quoting {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// Generates the `systemd --user` host service unit file, explicitly declaring the graphical
/// session dependency and the `PassEnvironment` list.
pub fn render_systemd_user_unit(
    executable_path: &Path,
    args: &[String],
    config_root: Option<&Path>,
) -> Result<String, InfraError> {
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input(
            "executable_path",
            "The executable path contains non-UTF-8 characters",
        )
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "The executable path cannot be empty",
        ));
    }

    let mut exec_parts = Vec::with_capacity(1 + args.len() + 2);
    exec_parts.push(escape_systemd_exec_arg(exe_str));
    for arg in args {
        exec_parts.push(escape_systemd_exec_arg(arg));
    }
    if let Some(root) = config_root {
        let root_str = root.to_str().ok_or_else(|| {
            InfraError::invalid_input(
                "config_root",
                "The config root directory path contains non-UTF-8 characters",
            )
        })?;
        if root_str.trim().is_empty() {
            return Err(InfraError::invalid_input(
                "config_root",
                "The config root directory path cannot be empty",
            ));
        }
        exec_parts.push("--config-root".to_owned());
        exec_parts.push(escape_systemd_exec_arg(root_str));
    }

    Ok(format!(
        "[Unit]\n\
         Description=NNDesk Remote Desktop Host\n\
         After=graphical-session.target network-online.target\n\
         PartOf=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         PassEnvironment=WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS XDG_CURRENT_DESKTOP XDG_SESSION_TYPE\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n",
        exec_start = exec_parts.join(" ")
    ))
}

/// Linux graphical session type classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LinuxDisplaySessionKind {
    Wayland,
    X11,
    Headless,
}

/// Snapshot of Linux graphics and D-Bus session environment variables, for pure function
/// diagnostics and deterministic unit tests.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxDisplayEnvSnapshot {
    pub wayland_display: Option<String>,
    pub display: Option<String>,
    pub dbus_session_bus_address: Option<String>,
    pub xdg_session_type: Option<String>,
    pub xdg_runtime_dir: Option<String>,
}

impl LinuxDisplayEnvSnapshot {
    /// Collects the snapshot from the current process environment variables (automatically ignoring
    /// empty or whitespace-only values).
    pub fn from_current_env() -> Self {
        Self {
            wayland_display: read_non_empty_env("WAYLAND_DISPLAY"),
            display: read_non_empty_env("DISPLAY"),
            dbus_session_bus_address: read_non_empty_env("DBUS_SESSION_BUS_ADDRESS"),
            xdg_session_type: read_non_empty_env("XDG_SESSION_TYPE"),
            xdg_runtime_dir: read_non_empty_env("XDG_RUNTIME_DIR"),
        }
    }

    /// Decides the current graphical session type from `WAYLAND_DISPLAY`, `DISPLAY` and
    /// `XDG_SESSION_TYPE`.
    pub fn session_kind(&self) -> LinuxDisplaySessionKind {
        let xdg_is_wayland = self
            .xdg_session_type
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("wayland"));
        let xdg_is_x11 = self
            .xdg_session_type
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("x11"));

        if self.wayland_display.is_some() || xdg_is_wayland {
            LinuxDisplaySessionKind::Wayland
        } else if self.display.is_some() || xdg_is_x11 {
            LinuxDisplaySessionKind::X11
        } else {
            LinuxDisplaySessionKind::Headless
        }
    }
}

/// Reads a non-empty environment variable with leading and trailing whitespace removed.
fn read_non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
}

/// Diagnostic result of the `systemd --user` graphical session environment variable import.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinuxDisplayEnvDiagnostic {
    pub session_kind: LinuxDisplaySessionKind,
    pub has_graphical_display: bool,
    pub has_dbus_session: bool,
    pub missing_env_vars: Vec<String>,
    pub import_environment_command: String,
    pub summary: String,
}

impl LinuxDisplayEnvDiagnostic {
    /// Returns whether the current environment already has the minimum variable set
    /// `systemd --user` needs to launch the graphical remote control service.
    pub fn is_systemd_user_ready(&self) -> bool {
        self.has_graphical_display && self.has_dbus_session && self.missing_env_vars.is_empty()
    }
}

/// Diagnoses whether `WAYLAND_DISPLAY` / `DISPLAY` / `DBUS_SESSION_BUS_ADDRESS` are all present,
/// giving actionable `systemd --user` import guidance.
pub fn diagnose_linux_systemd_user_env(
    snapshot: &LinuxDisplayEnvSnapshot,
) -> LinuxDisplayEnvDiagnostic {
    let session_kind = snapshot.session_kind();
    let has_dbus_session = snapshot.dbus_session_bus_address.is_some();
    let mut missing = Vec::new();

    let has_graphical_display = match session_kind {
        LinuxDisplaySessionKind::Wayland => {
            if snapshot.wayland_display.is_none() {
                missing.push("WAYLAND_DISPLAY".to_owned());
                false
            } else {
                true
            }
        }
        LinuxDisplaySessionKind::X11 => {
            if snapshot.display.is_none() {
                missing.push("DISPLAY".to_owned());
                false
            } else {
                true
            }
        }
        LinuxDisplaySessionKind::Headless => {
            missing.push("WAYLAND_DISPLAY/DISPLAY".to_owned());
            false
        }
    };

    if !has_dbus_session {
        missing.push("DBUS_SESSION_BUS_ADDRESS".to_owned());
    }

    let summary = if missing.is_empty() {
        format!(
            "The Linux graphical session environment variables are ready ({session_kind:?}); the systemd --user service can run directly."
        )
    } else {
        format!(
            "Missing graphical/session environment variables: {}. Run `{LINUX_SYSTEMD_IMPORT_ENV_COMMAND}` in the desktop session, then restart the service.",
            missing.join(", ")
        )
    };

    LinuxDisplayEnvDiagnostic {
        session_kind,
        has_graphical_display,
        has_dbus_session,
        missing_env_vars: missing,
        import_environment_command: LINUX_SYSTEMD_IMPORT_ENV_COMMAND.to_owned(),
        summary,
    }
}

/// Linux X11/Wayland Portal permission probe snapshot (a pure data structure supporting
/// deterministic cross-platform unit tests).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxPermissionProbeSnapshot {
    pub env: LinuxDisplayEnvSnapshot,
    pub portal_screencast_available: bool,
    pub portal_remote_desktop_available: bool,
    pub uinput_accessible: bool,
    pub pipewire_or_pulse_available: bool,
}

/// Evaluates the host permission state and readable fix suggestions from the Linux session type and
/// the Portal/uinput probe snapshot.
pub fn evaluate_linux_permissions(
    snapshot: &LinuxPermissionProbeSnapshot,
) -> PlatformPermissionState {
    let env_diag = diagnose_linux_systemd_user_env(&snapshot.env);
    let audio_status = if snapshot.pipewire_or_pulse_available {
        PermissionStatus::Granted
    } else {
        PermissionStatus::NotDetermined
    };

    match env_diag.session_kind {
        LinuxDisplaySessionKind::Headless => PlatformPermissionState {
            screen_capture: PermissionStatus::Denied,
            input_injection: PermissionStatus::Denied,
            audio_capture: audio_status,
            missing_permissions: vec!["linux_display_session".to_owned()],
            guidance: Some(env_diag.summary),
        },
        LinuxDisplaySessionKind::X11 => {
            if !env_diag.has_graphical_display {
                return PlatformPermissionState {
                    screen_capture: PermissionStatus::Denied,
                    input_injection: PermissionStatus::Denied,
                    audio_capture: audio_status,
                    missing_permissions: vec!["x11_display".to_owned()],
                    guidance: Some(env_diag.summary),
                };
            }
            PlatformPermissionState {
                screen_capture: PermissionStatus::Granted,
                input_injection: PermissionStatus::Granted,
                audio_capture: audio_status,
                missing_permissions: Vec::new(),
                guidance: None,
            }
        }
        LinuxDisplaySessionKind::Wayland => {
            let mut missing = Vec::new();
            let mut hints = Vec::new();

            if !env_diag.has_dbus_session {
                missing.push("dbus_session_bus".to_owned());
                hints.push(format!(
                    "DBUS_SESSION_BUS_ADDRESS was not detected. Run `{LINUX_SYSTEMD_IMPORT_ENV_COMMAND}` first"
                ));
            }

            let screen_capture = if env_diag.has_dbus_session
                && snapshot.portal_screencast_available
            {
                PermissionStatus::Granted
            } else {
                missing.push("wayland_screencast_portal".to_owned());
                hints.push(
                    "Install and enable xdg-desktop-portal and the matching desktop backend (gnome/kde/wlr/hyprland) to support Wayland screen sharing"
                        .to_owned(),
                );
                PermissionStatus::Denied
            };

            let input_injection = if (env_diag.has_dbus_session
                && snapshot.portal_remote_desktop_available)
                || snapshot.uinput_accessible
            {
                PermissionStatus::Granted
            } else {
                missing.push("wayland_remote_desktop_portal".to_owned());
                hints.push(
                    "Enable the xdg-desktop-portal RemoteDesktop interface, or add the current user to the input group to grant /dev/uinput write access"
                        .to_owned(),
                );
                PermissionStatus::Denied
            };

            let guidance = if hints.is_empty() {
                None
            } else {
                Some(hints.join("; "))
            };

            PlatformPermissionState {
                screen_capture,
                input_injection,
                audio_capture: audio_status,
                missing_permissions: missing,
                guidance,
            }
        }
    }
}

/// Linux XDG Autostart start-at-login adapter, reading and writing
/// `~/.config/autostart/nndesk.desktop`.
#[derive(Clone, Debug, Default)]
pub struct LinuxAutoStart {
    desktop_path_override: Option<PathBuf>,
    executable_path_override: Option<PathBuf>,
    args: Vec<String>,
}

impl LinuxAutoStart {
    /// Builds the default Linux XDG Autostart adapter (following `XDG_CONFIG_HOME` and the current
    /// executable path).
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds the adapter with an explicit `.desktop` target path and executable path (for
    /// cross-platform isolated tests).
    pub fn with_paths(
        desktop_path: impl Into<PathBuf>,
        executable_path: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self {
            desktop_path_override: Some(desktop_path.into()),
            executable_path_override: Some(executable_path.into()),
            args,
        }
    }

    /// Resolves the final `.desktop` target path.
    fn resolve_desktop_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.desktop_path_override {
            return Ok(path.clone());
        }
        let xdg_config_home = read_non_empty_env("XDG_CONFIG_HOME").map(PathBuf::from);
        let home = dirs::home_dir().ok_or_else(|| {
            InfraError::invalid_input(
                "home_dir",
                "Cannot locate the current user's home directory to configure XDG Autostart",
            )
        })?;
        Ok(xdg_autostart_desktop_path(
            xdg_config_home.as_deref(),
            &home,
        ))
    }

    /// Resolves the executable path written into `Exec=`.
    fn resolve_executable_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.executable_path_override {
            return Ok(path.clone());
        }
        std::env::current_exe()
            .map_err(|err| InfraError::storage_io("Getting the current executable path", err))
    }
}

impl AutoStartPort for LinuxAutoStart {
    /// Checks whether the XDG Autostart `.desktop` file exists.
    fn is_enabled(&self) -> Result<bool, AppError> {
        let path = self.resolve_desktop_path().map_err(AppError::from)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(AppError::from(InfraError::storage_io(
                "Reading the Linux XDG Autostart state",
                err,
            ))),
        }
    }

    /// Atomically writes `~/.config/autostart/nndesk.desktop` when enabling; deletes it
    /// idempotently when disabling.
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        let desktop_path = self.resolve_desktop_path().map_err(AppError::from)?;
        if enabled {
            let exe = self.resolve_executable_path().map_err(AppError::from)?;
            let content = render_xdg_autostart_desktop(&exe, &self.args).map_err(AppError::from)?;
            atomic_write_file(&desktop_path, content.as_bytes()).map_err(AppError::from)?;
        } else {
            match fs::remove_file(&desktop_path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(AppError::from(InfraError::storage_io(
                        "Removing the Linux XDG Autostart file",
                        err,
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Linux X11 / Wayland Portal permission state probe adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxPermissionChecker;

impl LinuxPermissionChecker {
    /// Builds the default Linux permission probe.
    pub fn new() -> Self {
        Self
    }
}

impl PlatformPermissionPort for LinuxPermissionChecker {
    /// Probes the availability of the X11/Wayland Portal, `/dev/uinput` and PipeWire/PulseAudio in
    /// the current Linux session.
    fn check_permissions(&self) -> PlatformPermissionState {
        #[cfg(target_os = "linux")]
        {
            let snapshot = linux_probe::probe_current_permissions();
            evaluate_linux_permissions(&snapshot)
        }
        #[cfg(not(target_os = "linux"))]
        {
            PlatformPermissionState {
                screen_capture: PermissionStatus::Unsupported,
                input_injection: PermissionStatus::Unsupported,
                audio_capture: PermissionStatus::Unsupported,
                missing_permissions: Vec::new(),
                guidance: Some(
                    "This is not Linux, so the Linux Portal/X11 permission probe does not apply"
                        .to_owned(),
                ),
            }
        }
    }

    /// Linux permissions are controlled by the desktop Portal session or system group config, so
    /// the latest live probe snapshot is returned directly.
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        Ok(self.check_permissions())
    }
}

#[cfg(target_os = "linux")]
mod linux_probe {
    use std::{ffi::CString, path::Path};

    use super::{LinuxDisplayEnvSnapshot, LinuxPermissionProbeSnapshot};

    /// Probes the graphical session, the xdg-desktop-portal interfaces, `/dev/uinput` and audio
    /// sockets non-destructively in a real Linux environment.
    pub(super) fn probe_current_permissions() -> LinuxPermissionProbeSnapshot {
        let env = LinuxDisplayEnvSnapshot::from_current_env();
        let uinput_accessible = check_path_writable("/dev/uinput");
        let pipewire_or_pulse_available =
            check_audio_socket_available(env.xdg_runtime_dir.as_deref());
        let (portal_screencast_available, portal_remote_desktop_available) =
            if env.dbus_session_bus_address.is_some() {
                probe_xdg_desktop_portal_interfaces()
            } else {
                (false, false)
            };

        LinuxPermissionProbeSnapshot {
            env,
            portal_screencast_available,
            portal_remote_desktop_available,
            uinput_accessible,
            pipewire_or_pulse_available,
        }
    }

    /// Checks whether `/dev/uinput` is writable by the current process through
    /// `libc::access(W_OK)`.
    fn check_path_writable(path: &str) -> bool {
        let Ok(c_path) = CString::new(path) else {
            return false;
        };
        // SAFETY: `c_path` is a legal NUL-terminated path string.
        unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
    }

    /// Checks whether an active PipeWire or PulseAudio socket exists under `XDG_RUNTIME_DIR`.
    fn check_audio_socket_available(xdg_runtime_dir: Option<&str>) -> bool {
        let Some(dir) = xdg_runtime_dir else {
            return false;
        };
        let base = Path::new(dir);
        base.join("pipewire-0").exists() || base.join("pulse").join("native").exists()
    }

    /// Queries the introspection XML of `org.freedesktop.portal.Desktop` through `zbus` on a
    /// separate lightweight Tokio thread,
    /// detecting whether the `ScreenCast` and `RemoteDesktop` interfaces are provided by the
    /// current desktop Portal.
    fn probe_xdg_desktop_portal_interfaces() -> (bool, bool) {
        let handle = std::thread::Builder::new()
            .name("nndesk-portal-probe".to_owned())
            .spawn(|| {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return (false, false);
                };
                rt.block_on(async {
                    let Ok(conn) = zbus::Connection::session().await else {
                        return (false, false);
                    };
                    let Ok(reply) = conn
                        .call_method(
                            Some("org.freedesktop.portal.Desktop"),
                            "/org/freedesktop/portal/desktop",
                            Some("org.freedesktop.DBus.Introspectable"),
                            "Introspect",
                            &(),
                        )
                        .await
                    else {
                        return (false, false);
                    };
                    let Ok(xml) = reply.body().deserialize::<String>() else {
                        return (false, false);
                    };
                    (
                        xml.contains("org.freedesktop.portal.ScreenCast"),
                        xml.contains("org.freedesktop.portal.RemoteDesktop"),
                    )
                })
            });

        handle
            .ok()
            .and_then(|join| join.join().ok())
            .unwrap_or((false, false))
    }
}
