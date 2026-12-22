//! Device aggregate and network identity value objects: `EndpointIdentity`, WoL magic packets,
//! quick-launch presets and device book invariants.
//!
//! @author kongweiguang

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    error::DomainError,
    session::{AccessMode, StreamProfile},
};

/// Maximum quick-launch presets stored per device, so the UI and storage cannot grow without bound.
pub const MAX_QUICK_LAUNCH_PRESETS: usize = 16;

/// Each launch mode on each device has its own quota, so switching modes does not eat into the
/// other list.
pub const MAX_QUICK_LAUNCH_APPS: usize = 24;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuickAppLaunchMode {
    #[default]
    DesktopQuick,
    StandaloneApp,
}

impl QuickAppLaunchMode {
    /// Fixed persisted spelling, so renaming the Rust enum does not break existing device books.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DesktopQuick => "desktop_quick",
            Self::StandaloneApp => "standalone_app",
        }
    }
}

/// Stable primary key of a device book entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct DeviceId(pub Uuid);

impl DeviceId {
    /// Generates a new random device primary key, used when a device is first saved or imported
    /// offline.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for DeviceId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Normalized public-key identity of a peer Iroh node, keeping the domain layer free of concrete
/// `iroh` types.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EndpointIdentity(String);

impl EndpointIdentity {
    /// Validates and normalizes a node identity: trims surrounding whitespace and rejects empty
    /// strings, whitespace and non-ASCII identifier characters.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, DomainError> {
        let trimmed = raw.as_ref().trim();
        if trimmed.len() < 8 || trimmed.len() > 128 {
            return Err(DomainError::invalid_argument(
                "endpoint_id",
                "The length must be between 8 and 128 characters",
            ));
        }
        if !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(DomainError::invalid_argument(
                "endpoint_id",
                "Only ASCII letters, digits, '-' and '_' are allowed",
            ));
        }
        Ok(Self(trimmed.to_ascii_lowercase()))
    }

    /// Returns the normalized string slice, for the transport layer to parse as an
    /// `iroh::EndpointId` or for UI copy/display.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Builds a compact short label (first 6 chars + ellipsis + last 4), for the sidebar and pill
    /// badges without breaking the layout.
    pub fn short_label(&self) -> String {
        if self.0.len() <= 12 {
            return self.0.clone();
        }
        format!("{}…{}", &self.0[..6], &self.0[self.0.len() - 4..])
    }
}

impl fmt::Display for EndpointIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for EndpointIdentity {
    type Error = DomainError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<EndpointIdentity> for String {
    fn from(value: EndpointIdentity) -> Self {
        value.0
    }
}

/// Remote device operating system type, used for the sidebar OS badge and to guide the key mapping
/// strategy.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DeviceOs {
    Windows,
    MacOs,
    Linux,
    #[default]
    Unknown,
}

/// Current online reachability of a device; online state must never be faked.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DeviceStatus {
    Online,
    #[default]
    Offline,
    Busy,
}

/// Source of a device entry: a persisted device, a LAN mDNS discovery, or a temporary assistance
/// target.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DeviceDiscoverySource {
    #[default]
    Saved,
    LanMdns,
    QuickAssist,
}

/// 6-byte Ethernet MAC address value object, covering format parsing and Wake-on-LAN magic packet
/// construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct MacAddress(pub [u8; 6]);

impl MacAddress {
    /// Parses a MAC address in the standard `AA:BB:CC:DD:EE:FF` or `AA-BB-CC-DD-EE-FF` format.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let trimmed = raw.trim();
        let separator = if trimmed.contains(':') {
            ':'
        } else if trimmed.contains('-') {
            '-'
        } else {
            return Err(DomainError::invalid_argument(
                "mac_address",
                "Must use ':' or '-' to separate 6 groups of hexadecimal bytes",
            ));
        };
        let parts: Vec<&str> = trimmed.split(separator).collect();
        if parts.len() != 6 {
            return Err(DomainError::invalid_argument(
                "mac_address",
                "Must contain exactly 6 groups of bytes",
            ));
        }
        let mut bytes = [0u8; 6];
        for (slot, part) in bytes.iter_mut().zip(parts.iter()) {
            if part.len() != 2 {
                return Err(DomainError::invalid_argument(
                    "mac_address",
                    "Each byte group must be two hexadecimal characters",
                ));
            }
            *slot = u8::from_str_radix(part, 16).map_err(|_| {
                DomainError::invalid_argument(
                    "mac_address",
                    "Contains illegal hexadecimal characters",
                )
            })?;
        }
        Ok(Self(bytes))
    }

    /// Builds the standard 102-byte Wake-on-LAN magic packet (6 bytes of 0xFF followed by the MAC
    /// repeated 16 times).
    pub fn magic_packet(&self) -> [u8; 102] {
        let mut packet = [0u8; 102];
        packet[..6].fill(0xFF);
        for index in 0..16 {
            let offset = 6 + index * 6;
            packet[offset..offset + 6].copy_from_slice(&self.0);
        }
        packet
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02X}:{b:02X}:{c:02X}:{d:02X}:{e:02X}:{g:02X}")
    }
}

/// Wake-on-LAN configuration, binding the target MAC, broadcast address and UDP port (default 9).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WakeOnLanConfig {
    pub mac_address: MacAddress,
    pub broadcast_addr: String,
    pub port: u16,
}

impl WakeOnLanConfig {
    /// Creates a WoL configuration with the standard broadcast address and port 9.
    pub fn new(mac_address: MacAddress) -> Self {
        Self {
            mac_address,
            broadcast_addr: "255.255.255.255".to_owned(),
            port: 9,
        }
    }

    /// Validates that the broadcast address is non-empty and the port is not 0, preventing invalid
    /// sends at runtime.
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.broadcast_addr.trim().is_empty() {
            return Err(DomainError::invalid_argument(
                "broadcast_addr",
                "The broadcast address cannot be empty",
            ));
        }
        if self.port == 0 {
            return Err(DomainError::invalid_argument(
                "port",
                "The WoL port cannot be 0",
            ));
        }
        Ok(())
    }
}

/// Quick-launch preset bound to a specific quality tier, access mode and target display.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuickLaunchPreset {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub profile: StreamProfile,
    pub preferred_display_id: Option<u16>,
    pub access_mode: AccessMode,
}

impl QuickLaunchPreset {
    /// Validates the preset name and its embedded stream profile, so a corrupt preset is never
    /// written to the device book.
    pub fn validate(&self) -> Result<(), DomainError> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 48 {
            return Err(DomainError::invalid_argument(
                "preset.name",
                "The preset name must be between 1 and 48 characters",
            ));
        }
        self.profile.validate()
    }
}

/// Quick-launch application entry bound to a remote executable path, letting the console device
/// page open the desktop and launch the app in one click.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuickLaunchApp {
    pub id: Uuid,
    #[serde(default)]
    pub launch_mode: QuickAppLaunchMode,
    #[serde(default)]
    pub app_id: Option<String>,
    pub name: String,
    pub executable_path: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub icon_key: Option<String>,
}

impl QuickLaunchApp {
    /// Old catalogs have no stable identifier, so match on path; two empty identifiers must never
    /// match each other.
    fn matches(&self, other: &Self) -> bool {
        self.launch_mode == other.launch_mode
            && (self.id == other.id
                || self.app_id.is_some() && self.app_id == other.app_id
                || self
                    .executable_path
                    .trim()
                    .replace('/', "\\")
                    .to_lowercase()
                    == other
                        .executable_path
                        .trim()
                        .replace('/', "\\")
                        .to_lowercase())
    }

    /// Validates that the quick-launch app name and executable path are non-empty and
    /// length-bounded, so oversized malicious values cannot pollute the device book.
    pub fn validate(&self) -> Result<(), DomainError> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            return Err(DomainError::invalid_argument(
                "quick_app.name",
                "The app name must be between 1 and 64 characters",
            ));
        }
        let path = self.executable_path.trim();
        if path.is_empty() || path.chars().count() > 512 {
            return Err(DomainError::invalid_argument(
                "quick_app.executable_path",
                "The app path must be between 1 and 512 characters",
            ));
        }
        if self.args.len() > 32 {
            return Err(DomainError::invalid_argument(
                "quick_app.args",
                "There cannot be more than 32 launch arguments",
            ));
        }
        Ok(())
    }
}

/// Aggregate root for a remote device in the device book, maintaining invariants across name, WoL
/// config, quick-launch apps and presets.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: DeviceId,
    pub name: String,
    pub endpoint_id: EndpointIdentity,
    pub os: DeviceOs,
    pub status: DeviceStatus,
    pub discovery_source: DeviceDiscoverySource,
    pub favorite: bool,
    pub lan_addresses: Vec<String>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub wol: Option<WakeOnLanConfig>,
    pub default_profile: StreamProfile,
    pub presets: Vec<QuickLaunchPreset>,
    #[serde(default)]
    pub quick_apps: Vec<QuickLaunchApp>,
    #[serde(default)]
    pub last_app_tab: QuickAppLaunchMode,
    pub notes: Option<String>,
}

impl Device {
    /// Creates a new device aggregate, validating the device name and initializing the default
    /// balanced quality tier.
    pub fn new(
        name: impl Into<String>,
        endpoint_id: EndpointIdentity,
        os: DeviceOs,
        now: DateTime<Utc>,
    ) -> Result<Self, DomainError> {
        let normalized_name = normalize_device_name(name.into())?;
        Ok(Self {
            id: DeviceId::new(),
            name: normalized_name,
            endpoint_id,
            os,
            status: DeviceStatus::Offline,
            discovery_source: DeviceDiscoverySource::Saved,
            favorite: false,
            lan_addresses: Vec::new(),
            last_seen_at: None,
            created_at: now,
            updated_at: now,
            wol: None,
            default_profile: StreamProfile::balanced(),
            presets: Vec::new(),
            quick_apps: Vec::new(),
            last_app_tab: QuickAppLaunchMode::default(),
            notes: None,
        })
    }

    /// Renames the device and refreshes the modification time, rejecting blank or overlong names.
    pub fn rename(
        &mut self,
        name: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        self.name = normalize_device_name(name.into())?;
        self.updated_at = now;
        Ok(())
    }

    /// Updates the device's default stream quality tier, validating the range before committing the
    /// change.
    pub fn set_default_profile(
        &mut self,
        profile: StreamProfile,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        profile.validate()?;
        self.default_profile = profile;
        self.updated_at = now;
        Ok(())
    }

    /// Sets or clears the Wake-on-LAN configuration; setting validates the broadcast address and
    /// port.
    pub fn set_wol(
        &mut self,
        wol: Option<WakeOnLanConfig>,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if let Some(config) = &wol {
            config.validate()?;
        }
        self.wol = wol;
        self.updated_at = now;
        Ok(())
    }

    /// Adds or overwrites (by ID) a quick-launch preset, capping the per-device total to keep the
    /// UI from overflowing.
    pub fn upsert_preset(
        &mut self,
        mut preset: QuickLaunchPreset,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        preset.name = preset.name.trim().to_owned();
        preset.validate()?;
        if let Some(existing) = self.presets.iter_mut().find(|item| item.id == preset.id) {
            *existing = preset;
        } else {
            if self.presets.len() >= MAX_QUICK_LAUNCH_PRESETS {
                return Err(DomainError::RuleConflict {
                    reason: format!(
                        "Each device keeps at most {MAX_QUICK_LAUNCH_PRESETS} quick launch presets"
                    ),
                });
            }
            self.presets.push(preset);
        }
        self.updated_at = now;
        Ok(())
    }

    /// Removes a quick-launch preset by primary key, returning whether an entry was actually
    /// removed.
    pub fn remove_preset(&mut self, preset_id: Uuid, now: DateTime<Utc>) -> bool {
        let before = self.presets.len();
        self.presets.retain(|item| item.id != preset_id);
        let removed = self.presets.len() != before;
        if removed {
            self.updated_at = now;
        }
        removed
    }

    /// Keeps the relative order within the list and never exposes a mutable reference that could
    /// bypass the capacity limit.
    pub fn quick_apps_for_mode(
        &self,
        mode: QuickAppLaunchMode,
    ) -> impl Iterator<Item = &QuickLaunchApp> {
        self.quick_apps
            .iter()
            .filter(move |item| item.launch_mode == mode)
    }

    /// Only accepts a complete permutation, rejecting entries added while a stale drag was in
    /// flight, and never moves slots of the other mode.
    pub fn reorder_quick_apps_for_mode(
        &mut self,
        mode: QuickAppLaunchMode,
        ordered_ids: &[Uuid],
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        let mut remaining: std::collections::HashMap<_, _> = self
            .quick_apps_for_mode(mode)
            .map(|item| (item.id, item.clone()))
            .collect();
        let sorted: Option<Vec<_>> = ordered_ids.iter().map(|id| remaining.remove(id)).collect();
        let Some(sorted) = sorted.filter(|_| remaining.is_empty()) else {
            return Err(DomainError::RuleConflict {
                reason: "The app list changed or the ordering contains duplicates".to_owned(),
            });
        };
        for (slot, item) in self
            .quick_apps
            .iter_mut()
            .filter(|item| item.launch_mode == mode)
            .zip(sorted)
        {
            *slot = item;
        }
        self.updated_at = now;
        Ok(())
    }

    /// Within a mode, match by row number, stable identifier or path and keep the original row
    /// number; across modes, share the app but not the row number.
    pub fn upsert_quick_app(
        &mut self,
        mut app: QuickLaunchApp,
        now: DateTime<Utc>,
    ) -> Result<Uuid, DomainError> {
        app.name = app.name.trim().to_owned();
        app.executable_path = app.executable_path.trim().to_owned();
        app.app_id = app
            .app_id
            .map(|id| id.trim().to_lowercase())
            .filter(|id| !id.is_empty());
        app.validate()?;
        let mut matches = self.quick_apps.iter_mut().filter(|item| item.matches(&app));
        let existing = matches.next();
        if matches.next().is_some() {
            return Err(DomainError::RuleConflict {
                reason: "The app identifier and path matched different entries".to_owned(),
            });
        }
        let row_id;
        if let Some(existing) = existing {
            row_id = existing.id;
            app.id = row_id;
            *existing = app;
        } else {
            if self.quick_apps_for_mode(app.launch_mode).count() >= MAX_QUICK_LAUNCH_APPS {
                return Err(DomainError::RuleConflict {
                    reason: format!(
                        "Each mode keeps at most {MAX_QUICK_LAUNCH_APPS} quick launch apps"
                    ),
                });
            }
            if self.quick_apps.iter().any(|item| item.id == app.id) {
                app.id = Uuid::new_v4();
            }
            row_id = app.id;
            self.quick_apps.push(app);
        }
        self.updated_at = now;
        Ok(row_id)
    }

    /// Deletes by globally unique row number, so a shared app identifier cannot delete the other
    /// mode's entry by mistake.
    pub fn remove_quick_app(&mut self, app_id: Uuid, now: DateTime<Utc>) -> bool {
        let before = self.quick_apps.len();
        self.quick_apps.retain(|item| item.id != app_id);
        let removed = self.quick_apps.len() != before;
        if removed {
            self.updated_at = now;
        }
        removed
    }

    /// Marks the device online and records the last-active time and its LAN direct-connect address
    /// list.
    pub fn mark_online(&mut self, lan_addresses: Vec<String>, now: DateTime<Utc>) {
        self.status = DeviceStatus::Online;
        self.lan_addresses = lan_addresses;
        self.last_seen_at = Some(now);
        self.updated_at = now;
    }

    /// Marks the device offline, keeping `last_seen_at` so the offline hero card can show when it
    /// was last online.
    pub fn mark_offline(&mut self, now: DateTime<Utc>) {
        self.status = DeviceStatus::Offline;
        self.updated_at = now;
    }
}

/// Trims and validates device names in one place, so the sidebar and session title bar never show
/// empty or abnormally long text.
fn normalize_device_name(raw: String) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return Err(DomainError::invalid_argument(
            "device.name",
            "The device name must be between 1 and 64 characters",
        ));
    }
    Ok(trimmed.to_owned())
}
