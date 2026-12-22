//! SQLite 设备簿行结构解码、枚举编码与持久化前校验辅助模块。
//!
//! @author kongweiguang

use chrono::{DateTime, Utc};
use nndesk_application::AppError;
use nndesk_domain::{
    AccessMode, Device, DeviceDiscoverySource, DeviceId, DeviceOs, DeviceStatus, EndpointIdentity,
    MacAddress, QuickAppLaunchMode, QuickLaunchApp, QuickLaunchPreset, StreamProfile,
    WakeOnLanConfig,
    device::{MAX_QUICK_LAUNCH_APPS, MAX_QUICK_LAUNCH_PRESETS},
};
use rusqlite::{Connection, ErrorCode, params};
use uuid::Uuid;

use crate::error::InfraError;

/// 原始设备表行结构，便于与关联的 `quick_launch_presets` 两段无 N+1 拼装。
pub(crate) struct RawDeviceRow {
    pub id: String,
    pub name: String,
    pub endpoint_id: String,
    pub os: String,
    pub status: String,
    pub discovery_source: String,
    pub favorite: i64,
    pub lan_addresses_json: String,
    pub last_seen_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub wol_mac: Option<String>,
    pub wol_broadcast_addr: Option<String>,
    pub wol_port: Option<i64>,
    pub default_profile_json: String,
    pub notes: Option<String>,
    pub last_app_tab: String,
}

/// 持久化前再次校验设备名称、WoL、默认画质与每个预设，防止绕过领域构造函数写入脏数据。
pub(crate) fn validate_device_for_persistence(device: &Device) -> Result<(), AppError> {
    if device.name.trim().is_empty() || device.name.chars().count() > 64 {
        return Err(InfraError::invalid_input("device.name", "Invalid device name length").into());
    }
    if device.presets.len() > MAX_QUICK_LAUNCH_PRESETS {
        return Err(InfraError::invalid_input(
            "presets",
            format!(
                "A single device can save at most {MAX_QUICK_LAUNCH_PRESETS} quick launch presets"
            ),
        )
        .into());
    }
    device.default_profile.validate()?;
    if let Some(wol) = &device.wol {
        wol.validate()?;
    }
    for preset in &device.presets {
        preset.validate()?;
    }
    if [
        QuickAppLaunchMode::DesktopQuick,
        QuickAppLaunchMode::StandaloneApp,
    ]
    .into_iter()
    .any(|mode| device.quick_apps_for_mode(mode).count() > MAX_QUICK_LAUNCH_APPS)
    {
        return Err(InfraError::invalid_input(
            "quick_apps",
            format!("Each mode can save at most {MAX_QUICK_LAUNCH_APPS} quick launch apps"),
        )
        .into());
    }
    for app in &device.quick_apps {
        app.validate()?;
    }
    Ok(())
}

/// 将 SQLite 写入错误分类为并发/唯一键冲突与一般数据库故障。
pub(crate) fn map_sqlite_write_error(context: &'static str, error: rusqlite::Error) -> InfraError {
    if let rusqlite::Error::SqliteFailure(ffi_err, _) = &error
        && matches!(ffi_err.code, ErrorCode::ConstraintViolation)
    {
        return InfraError::Conflict {
            reason: format!("{context} hit a unique or integrity constraint conflict: {error}"),
        };
    }
    InfraError::database(context, error.to_string())
}

/// 规范化可选分组名：去空白、空串视为取消分组，并限制长度在 48 字符以内。
pub(crate) fn normalize_group_name(
    group_name: Option<String>,
) -> Result<Option<String>, InfraError> {
    let Some(raw) = group_name else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > 48 {
        return Err(InfraError::invalid_input(
            "group_name",
            "The device group name cannot exceed 48 characters",
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// 执行设备主表查询并按收藏与名称稳定排序返回原始行。
pub(crate) fn load_device_rows_with_filter(
    conn: &Connection,
    where_clause: &str,
    bind_param: Option<&str>,
) -> Result<Vec<RawDeviceRow>, InfraError> {
    let sql = format!(
        "SELECT id, name, endpoint_id, os, status, discovery_source, favorite,
                lan_addresses_json, last_seen_at, created_at, updated_at,
                wol_mac, wol_broadcast_addr, wol_port, default_profile_json, notes, last_app_tab
         FROM devices
         {where_clause}
         ORDER BY favorite DESC, name COLLATE NOCASE ASC, id ASC"
    );
    let mut stmt = conn.prepare(&sql).map_err(|err| {
        InfraError::database("Preparing the device query statement", err.to_string())
    })?;

    let mapper = |row: &rusqlite::Row<'_>| -> rusqlite::Result<RawDeviceRow> {
        Ok(RawDeviceRow {
            id: row.get(0)?,
            name: row.get(1)?,
            endpoint_id: row.get(2)?,
            os: row.get(3)?,
            status: row.get(4)?,
            discovery_source: row.get(5)?,
            favorite: row.get(6)?,
            lan_addresses_json: row.get(7)?,
            last_seen_at: row.get(8)?,
            created_at: row.get(9)?,
            updated_at: row.get(10)?,
            wol_mac: row.get(11)?,
            wol_broadcast_addr: row.get(12)?,
            wol_port: row.get(13)?,
            default_profile_json: row.get(14)?,
            notes: row.get(15)?,
            last_app_tab: row.get(16)?,
        })
    };

    let iter = match bind_param {
        Some(value) => stmt.query_map(params![value], mapper).map_err(|err| {
            InfraError::database("Running the filtered device query", err.to_string())
        })?,
        None => stmt.query_map([], mapper).map_err(|err| {
            InfraError::database("Running the full device query", err.to_string())
        })?,
    };

    iter.collect::<Result<Vec<_>, _>>()
        .map_err(|err| InfraError::database("Failed to read a device row", err.to_string()))
}

/// 将原始设备行与关联的 `quick_launch_presets`、`device_quick_apps` 水合为完整领域 `Device` 聚合列表。
pub(crate) fn hydrate_devices(
    conn: &Connection,
    rows: Vec<RawDeviceRow>,
) -> Result<Vec<Device>, InfraError> {
    let mut preset_stmt = conn
        .prepare(
            "SELECT id, name, description, profile_json, preferred_display_id, access_mode
             FROM quick_launch_presets
             WHERE device_id = ?1
             ORDER BY sort_order ASC, id ASC",
        )
        .map_err(|err| {
            InfraError::database("Preparing the preset query statement", err.to_string())
        })?;
    let mut app_stmt = conn
        .prepare(
            "SELECT id, name, executable_path, args_json, icon_key, launch_mode, app_id
             FROM device_quick_apps
             WHERE device_id = ?1
             ORDER BY launch_mode, sort_order ASC, id ASC",
        )
        .map_err(|err| {
            InfraError::database(
                "Preparing the quick launch app query statement",
                err.to_string(),
            )
        })?;

    let mut devices = Vec::with_capacity(rows.len());
    for row in rows {
        let presets = load_presets_for_device(&mut preset_stmt, &row.id)?;
        let quick_apps = load_quick_apps_for_device(&mut app_stmt, &row.id)?;
        devices.push(decode_device_row(row, presets, quick_apps)?);
    }
    Ok(devices)
}

/// 读取指定设备对应的有序快速启动预设列表。
fn load_presets_for_device(
    stmt: &mut rusqlite::Statement<'_>,
    device_id: &str,
) -> Result<Vec<QuickLaunchPreset>, InfraError> {
    let raw_rows = stmt
        .query_map(params![device_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, String>(5)?,
            ))
        })
        .map_err(|err| InfraError::database("Running the preset query", err.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| InfraError::database("Failed to read a preset row", err.to_string()))?;

    let mut presets = Vec::with_capacity(raw_rows.len());
    for (id, name, description, profile_json, preferred_display_id, access_mode) in raw_rows {
        let id = Uuid::parse_str(&id)
            .map_err(|err| InfraError::database("Parsing the preset UUID", err.to_string()))?;
        let profile: StreamProfile = serde_json::from_str(&profile_json).map_err(|err| {
            InfraError::database("Deserializing the preset quality config", err.to_string())
        })?;
        let preferred_display_id = match preferred_display_id {
            Some(value) => Some(u16::try_from(value).map_err(|_| {
                InfraError::database(
                    "Parsing the preset display number",
                    format!("Out of the u16 range: {value}"),
                )
            })?),
            None => None,
        };
        let access_mode = decode_access_mode(&access_mode)?;
        presets.push(QuickLaunchPreset {
            id,
            name,
            description,
            profile,
            preferred_display_id,
            access_mode,
        });
    }
    Ok(presets)
}

/// 读取指定设备对应的有序快速启动远端应用列表。
fn load_quick_apps_for_device(
    stmt: &mut rusqlite::Statement<'_>,
    device_id: &str,
) -> Result<Vec<QuickLaunchApp>, InfraError> {
    let raw_rows = stmt
        .query_map(params![device_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })
        .map_err(|err| InfraError::database("Running the quick launch app query", err.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| {
            InfraError::database("Failed to read a quick launch app row", err.to_string())
        })?;

    let mut apps = Vec::with_capacity(raw_rows.len());
    for (id, name, executable_path, args_json, icon_key, mode, app_id) in raw_rows {
        let id = Uuid::parse_str(&id).map_err(|err| {
            InfraError::database("Parsing the quick launch app UUID", err.to_string())
        })?;
        let args: Vec<String> = serde_json::from_str(&args_json).map_err(|err| {
            InfraError::database(
                "Deserializing the quick launch app arguments",
                err.to_string(),
            )
        })?;
        apps.push(QuickLaunchApp {
            launch_mode: decode_app_mode(&mode)?,
            app_id,
            id,
            name,
            executable_path,
            args,
            icon_key,
        });
    }
    Ok(apps)
}

/// 将单条数据库行反序列化为领域 `Device`，严格校验 UUID、时间戳、MAC 与枚举值。
fn decode_device_row(
    row: RawDeviceRow,
    presets: Vec<QuickLaunchPreset>,
    quick_apps: Vec<QuickLaunchApp>,
) -> Result<Device, InfraError> {
    let id = DeviceId(
        Uuid::parse_str(&row.id)
            .map_err(|err| InfraError::database("Parsing the device UUID", err.to_string()))?,
    );
    let endpoint_id = EndpointIdentity::parse(&row.endpoint_id).map_err(|err| {
        InfraError::database("Parsing the device node identifier", err.to_string())
    })?;
    let lan_addresses: Vec<String> =
        serde_json::from_str(&row.lan_addresses_json).map_err(|err| {
            InfraError::database("Deserializing the LAN address list", err.to_string())
        })?;
    let default_profile: StreamProfile =
        serde_json::from_str(&row.default_profile_json).map_err(|err| {
            InfraError::database("Deserializing the default quality config", err.to_string())
        })?;
    let last_seen_at = row
        .last_seen_at
        .as_deref()
        .map(parse_timestamp)
        .transpose()?;
    let created_at = parse_timestamp(&row.created_at)?;
    let updated_at = parse_timestamp(&row.updated_at)?;
    let wol = decode_wol(row.wol_mac, row.wol_broadcast_addr, row.wol_port)?;

    Ok(Device {
        last_app_tab: decode_app_mode(&row.last_app_tab)?,
        id,
        name: row.name,
        endpoint_id,
        os: decode_device_os(&row.os)?,
        status: decode_device_status(&row.status)?,
        discovery_source: decode_discovery_source(&row.discovery_source)?,
        favorite: row.favorite != 0,
        lan_addresses,
        last_seen_at,
        created_at,
        updated_at,
        wol,
        default_profile,
        presets,
        quick_apps,
        notes: row.notes,
    })
}

/// 未知模式不能归入桌面列表，否则再次保存可能污染另一页签。
fn decode_app_mode(raw: &str) -> Result<QuickAppLaunchMode, InfraError> {
    match raw {
        "desktop_quick" => Ok(QuickAppLaunchMode::DesktopQuick),
        "standalone_app" => Ok(QuickAppLaunchMode::StandaloneApp),
        _ => Err(InfraError::database("Parsing the app mode", raw)),
    }
}

/// 解码三元组 WoL 字段；要求全为空或全非空，避免半损坏 WoL 记录静默混入领域模型。
fn decode_wol(
    mac: Option<String>,
    broadcast: Option<String>,
    port: Option<i64>,
) -> Result<Option<WakeOnLanConfig>, InfraError> {
    match (mac, broadcast, port) {
        (None, None, None) => Ok(None),
        (Some(mac_str), Some(broadcast_addr), Some(port_num)) => {
            let mac_address = MacAddress::parse(&mac_str).map_err(|err| {
                InfraError::database("Parsing the WoL MAC address", err.to_string())
            })?;
            let port = u16::try_from(port_num).map_err(|_| {
                InfraError::database(
                    "Parsing the WoL port",
                    format!("Port out of the u16 range: {port_num}"),
                )
            })?;
            let config = WakeOnLanConfig {
                mac_address,
                broadcast_addr,
                port,
            };
            config.validate().map_err(|err| {
                InfraError::database("Validating the WoL config", err.to_string())
            })?;
            Ok(Some(config))
        }
        _ => Err(InfraError::database(
            "Parsing the WoL config",
            "The WoL fields (MAC/broadcast address/port) are incomplete",
        )),
    }
}

/// 解析 RFC3339 UTC 时间戳字符串。
fn parse_timestamp(raw: &str) -> Result<DateTime<Utc>, InfraError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| InfraError::database("Parsing the device timestamp", err.to_string()))
}

/// 将 `DeviceOs` 映射为稳定数据库文本编码。
pub(crate) fn encode_device_os(os: DeviceOs) -> &'static str {
    match os {
        DeviceOs::Windows => "windows",
        DeviceOs::MacOs => "macos",
        DeviceOs::Linux => "linux",
        DeviceOs::Unknown => "unknown",
    }
}

/// 从稳定数据库文本编码恢复 `DeviceOs`。
fn decode_device_os(raw: &str) -> Result<DeviceOs, InfraError> {
    match raw {
        "windows" => Ok(DeviceOs::Windows),
        "macos" => Ok(DeviceOs::MacOs),
        "linux" => Ok(DeviceOs::Linux),
        "unknown" => Ok(DeviceOs::Unknown),
        other => Err(InfraError::database(
            "Parsing the device OS type",
            format!("Unknown value: {other}"),
        )),
    }
}

/// 将 `DeviceStatus` 映射为稳定数据库文本编码。
pub(crate) fn encode_device_status(status: DeviceStatus) -> &'static str {
    match status {
        DeviceStatus::Online => "online",
        DeviceStatus::Offline => "offline",
        DeviceStatus::Busy => "busy",
    }
}

/// 从稳定数据库文本编码恢复 `DeviceStatus`。
fn decode_device_status(raw: &str) -> Result<DeviceStatus, InfraError> {
    match raw {
        "online" => Ok(DeviceStatus::Online),
        "offline" => Ok(DeviceStatus::Offline),
        "busy" => Ok(DeviceStatus::Busy),
        other => Err(InfraError::database(
            "Parsing the device online status",
            format!("Unknown value: {other}"),
        )),
    }
}

/// 将 `DeviceDiscoverySource` 映射为稳定数据库文本编码。
pub(crate) fn encode_discovery_source(source: DeviceDiscoverySource) -> &'static str {
    match source {
        DeviceDiscoverySource::Saved => "saved",
        DeviceDiscoverySource::LanMdns => "lan_mdns",
        DeviceDiscoverySource::QuickAssist => "quick_assist",
    }
}

/// 从稳定数据库文本编码恢复 `DeviceDiscoverySource`。
fn decode_discovery_source(raw: &str) -> Result<DeviceDiscoverySource, InfraError> {
    match raw {
        "saved" => Ok(DeviceDiscoverySource::Saved),
        "lan_mdns" => Ok(DeviceDiscoverySource::LanMdns),
        "quick_assist" => Ok(DeviceDiscoverySource::QuickAssist),
        other => Err(InfraError::database(
            "Parsing the device discovery source",
            format!("Unknown value: {other}"),
        )),
    }
}

/// 将 `AccessMode` 映射为稳定数据库文本编码。
pub(crate) fn encode_access_mode(mode: AccessMode) -> &'static str {
    match mode {
        AccessMode::FullControl => "full_control",
        AccessMode::ViewOnly => "view_only",
    }
}

/// 从稳定数据库文本编码恢复 `AccessMode`。
fn decode_access_mode(raw: &str) -> Result<AccessMode, InfraError> {
    match raw {
        "full_control" => Ok(AccessMode::FullControl),
        "view_only" => Ok(AccessMode::ViewOnly),
        other => Err(InfraError::database(
            "Parsing the access permission mode",
            format!("Unknown value: {other}"),
        )),
    }
}
