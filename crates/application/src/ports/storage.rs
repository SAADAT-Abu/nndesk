//! 持久化与密钥保险库端口 Trait：设备簿仓储、乐观 revision 设置存储与加密 SecretVault。
//!
//! @author kongweiguang

use nndesk_domain::{
    AccessPolicy, Device, DeviceId, DeviceOs, EndpointIdentity, QuickAppLaunchMode, QuickLaunchApp,
    StreamProfile,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{error::AppError, ports::transport::RelayPolicy};

/// 应用外观主题偏好，对应 `design.md` 浅色/深色/跟随系统三态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ThemePreference {
    Light,
    Dark,
    #[default]
    System,
}

/// 应用全局可持久化设置模型，携带单调 `revision` 用于并发写门禁与异常保留草稿。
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

/// 根据远端设备操作系统返回人类可读的友好占位展示名（绝不把裸 UUID 或截断公钥哈希当设备名）。
///
/// 该名称会被 `is_placeholder_device_name` 识别为占位值：一旦设备上线通过云端注册、mDNS
/// 或 `HostInfo` 握手通告真实计算机名，系统会自动无感自愈替换为真实主机名。
pub const fn default_device_display_name(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::Windows => "Windows 设备",
        DeviceOs::MacOs => "macOS 设备",
        DeviceOs::Linux => "Linux 设备",
        DeviceOs::Unknown => "未命名设备",
    }
}

/// 判断给定设备名称是否为空白、默认未自定义占位值、截断哈希短码、裸长十六进制 ID / UUID
/// 或按系统生成的友好未命名占位名。
///
/// 用于启动配置自迁移、`HostInfo` 远端真实主机名自愈及云同步防占位名倒退覆盖，绝不误判用户主动设置的真实备注名。
pub fn is_placeholder_device_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("NNDesk-Host")
        || trimmed.eq_ignore_ascii_case("nnDesk")
        || matches!(
            trimmed,
            "Windows 设备" | "macOS 设备" | "Linux 设备" | "未命名设备"
        )
    {
        return true;
    }
    // 识别 EndpointIdentity::short_label() 生成的形如 `16552b…2ae7` 或 ASCII `16552b...2ae7` 的截断短码占位名。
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
    // 识别裸 36 位标准 UUID（xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx）或 >=32 位纯十六进制节点 ID。
    if is_raw_uuid_or_hex_id(trimmed) {
        return true;
    }
    false
}

/// 判断文本是否为裸 UUID 或长十六进制公钥/节点 ID，防止技术标识误作可读设备名称。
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

/// 按操作系统清洗入站或远端通告的对端展示名称：有效真实主机名裁剪空白并限长 64 字符，
/// 占位名/UUID/哈希短码统一回退为可读的系统友好占位名，彻底杜绝设备列表出现 UUID 乱码。
pub fn clean_peer_display_name_for_os(raw: &str, os: DeviceOs) -> String {
    let trimmed = raw.trim();
    if is_placeholder_device_name(trimmed) {
        default_device_display_name(os).to_owned()
    } else {
        trimmed.chars().take(64).collect()
    }
}

/// 清洗入站或远端通告的对端展示名称（未知操作系统兼容入口）：有效真实主机名限长 64 字符，
/// 占位名统一回退为可读默认名称（不再回退为截断十六进制短码）。
pub fn clean_peer_display_name(raw: &str, _fallback_endpoint: &EndpointIdentity) -> String {
    clean_peer_display_name_for_os(raw, DeviceOs::Unknown)
}

/// 设备簿持久化仓储端口（SQLite 实现位于 `nndesk-infrastructure`）。
#[async_trait::async_trait]
pub trait DeviceRepository: Send + Sync {
    /// 列出全部已保存设备。
    async fn list_devices(&self) -> Result<Vec<Device>, AppError>;

    /// 按主键读取单个设备。
    async fn get_device(&self, id: DeviceId) -> Result<Option<Device>, AppError>;

    /// 按 `EndpointIdentity` 查找已保存设备，用于 mDNS 去重与信任匹配。
    async fn find_by_endpoint(
        &self,
        endpoint_id: &EndpointIdentity,
    ) -> Result<Option<Device>, AppError>;

    /// 新增或覆盖保存设备聚合。
    async fn save_device(&self, device: &Device) -> Result<(), AppError>;

    /// 普通资料编辑不得把旧快照中的应用覆盖回库；无独立子表的实现可复用聚合保存。
    async fn save_device_details(&self, device: &Device) -> Result<(), AppError> {
        self.save_device(device).await
    }

    /// 按节点幂等认领临时设备，禁止用发现快照覆盖已保存设备。
    async fn ensure_device_persisted(&self, device: &Device) -> Result<DeviceId, AppError> {
        if let Some(saved) = self.find_by_endpoint(&device.endpoint_id).await? {
            return Ok(saved.id);
        }
        self.save_device(device).await?;
        Ok(device.id)
    }

    /// 单条与批量共用同一事务入口，避免额度校验分叉。
    async fn upsert_quick_app_atomic(
        &self,
        id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<Device, AppError> {
        self.batch_add_quick_apps_atomic(id, vec![app]).await
    }

    /// 未实现事务的仓储明确拒绝写入，不能退回有丢更新风险的读改写。
    async fn batch_add_quick_apps_atomic(
        &self,
        _id: DeviceId,
        _apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, AppError> {
        Err(AppError::InvalidState("仓储不支持原子添加应用".into()))
    }

    /// 仅删除目标行，并压紧所属模式的序号。
    async fn remove_quick_app_atomic(
        &self,
        _id: DeviceId,
        _app_id: Uuid,
    ) -> Result<Device, AppError> {
        Err(AppError::InvalidState("仓储不支持原子删除应用".into()))
    }

    /// 排序需在写锁内核对完整列表，防止过期排序丢失并发新增项。
    async fn reorder_quick_apps_atomic(
        &self,
        _id: DeviceId,
        _mode: QuickAppLaunchMode,
        _ordered_ids: &[Uuid],
    ) -> Result<Device, AppError> {
        Err(AppError::InvalidState("仓储不支持原子排序应用".into()))
    }

    /// 页签独立于应用列表，不能触发任何应用重写。
    async fn set_device_last_app_tab_atomic(
        &self,
        _id: DeviceId,
        _tab: QuickAppLaunchMode,
    ) -> Result<Device, AppError> {
        Err(AppError::InvalidState("仓储不支持记忆应用页签".into()))
    }

    /// 按主键删除设备；不存在时返回 `Ok(false)`。
    async fn delete_device(&self, id: DeviceId) -> Result<bool, AppError>;
}

/// 原子配置存储端口（TOML 原子替换 + revision 并发门禁）。
#[async_trait::async_trait]
pub trait SettingsStore: Send + Sync {
    /// 加载当前已持久化设置，首次运行不存在文件时返回默认值。
    async fn load(&self) -> Result<AppSettings, AppError>;

    /// 仅当磁盘当前 `revision == expected_revision` 时原子写入并递增 `revision`，否则返回 `AppError::Conflict`。
    async fn save_if_revision_matches(
        &self,
        settings: &AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, AppError>;
}

/// 敏感凭据加密保险库端口（用于安全保存节点 Ed25519 私钥与无人值守密码哈希，严禁明文落盘）。
#[async_trait::async_trait]
pub trait SecretVault: Send + Sync {
    /// 安全写入指定键对应的机密字节。
    async fn store_secret(&self, key: &str, secret: &[u8]) -> Result<(), AppError>;

    /// 读取指定键对应的机密字节；不存在返回 `Ok(None)`。
    async fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, AppError>;

    /// 删除指定键对应的机密条目。
    async fn delete_secret(&self, key: &str) -> Result<(), AppError>;
}
