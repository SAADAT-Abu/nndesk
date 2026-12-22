//! NNDesk local data root directory resolution and standard file layout, supporting
//! `NNDESK_CONFIG_ROOT` for isolated tests and production.
//!
//! @author kongweiguang

use std::{
    env,
    path::{Path, PathBuf},
};

use crate::error::InfraError;

/// Allows overriding the config and data root directory through an environment variable, for
/// isolated integration tests, portable mode and multi-instance runs.
pub const CONFIG_ROOT_ENV_VAR: &str = "NNDESK_CONFIG_ROOT";

/// Default root directory name of release builds (under the user's home directory).
pub const RELEASE_DATA_DIR_NAME: &str = ".nndesk";

/// Default root directory name of development builds (under the user's home directory), so debug
/// writes do not pollute the release config.
pub const DEV_DATA_DIR_NAME: &str = ".nndesk-dev";

/// Unified file layout of the NNDesk infrastructure layer, making SQLite, TOML settings and the
/// Vault share one predictable directory structure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataDirLayout {
    root: PathBuf,
}

impl DataDirLayout {
    /// Resolves the root directory from the `NNDESK_CONFIG_ROOT` environment variable first, then
    /// by build mode (release `~/.nndesk` / development `~/.nndesk-dev`).
    pub fn resolve_default() -> Result<Self, InfraError> {
        let env_override = env::var_os(CONFIG_ROOT_ENV_VAR);
        Self::resolve_with_inputs(
            env_override.as_deref().and_then(|value| value.to_str()),
            dirs::home_dir(),
            cfg!(debug_assertions),
        )
    }

    /// Resolves the default data root directory of the Windows machine-level background system
    /// service (`NNDESK_CONFIG_ROOT` first,
    /// otherwise `%ProgramData%\nnDesk\host`, so the `LocalSystem` service can read and write
    /// independently during boot without a logged-in user).
    pub fn resolve_windows_service_default() -> Result<Self, InfraError> {
        let env_override = env::var_os(CONFIG_ROOT_ENV_VAR);
        let program_data = env::var_os("ProgramData");
        Self::resolve_windows_service_with_inputs(
            env_override.as_deref().and_then(|v| v.to_str()),
            program_data.as_deref().and_then(|v| v.to_str()),
        )
    }

    /// Pure function Windows system service default root directory resolution, making it easy to
    /// unit test the priority cross-platform with zero side effects.
    pub fn resolve_windows_service_with_inputs(
        env_override: Option<&str>,
        program_data: Option<&str>,
    ) -> Result<Self, InfraError> {
        if let Some(raw) = env_override {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Self::from_root(PathBuf::from(trimmed));
            }
        }
        let base = program_data
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(r"C:\ProgramData");
        Self::from_root(PathBuf::from(base).join("nnDesk").join("host"))
    }

    /// Explicitly binds the given root directory, for dependency injection and `tempfile` isolated
    /// tests, never touching the user's real home directory.
    pub fn from_root(root: impl Into<PathBuf>) -> Result<Self, InfraError> {
        let root = root.into();
        if root.as_os_str().is_empty() {
            return Err(InfraError::invalid_input(
                "root",
                "The data root directory path cannot be empty",
            ));
        }
        Ok(Self { root })
    }

    /// Pure function root directory resolution entry: explicitly injects the environment variable
    /// value, home directory and development flag, to verify the resolution priority without global
    /// side effects.
    pub fn resolve_with_inputs(
        env_override: Option<&str>,
        home_dir: Option<PathBuf>,
        is_debug_build: bool,
    ) -> Result<Self, InfraError> {
        if let Some(raw) = env_override {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Self::from_root(PathBuf::from(trimmed));
            }
        }
        let home = home_dir.ok_or_else(|| {
            InfraError::invalid_input(
                "home_dir",
                "Cannot resolve the current user's home directory; set the data root directory explicitly with NNDESK_CONFIG_ROOT",
            )
        })?;
        let folder = if is_debug_build {
            DEV_DATA_DIR_NAME
        } else {
            RELEASE_DATA_DIR_NAME
        };
        Self::from_root(home.join(folder))
    }

    /// Returns the data root directory path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the SQLite device book file path (`devices.sqlite`).
    pub fn devices_db_path(&self) -> PathBuf {
        self.root.join("devices.sqlite")
    }

    /// Returns the global TOML settings file path (`settings.toml`).
    pub fn settings_path(&self) -> PathBuf {
        self.root.join("settings.toml")
    }

    /// Returns the local encrypted Vault ciphertext file path (`vault.toml`).
    pub fn vault_path(&self) -> PathBuf {
        self.root.join("vault.toml")
    }

    /// Returns the local master key fallback storage file path (`vault.key`), used only when the
    /// system keyring is unavailable or file mode is explicit.
    pub fn local_vault_key_path(&self) -> PathBuf {
        self.root.join("vault.key")
    }

    /// Returns the cross-process virtual display topology recovery state file path
    /// (`virtual_display_state.json`).
    pub fn virtual_display_state_path(&self) -> PathBuf {
        self.root.join("virtual_display_state.json")
    }

    /// Returns the crash-safe default microphone recording endpoint backup file path
    /// (`audio_endpoint_state.json`).
    pub fn audio_endpoint_state_path(&self) -> PathBuf {
        self.root.join("audio_endpoint_state.json")
    }

    /// Returns the persistence file path remembering the best system DPI scale per resolution tier
    /// (`display_dpi_memory.json`).
    pub fn display_dpi_memory_path(&self) -> PathBuf {
        self.root.join("display_dpi_memory.json")
    }

    /// Returns the physical display system DPI scale crash recovery state file path (next to
    /// `virtual_display_state.json`).
    pub fn physical_display_dpi_state_path(&self) -> PathBuf {
        self.root.join("physical_display_dpi_state.json")
    }

    /// Returns the Write-Ahead ledger file path for in-place adaptation of active windows on the
    /// original physical displays (`viewport_ledger.json`).
    pub fn viewport_ledger_path(&self) -> PathBuf {
        self.root.join("viewport_ledger.json")
    }
}
