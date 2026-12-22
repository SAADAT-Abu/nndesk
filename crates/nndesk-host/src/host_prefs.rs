//! 无头/系统服务被控端运行时安全与驱动偏好持久化（`host_runtime_prefs.json`）：
//! 负责将不在 `settings.toml` 中的关键安全开关（`assist_auth_mode`、`allow_file_transfer`、
//! `allow_same_account`）与首选虚拟外设驱动偏好原子持久化于 `%ProgramData%\nnDesk\host`，
//! 确保 `AdoptAndSync` 重启或远端电脑重启停留在锁屏界面时全部安全策略 100% 保留不回退。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use nndesk_application::AssistAuthMode;
use nndesk_infrastructure::HostAssistAuthModeDto;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// 将已写入临时文件的新内容原子替换到目标路径，任何失败都保留原有效文件。
///
/// P1-10 安全约束：Windows 使用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`
/// 做真正的原子覆盖替换；非 Windows 使用同目录 `fs::rename` + 父目录 `sync_all`。
/// **严禁在失败路径先 `remove_file` 删除原有效文件**（旧版先删后 rename 会丢毁原配置）。
fn atomic_replace_file(tmp_path: &Path, target_path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };

        let wide_from: Vec<u16> = tmp_path.as_os_str().encode_wide().chain(Some(0)).collect();
        let wide_to: Vec<u16> = target_path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: 两个宽字符串均以 null 结尾且在调用期间保持存活；flags 为合法组合。
        let result = unsafe {
            MoveFileExW(
                wide_from.as_ptr(),
                wide_to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp_path, target_path)?;
        if let Some(parent) = target_path.parent()
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

/// 服务目录内持久化运行时安全与驱动偏好的文件名。
pub const HOST_RUNTIME_PREFS_FILENAME: &str = "host_runtime_prefs.json";

fn default_true() -> bool {
    true
}

/// 持久化于服务数据目录的安全策略与外设驱动偏好快照。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostRuntimePrefs {
    #[serde(default)]
    pub assist_auth_mode: Option<HostAssistAuthModeDto>,
    #[serde(default = "default_true")]
    pub allow_file_transfer: bool,
    #[serde(default = "default_true")]
    pub allow_same_account: bool,
    #[serde(default)]
    pub preferred_virtual_display: Option<String>,
    #[serde(default)]
    pub preferred_virtual_audio: Option<String>,
    #[serde(default = "default_true")]
    pub hardware_codec_enabled: bool,
    #[serde(default)]
    pub keep_virtual_displays_on_disconnect: bool,
    /// 最近一次完整配置同步已确认的单调修订号，重启后仍用于拒绝旧请求。
    #[serde(default)]
    pub config_revision: u64,
}

impl Default for HostRuntimePrefs {
    fn default() -> Self {
        Self {
            assist_auth_mode: None,
            allow_file_transfer: true,
            allow_same_account: true,
            preferred_virtual_display: None,
            preferred_virtual_audio: None,
            hardware_codec_enabled: true,
            keep_virtual_displays_on_disconnect: false,
            config_revision: 0,
        }
    }
}

impl HostRuntimePrefs {
    /// 返回指定配置根目录下的 `host_runtime_prefs.json` 绝对路径。
    pub fn file_path(root: &Path) -> PathBuf {
        root.join(HOST_RUNTIME_PREFS_FILENAME)
    }

    /// 从配置根目录加载持久化偏好；文件不存在或损坏时安全回退默认值。
    pub fn load_from_root(root: &Path) -> Self {
        let path = Self::file_path(root);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        match serde_json::from_str::<Self>(&raw) {
            Ok(prefs) => prefs,
            Err(err) => {
                warn!(path = %path.display(), "Failed to parse the service runtime preference file; using defaults: {err}");
                Self::default()
            }
        }
    }

    /// 通过同目录唯一临时文件写入再原子替换的方式落盘偏好，防止掉电、重启截断与并发写入争用。
    ///
    /// P1-10 安全约束：Windows 上使用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`
    /// 做真正的原子覆盖替换；非 Windows 使用同目录 `fs::rename`。**严禁在失败路径先 `remove_file`
    /// 删除原有效文件**（旧版先删后 rename 的二次失败会直接丢毁原有有效配置）。
    pub fn save_atomic(&self, root: &Path) -> Result<(), String> {
        static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);
        let path = Self::file_path(root);
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create the service preference directory: {err}"))?;
        let json = serde_json::to_vec_pretty(self)
            .map_err(|err| format!("Failed to encode the service runtime preferences: {err}"))?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(HOST_RUNTIME_PREFS_FILENAME);
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
        if let Err(err) = std::fs::write(&tmp, &json) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "Failed to write the service preference temporary file: {err}"
            ));
        }
        // 原子替换：任何失败都保留原有效文件并清理临时文件，绝不先删除原文件。
        if let Err(err) = atomic_replace_file(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "Failed to atomically replace the service preference file (the original file was kept): {err}"
            ));
        }
        Ok(())
    }
}

/// 将控制面鉴权模式 DTO 映射为应用层 `AssistAuthMode`。
pub fn map_dto_auth_mode(mode: HostAssistAuthModeDto) -> AssistAuthMode {
    match mode {
        HostAssistAuthModeDto::PinOnly => AssistAuthMode::TempPinOnly,
        HostAssistAuthModeDto::UnattendedOnly => AssistAuthMode::UnattendedOnly,
        HostAssistAuthModeDto::Both => AssistAuthMode::Both,
    }
}

/// 将应用层 `AssistAuthMode` 映射为控制面鉴权模式 DTO，供运行快照回读当前生效鉴权模式。
pub fn map_app_auth_mode_to_dto(mode: AssistAuthMode) -> HostAssistAuthModeDto {
    match mode {
        AssistAuthMode::TempPinOnly => HostAssistAuthModeDto::PinOnly,
        AssistAuthMode::UnattendedOnly => HostAssistAuthModeDto::UnattendedOnly,
        AssistAuthMode::Both => HostAssistAuthModeDto::Both,
    }
}
