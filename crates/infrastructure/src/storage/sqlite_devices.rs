//! 基于 `rusqlite`（bundled SQLite）的生产级设备簿持久化仓储实现。
//!
//! 启用 WAL 日志模式、外键级联约束与显式 schema 版本迁移表，保证设备、分组/收藏、
//! WoL 配置、默认 `StreamProfile` 与 `QuickLaunchPreset` 的事务原子读写。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use chrono::Utc;
use nndesk_application::{AppError, ports::storage::DeviceRepository};
use nndesk_domain::{Device, DeviceId, EndpointIdentity, QuickAppLaunchMode, QuickLaunchApp};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use tokio::task;
use uuid::Uuid;

use crate::{
    error::InfraError,
    paths::DataDirLayout,
    storage::sqlite_codec::{
        encode_access_mode, encode_device_os, encode_device_status, encode_discovery_source,
        hydrate_devices, load_device_rows_with_filter, map_sqlite_write_error,
        normalize_group_name, validate_device_for_persistence,
    },
};

/// 当前设备簿 SQLite schema 版本号；打开高于此版本的库文件必须拒绝写入以防降级破坏。
pub const CURRENT_DEVICE_DB_SCHEMA_VERSION: u32 = 3;

#[path = "sqlite_apps.rs"]
mod apps;
#[path = "sqlite_schema.rs"]
mod schema;
use schema::{migrate_schema, read_schema_version};

#[derive(PartialEq)]
enum SaveScope {
    Full,
    Details,
    Ensure,
}

/// SQLite 设备簿仓储适配器，内部以互斥连接封装并在 Tokio 阻塞池中执行磁盘事务。
#[derive(Clone)]
pub struct SqliteDeviceRepository {
    db_path: PathBuf,
    conn: Arc<Mutex<Connection>>,
}

impl SqliteDeviceRepository {
    /// 按默认数据目录布局（支持 `NNDESK_CONFIG_ROOT` 覆写）打开并初始化设备簿数据库。
    pub fn open_default() -> Result<Self, InfraError> {
        let layout = DataDirLayout::resolve_default()?;
        Self::open(layout.devices_db_path())
    }

    /// 打开指定路径的 SQLite 设备簿，启用 WAL 与外键约束并执行幂等 schema 迁移。
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, InfraError> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                InfraError::storage_io("Creating the device database parent directory", err)
            })?;
        }
        let mut conn = Connection::open(&db_path).map_err(|err| {
            InfraError::database("Opening the SQLite connection", err.to_string())
        })?;
        migrate_schema(&mut conn, &db_path)?;
        Ok(Self {
            db_path,
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// 返回当前数据库文件路径，供诊断与测试核对隔离目录。
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// 读取当前数据库记录的 schema 版本号。
    pub async fn schema_version(&self) -> Result<u32, AppError> {
        let repo = self.clone();
        run_blocking("Reading the device database schema version", move || {
            let conn = repo.lock_conn()?;
            read_schema_version(&conn)
        })
        .await
    }

    /// 为指定设备设置或清空逻辑分组名称（`None` 或空白字符串视为移除分组）。
    pub async fn set_device_group(
        &self,
        id: DeviceId,
        group_name: Option<String>,
    ) -> Result<bool, AppError> {
        let repo = self.clone();
        run_blocking("Updating the device group", move || {
            let normalized = normalize_group_name(group_name)?;
            let mut conn = repo.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| {
                    InfraError::database("Starting the device group transaction", err.to_string())
                })?;
            let affected = tx
                .execute(
                    "UPDATE devices SET group_name = ?1, updated_at = ?2 WHERE id = ?3",
                    params![normalized, Utc::now().to_rfc3339(), id.to_string()],
                )
                .map_err(|err| {
                    InfraError::database("Updating the device group column", err.to_string())
                })?;
            tx.commit().map_err(|err| {
                InfraError::database("Committing the device group transaction", err.to_string())
            })?;
            Ok(affected > 0)
        })
        .await
    }

    /// 查询指定设备的逻辑分组名称；设备不存在或未分组时返回 `Ok(None)`。
    pub async fn get_device_group(&self, id: DeviceId) -> Result<Option<String>, AppError> {
        let repo = self.clone();
        run_blocking("Querying the device group", move || {
            let conn = repo.lock_conn()?;
            let group: Option<Option<String>> = conn
                .query_row(
                    "SELECT group_name FROM devices WHERE id = ?1",
                    params![id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|err| {
                    InfraError::database("Reading the device group column", err.to_string())
                })?;
            Ok(group.flatten())
        })
        .await
    }

    /// 按分组名称过滤设备列表（传入 `None` 返回未分组设备），按收藏与名称稳定排序。
    pub async fn list_devices_by_group(
        &self,
        group_name: Option<String>,
    ) -> Result<Vec<Device>, AppError> {
        let repo = self.clone();
        run_blocking("Querying the device list by group", move || {
            let normalized = normalize_group_name(group_name)?;
            let conn = repo.lock_conn()?;
            let rows = match normalized {
                Some(name) => load_device_rows_with_filter(
                    &conn,
                    "WHERE group_name = ?1",
                    Some(name.as_str()),
                )?,
                None => load_device_rows_with_filter(&conn, "WHERE group_name IS NULL", None)?,
            };
            hydrate_devices(&conn, rows)
        })
        .await
    }

    /// 返回全部已使用的非空分组名称（字典序去重），供侧栏分组筛选展示。
    pub async fn list_groups(&self) -> Result<Vec<String>, AppError> {
        let repo = self.clone();
        run_blocking("Listing device groups", move || {
            let conn = repo.lock_conn()?;
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT group_name FROM devices
                     WHERE group_name IS NOT NULL
                     ORDER BY group_name COLLATE NOCASE ASC",
                )
                .map_err(|err| {
                    InfraError::database("Preparing the group query", err.to_string())
                })?;
            let groups = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|err| InfraError::database("Running the group query", err.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| {
                    InfraError::database("Parsing the group results", err.to_string())
                })?;
            Ok(groups)
        })
        .await
    }

    /// 获取底层 SQLite 连接互斥锁，锁中毒时显式报错而不是继续读脏状态。
    fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, InfraError> {
        self.conn.lock().map_err(|_| {
            InfraError::database(
                "Locking the SQLite connection",
                "The connection mutex is poisoned",
            )
        })
    }
}

#[async_trait::async_trait]
impl DeviceRepository for SqliteDeviceRepository {
    /// 列出全部已持久化设备及其快速启动预设，按收藏、在线优先与名称排序。
    async fn list_devices(&self) -> Result<Vec<Device>, AppError> {
        let repo = self.clone();
        run_blocking("Listing all devices", move || {
            let conn = repo.lock_conn()?;
            let rows = load_device_rows_with_filter(&conn, "", None)?;
            hydrate_devices(&conn, rows)
        })
        .await
    }

    /// 按主键查询单个设备及其全部快速启动预设。
    async fn get_device(&self, id: DeviceId) -> Result<Option<Device>, AppError> {
        let repo = self.clone();
        run_blocking("Reading the device by primary key", move || {
            let conn = repo.lock_conn()?;
            let id_str = id.to_string();
            let rows = load_device_rows_with_filter(&conn, "WHERE id = ?1", Some(&id_str))?;
            Ok(hydrate_devices(&conn, rows)?.into_iter().next())
        })
        .await
    }

    /// 按 `EndpointIdentity` 唯一索引查询设备，支持局域网 mDNS 去重。
    async fn find_by_endpoint(
        &self,
        endpoint_id: &EndpointIdentity,
    ) -> Result<Option<Device>, AppError> {
        let repo = self.clone();
        let endpoint = endpoint_id.as_str().to_owned();
        run_blocking("Querying the device by node identifier", move || {
            let conn = repo.lock_conn()?;
            let rows =
                load_device_rows_with_filter(&conn, "WHERE endpoint_id = ?1", Some(&endpoint))?;
            Ok(hydrate_devices(&conn, rows)?.into_iter().next())
        })
        .await
    }

    /// 在单个事务内原子保存设备主体及全部快速启动预设；对重复 `endpoint_id` 返回 `AppError::Conflict`。
    async fn save_device(&self, device: &Device) -> Result<(), AppError> {
        self.save_scoped(device, SaveScope::Full).await.map(|_| ())
    }

    /// 资料编辑与双列表分开提交，避免过期设备快照抹除并发编辑。
    async fn save_device_details(&self, device: &Device) -> Result<(), AppError> {
        self.save_scoped(device, SaveScope::Details)
            .await
            .map(|_| ())
    }

    /// 在同一写锁内按节点查重和首次插入，消除并发首次添加时的竞态。
    async fn ensure_device_persisted(&self, device: &Device) -> Result<DeviceId, AppError> {
        self.save_scoped(device, SaveScope::Ensure).await
    }

    /// 共享批量事务以保持单选、多选的身份判定一致。
    async fn batch_add_quick_apps_atomic(
        &self,
        id: DeviceId,
        items: Vec<QuickLaunchApp>,
    ) -> Result<Device, AppError> {
        self.edit_apps(id, apps::Edit::Upsert(items)).await
    }

    /// 删除行与同模式序号压紧必须同时生效。
    async fn remove_quick_app_atomic(
        &self,
        id: DeviceId,
        app_id: Uuid,
    ) -> Result<Device, AppError> {
        self.edit_apps(id, apps::Edit::Remove(app_id)).await
    }

    /// 复制有限的行号列表移交阻塞池，持锁后再核对版本。
    async fn reorder_quick_apps_atomic(
        &self,
        id: DeviceId,
        mode: QuickAppLaunchMode,
        ids: &[Uuid],
    ) -> Result<Device, AppError> {
        self.edit_apps(id, apps::Edit::Reorder(mode, ids.to_vec()))
            .await
    }

    /// 切换页签不涉及子表写入。
    async fn set_device_last_app_tab_atomic(
        &self,
        id: DeviceId,
        tab: QuickAppLaunchMode,
    ) -> Result<Device, AppError> {
        self.edit_apps(id, apps::Edit::Tab(tab)).await
    }

    /// 在事务中删除设备（通过外键 `ON DELETE CASCADE` 自动级联删除关联预设）。
    async fn delete_device(&self, id: DeviceId) -> Result<bool, AppError> {
        let repo = self.clone();
        run_blocking("Deleting the device", move || {
            let conn = repo.lock_conn()?;
            let affected = conn
                .execute("DELETE FROM devices WHERE id = ?1", params![id.to_string()])
                .map_err(|err| {
                    InfraError::database("Deleting the device record", err.to_string())
                })?;
            Ok(affected > 0)
        })
        .await
    }
}

impl SqliteDeviceRepository {
    /// 仅显式完整保存覆盖应用；日常元数据刷新和发现认领均不能回写旧列表。
    async fn save_scoped(&self, device: &Device, scope: SaveScope) -> Result<DeviceId, AppError> {
        validate_device_for_persistence(device)?;
        let repo = self.clone();
        let device = device.clone();
        run_blocking("Saving the device aggregate", move || {
            let lan_addresses_json = serde_json::to_string(&device.lan_addresses)
                .map_err(|err| InfraError::database("Serializing the LAN address list", err.to_string()))?;
            let default_profile_json = serde_json::to_string(&device.default_profile)
                .map_err(|err| InfraError::database("Serializing the default quality config", err.to_string()))?;
            let (wol_mac, wol_broadcast, wol_port) = match &device.wol {
                Some(wol) => (
                    Some(wol.mac_address.to_string()),
                    Some(wol.broadcast_addr.clone()),
                    Some(i64::from(wol.port)),
                ),
                None => (None, None, None),
            };

            let mut conn = repo.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| InfraError::database("Starting the save device transaction", err.to_string()))?;

            if scope == SaveScope::Ensure {
                let saved: Option<String> = tx.query_row("SELECT id FROM devices WHERE endpoint_id=?1", [device.endpoint_id.as_str()], |row| row.get(0)).optional().map_err(|err| InfraError::database("Looking up the existing node", err.to_string()))?;
                if let Some(saved) = saved {
                    return Uuid::parse_str(&saved).map(DeviceId).map_err(|err| InfraError::database("Parsing the node primary key", err.to_string()));
                }
            }
            let upsert_result = tx.execute(
                "INSERT INTO devices (
                    id, name, endpoint_id, os, status, discovery_source, favorite,
                    lan_addresses_json, last_seen_at, created_at, updated_at,
                    wol_mac, wol_broadcast_addr, wol_port, default_profile_json, notes, last_app_tab
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                    ?8, ?9, ?10, ?11,
                    ?12, ?13, ?14, ?15, ?16, ?17
                 )
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    endpoint_id = excluded.endpoint_id,
                    os = excluded.os,
                    status = excluded.status,
                    discovery_source = excluded.discovery_source,
                    favorite = excluded.favorite,
                    lan_addresses_json = excluded.lan_addresses_json,
                    last_seen_at = excluded.last_seen_at,
                    created_at = excluded.created_at,
                    updated_at = excluded.updated_at,
                    wol_mac = excluded.wol_mac,
                    wol_broadcast_addr = excluded.wol_broadcast_addr,
                    wol_port = excluded.wol_port,
                    default_profile_json = excluded.default_profile_json,
                    notes = excluded.notes,
                    last_app_tab = CASE WHEN ?18 THEN excluded.last_app_tab ELSE devices.last_app_tab END",
                params![
                    device.id.to_string(),
                    device.name,
                    device.endpoint_id.as_str(),
                    encode_device_os(device.os),
                    encode_device_status(device.status),
                    encode_discovery_source(device.discovery_source),
                    i64::from(device.favorite),
                    lan_addresses_json,
                    device.last_seen_at.map(|ts| ts.to_rfc3339()),
                    device.created_at.to_rfc3339(),
                    device.updated_at.to_rfc3339(),
                    wol_mac,
                    wol_broadcast,
                    wol_port,
                    default_profile_json,
                    device.notes,
                    device.last_app_tab.as_str(),
                    scope == SaveScope::Full,
                ],
            );
            if let Err(err) = upsert_result {
                return Err(map_sqlite_write_error("Writing the device record", err));
            }

            let device_id_str = device.id.to_string();
            tx.execute(
                "DELETE FROM quick_launch_presets WHERE device_id = ?1",
                params![device_id_str],
            )
            .map_err(|err| InfraError::database("Cleaning up old quick launch presets", err.to_string()))?;

            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO quick_launch_presets (
                            id, device_id, sort_order, name, description,
                            profile_json, preferred_display_id, access_mode
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    )
                    .map_err(|err| InfraError::database("Preparing the preset insert statement", err.to_string()))?;
                for (index, preset) in device.presets.iter().enumerate() {
                    let profile_json = serde_json::to_string(&preset.profile).map_err(|err| {
                        InfraError::database("Serializing the preset quality config", err.to_string())
                    })?;
                    let sort_order = i64::try_from(index)
                        .map_err(|_| InfraError::invalid_input("presets", "The preset sequence number overflowed"))?;
                    stmt.execute(params![
                        preset.id.to_string(),
                        device_id_str,
                        sort_order,
                        preset.name,
                        preset.description,
                        profile_json,
                        preset.preferred_display_id.map(i64::from),
                        encode_access_mode(preset.access_mode),
                    ])
                    .map_err(|err| map_sqlite_write_error("Writing the quick launch preset", err))?;
                }
            }

            if scope != SaveScope::Details {
                tx.execute("DELETE FROM device_quick_apps WHERE device_id = ?1", [&device_id_str])
                    .map_err(|err| InfraError::database("Cleaning up old quick launch apps", err.to_string()))?;
                for app in &device.quick_apps {
                    apps::write_app(&tx, &device_id_str, app)?;
                }
            }

            tx.commit()
                .map_err(|err| InfraError::database("Committing the save device transaction", err.to_string()))?;
            Ok(device.id)
        })
        .await
    }
}

/// 统一在 Tokio 阻塞池中执行同步 SQLite 事务并将错误映射为 `AppError`。
async fn run_blocking<T, F>(task_name: &'static str, work: F) -> Result<T, AppError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, InfraError> + Send + 'static,
{
    task::spawn_blocking(work)
        .await
        .map_err(|err| InfraError::TaskJoin {
            reason: format!("{task_name}: {err}"),
        })?
        .map_err(AppError::from)
}
