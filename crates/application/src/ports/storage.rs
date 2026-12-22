//! Persistence and secret vault port traits: device book repository, optimistic-revision settings
//! store and encrypted SecretVault.
//!
//! @author kongweiguang

use nndesk_domain::{
    AccessPolicy, Device, DeviceId, DeviceOs, EndpointIdentity, QuickAppLaunchMode, QuickLaunchApp,
    StreamProfile,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{error::AppError, ports::transport::RelayPolicy};

/// App appearance theme preference, matching the light/dark/follow-system modes in `design.md`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ThemePreference {
    Light,
    Dark,
    #[default]
    System,
}

/// Globally persisted app settings model, carrying a monotonic `revision` for concurrent write
/// gating and keeping drafts on errors.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    pub revision: u64,
    pub theme: ThemePreference,
    pub reduce_motion: bool,
    pub device_name: String,
    pub relay_policy: RelayPolicy,
    pub default_profile: StreamProfile,
    pub access_policy: AccessPolicy,
    pub launch_on_startup: bool,
    pub enable_lan_discovery: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            revision: 0,
            theme: ThemePreference::System,
            reduce_motion: false,
            device_name: "NNDesk-Host".to_owned(),
            relay_policy: RelayPolicy::DefaultN0,
            default_profile: StreamProfile::balanced(),
            access_policy: AccessPolicy::default(),
            launch_on_startup: false,
            enable_lan_discovery: true,
        }
    }
}

/// Returns a human-readable friendly placeholder display name from the remote device's OS (never
/// using a bare UUID or truncated public key hash as the device name).
///
/// This name is recognized as a placeholder by `is_placeholder_device_name`: once the device comes
/// online and announces its real computer name via cloud registration, mDNS
/// or the `HostInfo` handshake, the system self-heals transparently and replaces it with the real
/// hostname.
pub const fn default_device_display_name(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::Windows => "Windows device",
        DeviceOs::MacOs => "macOS device",
        DeviceOs::Linux => "Linux device",
        DeviceOs::Unknown => "Unnamed device",
    }
}

/// Returns whether a device name is blank, an uncustomized default placeholder, a truncated hash
/// short code, a bare long hex ID / UUID
/// or a system-generated friendly unnamed placeholder.
///
/// Used for startup config self-migration, self-healing from the remote real hostname in `HostInfo`
/// and preventing cloud sync from regressing to placeholder names; never misjudges a real name the
/// user set deliberately.
pub fn is_placeholder_device_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("NNDesk-Host")
        || trimmed.eq_ignore_ascii_case("nnDesk")
        || matches!(
            trimmed,
            "Windows 设备"
                | "macOS 设备"
                | "Linux 设备"
                | "未命名设备"
                | "Windows device"
                | "macOS device"
                | "Linux device"
                | "Unnamed device"
        )
    {
        return true;
    }
    // Recognizes truncated short code placeholders produced by EndpointIdentity::short_label(),
    // like `16552b…2ae7` or ASCII `16552b...2ae7`.
    let split_short = trimmed
        .split_once('…')
        .or_else(|| trimmed.split_once("..."));
    if let Some((head, tail)) = split_short
        && !head.is_empty()
        && !tail.is_empty()
        && head.chars().count() <= 16
        && tail.chars().count() <= 8
        && head.chars().all(|c| c.is_ascii_alphanumeric())
        && tail.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return true;
    }
    // Recognizes a bare 36-character standard UUID (xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx) or a pure
    // hex node ID of 32+ characters.
    if is_raw_uuid_or_hex_id(trimmed) {
        return true;
    }
    false
}

/// Returns whether text is a bare UUID or long hex public key/node ID, so technical identifiers are
/// not mistaken for a readable device name.
fn is_raw_uuid_or_hex_id(trimmed: &str) -> bool {
    if trimmed.len() >= 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if trimmed.len() == 36 {
        let bytes = trimmed.as_bytes();
        let dashes_ok =
            bytes[8] == b'-' && bytes[13] == b'-' && bytes[18] == b'-' && bytes[23] == b'-';
        if dashes_ok
            && bytes
                .iter()
                .enumerate()
                .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
        {
            return true;
        }
    }
    false
}

/// Cleans an inbound or remotely announced peer display name per OS: a valid real hostname is
/// trimmed and limited to 64 characters,
/// while placeholders/UUIDs/hash short codes fall back to a readable friendly system placeholder,
/// so UUID garbage never appears in the device list.
pub fn clean_peer_display_name_for_os(raw: &str, os: DeviceOs) -> String {
    let trimmed = raw.trim();
    if is_placeholder_device_name(trimmed) {
        default_device_display_name(os).to_owned()
    } else {
        trimmed.chars().take(64).collect()
    }
}

/// Cleans an inbound or remotely announced peer display name (compatibility entry for unknown OS):
/// a valid real hostname is limited to 64 characters,
/// and placeholders fall back to a readable default name (no longer to a truncated hex short code).
pub fn clean_peer_display_name(raw: &str, _fallback_endpoint: &EndpointIdentity) -> String {
    clean_peer_display_name_for_os(raw, DeviceOs::Unknown)
}

/// Device book persistence repository port (the SQLite implementation lives in
/// `nndesk-infrastructure`).
#[async_trait::async_trait]
pub trait DeviceRepository: Send + Sync {
    /// Lists every saved device.
    async fn list_devices(&self) -> Result<Vec<Device>, AppError>;

    /// Reads a single device by primary key.
    async fn get_device(&self, id: DeviceId) -> Result<Option<Device>, AppError>;

    /// Finds a saved device by `EndpointIdentity`, for mDNS dedup and trust matching.
    async fn find_by_endpoint(
        &self,
        endpoint_id: &EndpointIdentity,
    ) -> Result<Option<Device>, AppError>;

    /// Adds or overwrites a device aggregate.
    async fn save_device(&self, device: &Device) -> Result<(), AppError>;

    /// Ordinary profile edits must not write apps from an old snapshot back to the store;
    /// implementations without a separate child table may reuse the aggregate save.
    async fn save_device_details(&self, device: &Device) -> Result<(), AppError> {
        self.save_device(device).await
    }

    /// Claims a temporary device idempotently per node, never overwriting a saved device with a
    /// discovery snapshot.
    async fn ensure_device_persisted(&self, device: &Device) -> Result<DeviceId, AppError> {
        if let Some(saved) = self.find_by_endpoint(&device.endpoint_id).await? {
            return Ok(saved.id);
        }
        self.save_device(device).await?;
        Ok(device.id)
    }

    /// Single and batch writes share one transaction entry, so quota checks never diverge.
    async fn upsert_quick_app_atomic(
        &self,
        id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<Device, AppError> {
        self.batch_add_quick_apps_atomic(id, vec![app]).await
    }

    /// Repositories without transactions explicitly refuse the write and must not fall back to a
    /// read-modify-write that risks lost updates.
    async fn batch_add_quick_apps_atomic(
        &self,
        _id: DeviceId,
        _apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, AppError> {
        Err(AppError::InvalidState(
            "The repository does not support adding apps atomically".into(),
        ))
    }

    /// Deletes only the target row and compacts the sequence numbers of its mode.
    async fn remove_quick_app_atomic(
        &self,
        _id: DeviceId,
        _app_id: Uuid,
    ) -> Result<Device, AppError> {
        Err(AppError::InvalidState(
            "The repository does not support removing apps atomically".into(),
        ))
    }

    /// Reordering must check the full list under the write lock, so a stale reorder cannot lose
    /// concurrently added entries.
    async fn reorder_quick_apps_atomic(
        &self,
        _id: DeviceId,
        _mode: QuickAppLaunchMode,
        _ordered_ids: &[Uuid],
    ) -> Result<Device, AppError> {
        Err(AppError::InvalidState(
            "The repository does not support reordering apps atomically".into(),
        ))
    }

    /// The tab is independent of the app list and must not trigger any app rewrite.
    async fn set_device_last_app_tab_atomic(
        &self,
        _id: DeviceId,
        _tab: QuickAppLaunchMode,
    ) -> Result<Device, AppError> {
        Err(AppError::InvalidState(
            "The repository does not support remembering app tabs".into(),
        ))
    }

    /// Deletes a device by primary key; returns `Ok(false)` when it does not exist.
    async fn delete_device(&self, id: DeviceId) -> Result<bool, AppError>;
}

/// Atomic config store port (atomic TOML replace + revision concurrency gate).
#[async_trait::async_trait]
pub trait SettingsStore: Send + Sync {
    /// Loads the currently persisted settings, returning defaults when no file exists on first run.
    async fn load(&self) -> Result<AppSettings, AppError>;

    /// Writes atomically and increments `revision` only when the on-disk `revision ==
    /// expected_revision`, otherwise returns `AppError::Conflict`.
    async fn save_if_revision_matches(
        &self,
        settings: &AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, AppError>;
}

/// Encrypted vault port for sensitive credentials (used to store the node's Ed25519 private key and
/// unattended password hash securely; never written to disk in plaintext).
#[async_trait::async_trait]
pub trait SecretVault: Send + Sync {
    /// Securely writes the secret bytes for a key.
    async fn store_secret(&self, key: &str, secret: &[u8]) -> Result<(), AppError>;

    /// Reads the secret bytes for a key; returns `Ok(None)` when absent.
    async fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, AppError>;

    /// Deletes the secret entry for a key.
    async fn delete_secret(&self, key: &str) -> Result<(), AppError>;
}
