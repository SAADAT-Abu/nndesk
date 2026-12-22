//! macOS start at login (LaunchAgent `.plist`) and the TCC system permission probe (a three-state
//! state machine for screen recording/accessibility against repeated prompts).
//!
//! Design trade-offs:
//! - LaunchAgent path computation, XML escaping, plist rendering, the TCC three-state
//!   anti-repeat-prompt state machine and the system settings URL mapping are all extracted into
//!   pure functions/state machines without `cfg`
//!   gates, unit testable 100% offline on Windows/Linux hosts;
//! - `check_permissions()` only calls the non-blocking `CGPreflightScreenCaptureAccess()` and
//!   `AXIsProcessTrusted()`, never popping up dialogs on its own;
//! - `request_missing_permissions()` is strictly bound by the three-state state machine, actively
//!   triggering a system authorization dialog at most once per missing permission within one
//!   lifetime,
//!   so the user is not bothered repeatedly, and afterwards is guided to the matching macOS system
//!   settings page through `open_permission_settings()`.
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};

use nndesk_application::{
    AppError,
    ports::system::{
        AutoStartPort, PermissionStatus, PlatformPermissionPort, PlatformPermissionState,
    },
};

use crate::{error::InfraError, storage::atomic::atomic_write_file};

/// Unique service label of the macOS LaunchAgent (aligned with the desktop app Bundle ID).
pub const MAC_LAUNCH_AGENT_LABEL: &str = "com.kongweiguang.nndesk.desktop";

/// macOS LaunchAgent config file name.
pub const MAC_LAUNCH_AGENT_FILENAME: &str = "com.kongweiguang.nndesk.desktop.plist";

/// macOS System Settings deep link to the screen recording permission panel.
pub const MAC_SETTINGS_SCREEN_CAPTURE_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";

/// macOS System Settings deep link to the accessibility (keyboard/mouse injection) permission
/// panel.
pub const MAC_SETTINGS_ACCESSIBILITY_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

/// macOS System Settings deep link to the system audio recording (macOS 14.2+ CoreAudio Process
/// Tap) permission panel.
pub const MAC_SETTINGS_AUDIO_CAPTURE_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture";

/// macOS System Settings deep link to the microphone permission panel.
pub const MAC_SETTINGS_AUDIO_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone";

/// macOS System Settings deep link to the Privacy & Security overview panel.
pub const MAC_SETTINGS_PRIVACY_ROOT_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy";

/// Computes the full LaunchAgent `.plist` path under the given user home directory
/// (`~/Library/LaunchAgents/com.kongweiguang.nndesk.desktop.plist`).
pub fn launch_agent_plist_path(home_dir: &Path) -> PathBuf {
    home_dir
        .join("Library")
        .join("LaunchAgents")
        .join(MAC_LAUNCH_AGENT_FILENAME)
}

/// Strictly entity-escapes the 5 reserved characters in XML text nodes, so paths with spaces or
/// special characters do not break the `.plist` structure.
pub fn escape_plist_xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Generates LaunchAgent config file content in the standard Apple Property List 1.0 format.
pub fn render_launch_agent_plist(
    label: &str,
    executable_path: &Path,
    args: &[String],
) -> Result<String, InfraError> {
    let trimmed_label = label.trim();
    if trimmed_label.is_empty() {
        return Err(InfraError::invalid_input(
            "label",
            "The macOS LaunchAgent Label cannot be empty",
        ));
    }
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

    let mut program_arguments = String::new();
    program_arguments.push_str(&format!(
        "        <string>{}</string>\n",
        escape_plist_xml(exe_str)
    ));
    for arg in args {
        program_arguments.push_str(&format!(
            "        <string>{}</string>\n",
            escape_plist_xml(arg)
        ));
    }

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{program_arguments}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
        label = escape_plist_xml(trimmed_label),
    ))
}

/// Returns the matching macOS system settings URL for a permission identifier (supporting standard
/// key names and common aliases).
pub fn mac_permission_settings_url(permission: &str) -> &'static str {
    match permission.trim().to_ascii_lowercase().as_str() {
        "screen_capture" | "screen_recording" | "screen" | "screencapture" => {
            MAC_SETTINGS_SCREEN_CAPTURE_URL
        }
        "input_injection" | "accessibility" | "input" | "ax" => MAC_SETTINGS_ACCESSIBILITY_URL,
        "audio_capture" | "system_audio" | "audio" => MAC_SETTINGS_AUDIO_CAPTURE_URL,
        "microphone" | "mic" => MAC_SETTINGS_AUDIO_URL,
        _ => MAC_SETTINGS_PRIVACY_ROOT_URL,
    }
}

/// macOS TCC permission three-state anti-repeat-prompt state: prevents repeatedly triggering system
/// dialogs while unauthorized.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum TccPromptState {
    /// Not yet detected as granted, and never actively prompted within this process's lifetime.
    #[default]
    NotPrompted,
    /// A system dialog was already triggered (or the permission was revoked by the user while
    /// running); waiting for the user to authorize manually in system settings, without prompting
    /// again.
    PromptedAwaitingUser,
    /// System TCC has explicitly granted authorization.
    Granted,
}

impl TccPromptState {
    /// Maps the internal three states to the application layer's unified `PermissionStatus`.
    pub fn as_permission_status(self) -> PermissionStatus {
        match self {
            Self::Granted => PermissionStatus::Granted,
            Self::NotPrompted => PermissionStatus::NotDetermined,
            Self::PromptedAwaitingUser => PermissionStatus::Denied,
        }
    }
}

/// macOS TCC (screen recording + accessibility) three-state anti-repeat-prompt state machine,
/// implemented purely in memory for full cross-platform unit test coverage.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TccPromptTracker {
    screen_capture: TccPromptState,
    accessibility: TccPromptState,
}

impl TccPromptTracker {
    /// Creates the TCC state machine starting at `NotPrompted`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Syncs the state machine with the latest non-blocking probe result:
    /// - when the probe returns granted it advances to `Granted`;
    /// - when the probe returns not granted and it was granted before (revoked at runtime) it
    ///   switches to `PromptedAwaitingUser`, avoiding repeated prompts.
    pub fn reconcile(&mut self, screen_granted: bool, accessibility_granted: bool) {
        self.screen_capture = reconcile_single_tcc_state(self.screen_capture, screen_granted);
        self.accessibility = reconcile_single_tcc_state(self.accessibility, accessibility_granted);
    }

    /// Returns the current three-state screen recording permission.
    pub fn screen_capture_state(&self) -> TccPromptState {
        self.screen_capture
    }

    /// Returns the current three-state accessibility permission.
    pub fn accessibility_state(&self) -> TccPromptState {
        self.accessibility
    }

    /// Returns whether triggering one screen recording system authorization dialog is currently
    /// allowed (only `NotPrompted` allows it).
    pub fn should_prompt_screen_capture(&self) -> bool {
        self.screen_capture == TccPromptState::NotPrompted
    }

    /// Returns whether triggering one accessibility system authorization dialog is currently
    /// allowed (only `NotPrompted` allows it).
    pub fn should_prompt_accessibility(&self) -> bool {
        self.accessibility == TccPromptState::NotPrompted
    }

    /// Marks that the screen recording system authorization request was made; if the system has not
    /// granted it immediately it enters `PromptedAwaitingUser`.
    pub fn mark_screen_capture_prompted(&mut self, granted_immediately: bool) {
        self.screen_capture = if granted_immediately {
            TccPromptState::Granted
        } else {
            TccPromptState::PromptedAwaitingUser
        };
    }

    /// Marks that the accessibility system authorization request was made; if the system has not
    /// granted it immediately it enters `PromptedAwaitingUser`.
    pub fn mark_accessibility_prompted(&mut self, granted_immediately: bool) {
        self.accessibility = if granted_immediately {
            TccPromptState::Granted
        } else {
            TccPromptState::PromptedAwaitingUser
        };
    }

    /// Converts the current three-state snapshot into the application layer
    /// `PlatformPermissionState` (with the missing item list and user-facing guidance text).
    pub fn to_permission_state(&self) -> PlatformPermissionState {
        let screen_status = self.screen_capture.as_permission_status();
        let input_status = self.accessibility.as_permission_status();
        // macOS ScreenCaptureKit system audio reuses the screen recording authorization, and no
        // longer separately blocks the host's ready state.
        let audio_status = screen_status;

        let mut missing_permissions = Vec::new();
        let mut hints = Vec::new();
        if screen_status != PermissionStatus::Granted {
            missing_permissions.push("screen_capture".to_owned());
            hints.push("Screen Recording (Privacy & Security -> Screen Recording)");
        }
        if input_status != PermissionStatus::Granted {
            missing_permissions.push("input_injection".to_owned());
            hints.push("Accessibility (Privacy & Security -> Accessibility)");
        }

        let guidance = if hints.is_empty() {
            None
        } else {
            Some(format!(
                "Enable the {} permission for NNDesk in macOS “System Settings”. If it does not take effect right after checking it, restart the app. If it still shows as checked but does not work after an overwrite or in-app update, remove the old nnDesk entry from the list first, add the current version again and restart the app.",
                hints.join(", ")
            ))
        };

        PlatformPermissionState {
            screen_capture: screen_status,
            input_injection: input_status,
            audio_capture: audio_status,
            missing_permissions,
            guidance,
        }
    }
}

/// Per-item TCC state sync rule: granted turns into `Granted`; when not granted it keeps
/// `NotPrompted` or downgrades a revoked `Granted` to `PromptedAwaitingUser`.
fn reconcile_single_tcc_state(current: TccPromptState, granted: bool) -> TccPromptState {
    if granted {
        TccPromptState::Granted
    } else {
        match current {
            TccPromptState::NotPrompted => TccPromptState::NotPrompted,
            TccPromptState::PromptedAwaitingUser | TccPromptState::Granted => {
                TccPromptState::PromptedAwaitingUser
            }
        }
    }
}

/// macOS LaunchAgent start-at-login adapter, taking effect by atomically reading and writing
/// `~/Library/LaunchAgents/com.kongweiguang.nndesk.desktop.plist`.
#[derive(Clone, Debug, Default)]
pub struct MacAutoStart {
    plist_path_override: Option<PathBuf>,
    executable_path_override: Option<PathBuf>,
    args: Vec<String>,
}

impl MacAutoStart {
    /// Builds the default macOS LaunchAgent adapter (automatically resolving the current user's
    /// home directory and the current executable path).
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds the adapter with explicit paths and launch arguments (for cross-platform temp
    /// directory integration tests, never touching the real `~/Library/LaunchAgents`).
    pub fn with_paths(
        plist_path: impl Into<PathBuf>,
        executable_path: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self {
            plist_path_override: Some(plist_path.into()),
            executable_path_override: Some(executable_path.into()),
            args,
        }
    }

    /// Resolves the target `.plist` file path.
    fn resolve_plist_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.plist_path_override {
            return Ok(path.clone());
        }
        let home = dirs::home_dir().ok_or_else(|| {
            InfraError::invalid_input("home_dir", "Cannot locate the current user's home directory to configure the macOS LaunchAgent")
        })?;
        Ok(launch_agent_plist_path(&home))
    }

    /// Resolves the executable path written into the `.plist`.
    fn resolve_executable_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.executable_path_override {
            return Ok(path.clone());
        }
        std::env::current_exe()
            .map_err(|err| InfraError::storage_io("Getting the current executable path", err))
    }
}

impl AutoStartPort for MacAutoStart {
    /// Checks whether the LaunchAgent `.plist` file already exists as a regular file.
    fn is_enabled(&self) -> Result<bool, AppError> {
        let path = self.resolve_plist_path().map_err(AppError::from)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(AppError::from(InfraError::storage_io(
                "Reading the macOS LaunchAgent state",
                err,
            ))),
        }
    }

    /// Atomically writes the LaunchAgent `.plist` when enabling; deletes the target `.plist` file
    /// idempotently when disabling.
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        let plist_path = self.resolve_plist_path().map_err(AppError::from)?;
        if enabled {
            let exe = self.resolve_executable_path().map_err(AppError::from)?;
            let xml = render_launch_agent_plist(MAC_LAUNCH_AGENT_LABEL, &exe, &self.args)
                .map_err(AppError::from)?;
            atomic_write_file(&plist_path, xml.as_bytes()).map_err(AppError::from)?;
        } else {
            match fs::remove_file(&plist_path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(AppError::from(InfraError::storage_io(
                        "Removing the macOS LaunchAgent config file",
                        err,
                    )));
                }
            }
            // launchd is only notified to unload when operating on the real user LaunchAgents
            // directory, so temp directory integration tests do not touch system services.
            #[cfg(target_os = "macos")]
            if self.plist_path_override.is_none() {
                let uid = unsafe { libc::geteuid() };
                let domain_target = format!("gui/{uid}/{MAC_LAUNCH_AGENT_LABEL}");
                let _ = std::process::Command::new("launchctl")
                    .args(["bootout", &domain_target])
                    .status();
            }
        }
        Ok(())
    }
}

/// macOS TCC permission probe adapter: combines native CoreGraphics/ApplicationServices APIs with
/// the three-state anti-repeat-prompt state machine.
#[derive(Default)]
pub struct MacPermissionChecker {
    tracker: Mutex<TccPromptTracker>,
}

impl MacPermissionChecker {
    /// Builds the default macOS permission checker.
    pub fn new() -> Self {
        Self::default()
    }
}

impl PlatformPermissionPort for MacPermissionChecker {
    /// Non-blockingly detects the current process's screen recording and accessibility
    /// authorization state under macOS TCC.
    fn check_permissions(&self) -> PlatformPermissionState {
        #[cfg(target_os = "macos")]
        {
            let screen_ok = mac_tcc::preflight_screen_capture();
            let ax_ok = mac_tcc::is_accessibility_trusted();
            if let Ok(mut tracker) = self.tracker.lock() {
                tracker.reconcile(screen_ok, ax_ok);
                tracker.to_permission_state()
            } else {
                let mut fallback = TccPromptTracker::new();
                fallback.reconcile(screen_ok, ax_ok);
                fallback.to_permission_state()
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = &self.tracker;
            PlatformPermissionState {
                screen_capture: PermissionStatus::Unsupported,
                input_injection: PermissionStatus::Unsupported,
                audio_capture: PermissionStatus::Unsupported,
                missing_permissions: Vec::new(),
                guidance: Some(
                    "This is not macOS, so the macOS TCC permission probe does not apply"
                        .to_owned(),
                ),
            }
        }
    }

    /// Requests missing permissions on demand per the three-state state machine: each permission
    /// triggers a system dialog at most once, avoiding repeated prompts.
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError> {
        #[cfg(target_os = "macos")]
        {
            let mut tracker = self.tracker.lock().map_err(|_| {
                AppError::from(InfraError::SystemControl {
                    action: "mac_permission_request",
                    reason: "The macOS TCC permission state lock is poisoned".to_owned(),
                })
            })?;
            tracker.reconcile(
                mac_tcc::preflight_screen_capture(),
                mac_tcc::is_accessibility_trusted(),
            );
            if tracker.should_prompt_screen_capture() {
                let granted = mac_tcc::request_screen_capture();
                tracker.mark_screen_capture_prompted(granted);
            }
            if tracker.should_prompt_accessibility() {
                let granted = mac_tcc::request_accessibility_with_prompt();
                tracker.mark_accessibility_prompted(granted);
            }
            Ok(tracker.to_permission_state())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(AppError::from(InfraError::Unsupported {
                feature: "mac_tcc_permissions",
                reason: "This is not macOS, so macOS TCC permission requests cannot be triggered"
                    .to_owned(),
            }))
        }
    }

    /// Opens the macOS "System Settings" privacy subpanel for the matching permission.
    fn open_permission_settings(&self, permission: &str) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let url = mac_permission_settings_url(permission);
            let status = std::process::Command::new("open")
                .arg(url)
                .status()
                .map_err(|err| {
                    AppError::from(InfraError::SystemControl {
                        action: "open_permission_settings",
                        reason: format!("Failed to launch macOS System Settings ({url}): {err}"),
                    })
                })?;
            if status.success() {
                Ok(())
            } else {
                Err(AppError::from(InfraError::SystemControl {
                    action: "open_permission_settings",
                    reason: format!(
                        "Opening macOS System Settings ({url}) returned a non-zero exit code: {status}"
                    ),
                }))
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = mac_permission_settings_url(permission);
            Err(AppError::from(InfraError::Unsupported {
                feature: "open_permission_settings",
                reason: "This is not macOS, so macOS System Settings cannot be opened".to_owned(),
            }))
        }
    }
}

#[cfg(target_os = "macos")]
mod mac_tcc {
    use std::{ffi::c_void, ptr};

    type CFAllocatorRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type CFTypeRef = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: CFStringRef;
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFBooleanRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFRelease(cf: CFTypeRef);
    }

    /// Non-blocking check of the macOS screen recording permission, without triggering a system
    /// dialog.
    pub(super) fn preflight_screen_capture() -> bool {
        // SAFETY: `CGPreflightScreenCaptureAccess` is a parameterless read-only CoreGraphics probe
        // function.
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    /// Triggers one macOS screen recording system authorization request.
    pub(super) fn request_screen_capture() -> bool {
        // SAFETY: `CGRequestScreenCaptureAccess` is a parameterless standard CoreGraphics API.
        unsafe { CGRequestScreenCaptureAccess() }
    }

    /// Non-blocking check of the macOS accessibility (keyboard/mouse injection) permission, without
    /// triggering a system dialog.
    pub(super) fn is_accessibility_trusted() -> bool {
        // SAFETY: `AXIsProcessTrusted` is a parameterless read-only ApplicationServices probe
        // function.
        unsafe { AXIsProcessTrusted() }
    }

    /// Triggers one accessibility authorization prompt through
    /// `AXIsProcessTrustedWithOptions({ kAXTrustedCheckOptionPrompt: kCFBooleanTrue })`.
    pub(super) fn request_accessibility_with_prompt() -> bool {
        // SAFETY: builds a single key/value CFDictionary and calls `CFRelease` in a pair before the
        // function returns.
        unsafe {
            let keys = [kAXTrustedCheckOptionPrompt];
            let values = [kCFBooleanTrue];
            let options = CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            );
            if options.is_null() {
                return AXIsProcessTrusted();
            }
            let trusted = AXIsProcessTrustedWithOptions(options);
            CFRelease(options);
            trusted
        }
    }
}
