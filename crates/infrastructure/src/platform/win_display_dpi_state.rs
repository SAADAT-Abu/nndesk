//! Windows 物理显示器系统 DPI 缩放崩溃恢复状态持久化模块（`physical_display_dpi_state.json`）。
//!
//! 根因治本说明：
//! - 与 `ChangeDisplaySettingsExW(dwFlags = 0)` 纯内存临时态分辨率不同，Windows CCD `-4`
//!   （`DisplayConfigSetDeviceInfo`）写入的系统 DPI 缩放立即落入系统配置，不会随进程崩溃自动撤销；
//! - 若仅依赖内存态 `RESTORE_REGISTRY`，被控端一旦发生硬崩溃、强制终止或服务重启，用户物理屏将被永久锁死在
//!   远控缩放比例（如 150%/200%）；
//! - 本模块与 `virtual_display_state.json` 同级维护原子持久化状态文件，严格采用 Write-Ahead 流程：
//!   修改物理屏 DPI 前先将原始缩放值原子写盘（`.tmp` → rename），写盘失败直接拒绝修改；修改后回填实际
//!   生效值；正常断开或硬崩溃重启冷启动时均从磁盘读取并自动还原，全部还原成功后删除状态文件。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{
    error::InfraError,
    paths::DataDirLayout,
    platform::win_display_mode::WINDOWS_DPI_SCALE_TABLE,
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 与 `virtual_display_state.json` 同级存放的物理屏 DPI 崩溃恢复状态文件名。
pub const PHYSICAL_DPI_STATE_FILENAME: &str = "physical_display_dpi_state.json";

/// 物理屏 DPI 恢复状态文件当前 schema 版本号。
pub const PHYSICAL_DPI_STATE_SCHEMA_VERSION: u32 = 1;

/// 防止损坏或恶意超大状态文件耗尽内存的读取上限（1 MiB）。
const MAX_PHYSICAL_DPI_STATE_BYTES: u64 = 1024 * 1024;

/// 单个物理显示器在远控会话前后的 DPI 缩放持久化快照。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersistedPhysicalDpiEntry {
    /// Win32 GDI 显示设备名（如 `\\.\DISPLAY1`）。
    pub device_name: String,
    /// 首次修改前采集的宿主机原始系统 DPI 缩放百分比（一旦落盘在还原前保持不可变）。
    pub original_scale_percent: u16,
    /// 最近一次远控修改前后记录的目标/实际生效 DPI 缩放百分比。
    pub applied_scale_percent: u16,
    /// 最近一次写入状态文件的 Unix 秒级时间戳。
    pub updated_at_unix_secs: u64,
}

/// 跨进程共享的物理屏 DPI 崩溃恢复状态文件结构。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersistedPhysicalDpiState {
    pub schema_version: u32,
    /// 以小写 GDI 设备名为键，避免大小写差异产生重复还原项。
    #[serde(default)]
    pub entries: BTreeMap<String, PersistedPhysicalDpiEntry>,
}

impl Default for PersistedPhysicalDpiState {
    fn default() -> Self {
        Self::new()
    }
}

impl PersistedPhysicalDpiState {
    /// 构造空的物理屏 DPI 恢复状态。
    pub fn new() -> Self {
        Self {
            schema_version: PHYSICAL_DPI_STATE_SCHEMA_VERSION,
            entries: BTreeMap::new(),
        }
    }

    /// 判断是否已无任何待还原的物理屏 DPI 条目。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 按设备名（大小写不敏感）查询已持久化的恢复条目。
    pub fn get(&self, device_name: &str) -> Option<&PersistedPhysicalDpiEntry> {
        self.entries.get(&normalize_device_key(device_name))
    }
}

/// 物理屏 DPI 崩溃恢复执行结果摘要。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PhysicalDpiRestoreReport {
    /// 本次成功还原原始 DPI 的活跃物理屏列表。
    pub restored_devices: Vec<String>,
    /// 系统已拔出/不再活跃因而自动清理的陈旧设备列表。
    pub pruned_inactive_devices: Vec<String>,
    /// 本次还原失败、仍保留在磁盘等待重试的错误信息列表。
    pub failures: Vec<String>,
}

impl PhysicalDpiRestoreReport {
    /// 判断是否未发生任何还原失败。
    pub fn is_clean(&self) -> bool {
        self.failures.is_empty()
    }
}

/// 计算指定配置根目录下物理屏 DPI 崩溃恢复状态文件的完整路径。
pub fn physical_display_dpi_state_path(config_root: &Path) -> PathBuf {
    config_root.join(PHYSICAL_DPI_STATE_FILENAME)
}

/// 解析默认物理屏 DPI 恢复状态路径：优先遵循 `DataDirLayout::resolve_default()`（含 `NNDESK_CONFIG_ROOT`），
/// 在无用户主目录的 Windows `LocalSystem` 服务态自动回落至 `%ProgramData%\nnDesk\host`。
pub fn resolve_default_physical_dpi_state_path() -> Result<PathBuf, InfraError> {
    let layout = DataDirLayout::resolve_default()
        .or_else(|_| DataDirLayout::resolve_windows_service_default())?;
    Ok(layout.physical_display_dpi_state_path())
}

/// 绑定状态文件路径的物理屏 DPI 崩溃安全持久化存储，支持全平台纯逻辑测试与 Windows CCD 联动。
#[derive(Clone, Debug)]
pub struct PhysicalDpiRecoveryStore {
    state_path: PathBuf,
}

impl PhysicalDpiRecoveryStore {
    /// 绑定指定状态文件路径构造持久化恢复存储。
    pub fn new(state_path: PathBuf) -> Self {
        Self { state_path }
    }

    /// 按配置根目录构造位于 `virtual_display_state.json` 同级的物理屏 DPI 恢复存储。
    pub fn in_config_root(config_root: &Path) -> Self {
        Self::new(physical_display_dpi_state_path(config_root))
    }

    /// 返回当前绑定的状态文件路径。
    pub fn path(&self) -> &Path {
        &self.state_path
    }

    /// 从磁盘加载待还原的物理屏 DPI 状态；文件不存在时返回空状态，损坏或未知版本返回明确错误。
    pub fn load(&self) -> Result<PersistedPhysicalDpiState, InfraError> {
        ensure_regular_or_missing(&self.state_path)?;
        let metadata = match fs::metadata(&self.state_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(PersistedPhysicalDpiState::new());
            }
            Err(err) => {
                return Err(InfraError::storage_io(
                    "Reading the physical display DPI restore state metadata",
                    err,
                ));
            }
        };
        if metadata.len() > MAX_PHYSICAL_DPI_STATE_BYTES {
            return Err(InfraError::CorruptConfiguration {
                path: self.state_path.display().to_string(),
                reason: format!(
                    "The physical display DPI restore state file is too large ({} bytes, limit {} bytes)",
                    metadata.len(),
                    MAX_PHYSICAL_DPI_STATE_BYTES
                ),
            });
        }
        let raw = match fs::read_to_string(&self.state_path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(PersistedPhysicalDpiState::new());
            }
            Err(err) => {
                return Err(InfraError::storage_io(
                    "Reading the physical display DPI restore state file",
                    err,
                ));
            }
        };
        let parsed: PersistedPhysicalDpiState =
            serde_json::from_str(&raw).map_err(|err| InfraError::CorruptConfiguration {
                path: self.state_path.display().to_string(),
                reason: format!(
                    "Failed to parse the physical display DPI restore state file: {err}"
                ),
            })?;
        if parsed.schema_version != PHYSICAL_DPI_STATE_SCHEMA_VERSION {
            return Err(InfraError::CorruptConfiguration {
                path: self.state_path.display().to_string(),
                reason: format!(
                    "Unsupported physical display DPI restore state version {} (supported version {})",
                    parsed.schema_version, PHYSICAL_DPI_STATE_SCHEMA_VERSION
                ),
            });
        }
        Ok(parsed)
    }

    /// 将状态原子落盘（`.tmp` → rename）；当所有条目已清空时自动删除状态文件保持目录洁净。
    pub fn save(&self, state: &PersistedPhysicalDpiState) -> Result<(), InfraError> {
        if state.entries.is_empty() {
            return self.remove_file();
        }
        let mut normalized = state.clone();
        normalized.schema_version = PHYSICAL_DPI_STATE_SCHEMA_VERSION;
        let bytes =
            serde_json::to_vec_pretty(&normalized).map_err(|err| InfraError::SystemControl {
                action: "save_physical_dpi_state",
                reason: format!(
                    "Failed to serialize the physical display DPI restore state: {err}"
                ),
            })?;
        atomic_write_file(&self.state_path, &bytes)
    }

    /// 幂等删除状态文件；文件已不存在时返回 `Ok(())`。
    pub fn remove_file(&self) -> Result<(), InfraError> {
        ensure_regular_or_missing(&self.state_path)?;
        match fs::remove_file(&self.state_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(InfraError::storage_io(
                "Cleaning up the physical display DPI restore state file",
                err,
            )),
        }
    }

    /// Write-Ahead 物理屏 DPI 修改护栏：
    /// 1. 校验设备名与原始/目标缩放档位合法性；
    /// 2. 在调用 `apply` 修改系统 DPI 之前，先将原始缩放值原子写盘（若该设备已存在记录，严禁覆盖其首次原始值）；
    ///    若预写盘失败，直接返回错误拒绝修改系统 DPI；
    /// 3. 调用 `apply` 执行真实修改：
    ///    - 若失败且为该设备首次写入，回滚清理该预写条目；
    ///    - 若成功，回填实际生效缩放值并再次原子落盘（若最终生效值已等于原始值，自动移除条目）。
    pub fn apply_dpi_scale_with_recovery<F>(
        &self,
        device_name: &str,
        original_scale_percent: u16,
        target_scale_percent: u16,
        apply: F,
    ) -> Result<u16, InfraError>
    where
        F: FnOnce() -> Result<u16, InfraError>,
    {
        validate_device_and_scale(
            device_name,
            original_scale_percent,
            "original_scale_percent",
        )?;
        validate_device_and_scale(device_name, target_scale_percent, "target_scale_percent")?;

        let key = normalize_device_key(device_name);
        let mut state = self.load()?;
        let was_absent = !state.entries.contains_key(&key);
        let now_secs = current_unix_secs();

        let previous_entry = state.entries.get(&key).cloned();
        match state.entries.get_mut(&key) {
            Some(existing) => {
                existing.applied_scale_percent = target_scale_percent;
                existing.updated_at_unix_secs = now_secs;
            }
            None => {
                state.entries.insert(
                    key.clone(),
                    PersistedPhysicalDpiEntry {
                        device_name: device_name.trim().to_owned(),
                        original_scale_percent,
                        applied_scale_percent: target_scale_percent,
                        updated_at_unix_secs: now_secs,
                    },
                );
            }
        }
        // Write-Ahead：修改系统前必须落盘成功，否则严禁触发 CCD 修改。
        self.save(&state)?;

        match apply() {
            Ok(effective_pct) => {
                let effective = if WINDOWS_DPI_SCALE_TABLE.contains(&effective_pct) {
                    effective_pct
                } else {
                    target_scale_percent
                };
                if let Some(entry) = state.entries.get_mut(&key) {
                    if effective == entry.original_scale_percent {
                        state.entries.remove(&key);
                    } else {
                        entry.applied_scale_percent = effective;
                        entry.updated_at_unix_secs = current_unix_secs();
                    }
                }
                let _ = self.save(&state);
                Ok(effective)
            }
            Err(err) => {
                if was_absent {
                    state.entries.remove(&key);
                } else if let Some(prev) = previous_entry {
                    state.entries.insert(key, prev);
                }
                let _ = self.save(&state);
                Err(err)
            }
        }
    }

    /// 显式登记某物理屏在修改前的原始 DPI 基线（用于分辨率切换联动前预落盘，已有记录不覆盖原始值）。
    pub fn record_baseline_if_absent(
        &self,
        device_name: &str,
        original_scale_percent: u16,
    ) -> Result<(), InfraError> {
        validate_device_and_scale(
            device_name,
            original_scale_percent,
            "original_scale_percent",
        )?;
        let key = normalize_device_key(device_name);
        let mut state = self.load()?;
        if state.entries.contains_key(&key) {
            return Ok(());
        }
        state.entries.insert(
            key,
            PersistedPhysicalDpiEntry {
                device_name: device_name.trim().to_owned(),
                original_scale_percent,
                applied_scale_percent: original_scale_percent,
                updated_at_unix_secs: current_unix_secs(),
            },
        );
        self.save(&state)
    }

    /// 剔除已完成还原或不再活跃的设备条目并同步更新/清理磁盘状态文件。
    pub fn remove_devices(&self, device_names: &[String]) -> Result<(), InfraError> {
        if device_names.is_empty() {
            return Ok(());
        }
        let mut state = self.load()?;
        if state.is_empty() {
            return Ok(());
        }
        for name in device_names {
            state.entries.remove(&normalize_device_key(name));
        }
        self.save(&state)
    }

    /// 从磁盘读取全部未归还的物理屏 DPI 条目并逐项调用外部回调还原：
    /// - 不再活跃的物理屏自动清理；
    /// - 还原成功的设备从磁盘剔除；
    /// - 还原失败的设备保留在磁盘，便于下次重试，绝不丢状态。
    pub fn restore_persisted_with<P, F>(
        &self,
        mut is_device_active: P,
        mut restore_dpi: F,
    ) -> Result<PhysicalDpiRestoreReport, InfraError>
    where
        P: FnMut(&str) -> bool,
        F: FnMut(&str, u16) -> Result<(), InfraError>,
    {
        let mut state = self.load()?;
        let mut report = PhysicalDpiRestoreReport::default();
        if state.is_empty() {
            return Ok(report);
        }

        let snapshot: Vec<(String, PersistedPhysicalDpiEntry)> = state
            .entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        for (key, entry) in snapshot {
            if !is_device_active(&entry.device_name) {
                state.entries.remove(&key);
                report.pruned_inactive_devices.push(entry.device_name);
                continue;
            }
            match restore_dpi(&entry.device_name, entry.original_scale_percent) {
                Ok(()) => {
                    state.entries.remove(&key);
                    report.restored_devices.push(entry.device_name);
                }
                Err(err) => {
                    report.failures.push(format!(
                        "Restoring the original DPI ({}%) of physical display {} failed: {err}",
                        entry.device_name, entry.original_scale_percent
                    ));
                }
            }
        }

        self.save(&state)?;
        Ok(report)
    }
}

/// 校验设备名非空且 DPI 缩放百分比落在 Windows CCD 标准阶梯表内。
fn validate_device_and_scale(
    device_name: &str,
    scale_percent: u16,
    field: &'static str,
) -> Result<(), InfraError> {
    if device_name.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "device_name",
            "The display device name cannot be empty",
        ));
    }
    if !WINDOWS_DPI_SCALE_TABLE.contains(&scale_percent) {
        return Err(InfraError::invalid_input(
            field,
            format!("Unsupported system DPI scaling {scale_percent}%"),
        ));
    }
    Ok(())
}

/// 将 GDI 设备名归一化为大小写不敏感索引键。
fn normalize_device_key(device_name: &str) -> String {
    device_name.trim().to_ascii_lowercase()
}

/// 获取当前 Unix 秒级时间戳（系统时钟倒拨时安全归零）。
fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
