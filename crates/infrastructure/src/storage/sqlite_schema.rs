//! 双列表升级前保留一致快照。@author kongweiguang

use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::{
    Connection, OpenFlags, TransactionBehavior,
    backup::{Backup, StepResult},
};
use tempfile::NamedTempFile;

use super::{CURRENT_DEVICE_DB_SCHEMA_VERSION, InfraError};

const SCHEMA_V1_DDL: &str = "
CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS devices (
    id TEXT PRIMARY KEY, name TEXT NOT NULL, endpoint_id TEXT NOT NULL UNIQUE,
    os TEXT NOT NULL, status TEXT NOT NULL, discovery_source TEXT NOT NULL,
    favorite INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
    group_name TEXT, lan_addresses_json TEXT NOT NULL, last_seen_at TEXT,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
    wol_mac TEXT, wol_broadcast_addr TEXT, wol_port INTEGER,
    default_profile_json TEXT NOT NULL, notes TEXT
);
CREATE TABLE IF NOT EXISTS quick_launch_presets (
    id TEXT PRIMARY KEY, device_id TEXT NOT NULL, sort_order INTEGER NOT NULL,
    name TEXT NOT NULL, description TEXT NOT NULL, profile_json TEXT NOT NULL,
    preferred_display_id INTEGER, access_mode TEXT NOT NULL,
    FOREIGN KEY (device_id) REFERENCES devices(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_devices_endpoint_id ON devices(endpoint_id);
CREATE INDEX IF NOT EXISTS idx_devices_favorite_group ON devices(favorite DESC, group_name, name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_presets_device_order ON quick_launch_presets(device_id, sort_order ASC);";

const SCHEMA_V2_DDL: &str = "
CREATE TABLE IF NOT EXISTS device_quick_apps (
    id TEXT PRIMARY KEY, device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    name TEXT NOT NULL, executable_path TEXT NOT NULL, args_json TEXT NOT NULL,
    icon_key TEXT, sort_order INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_quick_apps_device_order ON device_quick_apps(device_id, sort_order ASC);";

/// 检查版本先于修改 WAL 模式，避免降级打开改写未来版本的库文件。
pub(super) fn read_schema_version(conn: &Connection) -> Result<u32, InfraError> {
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(migration_error)?;
    if version > CURRENT_DEVICE_DB_SCHEMA_VERSION {
        return Err(InfraError::UnsupportedSchemaVersion {
            target: "device book SQLite database",
            found: version,
            supported: CURRENT_DEVICE_DB_SCHEMA_VERSION,
        });
    }
    Ok(version)
}

/// 旧库逐版提交，写锁内复核版本，以便多进程同时首次启动也不会重复升级。
pub(super) fn migrate_schema(conn: &mut Connection, path: &Path) -> Result<(), InfraError> {
    let initial = read_schema_version(conn)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(migration_error)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;",
    )
    .map_err(migration_error)?;
    for (version, ddl, description) in [
        (
            1,
            SCHEMA_V1_DDL,
            "initial devices and quick_launch_presets schema with WAL and FK",
        ),
        (
            2,
            SCHEMA_V2_DDL,
            "add device_quick_apps table for remote quick-launch apps",
        ),
    ] {
        if initial >= version {
            continue;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(migration_error)?;
        if read_schema_version(&tx)? >= version {
            continue;
        }
        tx.execute_batch(ddl).map_err(migration_error)?;
        tx.execute(
            "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![version, description, Utc::now().to_rfc3339()],
        )
        .map_err(migration_error)?;
        tx.pragma_update(None, "user_version", version)
            .map_err(migration_error)?;
        tx.commit().map_err(migration_error)?;
    }
    if initial < 3 {
        let backup = initial != 0 && path != Path::new(":memory:");
        migrate(conn, backup.then_some(path))?;
    }
    validate_schema_tables(conn)?;
    conn.prepare("SELECT last_app_tab FROM devices")
        .map_err(migration_error)?;
    conn.prepare("SELECT launch_mode,app_id FROM device_quick_apps")
        .map_err(migration_error)?;
    Ok(())
}

/// 备份与主库均需具备完整的核心表，避免用损坏的快照冒充可恢复数据。
fn validate_schema_tables(conn: &Connection) -> Result<(), InfraError> {
    for table in [
        "schema_migrations",
        "devices",
        "quick_launch_presets",
        "device_quick_apps",
    ] {
        if !conn.table_exists(None, table).map_err(migration_error)? {
            return Err(InfraError::database(
                "Verifying the table structure",
                format!("Missing core table {table}"),
            ));
        }
    }
    Ok(())
}

/// 将备份失败与 SQL 失败统一为可追踪的迁移故障。
fn migration_error(error: rusqlite::Error) -> InfraError {
    InfraError::database(
        "Device database version check and upgrade",
        error.to_string(),
    )
}

/// 写锁下对每次迁移生成独立快照；重试不覆盖既有副本，且不得沿用过期内容。
fn snapshot(path: &Path) -> Result<(), InfraError> {
    let mut name = path.as_os_str().to_owned();
    name.push(".v2.bak");
    let mut target = PathBuf::from(name);
    if target.is_file() {
        let backup = Connection::open_with_flags(&target, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(migration_error)?;
        if read_schema_version(&backup)? != 2 {
            return Err(InfraError::database(
                "Verifying the existing snapshot",
                "The backup is not a v2 database",
            ));
        }
        validate_schema_tables(&backup)?;
        let mut unique = path.as_os_str().to_owned();
        unique.push(format!(".v2.{}.bak", uuid::Uuid::new_v4()));
        target = PathBuf::from(unique);
    }
    let temp = NamedTempFile::new_in(path.parent().unwrap_or(Path::new("."))).map_err(|err| {
        InfraError::storage_io("Creating the temporary device database snapshot", err)
    })?;
    {
        let source = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(migration_error)?;
        let mut dest = Connection::open(temp.path()).map_err(migration_error)?;
        let backup = Backup::new(&source, &mut dest).map_err(migration_error)?;
        if !matches!(backup.step(-1).map_err(migration_error)?, StepResult::Done) {
            return Err(InfraError::database(
                "Backing up the device database",
                "The snapshot was not fully written",
            ));
        }
    }
    temp.persist_noclobber(target).map_err(|err| {
        InfraError::storage_io("Publishing the device database snapshot", err.error)
    })?;
    Ok(())
}

/// 将 DDL、版本和历史放在一个事务内，等待并发升级后再次核对实际版本。
fn migrate(conn: &mut Connection, path: Option<&Path>) -> Result<(), InfraError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(migration_error)?;
    if read_schema_version(&tx)? == 3 {
        return Ok(());
    }
    validate_schema_tables(&tx)?;
    if let Some(path) = path {
        snapshot(path)?;
    }
    tx.execute_batch("ALTER TABLE device_quick_apps ADD COLUMN launch_mode TEXT NOT NULL DEFAULT 'desktop_quick';
        ALTER TABLE device_quick_apps ADD COLUMN app_id TEXT;
        DROP INDEX IF EXISTS idx_quick_apps_device_order;
        CREATE INDEX idx_quick_apps_device_order ON device_quick_apps(device_id, launch_mode, sort_order ASC);
        ALTER TABLE devices ADD COLUMN last_app_tab TEXT NOT NULL DEFAULT 'desktop_quick';
        PRAGMA user_version=3;").map_err(migration_error)?;
    tx.execute("INSERT INTO schema_migrations(version, description, applied_at) VALUES (3, 'dual quick app lists', ?1)", [Utc::now().to_rfc3339()]).map_err(migration_error)?;
    tx.commit().map_err(migration_error)
}
