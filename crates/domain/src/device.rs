//! 设备聚合与网络标识值对象：涵盖 `EndpointIdentity`、WoL 魔术包、快速启动预设与设备簿不变量。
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

/// 单台设备允许保存的最大快速启动预设数量，防止界面与存储无界膨胀。
pub const MAX_QUICK_LAUNCH_PRESETS: usize = 16;

/// 每台设备的每个启动模式独享额度，切换模式不挤占另一列表。
pub const MAX_QUICK_LAUNCH_APPS: usize = 24;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuickAppLaunchMode {
    #[default]
    DesktopQuick,
    StandaloneApp,
}

impl QuickAppLaunchMode {
    /// 固定持久化拼写，避免重命名 Rust 枚举破坏旧设备簿。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DesktopQuick => "desktop_quick",
            Self::StandaloneApp => "standalone_app",
        }
    }
}

/// 设备簿条目的稳定主键。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct DeviceId(pub Uuid);

impl DeviceId {
    /// 生成新的随机设备主键，用于首次保存设备或离线导入。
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

/// 对端 Iroh 节点的规范化公钥标识，保持领域层不直接耦合 `iroh` 具体类型。
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EndpointIdentity(String);

impl EndpointIdentity {
    /// 校验并规范化节点标识：去除首尾空白，拒绝空串、空白字符及非 ASCII 标识字符。
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, DomainError> {
        let trimmed = raw.as_ref().trim();
        if trimmed.len() < 8 || trimmed.len() > 128 {
            return Err(DomainError::invalid_argument(
                "endpoint_id",
                "长度必须在 8 到 128 个字符之间",
            ));
        }
        if !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(DomainError::invalid_argument(
                "endpoint_id",
                "仅允许 ASCII 字母、数字、'-' 与 '_'",
            ));
        }
        Ok(Self(trimmed.to_ascii_lowercase()))
    }

    /// 返回规范化后的字符串切片，供传输层解析为 `iroh::EndpointId` 或 UI 复制展示。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 生成紧凑短标签（前 6 位 + 省略号 + 后 4 位），供侧栏和胶囊徽标展示而不撑爆布局。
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

/// 远端设备操作系统类型，用于在侧栏显示 OS 徽标及指导按键映射策略。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DeviceOs {
    Windows,
    MacOs,
    Linux,
    #[default]
    Unknown,
}

/// 设备当前在线可达状态，严禁伪造在线态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DeviceStatus {
    Online,
    #[default]
    Offline,
    Busy,
}

/// 设备条目来源，区分已持久保存设备、局域网 mDNS 发现设备与临时协助目标。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum DeviceDiscoverySource {
    #[default]
    Saved,
    LanMdns,
    QuickAssist,
}

/// 6 字节以太网 MAC 地址值对象，封装格式解析与 Wake-on-LAN 魔术包构造。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct MacAddress(pub [u8; 6]);

impl MacAddress {
    /// 解析标准 `AA:BB:CC:DD:EE:FF` 或 `AA-BB-CC-DD-EE-FF` 格式的 MAC 地址。
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let trimmed = raw.trim();
        let separator = if trimmed.contains(':') {
            ':'
        } else if trimmed.contains('-') {
            '-'
        } else {
            return Err(DomainError::invalid_argument(
                "mac_address",
                "必须使用 ':' 或 '-' 分隔 6 组十六进制字节",
            ));
        };
        let parts: Vec<&str> = trimmed.split(separator).collect();
        if parts.len() != 6 {
            return Err(DomainError::invalid_argument(
                "mac_address",
                "必须包含恰好 6 组字节",
            ));
        }
        let mut bytes = [0u8; 6];
        for (slot, part) in bytes.iter_mut().zip(parts.iter()) {
            if part.len() != 2 {
                return Err(DomainError::invalid_argument(
                    "mac_address",
                    "每组字节必须为两位十六进制字符",
                ));
            }
            *slot = u8::from_str_radix(part, 16).map_err(|_| {
                DomainError::invalid_argument("mac_address", "包含非法十六进制字符")
            })?;
        }
        Ok(Self(bytes))
    }

    /// 构造标准 102 字节 Wake-on-LAN 魔术包（6 字节 0xFF 前导 + 16 次 MAC 重复）。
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

/// 局域网唤醒（Wake-on-LAN）配置，绑定目标 MAC、广播地址与 UDP 端口（默认 9）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WakeOnLanConfig {
    pub mac_address: MacAddress,
    pub broadcast_addr: String,
    pub port: u16,
}

impl WakeOnLanConfig {
    /// 创建带标准广播地址与端口 9 的 WoL 配置。
    pub fn new(mac_address: MacAddress) -> Self {
        Self {
            mac_address,
            broadcast_addr: "255.255.255.255".to_owned(),
            port: 9,
        }
    }

    /// 校验广播地址非空且端口不为 0，防止运行时无效发送。
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.broadcast_addr.trim().is_empty() {
            return Err(DomainError::invalid_argument(
                "broadcast_addr",
                "广播地址不能为空",
            ));
        }
        if self.port == 0 {
            return Err(DomainError::invalid_argument("port", "WoL 端口不能为 0"));
        }
        Ok(())
    }
}

/// 绑定特定画质档位、访问模式与目标显示器的快速启动预设。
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
    /// 校验预设名称与内嵌串流配置均合法，防止把损坏预设写入设备簿。
    pub fn validate(&self) -> Result<(), DomainError> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 48 {
            return Err(DomainError::invalid_argument(
                "preset.name",
                "预设名称长度必须在 1 到 48 个字符之间",
            ));
        }
        self.profile.validate()
    }
}

/// 绑定远端可执行程序路径的快速启动应用条目，供主控制台设备详情页一键进入桌面并拉起应用。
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
    /// 旧目录没有稳定标识，以路径补齐匹配；不能让两个空标识互相命中。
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

    /// 校验快速启动应用名称与可执行路径非空且长度受控，防止恶意超长参数污染设备簿。
    pub fn validate(&self) -> Result<(), DomainError> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            return Err(DomainError::invalid_argument(
                "quick_app.name",
                "应用名称长度必须在 1 到 64 个字符之间",
            ));
        }
        let path = self.executable_path.trim();
        if path.is_empty() || path.chars().count() > 512 {
            return Err(DomainError::invalid_argument(
                "quick_app.executable_path",
                "应用路径长度必须在 1 到 512 个字符之间",
            ));
        }
        if self.args.len() > 32 {
            return Err(DomainError::invalid_argument(
                "quick_app.args",
                "启动参数数量不能超过 32 项",
            ));
        }
        Ok(())
    }
}

/// 设备簿中的远端设备聚合根，负责维护名称、WoL 配置、快速启动应用与预设的一致性不变量。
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
    /// 创建新设备聚合，统一校验设备名称并初始化默认均衡画质档位。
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

    /// 重命名设备并刷新修改时间，拒绝空白或超长名称。
    pub fn rename(
        &mut self,
        name: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        self.name = normalize_device_name(name.into())?;
        self.updated_at = now;
        Ok(())
    }

    /// 更新设备默认串流画质档位，先做范围校验再提交变更。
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

    /// 设置或清除局域网唤醒配置；设置时校验广播地址与端口有效性。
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

    /// 新增或按 ID 覆盖快速启动预设，同时限制单设备预设总数避免界面溢出。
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
                    reason: format!("单台设备最多保留 {MAX_QUICK_LAUNCH_PRESETS} 个快速启动预设"),
                });
            }
            self.presets.push(preset);
        }
        self.updated_at = now;
        Ok(())
    }

    /// 按主键移除快速启动预设，返回是否确实移除了条目。
    pub fn remove_preset(&mut self, preset_id: Uuid, now: DateTime<Utc>) -> bool {
        let before = self.presets.len();
        self.presets.retain(|item| item.id != preset_id);
        let removed = self.presets.len() != before;
        if removed {
            self.updated_at = now;
        }
        removed
    }

    /// 保留列表内的相对次序，不向调用者暴露可绕过容量约束的可变引用。
    pub fn quick_apps_for_mode(
        &self,
        mode: QuickAppLaunchMode,
    ) -> impl Iterator<Item = &QuickLaunchApp> {
        self.quick_apps
            .iter()
            .filter(move |item| item.launch_mode == mode)
    }

    /// 只接受完整排列，拒绝过期拖动覆盖期间新增的条目，且不移动另一模式的槽位。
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
                reason: "应用列表已变化或排序包含重复项".to_owned(),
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

    /// 同模式按行号、稳定标识或路径匹配并保留原行号；跨模式共享软件但不共享行号。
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
                reason: "应用标识与路径命中了不同条目".to_owned(),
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
                    reason: format!("每个模式最多保留 {MAX_QUICK_LAUNCH_APPS} 个快速启动应用"),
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

    /// 用全局唯一行号删除，避免按共享的软件标识误删另一模式的条目。
    pub fn remove_quick_app(&mut self, app_id: Uuid, now: DateTime<Utc>) -> bool {
        let before = self.quick_apps.len();
        self.quick_apps.retain(|item| item.id != app_id);
        let removed = self.quick_apps.len() != before;
        if removed {
            self.updated_at = now;
        }
        removed
    }

    /// 标记设备在线并记录最近活跃时间与局域网直连地址列表。
    pub fn mark_online(&mut self, lan_addresses: Vec<String>, now: DateTime<Utc>) {
        self.status = DeviceStatus::Online;
        self.lan_addresses = lan_addresses;
        self.last_seen_at = Some(now);
        self.updated_at = now;
    }

    /// 标记设备离线，保留 `last_seen_at` 供离线 Hero 卡片展示最后在线时间。
    pub fn mark_offline(&mut self, now: DateTime<Utc>) {
        self.status = DeviceStatus::Offline;
        self.updated_at = now;
    }
}

/// 统一裁剪并校验设备名称，保证侧栏与会话标题栏不出现空名称或异常超长文本。
fn normalize_device_name(raw: String) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return Err(DomainError::invalid_argument(
            "device.name",
            "设备名称长度必须在 1 到 64 个字符之间",
        ));
    }
    Ok(trimmed.to_owned())
}
