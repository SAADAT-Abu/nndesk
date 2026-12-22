//! 设备应用子表行级事务。@author kongweiguang

use chrono::Utc;
use nndesk_application::AppError;
use nndesk_domain::{Device, DeviceId, QuickAppLaunchMode, QuickLaunchApp};
use rusqlite::{Transaction, TransactionBehavior, params};
use uuid::Uuid;

use super::{
    InfraError, SqliteDeviceRepository, hydrate_devices, load_device_rows_with_filter,
    map_sqlite_write_error,
};

pub(super) enum Edit {
    Upsert(Vec<QuickLaunchApp>),
    Remove(Uuid),
    Reorder(QuickAppLaunchMode, Vec<Uuid>),
    Tab(QuickAppLaunchMode),
}

impl SqliteDeviceRepository {
    /// 先获得跨连接写锁，再读取最多两页的聚合；只把变更行落库，提交失败不发布快照。
    pub(super) async fn edit_apps(&self, id: DeviceId, edit: Edit) -> Result<Device, AppError> {
        let repo = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = repo.lock_conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| InfraError::database("Starting the app edit", err.to_string()))?;
            let key = id.to_string();
            let rows = load_device_rows_with_filter(&tx, "WHERE id=?1", Some(&key))?;
            let mut device = hydrate_devices(&tx, rows)?
                .pop()
                .ok_or_else(|| AppError::NotFound(format!("Device {id} not found")))?;
            let now = Utc::now();
            match edit {
                Edit::Upsert(items) => {
                    for app in items {
                        let row_id = device.upsert_quick_app(app, now)?;
                        let saved = device
                            .quick_apps
                            .iter()
                            .find(|item| item.id == row_id)
                            .ok_or_else(|| {
                                AppError::Internal("The app row number is missing".into())
                            })?;
                        write_app(&tx, &key, saved)?;
                    }
                }
                Edit::Remove(row_id) => {
                    let mode = device
                        .quick_apps
                        .iter()
                        .find(|app| app.id == row_id)
                        .ok_or_else(|| AppError::NotFound(format!("App {row_id} not found")))?
                        .launch_mode;
                    tx.execute(
                        "DELETE FROM device_quick_apps WHERE device_id=?1 AND id=?2",
                        params![key, row_id.to_string()],
                    )
                    .map_err(|err| map_sqlite_write_error("Deleting the app", err))?;
                    device.remove_quick_app(row_id, now);
                    write_order(&tx, &device, mode)?;
                }
                Edit::Reorder(mode, ids) => {
                    device.reorder_quick_apps_for_mode(mode, &ids, now)?;
                    write_order(&tx, &device, mode)?;
                }
                Edit::Tab(tab) => device.last_app_tab = tab,
            }
            device.updated_at = now;
            tx.execute(
                "UPDATE devices SET last_app_tab=?1, updated_at=?2 WHERE id=?3",
                params![device.last_app_tab.as_str(), now.to_rfc3339(), key],
            )
            .map_err(|err| map_sqlite_write_error("Updating the device app preferences", err))?;
            tx.commit()
                .map_err(|err| InfraError::database("Committing the app edit", err.to_string()))?;
            Ok(device)
        })
        .await
        .map_err(|err| AppError::Internal(format!("App transaction error: {err}")))?
    }
}

/// 新行按模式追加，命中旧行保留序号；其他设备或模式的主键冲突不能被当作更新。
pub(super) fn write_app(
    tx: &Transaction<'_>,
    key: &str,
    app: &QuickLaunchApp,
) -> Result<(), InfraError> {
    let args = serde_json::to_string(&app.args)
        .map_err(|err| InfraError::database("Serializing the launch arguments", err.to_string()))?;
    let affected = tx.execute("INSERT INTO device_quick_apps(id,device_id,launch_mode,app_id,name,executable_path,args_json,icon_key,sort_order)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,(SELECT COALESCE(MAX(sort_order)+1,0) FROM device_quick_apps WHERE device_id=?2 AND launch_mode=?3))
        ON CONFLICT(id) DO UPDATE SET app_id=excluded.app_id,name=excluded.name,executable_path=excluded.executable_path,args_json=excluded.args_json,icon_key=excluded.icon_key
        WHERE device_id=excluded.device_id AND launch_mode=excluded.launch_mode",
        params![app.id.to_string(), key, app.launch_mode.as_str(), app.app_id, app.name, app.executable_path, args, app.icon_key])
        .map_err(|err| map_sqlite_write_error("Writing the app", err))?;
    if affected != 1 {
        return Err(InfraError::Conflict {
            reason: "The app row number is already in use".into(),
        });
    }
    Ok(())
}

/// 删除和排序共用紧凑序号；仅更新确实移动的行，不触碰同设备另一页。
fn write_order(
    tx: &Transaction<'_>,
    device: &Device,
    mode: QuickAppLaunchMode,
) -> Result<(), InfraError> {
    for (index, app) in (0i64..).zip(device.quick_apps_for_mode(mode)) {
        tx.execute("UPDATE device_quick_apps SET sort_order=?1 WHERE device_id=?2 AND launch_mode=?3 AND id=?4 AND sort_order<>?1",
            params![index, device.id.to_string(), mode.as_str(), app.id.to_string()]).map_err(|err| map_sqlite_write_error("Updating the app order", err))?;
    }
    Ok(())
}
