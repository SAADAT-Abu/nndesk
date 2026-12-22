//! 账本文件的读写：Write-Ahead 原子落盘、损坏文件隔离与跨进程所有权探测。
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use super::model::{LEDGER_SCHEMA_VERSION, LedgerFile};
use crate::{error::InfraError, storage::atomic::atomic_write_file};

/// 读取结果：`corrupt_moved_to` 非空表示原文件无法解析，已被改名保留以供排查，账本从空白开始。
pub(super) struct LoadedLedger {
    pub file: Option<LedgerFile>,
    pub corrupt_moved_to: Option<PathBuf>,
}

/// 读取账本文件。
///
/// 设计取舍：解析失败不能阻塞崩溃自愈（否则用户窗口永远无法还原且后续全部拒改），
/// 因此把损坏文件改名为 `.corrupt` 保留证据并按空账本继续；更高 schema 版本则拒绝覆盖。
pub(super) fn load(path: &Path) -> Result<LoadedLedger, InfraError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(LoadedLedger {
                file: None,
                corrupt_moved_to: None,
            });
        }
        Err(error) => return Err(InfraError::storage_io("Reading the viewport ledger", error)),
    };
    match serde_json::from_slice::<LedgerFile>(&bytes) {
        Ok(file) if file.schema_version > LEDGER_SCHEMA_VERSION => {
            Err(InfraError::UnsupportedSchemaVersion {
                target: "viewport_ledger",
                found: file.schema_version,
                supported: LEDGER_SCHEMA_VERSION,
            })
        }
        Ok(file) => Ok(LoadedLedger {
            file: Some(file),
            corrupt_moved_to: None,
        }),
        Err(error) => {
            let quarantine = corrupt_path(path);
            fs::rename(path, &quarantine).map_err(|err| {
                InfraError::storage_io("Quarantining the corrupted viewport ledger", err)
            })?;
            tracing::warn!(error = %error, path = %quarantine.display(), "视口账本已损坏，已改名保留");
            Ok(LoadedLedger {
                file: None,
                corrupt_moved_to: Some(quarantine),
            })
        }
    }
}

/// 写入账本：有记录时 `.tmp`→`rename` 原子替换；无记录时删除文件（账本为空即无残留可自愈）。
///
/// 写盘失败必须原样向上返回，调用方据此拒绝修改窗口（Write-Ahead 的核心约束）。
pub(super) fn save(path: &Path, file: &LedgerFile) -> Result<(), InfraError> {
    if file.records.is_empty() && file.handoff.is_none() {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(InfraError::storage_io(
                "Deleting the empty viewport ledger",
                error,
            )),
        };
    }
    let bytes = serde_json::to_vec_pretty(file).map_err(|error| {
        InfraError::invalid_input(
            "viewport_ledger",
            format!("Ledger serialization failed: {error}"),
        )
    })?;
    atomic_write_file(path, &bytes)
}

/// 宽松读取磁盘上的账本头信息，用于判断自己是否已被新持有者取代；不存在或无法解析均视为无冲突。
pub(super) fn peek(path: &Path) -> Option<LedgerFile> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice::<LedgerFile>(&bytes).ok()
}

/// 损坏文件的隔离路径：在原文件名后追加 `.corrupt`。
fn corrupt_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".corrupt");
    path.with_file_name(name)
}
