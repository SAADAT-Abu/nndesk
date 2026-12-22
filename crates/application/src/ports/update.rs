//! In-app signed self-update state model: isolates download, signature verification and platform
//! replacement details, exposing only a renderable read-only snapshot to the UI.
//!
//! @author kongweiguang

/// Current stage of the in-app update state machine; never leaks the download URL, public key or
/// raw signature.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum UpdatePhase {
    /// Not yet checked, or reset to idle.
    #[default]
    Idle,
    /// Fetching the Ed25519-signed manifest from the official release source and verifying it.
    Checking,
    /// Check finished and this is already the latest stable version.
    UpToDate { checked_at: String },
    /// A higher SemVer version was found and the platform artifact metadata validated; waiting for
    /// the user to confirm the download.
    Available {
        version: String,
        release_tag: String,
        notes: String,
        published_at: String,
        size_bytes: u64,
    },
    /// Streaming the target platform archive and tracking byte progress live.
    Downloading {
        version: String,
        received_bytes: u64,
        total_bytes: u64,
    },
    /// The archive passed SHA-256 and directory safety checks and has been extracted to staging;
    /// waiting for the user to click "Restart and install".
    ReadyToInstall {
        version: String,
        release_tag: String,
        notes: String,
    },
    /// An external replacement process was launched or the binary was atomically replaced;
    /// gracefully exiting this instance and restarting the new version.
    Installing { version: String },
    /// A recoverable error occurred while checking, downloading, verifying or installing.
    Error { message: String },
}

/// Read-only app update snapshot shown by the main console and settings page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateStatusSnapshot {
    pub current_version: String,
    pub configured: bool,
    pub unavailable_reason: Option<String>,
    pub can_self_install: bool,
    pub manual_update_reason: Option<String>,
    pub phase: UpdatePhase,
}

impl UpdateStatusSnapshot {
    /// Builds the initial idle snapshot with a configured signed update trust root and in-app
    /// automatic install supported.
    pub fn configured_idle(current_version: impl Into<String>) -> Self {
        Self {
            current_version: current_version.into(),
            configured: true,
            unavailable_reason: None,
            can_self_install: true,
            manual_update_reason: None,
            phase: UpdatePhase::Idle,
        }
    }

    /// Builds an idle snapshot with a configured signed update trust root that may check for new
    /// versions but needs a manual upgrade (e.g. Linux `.deb` or a read-only mounted volume).
    pub fn configured_manual_only(
        current_version: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            current_version: current_version.into(),
            configured: true,
            unavailable_reason: None,
            can_self_install: false,
            manual_update_reason: Some(reason.into()),
            phase: UpdatePhase::Idle,
        }
    }

    /// Builds a read-only snapshot for when no public key is configured or the current platform
    /// does not support in-app updates.
    pub fn unavailable(current_version: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            current_version: current_version.into(),
            configured: false,
            unavailable_reason: Some(reason.into()),
            can_self_install: false,
            manual_update_reason: None,
            phase: UpdatePhase::Idle,
        }
    }

    /// Returns whether an update trust root is configured and a new version is available or
    /// downloaded and waiting to install (for the dot/badge hint, consistent with the top bar).
    pub fn has_actionable_update(&self) -> bool {
        self.configured
            && matches!(
                self.phase,
                UpdatePhase::Available { .. } | UpdatePhase::ReadyToInstall { .. }
            )
    }

    /// Returns whether the "update" shortcut icon on the right of the main console title bar should
    /// be rendered.
    ///
    /// Design constraint: only shown when an update trust root is configured (`self.configured`)
    /// and in a stage needing attention or in progress
    /// (`Available`, `Downloading`, `ReadyToInstall`, `Installing`, `Error`);
    /// idle, background checking, already latest, or development builds without a trust root are
    /// always hidden, keeping everyday use free of visual noise.
    pub fn has_titlebar_indicator(&self) -> bool {
        self.configured
            && matches!(
                self.phase,
                UpdatePhase::Available { .. }
                    | UpdatePhase::Downloading { .. }
                    | UpdatePhase::ReadyToInstall { .. }
                    | UpdatePhase::Installing { .. }
                    | UpdatePhase::Error { .. }
            )
    }

    /// Returns whether the current update stage is a recoverable error, so the top bar badge and
    /// popover can use the error color instead of the accent color.
    pub fn is_error(&self) -> bool {
        matches!(self.phase, UpdatePhase::Error { .. })
    }

    /// Produces the semantic hover tooltip for the title bar "update" shortcut icon; returns `None`
    /// when hidden.
    pub fn titlebar_tooltip(&self) -> Option<String> {
        if !self.has_titlebar_indicator() {
            return None;
        }
        match &self.phase {
            UpdatePhase::Available { version, .. } => Some(format!(
                "New version available: {}",
                normalize_version_tag(version)
            )),
            UpdatePhase::Downloading {
                version,
                received_bytes,
                total_bytes,
            } => {
                let tag = normalize_version_tag(version);
                if *total_bytes > 0 {
                    let ratio = (*received_bytes as f64 / *total_bytes as f64).clamp(0.0, 1.0);
                    let pct = (ratio * 100.0).round() as u32;
                    Some(format!("Downloading update {tag} ({pct}%)"))
                } else {
                    Some(format!("Downloading update {tag}"))
                }
            }
            UpdatePhase::ReadyToInstall { version, .. } => Some(format!(
                "Update {} is ready; click to restart and install",
                normalize_version_tag(version)
            )),
            UpdatePhase::Installing { version } => Some(format!(
                "Installing update {} and preparing to restart…",
                normalize_version_tag(version)
            )),
            UpdatePhase::Error { .. } => {
                Some("The app update failed; click to view or retry".to_owned())
            }
            UpdatePhase::Idle | UpdatePhase::Checking | UpdatePhase::UpToDate { .. } => None,
        }
    }
}

/// Normalizes the version to a tag with a single `v` prefix, avoiding a doubled prefix when the
/// source string already has `v`/`V`.
pub fn normalize_version_tag(version: &str) -> String {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        "v0.0.0".to_owned()
    } else if let Some(rest) = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
    {
        format!("v{rest}")
    } else {
        format!("v{trimmed}")
    }
}

impl Default for UpdateStatusSnapshot {
    /// Returns a no-update-service snapshot for the current crate version by default, so test stubs
    /// cannot fake an available state.
    fn default() -> Self {
        Self::unavailable(
            env!("CARGO_PKG_VERSION"),
            "This build has no update trust root configured. Please get new versions from GitHub Releases",
        )
    }
}
