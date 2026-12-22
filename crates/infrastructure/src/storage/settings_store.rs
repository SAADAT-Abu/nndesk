//! 基于 TOML 的原子配置存储：独立 DTO 转换、乐观 `revision` 并发门禁与只读损坏恢复保护。
//!
//! 关键不变量：
//! - 仅当磁盘当前 `revision == expected_revision` 时递增版本并原子落盘，否则返回 `AppError::Conflict`；
//! - 配置文件损坏或出现未知未来 `schema_version` 时进入可读恢复错误态，绝不静默覆盖用户原文件；
//! - 通过 `NNDESK_CONFIG_ROOT` 支持隔离测试目录与正式 `~/.nndesk` / 开发 `~/.nndesk-dev` 目录。
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use nndesk_application::{
    AppError,
    ports::storage::{AppSettings, SettingsStore},
};
use tokio::task;

use crate::{
    error::InfraError,
    paths::DataDirLayout,
    storage::{
        atomic::{atomic_write_file, ensure_regular_or_missing},
        settings_dto::{
            CURRENT_SETTINGS_SCHEMA_VERSION, encode_settings_toml, parse_settings_toml,
            validate_app_settings,
        },
    },
};

/// 单个 `settings.toml` 文件允许读取的最大字节数（2 MiB），防止异常超大损坏文件引发 OOM。
const MAX_SETTINGS_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// 配置文件健康与恢复诊断状态，供启动引导与设置页展示可读修复指引。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SettingsRecoveryState {
    /// 首次运行尚无 `settings.toml`，加载将返回默认值且允许以 `expected_revision = 0` 创建。
    NotInitialized,
    /// 配置文件格式与版本均有效，处于正常可读写状态。
    Healthy { revision: u64 },
    /// 配置文件存在语法、字段或语义损坏，原文件已保留且禁止自动覆盖。
    Corrupt {
        path: PathBuf,
        reason: String,
        original_preserved: bool,
    },
    /// 配置文件由更高版本客户端写入，拒绝降级解析与覆盖。
    UnsupportedFutureVersion {
        path: PathBuf,
        found_version: u32,
        supported_version: u32,
        original_preserved: bool,
    },
}

/// TOML 持久化应用设置存储适配器。
#[derive(Clone)]
pub struct TomlSettingsStore {
    settings_path: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl TomlSettingsStore {
    /// 按默认数据目录规则构造（优先读取 `NNDESK_CONFIG_ROOT`，否则正式 `~/.nndesk` / 开发 `~/.nndesk-dev`）。
    pub fn from_env() -> Result<Self, InfraError> {
        let layout = DataDirLayout::resolve_default()?;
        Ok(Self::from_layout(&layout))
    }

    /// 绑定指定数据根目录下的 `settings.toml`，便于测试与依赖注入隔离目录。
    pub fn in_root(root: impl Into<PathBuf>) -> Result<Self, InfraError> {
        let layout = DataDirLayout::from_root(root)?;
        Ok(Self::from_layout(&layout))
    }

    /// 从标准目录布局构造设置存储。
    pub fn from_layout(layout: &DataDirLayout) -> Self {
        Self {
            settings_path: layout.settings_path(),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    /// 返回当前绑定的 `settings.toml` 路径。
    pub fn settings_path(&self) -> &Path {
        &self.settings_path
    }

    /// 检查当前磁盘配置文件的健康或恢复状态，绝不修改或覆写原文件。
    pub async fn inspect_recovery_state(&self) -> Result<SettingsRecoveryState, AppError> {
        let store = self.clone();
        task::spawn_blocking(move || store.inspect_recovery_state_sync())
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("Checking the config restore state: {err}"),
            })?
            .map_err(AppError::from)
    }

    /// 同步探测配置文件状态，将损坏和未来版本显式归类为可读恢复态。
    fn inspect_recovery_state_sync(&self) -> Result<SettingsRecoveryState, InfraError> {
        let _guard = self.lock_write_gate()?;
        match self.read_existing_settings_sync() {
            Ok(None) => Ok(SettingsRecoveryState::NotInitialized),
            Ok(Some(settings)) => Ok(SettingsRecoveryState::Healthy {
                revision: settings.revision,
            }),
            Err(InfraError::CorruptConfiguration { reason, .. }) => {
                Ok(SettingsRecoveryState::Corrupt {
                    path: self.settings_path.clone(),
                    reason,
                    original_preserved: true,
                })
            }
            Err(InfraError::UnsupportedSchemaVersion {
                found, supported, ..
            }) => Ok(SettingsRecoveryState::UnsupportedFutureVersion {
                path: self.settings_path.clone(),
                found_version: found,
                supported_version: supported,
                original_preserved: true,
            }),
            Err(other) => Err(other),
        }
    }

    /// 同步加载配置；文件不存在返回默认值，损坏或未来版本 fail-closed 保留原文件。
    fn load_sync(&self) -> Result<AppSettings, InfraError> {
        let _guard = self.lock_write_gate()?;
        Ok(self.read_existing_settings_sync()?.unwrap_or_default())
    }

    /// 在进程互斥门禁内执行 `expected_revision` CAS 校验、版本递增与同目录原子替换。
    fn save_if_revision_matches_sync(
        &self,
        settings: &AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, InfraError> {
        validate_app_settings(settings)?;
        let _guard = self.lock_write_gate()?;

        // 先尝试读取并校验磁盘现状：若原文件已损坏或属于未知未来版本，必须拒绝覆盖以保护用户数据。
        let current_revision = match self.read_existing_settings_sync()? {
            Some(existing) => existing.revision,
            None => 0,
        };
        if current_revision != expected_revision {
            return Err(InfraError::Conflict {
                reason: format!(
                    "Settings version conflict: expected revision={expected_revision}, current disk revision={current_revision}. Reload before saving"
                ),
            });
        }

        let next_revision = expected_revision.checked_add(1).ok_or_else(|| {
            InfraError::invalid_input(
                "revision",
                "The settings version number reached the u64 limit and cannot be incremented",
            )
        })?;
        let rendered = encode_settings_toml(settings, next_revision)?;
        atomic_write_file(&self.settings_path, rendered.as_bytes())?;

        let mut saved = settings.clone();
        saved.device_name = saved.device_name.trim().to_owned();
        saved.revision = next_revision;
        Ok(saved)
    }

    /// 读取磁盘已有 `settings.toml` 并按 DTO 边界解析；文件不存在返回 `Ok(None)`。
    fn read_existing_settings_sync(&self) -> Result<Option<AppSettings>, InfraError> {
        ensure_regular_or_missing(&self.settings_path)?;
        match fs::symlink_metadata(&self.settings_path) {
            Ok(meta) if meta.len() > MAX_SETTINGS_FILE_BYTES => {
                return Err(InfraError::CorruptConfiguration {
                    path: self.settings_path.display().to_string(),
                    reason: format!(
                        "The config file size ({} bytes) exceeds the safety limit ({MAX_SETTINGS_FILE_BYTES} bytes)",
                        meta.len()
                    ),
                });
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(InfraError::storage_io(
                    "Checking the settings.toml size",
                    err,
                ));
            }
        }
        let raw = match fs::read_to_string(&self.settings_path) {
            Ok(content) => content,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) if err.kind() == ErrorKind::InvalidData => {
                return Err(InfraError::CorruptConfiguration {
                    path: self.settings_path.display().to_string(),
                    reason: "The config file contains non-UTF-8 bytes".to_owned(),
                });
            }
            Err(err) => return Err(InfraError::storage_io("Reading settings.toml", err)),
        };

        let path_label = self.settings_path.display().to_string();
        let parsed = parse_settings_toml(&raw, &path_label)?;
        Ok(Some(parsed))
    }

    /// 获取进程内串行写锁，避免并发保存竞态跳过 CAS 检查。
    fn lock_write_gate(&self) -> Result<std::sync::MutexGuard<'_, ()>, InfraError> {
        self.write_lock
            .lock()
            .map_err(|_| InfraError::InvalidInput {
                field: "write_lock",
                reason: "The config storage mutex is poisoned".to_owned(),
            })
    }
}

/// 返回当前受支持的配置文件 schema 版本号，供外部诊断或升级提示使用。
pub fn supported_settings_schema_version() -> u32 {
    CURRENT_SETTINGS_SCHEMA_VERSION
}

#[async_trait::async_trait]
impl SettingsStore for TomlSettingsStore {
    /// 异步加载持久化配置，将同步文件读取调度至 Tokio 阻塞池。
    async fn load(&self) -> Result<AppSettings, AppError> {
        let store = self.clone();
        task::spawn_blocking(move || store.load_sync())
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("Loading app settings: {err}"),
            })?
            .map_err(AppError::from)
    }

    /// 异步执行乐观 `revision` 校验与原子写入；冲突时返回 `AppError::Conflict`。
    async fn save_if_revision_matches(
        &self,
        settings: &AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, AppError> {
        let store = self.clone();
        let settings = settings.clone();
        task::spawn_blocking(move || {
            store.save_if_revision_matches_sync(&settings, expected_revision)
        })
        .await
        .map_err(|err| InfraError::TaskJoin {
            reason: format!("Saving app settings: {err}"),
        })?
        .map_err(AppError::from)
    }
}
