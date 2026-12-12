//! 设备簿用例服务：CRUD、局域网 mDNS 合并视图、快速启动预设管理、WoL 唤醒与 `nnd1:` 分享票据编解码。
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

/// NNDesk 去中心化协助分享票据文本前缀。
pub const SHARE_TICKET_PREFIX: &str = "nnd1:";

/// 可复制粘贴的去中心化远程协助票据，包含节点地址、可选设备名与操作系统提示。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShareTicket {
    pub address: PeerAddress,
    pub device_name: Option<String>,
    pub os: Option<DeviceOs>,
}

impl ShareTicket {
    /// 将分享票据编码为紧凑 URL-safe `nnd1:<payload>` 字符串，供远程协助页一键复制。
    pub fn encode(&self) -> Result<String, AppError> {
        let json = serde_json::to_vec(self)
            .map_err(|err| AppError::Internal(format!("序列化分享票据失败：{err}")))?;
        Ok(format!(
            "{SHARE_TICKET_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(json)
        ))
    }

    /// 解析 `nnd1:<payload>` 分享票据，并严格校验内嵌 `EndpointIdentity` 合法性。
    pub fn decode(raw: &str) -> Result<Self, AppError> {
        let trimmed = raw.trim();
        let Some(encoded) = trimmed.strip_prefix(SHARE_TICKET_PREFIX) else {
            return Err(AppError::InvalidState(
                "分享票据必须以 nnd1: 开头".to_owned(),
            ));
        };
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|err| AppError::InvalidState(format!("分享票据 Base64 格式错误：{err}")))?;
        let ticket: Self = serde_json::from_slice(&bytes)
            .map_err(|err| AppError::InvalidState(format!("分享票据内容无效：{err}")))?;
        // 再次验证节点标识格式，确保反序列化输入始终满足领域不变量。
        EndpointIdentity::parse(ticket.address.endpoint_id.as_str())?;
        Ok(ticket)
    }
}

/// 设备目录编排服务：统一协调持久化设备簿、实时 mDNS 局域网发现与 Wake-on-LAN 唤醒。
pub struct DeviceDirectoryService {
    repository: Arc<dyn DeviceRepository>,
    lan_discovery: Option<Arc<dyn LanDiscovery>>,
    wol: Option<Arc<dyn WakeOnLanPort>>,
}

impl DeviceDirectoryService {
    /// 构造设备目录服务，支持注入可选的局域网发现与 WoL 端口。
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

    /// 返回持久化设备簿与实时 mDNS 局域网设备的合并视图：
    /// 相同 `EndpointIdentity` 自动去重，已保存设备同步更新为在线并附带局域网直连地址。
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
                            .expect("BLAKE3 固定 32 字节"),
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

    /// 添加新设备到设备簿；若已存在相同 `EndpointIdentity` 则返回 `AppError::Conflict` 防止重复条目。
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
                "节点 {} 已存在于设备簿中",
                endpoint_id.short_label()
            )));
        }
        let device = Device::new(name, endpoint_id, os, Utc::now())?;
        self.repository.save_device(&device).await?;
        Ok(device)
    }

    /// 重命名指定设备并持久化更新。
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

    /// 切换设备收藏标记并持久化。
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

    /// 配置或移除设备的局域网唤醒（WoL）参数。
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

    /// 新增或覆盖更新设备的快速启动画质预设。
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

    /// 删除设备的指定快速启动预设。
    pub async fn remove_quick_launch_preset(
        &self,
        device_id: DeviceId,
        preset_id: Uuid,
    ) -> Result<Device, AppError> {
        let mut device = self.load_required_device(device_id).await?;
        if !device.remove_preset(preset_id, Utc::now()) {
            return Err(AppError::NotFound(format!("未找到预设 {preset_id}")));
        }
        self.repository.save_device_details(&device).await?;
        Ok(device)
    }

    /// 发现记录的随机 ID 可能随刷新改变，始终以已保存节点的主键为准。
    pub async fn ensure_device_persisted(&self, device: &Device) -> Result<DeviceId, AppError> {
        if device.discovery_source != DeviceDiscoverySource::LanMdns {
            return Ok(self.load_required_device(device.id).await?.id);
        }
        let mut saved = device.clone();
        saved.discovery_source = DeviceDiscoverySource::Saved;
        self.repository.ensure_device_persisted(&saved).await
    }

    /// 写锁内完成查重、额度检查与插入，不再回写过期聚合。
    pub async fn upsert_quick_launch_app(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<Device, AppError> {
        self.repository
            .upsert_quick_app_atomic(device_id, app)
            .await
    }

    /// 多选添加共用一次提交，超额时整批回滚。
    pub async fn batch_add_quick_apps(
        &self,
        id: DeviceId,
        apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, AppError> {
        self.repository.batch_add_quick_apps_atomic(id, apps).await
    }

    /// 将完整排序交给持锁的仓储判定是否过期。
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

    /// 页签是单列偏好，切换时不重新保存聚合。
    pub async fn set_device_last_app_tab(
        &self,
        id: DeviceId,
        tab: QuickAppLaunchMode,
    ) -> Result<Device, AppError> {
        self.repository
            .set_device_last_app_tab_atomic(id, tab)
            .await
    }

    /// 由仓储按行号删除，保留另一页签及并发新增项。
    pub async fn remove_quick_launch_app(
        &self,
        device_id: DeviceId,
        app_id: Uuid,
    ) -> Result<Device, AppError> {
        self.repository
            .remove_quick_app_atomic(device_id, app_id)
            .await
    }

    /// 从设备簿删除设备。
    pub async fn delete_device(&self, device_id: DeviceId) -> Result<bool, AppError> {
        self.repository.delete_device(device_id).await
    }

    /// 向配置了 WoL 的离线设备发送局域网魔术包。
    pub async fn wake_device(&self, device_id: DeviceId) -> Result<(), AppError> {
        let wol_port = self
            .wol
            .as_ref()
            .ok_or_else(|| AppError::InvalidState("当前环境未注入 Wake-on-LAN 端口".to_owned()))?;
        let device = self.load_required_device(device_id).await?;
        let config = device.wol.as_ref().ok_or_else(|| {
            AppError::InvalidState("该设备尚未配置 Wake-on-LAN MAC 地址".to_owned())
        })?;
        config.validate()?;
        wol_port.send_magic_packet(config).await
    }

    /// 构造本机或目标设备的 `nnd1:` 分享票据。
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

    /// 解析用户粘贴的 `nnd1:` 分享票据或裸 `EndpointIdentity`。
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

    /// 读取必需存在的设备记录，缺失时返回强类型 `AppError::NotFound`。
    async fn load_required_device(&self, device_id: DeviceId) -> Result<Device, AppError> {
        self.repository
            .get_device(device_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("未找到设备 {device_id}")))
    }
}
