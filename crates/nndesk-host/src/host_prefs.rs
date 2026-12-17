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
                warn!(path = %path.display(), "解析服务运行时偏好文件失败，使用默认值：{err}");
                Self::default()
            }
        }
    }

    /// 通过同目录唯一临时文件写入再替换的方式原子落盘偏好，防止掉电、重启截断与并发写入争用同一临时文件。
    pub fn save_atomic(&self, root: &Path) -> Result<(), String> {
        static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);
        let path = Self::file_path(root);
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|err| format!("创建服务偏好目录失败：{err}"))?;
        let json = serde_json::to_vec_pretty(self)
            .map_err(|err| format!("编码服务运行时偏好失败：{err}"))?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(HOST_RUNTIME_PREFS_FILENAME);
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
        if let Err(err) = std::fs::write(&tmp, &json) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("写入服务偏好临时文件失败：{err}"));
        }
        if let Err(err) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&path);
            if let Err(err2) = std::fs::rename(&tmp, &path) {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("原子替换服务偏好文件失败：{err} / {err2}"));
            }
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
