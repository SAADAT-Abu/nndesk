//! SQLite 设备簿仓储集成测试：验证 WAL、外键级联、schema 迁移、完整聚合往返、分组与 `DeviceDirectoryService` 协同。
//!
//! @author kongweiguang

use std::{error::Error, sync::Arc};

use chrono::{SubsecRound, Utc};
use nndesk_application::{AppError, DeviceDirectoryService, ports::storage::DeviceRepository};
use nndesk_domain::{
    AccessMode, Device, DeviceOs, DeviceStatus, EndpointIdentity, MacAddress, QuickLaunchApp,
    QuickLaunchPreset, StreamProfile, WakeOnLanConfig,
};
use nndesk_infrastructure::{CURRENT_DEVICE_DB_SCHEMA_VERSION, SqliteDeviceRepository};
use rusqlite::Connection;
use tempfile::tempdir;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

/// 构造测试用合法节点标识。
fn endpoint(raw: &str) -> Result<EndpointIdentity, Box<dyn Error>> {
    Ok(EndpointIdentity::parse(raw)?)
}

/// 验证数据库自动开启 WAL 模式、外键约束并写入 schema v1 迁移记录。
#[tokio::test]
async fn sqlite_initializes_wal_foreign_keys_and_migrations() -> TestResult {
    let dir = tempdir()?;
    let db_path = dir.path().join("devices.sqlite");
    let repo = SqliteDeviceRepository::open(&db_path)?;

    assert_eq!(
        repo.schema_version().await?,
        CURRENT_DEVICE_DB_SCHEMA_VERSION
    );

    let conn = Connection::open(&db_path)?;
    let journal_mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let migration_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM schema_migrations WHERE version = 1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(migration_count, 1);
    Ok(())
}

/// 验证设备完整字段（收藏、最后在线时间、WoL、默认画质与多个快速启动预设）的事务持久化与查询往返。
#[tokio::test]
async fn sqlite_roundtrips_full_device_aggregate_and_groups() -> TestResult {
    let dir = tempdir()?;
    let db_path = dir.path().join("devices.sqlite");
    let repo = SqliteDeviceRepository::open(&db_path)?;

    let now = Utc::now().trunc_subsecs(3);
    let ep = endpoint("node-alpha-0011223344")?;
    let mut device = Device::new("设计工作站", ep.clone(), DeviceOs::Windows, now)?;
    device.favorite = true;
    device.mark_online(vec!["192.168.1.42:7900".to_owned()], now);
    device.set_default_profile(StreamProfile::office_true_color(), now)?;
    device.set_wol(
        Some(WakeOnLanConfig {
            mac_address: MacAddress::parse("AA:BB:CC:DD:EE:FF")?,
            broadcast_addr: "192.168.1.255".to_owned(),
            port: 9,
        }),
        now,
    )?;
    device.notes = Some("主开发机 4K 120Hz".to_owned());
    device.upsert_preset(
        QuickLaunchPreset {
            id: Uuid::new_v4(),
            name: "代码真彩".to_owned(),
            description: "HEVC 4:4:4 办公模式".to_owned(),
            profile: StreamProfile::office_true_color(),
            preferred_display_id: Some(1),
            access_mode: AccessMode::FullControl,
        },
        now,
    )?;
    device.upsert_preset(
        QuickLaunchPreset {
            id: Uuid::new_v4(),
            name: "高刷游戏".to_owned(),
            description: "144Hz 相对锁鼠".to_owned(),
            profile: StreamProfile::high_refresh_game(),
            preferred_display_id: Some(2),
            access_mode: AccessMode::ViewOnly,
        },
        now,
    )?;

    repo.save_device(&device).await?;
    assert!(
        repo.set_device_group(device.id, Some("工作室".to_owned()))
            .await?
    );

    // 重新保存设备不应清除既有逻辑分组。
    device.rename("设计工作站-Pro", now)?;
    repo.save_device(&device).await?;

    let loaded = repo
        .get_device(device.id)
        .await?
        .ok_or("应按主键查询到设备")?;
    assert_eq!(loaded, device);
    assert_eq!(loaded.status, DeviceStatus::Online);
    assert_eq!(loaded.presets.len(), 2);
    assert_eq!(loaded.presets[0].name, "代码真彩");
    assert_eq!(loaded.presets[1].name, "高刷游戏");

    let by_ep = repo
        .find_by_endpoint(&ep)
        .await?
        .ok_or("应按 EndpointIdentity 查询到设备")?;
    assert_eq!(by_ep.id, device.id);

    assert_eq!(
        repo.get_device_group(device.id).await?,
        Some("工作室".to_owned())
    );
    assert_eq!(repo.list_groups().await?, vec!["工作室".to_owned()]);
    assert_eq!(
        repo.list_devices_by_group(Some("工作室".to_owned()))
            .await?
            .len(),
        1
    );
    assert!(repo.list_devices_by_group(None).await?.is_empty());
    Ok(())
}

/// 验证删除设备时通过外键 `ON DELETE CASCADE` 自动清理快速启动预设，且重复 `endpoint_id` 返回 `Conflict`。
#[tokio::test]
async fn sqlite_enforces_unique_endpoint_and_cascade_delete() -> TestResult {
    let dir = tempdir()?;
    let db_path = dir.path().join("devices.sqlite");
    let repo = SqliteDeviceRepository::open(&db_path)?;

    let now = Utc::now();
    let ep = endpoint("node-unique-99887766")?;
    let mut first = Device::new("主机一", ep.clone(), DeviceOs::Linux, now)?;
    first.upsert_preset(
        QuickLaunchPreset {
            id: Uuid::new_v4(),
            name: "默认预设".to_owned(),
            description: "均衡画质".to_owned(),
            profile: StreamProfile::balanced(),
            preferred_display_id: None,
            access_mode: AccessMode::FullControl,
        },
        now,
    )?;
    repo.save_device(&first).await?;

    let duplicate = Device::new("主机二", ep, DeviceOs::Linux, now)?;
    let err = repo
        .save_device(&duplicate)
        .await
        .err()
        .ok_or("重复 endpoint_id 必须返回冲突错误")?;
    assert!(matches!(err, AppError::Conflict(_)));

    assert!(repo.delete_device(first.id).await?);
    assert!(!repo.delete_device(first.id).await?);

    let conn = Connection::open(&db_path)?;
    let orphan_presets: i64 =
        conn.query_row("SELECT COUNT(*) FROM quick_launch_presets", [], |row| {
            row.get(0)
        })?;
    assert_eq!(orphan_presets, 0);
    Ok(())
}

/// 验证高于当前支持版本的 SQLite 数据库在打开时 fail-closed，拒绝降级覆盖。
#[test]
fn sqlite_rejects_future_schema_version() -> TestResult {
    let dir = tempdir()?;
    let db_path = dir.path().join("future.sqlite");
    {
        let conn = Connection::open(&db_path)?;
        conn.pragma_update(None, "user_version", 99u32)?;
    }

    let err = SqliteDeviceRepository::open(&db_path)
        .err()
        .ok_or("未知未来 schema 版本必须被拒绝")?;
    assert!(err.to_string().contains("v99"));
    Ok(())
}

/// 验证 `SqliteDeviceRepository` 与应用层 `DeviceDirectoryService` 的端到端编排闭环。
#[tokio::test]
async fn sqlite_integrates_with_device_directory_service() -> TestResult {
    let dir = tempdir()?;
    let repo = Arc::new(SqliteDeviceRepository::open(dir.path().join("dir.sqlite"))?);
    let service = DeviceDirectoryService::new(repo, None, None);

    let created = service
        .add_device(
            "办公室主机",
            endpoint("node-office-12345678")?,
            DeviceOs::MacOs,
        )
        .await?;
    let favorited = service.set_favorite(created.id, true).await?;
    assert!(favorited.favorite);

    let merged = service.list_merged_devices().await?;
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].name, "办公室主机");
    assert!(merged[0].favorite);
    Ok(())
}

/// 验证 v1 客户端可跨版本升级，保留旧设备及中间迁移历史。
#[tokio::test]
async fn sqlite_migrates_v1_database_to_current_and_preserves_existing_rows() -> TestResult {
    let dir = tempdir()?;
    let db_path = dir.path().join("legacy_v1.sqlite");
    let now = Utc::now().trunc_subsecs(3);
    let legacy_id = Uuid::new_v4();
    let profile_json = serde_json::to_string(&StreamProfile::balanced())?;

    // 1. 构造纯 v1 schema 数据库（不含 `device_quick_apps` 表，user_version = 1）。
    {
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE schema_migrations (
                 version INTEGER PRIMARY KEY,
                 description TEXT NOT NULL,
                 applied_at TEXT NOT NULL
             );
             CREATE TABLE devices (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 endpoint_id TEXT NOT NULL UNIQUE,
                 os TEXT NOT NULL,
                 status TEXT NOT NULL,
                 discovery_source TEXT NOT NULL,
                 favorite INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
                 group_name TEXT,
                 lan_addresses_json TEXT NOT NULL,
                 last_seen_at TEXT,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 wol_mac TEXT,
                 wol_broadcast_addr TEXT,
                 wol_port INTEGER,
                 default_profile_json TEXT NOT NULL,
                 notes TEXT
             );
             CREATE TABLE quick_launch_presets (
                 id TEXT PRIMARY KEY,
                 device_id TEXT NOT NULL,
                 sort_order INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 description TEXT NOT NULL,
                 profile_json TEXT NOT NULL,
                 preferred_display_id INTEGER,
                 access_mode TEXT NOT NULL,
                 FOREIGN KEY (device_id) REFERENCES devices(id) ON DELETE CASCADE
             );",
        )?;
        conn.execute(
            "INSERT INTO schema_migrations (version, description, applied_at) VALUES (1, 'v1', ?1)",
            rusqlite::params![now.to_rfc3339()],
        )?;
        conn.execute(
            "INSERT INTO devices (
                id, name, endpoint_id, os, status, discovery_source, favorite,
                lan_addresses_json, last_seen_at, created_at, updated_at,
                wol_mac, wol_broadcast_addr, wol_port, default_profile_json, notes
             ) VALUES (
                ?1, '旧版办公机', 'node-legacy-11223344', 'windows', 'offline', 'saved', 1,
                '[]', NULL, ?2, ?2,
                NULL, NULL, NULL, ?3, 'v1-data'
             )",
            rusqlite::params![legacy_id.to_string(), now.to_rfc3339(), profile_json],
        )?;
        conn.pragma_update(None, "user_version", 1u32)?;
    }

    // 2. 用当前仓库打开旧库，应自动执行 v1 -> v2 迁移并保留原有设备。
    let repo = SqliteDeviceRepository::open(&db_path)?;
    assert_eq!(
        repo.schema_version().await?,
        CURRENT_DEVICE_DB_SCHEMA_VERSION
    );

    let devices = repo.list_devices().await?;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id.0, legacy_id);
    assert_eq!(devices[0].name, "旧版办公机");
    assert!(devices[0].quick_apps.is_empty());

    let conn = Connection::open(&db_path)?;
    let v2_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM schema_migrations WHERE version = 2",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(v2_count, 1);
    Ok(())
}

/// 验证 `Device.quick_apps` 的完整保存、有序读取、覆盖更新与删除设备时的外键级联清理。
#[tokio::test]
async fn sqlite_roundtrips_and_cascade_deletes_device_quick_apps() -> TestResult {
    let dir = tempdir()?;
    let db_path = dir.path().join("quick_apps.sqlite");
    let repo = SqliteDeviceRepository::open(&db_path)?;

    let now = Utc::now().trunc_subsecs(3);
    let ep = endpoint("node-quickapps-44556677")?;
    let mut device = Device::new("游戏与办公主机", ep, DeviceOs::Windows, now)?;

    let app_vscode = QuickLaunchApp {
        launch_mode: Default::default(),
        app_id: None,
        id: Uuid::new_v4(),
        name: "Visual Studio Code".to_owned(),
        executable_path: r"C:\Users\kong\AppData\Local\Programs\Microsoft VS Code\Code.exe"
            .to_owned(),
        args: vec!["--new-window".to_owned(), r"C:\workspace".to_owned()],
        icon_key: Some("editor".to_owned()),
    };
    let app_edge = QuickLaunchApp {
        launch_mode: Default::default(),
        app_id: None,
        id: Uuid::new_v4(),
        name: "Microsoft Edge".to_owned(),
        executable_path: r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".to_owned(),
        args: Vec::new(),
        icon_key: Some("browser".to_owned()),
    };
    device.upsert_quick_app(app_vscode.clone(), now)?;
    device.upsert_quick_app(app_edge.clone(), now)?;

    repo.save_device(&device).await?;

    let loaded = repo
        .get_device(device.id)
        .await?
        .ok_or("应按主键读取到含 quick_apps 的设备")?;
    assert_eq!(
        loaded.quick_apps,
        vec![app_vscode.clone(), app_edge.clone()]
    );

    let listed = repo.list_devices().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].quick_apps.len(), 2);

    // 移除其中一项并重存，确认旧行被事务内原子替换。
    assert!(device.remove_quick_app(app_vscode.id, now));
    repo.save_device(&device).await?;
    let updated = repo
        .get_device(device.id)
        .await?
        .ok_or("更新 quick_apps 后应可读取设备")?;
    assert_eq!(updated.quick_apps, vec![app_edge]);

    // 删除设备后，关联的 `device_quick_apps` 必须通过外键 `ON DELETE CASCADE` 自动清空。
    assert!(repo.delete_device(device.id).await?);
    let conn = Connection::open(&db_path)?;
    let remaining_apps: i64 =
        conn.query_row("SELECT COUNT(*) FROM device_quick_apps", [], |row| {
            row.get(0)
        })?;
    assert_eq!(remaining_apps, 0);
    Ok(())
}
