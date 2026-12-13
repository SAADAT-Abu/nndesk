//! 双列表持久化与跨连接并发回归。@author kongweiguang

use std::{error::Error, path::Path, sync::Arc};

use chrono::Utc;
use nndesk_application::{DeviceDirectoryService, ports::storage::DeviceRepository};
use nndesk_domain::{
    Device, DeviceDiscoverySource, DeviceOs, EndpointIdentity,
    QuickAppLaunchMode::{self, DesktopQuick, StandaloneApp},
    QuickLaunchApp,
};
use nndesk_infrastructure::{InfraError, SqliteDeviceRepository};
use rusqlite::Connection;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error>>;

/// 两种模式共享软件标识，但各自持有用于排序和删除的行号。
fn app(index: usize, launch_mode: QuickAppLaunchMode) -> QuickLaunchApp {
    QuickLaunchApp {
        id: Uuid::new_v4(),
        name: format!("应用{index}"),
        executable_path: format!(r"C:\应用\{index}.exe"),
        launch_mode,
        app_id: Some(format!("id-{index}")),
        args: vec![],
        icon_key: None,
    }
}

/// 用固定节点模拟多个 mDNS 快照指向同一台机器。
fn device() -> Device {
    Device::new(
        "工作站",
        EndpointIdentity::parse("test-apps-12345").unwrap(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .unwrap()
}

/// 从真实设备聚合还原 v2 表结构，并保持 WAL 连接打开以验证快照包含未 checkpoint 的记录。
async fn legacy(path: &Path) -> Result<(Device, Connection), Box<dyn Error>> {
    let repo = SqliteDeviceRepository::open(path)?;
    let mut saved = device();
    saved.upsert_quick_app(app(0, DesktopQuick), Utc::now())?;
    repo.save_device(&saved).await?;
    drop(repo);
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "DROP INDEX idx_quick_apps_device_order;
        ALTER TABLE device_quick_apps DROP COLUMN launch_mode;
        ALTER TABLE device_quick_apps DROP COLUMN app_id;
        ALTER TABLE devices DROP COLUMN last_app_tab;
        CREATE INDEX idx_quick_apps_device_order ON device_quick_apps(device_id,sort_order);
        DELETE FROM schema_migrations WHERE version=3;
        PRAGMA user_version=2;
        UPDATE devices SET notes='wal';",
    )?;
    Ok((saved, conn))
}

/// 校验 v2 快照独立可读，升级后默认页签、原行号和新增模式均可重开。
#[tokio::test]
async fn migrates_live_wal_and_preserves_recovery_copy() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("apps.db");
    let (saved, _writer) = legacy(&path).await?;
    let repo = SqliteDeviceRepository::open(&path)?;
    let backup = Connection::open(dir.path().join("apps.db.v2.bak"))?;
    assert_eq!(
        backup.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?,
        2
    );
    assert_eq!(
        backup.query_row("SELECT notes FROM devices", [], |row| row
            .get::<_, String>(0))?,
        "wal"
    );
    assert!(
        backup
            .prepare("SELECT launch_mode FROM device_quick_apps")
            .is_err()
    );
    let old = repo.get_device(saved.id).await?.unwrap();
    assert_eq!(old.last_app_tab, DesktopQuick);
    assert_eq!(old.quick_apps[0].id, saved.quick_apps[0].id);
    assert_eq!(old.quick_apps[0].launch_mode, DesktopQuick);
    assert_eq!(old.quick_apps[0].app_id, None);
    repo.upsert_quick_app_atomic(saved.id, app(0, StandaloneApp))
        .await?;
    repo.set_device_last_app_tab_atomic(saved.id, StandaloneApp)
        .await?;
    drop(repo);
    let repo = SqliteDeviceRepository::open(path)?;
    assert_eq!(repo.schema_version().await?, 3);
    let current = repo.get_device(saved.id).await?.unwrap();
    assert_eq!(current.last_app_tab, StandaloneApp);
    assert_eq!(current.quick_apps.len(), 2);
    assert_eq!(current.quick_apps[1].app_id.as_deref(), Some("id-0"));
    Ok(())
}

/// 最后一步插入历史时失败也必须撤销所有 DDL 和版本号；未来库不得降级。
#[tokio::test]
async fn rolls_back_failed_ddl_and_rejects_future_schema() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("apps.db");
    let (_, conn) = legacy(&path).await?;
    conn.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON schema_migrations BEGIN SELECT RAISE(ABORT,'forced'); END;")?;
    assert!(
        SqliteDeviceRepository::open(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("forced")
    );
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?,
        2
    );
    assert!(
        conn.prepare("SELECT launch_mode FROM device_quick_apps")
            .is_err()
    );
    assert!(conn.prepare("SELECT last_app_tab FROM devices").is_err());
    assert_eq!(
        conn.query_row("SELECT count(*) FROM device_quick_apps", [], |row| row
            .get::<_, i64>(0))?,
        1
    );
    conn.execute_batch("DROP TRIGGER fail")?;
    drop(SqliteDeviceRepository::open(&path)?);
    conn.execute_batch("PRAGMA user_version=4")?;
    assert!(matches!(
        SqliteDeviceRepository::open(path),
        Err(InfraError::UnsupportedSchemaVersion {
            found: 4,
            supported: 3,
            ..
        })
    ));
    Ok(())
}

/// 上次失败留下的恢复副本不能冒充重试时的新快照，也不能被覆盖。
#[tokio::test]
async fn failed_migration_retry_preserves_old_and_snapshots_current_v2() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("apps.db");
    let (_, conn) = legacy(&path).await?;
    conn.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON schema_migrations BEGIN SELECT RAISE(ABORT,'forced'); END;")?;
    assert!(SqliteDeviceRepository::open(&path).is_err());
    let first = dir.path().join("apps.db.v2.bak");
    assert!(first.exists());
    conn.execute_batch("DROP TRIGGER fail; UPDATE devices SET notes='after-failure';")?;
    drop(SqliteDeviceRepository::open(&path)?);
    let mut snapshots = Vec::new();
    for entry in std::fs::read_dir(dir.path())? {
        let path = entry?.path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("apps.db.v2")
            && path.extension().is_some_and(|ext| ext == "bak")
        {
            let backup = Connection::open(&path)?;
            snapshots.push((
                path,
                backup.query_row("SELECT notes FROM devices", [], |row| {
                    row.get::<_, String>(0)
                })?,
            ));
        }
    }
    assert_eq!(snapshots.len(), 2);
    assert!(
        snapshots
            .iter()
            .any(|(path, note)| path == &first && note == "wal")
    );
    assert!(
        snapshots
            .iter()
            .any(|(path, note)| path != &first && note == "after-failure")
    );
    Ok(())
}

/// 不能把用户同名文件当成恢复快照覆盖或移除。
#[tokio::test]
async fn migration_does_not_overwrite_unrelated_backup_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("apps.db");
    let (_, _conn) = legacy(&path).await?;
    let backup = dir.path().join("apps.db.v2.bak");
    std::fs::write(&backup, b"unrelated")?;
    assert!(SqliteDeviceRepository::open(&path).is_err());
    assert_eq!(std::fs::read(&backup)?, b"unrelated");
    Ok(())
}

/// 两条真实连接交错写满两页，随后过期资料保存、同页去重和另一页排序均不得丢行。
#[tokio::test]
async fn independent_caps_and_atomic_sibling_edits() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("apps.db");
    let first = SqliteDeviceRepository::open(&path)?;
    let second = SqliteDeviceRepository::open(&path)?;
    let stale = device();
    let id = stale.id;
    first.save_device(&stale).await?;
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..24 {
        for mode in [DesktopQuick, StandaloneApp] {
            let repo = if (index % 2 == 0) == (mode == DesktopQuick) {
                first.clone()
            } else {
                second.clone()
            };
            tasks.spawn(async move { repo.upsert_quick_app_atomic(id, app(index, mode)).await });
        }
    }
    while let Some(result) = tasks.join_next().await {
        result??;
    }
    for mode in [DesktopQuick, StandaloneApp] {
        assert!(
            first
                .upsert_quick_app_atomic(id, app(24, mode))
                .await
                .is_err()
        );
    }
    first
        .set_device_last_app_tab_atomic(id, StandaloneApp)
        .await?;
    second.save_device_details(&stale).await?;
    let full = first.get_device(id).await?.unwrap();
    assert_eq!(full.quick_apps.len(), 48);
    assert_eq!(full.last_app_tab, StandaloneApp);
    let mut ids: Vec<_> = full
        .quick_apps_for_mode(StandaloneApp)
        .map(|item| item.id)
        .collect();
    ids.reverse();
    let removed = full.quick_apps[0].id;
    let (left, right) = tokio::join!(
        first.reorder_quick_apps_atomic(id, StandaloneApp, &ids),
        second.remove_quick_app_atomic(id, removed)
    );
    left?;
    right?;
    let after = first.get_device(id).await?.unwrap();
    assert_eq!(
        after
            .quick_apps_for_mode(StandaloneApp)
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        ids
    );
    assert_eq!(after.quick_apps_for_mode(DesktopQuick).count(), 23);
    assert!(
        first
            .reorder_quick_apps_atomic(id, StandaloneApp, &ids[1..])
            .await
            .is_err()
    );
    let conn = Connection::open(path)?;
    assert_eq!(
        conn.query_row(
            "SELECT MAX(sort_order) FROM device_quick_apps WHERE launch_mode='desktop_quick'",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        22
    );
    Ok(())
}

/// 首次认领保留选择主键；后续发现不覆盖原记录，批量中途失败向上返回且不留下半批。
#[tokio::test]
async fn lan_identity_and_persistence_errors_are_preserved() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("apps.db");
    let repo = Arc::new(SqliteDeviceRepository::open(&path)?);
    let service = DeviceDirectoryService::new(repo.clone(), None, None);
    let mut lan = device();
    lan.discovery_source = DeviceDiscoverySource::LanMdns;
    let id = service.ensure_device_persisted(&lan).await?;
    assert_eq!(id, lan.id);
    service
        .upsert_quick_launch_app(id, app(0, DesktopQuick))
        .await?;
    lan.id = nndesk_domain::DeviceId::new();
    assert_eq!(service.ensure_device_persisted(&lan).await?, id);
    let conn = Connection::open(path)?;
    conn.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON device_quick_apps WHEN NEW.app_id='id-2' BEGIN SELECT RAISE(ABORT,'forced'); END;")?;
    let err = service
        .batch_add_quick_apps(id, vec![app(1, StandaloneApp), app(2, StandaloneApp)])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("forced"));
    let saved = repo.get_device(id).await?.unwrap();
    assert_eq!(saved.discovery_source, DeviceDiscoverySource::Saved);
    assert_eq!(saved.quick_apps.len(), 1);
    Ok(())
}
