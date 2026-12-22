//! Device book use case service: CRUD, merged LAN mDNS view, quick-launch preset management, WoL
//! wake-up and `nnd1:` share ticket encoding.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, sync::Arc};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use nndesk_domain::{
    Device, DeviceDiscoverySource, DeviceId, DeviceOs, DeviceStatus, EndpointIdentity,
    QuickAppLaunchMode, QuickLaunchApp, QuickLaunchPreset, WakeOnLanConfig,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    error::AppError,
    ports::{
        storage::DeviceRepository,
        system::WakeOnLanPort,
        transport::{LanDiscovery, PeerAddress},
    },
};

/// Text prefix of NNDesk decentralized assistance share tickets.
pub const SHARE_TICKET_PREFIX: &str = "nnd1:";

/// Copy-pasteable decentralized remote assistance ticket, containing the node address plus optional
/// device name and OS hint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShareTicket {
    pub address: PeerAddress,
    pub device_name: Option<String>,
    pub os: Option<DeviceOs>,
}

impl ShareTicket {
    /// Encodes a share ticket as a compact URL-safe `nnd1:<payload>` string, for one-click copy on
    /// the remote assistance page.
    pub fn encode(&self) -> Result<String, AppError> {
        let json = serde_json::to_vec(self).map_err(|err| {
            AppError::Internal(format!("Failed to serialize the share ticket: {err}"))
        })?;
        Ok(format!(
            "{SHARE_TICKET_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(json)
        ))
    }

    /// Parses an `nnd1:<payload>` share ticket and strictly validates the embedded
    /// `EndpointIdentity`.
    pub fn decode(raw: &str) -> Result<Self, AppError> {
        let trimmed = raw.trim();
        let Some(encoded) = trimmed.strip_prefix(SHARE_TICKET_PREFIX) else {
            return Err(AppError::InvalidState(
                "Share tickets must start with nnd1:".to_owned(),
            ));
        };
        let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|err| {
            AppError::InvalidState(format!("Invalid share ticket Base64 format: {err}"))
        })?;
        let ticket: Self = serde_json::from_slice(&bytes).map_err(|err| {
            AppError::InvalidState(format!("Invalid share ticket content: {err}"))
        })?;
        // Re-validates the node identity format, so deserialized input always satisfies domain
        // invariants.
        EndpointIdentity::parse(ticket.address.endpoint_id.as_str())?;
        Ok(ticket)
    }
}

/// Device directory orchestration service: coordinates the persisted device book, live mDNS LAN
/// discovery and Wake-on-LAN.
pub struct DeviceDirectoryService {
    repository: Arc<dyn DeviceRepository>,
    lan_discovery: Option<Arc<dyn LanDiscovery>>,
    wol: Option<Arc<dyn WakeOnLanPort>>,
}

impl DeviceDirectoryService {
    /// Builds the device directory service, with optional LAN discovery and WoL ports injected.
    pub fn new(
        repository: Arc<dyn DeviceRepository>,
        lan_discovery: Option<Arc<dyn LanDiscovery>>,
        wol: Option<Arc<dyn WakeOnLanPort>>,
    ) -> Self {
        Self {
            repository,
            lan_discovery,
            wol,
        }
    }

    /// Returns the merged view of the persisted device book and live mDNS LAN devices:
    /// the same `EndpointIdentity` is deduplicated automatically, and saved devices are updated to
    /// online with their LAN direct addresses.
    pub async fn list_merged_devices(&self) -> Result<Vec<Device>, AppError> {
        let saved = self.repository.list_devices().await?;
        let mut by_endpoint: BTreeMap<EndpointIdentity, Device> = BTreeMap::new();
        for device in saved {
            by_endpoint.insert(device.endpoint_id.clone(), device);
        }

        if let Some(discovery) = &self.lan_discovery {
            for peer in discovery.discovered_peers().await? {
                let clean_lan_name = crate::ports::storage::clean_peer_display_name_for_os(
                    &peer.device_name,
                    peer.os,
                );
                if let Some(existing) = by_endpoint.get_mut(&peer.endpoint_id) {
                    existing.mark_online(peer.addresses, peer.discovered_at);
                    if crate::ports::storage::is_placeholder_device_name(&existing.name)
                        && !crate::ports::storage::is_placeholder_device_name(&peer.device_name)
                        && existing.name != clean_lan_name
                    {
                        existing.name = clean_lan_name;
                        self.repository.save_device_details(existing).await?;
                    }
                } else if let Ok(mut discovered) = Device::new(
                    clean_lan_name,
                    peer.endpoint_id.clone(),
                    peer.os,
                    peer.discovered_at,
                ) {
                    let identity = blake3::hash(peer.endpoint_id.as_str().as_bytes());
                    discovered.id = DeviceId(Uuid::from_bytes(
                        *identity
                            .as_bytes()
                            .first_chunk()
                            .expect("BLAKE3 is fixed at 32 bytes"),
                    ));
                    discovered.discovery_source = DeviceDiscoverySource::LanMdns;
                    discovered.status = DeviceStatus::Online;
                    discovered.lan_addresses = peer.addresses;
                    discovered.last_seen_at = Some(peer.discovered_at);
                    by_endpoint.insert(peer.endpoint_id, discovered);
                }
            }
        }

        let mut merged: Vec<Device> = by_endpoint.into_values().collect();
        merged.sort_by(|lhs, rhs| {
            rhs.favorite
                .cmp(&lhs.favorite)
                .then_with(|| {
                    (rhs.status == DeviceStatus::Online).cmp(&(lhs.status == DeviceStatus::Online))
                })
                .then_with(|| lhs.name.to_lowercase().cmp(&rhs.name.to_lowercase()))
        });
        Ok(merged)
    }

    /// Adds a new device to the device book; returns `AppError::Conflict` if the same
    /// `EndpointIdentity` already exists, preventing duplicates.
    pub async fn add_device(
        &self,
        name: impl Into<String>,
        endpoint_id: EndpointIdentity,
        os: DeviceOs,
    ) -> Result<Device, AppError> {
        if self
            .repository
            .find_by_endpoint(&endpoint_id)
            .await?
            .is_some()
        {
            return Err(AppError::Conflict(format!(
                "Node {} already exists in the device list",
                endpoint_id.short_label()
            )));
        }
        let device = Device::new(name, endpoint_id, os, Utc::now())?;
        self.repository.save_device(&device).await?;
        Ok(device)
    }

    /// Renames a device and persists the update.
    pub async fn rename_device(
        &self,
        device_id: DeviceId,
        new_name: impl Into<String>,
    ) -> Result<Device, AppError> {
        let mut device = self.load_required_device(device_id).await?;
        device.rename(new_name, Utc::now())?;
        self.repository.save_device_details(&device).await?;
        Ok(device)
    }

    /// Toggles a device's favourite flag and persists it.
    pub async fn set_favorite(
        &self,
        device_id: DeviceId,
        favorite: bool,
    ) -> Result<Device, AppError> {
        let mut device = self.load_required_device(device_id).await?;
        device.favorite = favorite;
        device.updated_at = Utc::now();
        self.repository.save_device_details(&device).await?;
        Ok(device)
    }

    /// Configures or removes a device's Wake-on-LAN parameters.
    pub async fn configure_wol(
        &self,
        device_id: DeviceId,
        wol: Option<WakeOnLanConfig>,
    ) -> Result<Device, AppError> {
        let mut device = self.load_required_device(device_id).await?;
        device.set_wol(wol, Utc::now())?;
        self.repository.save_device_details(&device).await?;
        Ok(device)
    }

    /// Adds or overwrites a device's quick-launch quality preset.
    pub async fn upsert_quick_launch_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, AppError> {
        let mut device = self.load_required_device(device_id).await?;
        device.upsert_preset(preset, Utc::now())?;
        self.repository.save_device_details(&device).await?;
        Ok(device)
    }

    /// Deletes a quick-launch preset from a device.
    pub async fn remove_quick_launch_preset(
        &self,
        device_id: DeviceId,
        preset_id: Uuid,
    ) -> Result<Device, AppError> {
        let mut device = self.load_required_device(device_id).await?;
        if !device.remove_preset(preset_id, Utc::now()) {
            return Err(AppError::NotFound(format!("Preset {preset_id} not found")));
        }
        self.repository.save_device_details(&device).await?;
        Ok(device)
    }

    /// The random ID of a discovery record may change on refresh, so the saved node's primary key
    /// always wins.
    pub async fn ensure_device_persisted(&self, device: &Device) -> Result<DeviceId, AppError> {
        if device.discovery_source != DeviceDiscoverySource::LanMdns {
            return Ok(self.load_required_device(device.id).await?.id);
        }
        let mut saved = device.clone();
        saved.discovery_source = DeviceDiscoverySource::Saved;
        self.repository.ensure_device_persisted(&saved).await
    }

    /// Duplicate check, quota check and insert all happen under the write lock, never writing back
    /// a stale aggregate.
    pub async fn upsert_quick_launch_app(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<Device, AppError> {
        self.repository
            .upsert_quick_app_atomic(device_id, app)
            .await
    }

    /// Multi-select add shares one commit, and the whole batch rolls back when over quota.
    pub async fn batch_add_quick_apps(
        &self,
        id: DeviceId,
        apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, AppError> {
        self.repository.batch_add_quick_apps_atomic(id, apps).await
    }

    /// Hands the full ordering to the repository, which decides under its lock whether it is stale.
    pub async fn reorder_quick_apps(
        &self,
        id: DeviceId,
        mode: QuickAppLaunchMode,
        ids: &[Uuid],
    ) -> Result<Device, AppError> {
        self.repository
            .reorder_quick_apps_atomic(id, mode, ids)
            .await
    }

    /// The tab is a single-column preference, so switching it does not re-save the aggregate.
    pub async fn set_device_last_app_tab(
        &self,
        id: DeviceId,
        tab: QuickAppLaunchMode,
    ) -> Result<Device, AppError> {
        self.repository
            .set_device_last_app_tab_atomic(id, tab)
            .await
    }

    /// The repository deletes by row number, keeping the other tab and concurrently added entries.
    pub async fn remove_quick_launch_app(
        &self,
        device_id: DeviceId,
        app_id: Uuid,
    ) -> Result<Device, AppError> {
        self.repository
            .remove_quick_app_atomic(device_id, app_id)
            .await
    }

    /// Deletes a device from the device book.
    pub async fn delete_device(&self, device_id: DeviceId) -> Result<bool, AppError> {
        self.repository.delete_device(device_id).await
    }

    /// Sends a LAN magic packet to an offline device that has WoL configured.
    pub async fn wake_device(&self, device_id: DeviceId) -> Result<(), AppError> {
        let wol_port = self.wol.as_ref().ok_or_else(|| {
            AppError::InvalidState(
                "No Wake-on-LAN port was injected in this environment".to_owned(),
            )
        })?;
        let device = self.load_required_device(device_id).await?;
        let config = device.wol.as_ref().ok_or_else(|| {
            AppError::InvalidState(
                "This device has no Wake-on-LAN MAC address configured".to_owned(),
            )
        })?;
        config.validate()?;
        wol_port.send_magic_packet(config).await
    }

    /// Builds the `nnd1:` share ticket for this machine or a target device.
    pub fn generate_share_ticket(
        &self,
        address: PeerAddress,
        device_name: Option<String>,
        os: Option<DeviceOs>,
    ) -> Result<String, AppError> {
        ShareTicket {
            address,
            device_name,
            os,
        }
        .encode()
    }

    /// Parses an `nnd1:` share ticket or bare `EndpointIdentity` pasted by the user.
    pub fn parse_connect_target(&self, raw: &str) -> Result<ShareTicket, AppError> {
        let trimmed = raw.trim();
        if trimmed.starts_with(SHARE_TICKET_PREFIX) {
            ShareTicket::decode(trimmed)
        } else {
            let endpoint_id = EndpointIdentity::parse(trimmed)?;
            Ok(ShareTicket {
                address: PeerAddress::from_endpoint(endpoint_id),
                device_name: None,
                os: None,
            })
        }
    }

    /// Reads a device record that must exist, returning a strongly typed `AppError::NotFound` when
    /// missing.
    async fn load_required_device(&self, device_id: DeviceId) -> Result<Device, AppError> {
        self.repository
            .get_device(device_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("Device {device_id} not found")))
    }
}
