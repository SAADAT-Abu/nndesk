//! 跨平台应用目录 V2 本地数据结构与统一派发入口。
//!
//! 设计取舍：
//! - `AppCatalogEntryV2Info` 保持为 infrastructure 本地结构，不依赖 `nndesk-protocol`（严格遵守 DDD 边界），
//!   由上层适配层映射到协议 `AppCatalogEntryV2`；
//! - Windows 侧通过 `build_windows_v2_entries` 将 V1 发现列表、`.lnk` 目标解析与运行态快照纯函数组装，
//!   生产入口 `list_installed_apps_v2()` 按编译目标平台分派，不支持平台诚实返回空列表。
//!
//! @author kongweiguang

use std::path::Path;

use nndesk_application::ports::system::InstalledAppDescriptor;

use super::{
    lnk::read_lnk_target_path,
    running::{WinRunningSnapshot, collect_windows_running_snapshot, match_windows_running_app},
};
use crate::error::InfraError;

/// 不适合作为英文显示名兜底的通用 `.exe` 文件干名（小写）。
const GENERIC_EXE_STEMS: [&str; 8] = [
    "update", "launcher", "squirrel", "rundll32", "cmd", "msiexec", "setup", "install",
];

/// 应用目录 V2 本地条目信息（供上层映射到协议 `AppCatalogEntryV2`）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AppCatalogEntryV2Info {
    pub app_id: String,
    pub name: String,
    pub english_name: Option<String>,
    pub executable_path: String,
    pub icon_key: Option<String>,
    pub is_running: bool,
    pub window_titles: Vec<String>,
}

/// 为 Windows 应用推断英文显示名：优先匹配常见内置中文应用，其次对非 ASCII 名称从目标 `.exe` 文件干名提取。
pub fn infer_windows_english_name(name: &str, target_exe: Option<&str>) -> Option<String> {
    match name.trim() {
        "记事本" => return Some("Notepad".to_owned()),
        "文件资源管理器" => return Some("File Explorer".to_owned()),
        "Windows 终端" => return Some("Windows Terminal".to_owned()),
        "任务管理器" => return Some("Task Manager".to_owned()),
        "计算器" => return Some("Calculator".to_owned()),
        _ => {}
    }

    if name.is_ascii() {
        return None;
    }

    let exe_path = target_exe?;
    let file_name = exe_path.rsplit(['\\', '/']).next()?;
    let stem = file_name
        .strip_suffix(".exe")
        .or_else(|| file_name.strip_suffix(".EXE"))
        .or_else(|| {
            file_name
                .len()
                .checked_sub(4)
                .filter(|&idx| {
                    file_name
                        .get(idx..)
                        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".exe"))
                })
                .and_then(|idx| file_name.get(..idx))
        })?;
    let trimmed = stem.trim();
    if trimmed.is_empty()
        || !trimmed.is_ascii()
        || !trimmed.chars().any(|ch| ch.is_ascii_alphabetic())
        || GENERIC_EXE_STEMS.contains(&trimmed.to_ascii_lowercase().as_str())
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// 将 Windows V1 发现条目与 `.lnk` 目标解析回调、运行态快照纯函数组装为 V2 目录条目列表。
pub fn build_windows_v2_entries(
    apps: Vec<InstalledAppDescriptor>,
    resolve_lnk: &dyn Fn(&Path) -> Option<String>,
    snapshot: &WinRunningSnapshot,
) -> Vec<AppCatalogEntryV2Info> {
    apps.into_iter()
        .map(|app| {
            let resolved_target = resolve_lnk(Path::new(&app.executable_path));
            let target_for_english = resolved_target.as_deref().or_else(|| {
                app.executable_path
                    .to_ascii_lowercase()
                    .ends_with(".exe")
                    .then_some(app.executable_path.as_str())
            });
            let english_name = infer_windows_english_name(&app.name, target_for_english);
            let (is_running, window_titles) = match_windows_running_app(
                &app.executable_path,
                resolved_target.as_deref(),
                snapshot,
            );
            AppCatalogEntryV2Info {
                app_id: nndesk_application::ports::system::stable_app_id(&app.executable_path),
                name: app.name,
                english_name,
                executable_path: app.executable_path,
                icon_key: app.icon_key,
                is_running,
                window_titles,
            }
        })
        .collect()
}

/// 枚举当前 Windows 主机的应用目录 V2（自动避开 `systemprofile`，附加运行状态与可见窗口标题）。
pub fn list_windows_installed_apps_v2() -> Result<Vec<AppCatalogEntryV2Info>, InfraError> {
    #[cfg(windows)]
    {
        let apps = super::list_windows_installed_apps()?;
        let snapshot = collect_windows_running_snapshot();
        Ok(build_windows_v2_entries(
            apps,
            &read_lnk_target_path,
            &snapshot,
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = (read_lnk_target_path, collect_windows_running_snapshot);
        Ok(Vec::new())
    }
}

/// 跨平台统一应用目录 V2 枚举入口：按编译目标平台分派，不支持的平台返回空列表。
pub fn list_installed_apps_v2() -> Result<Vec<AppCatalogEntryV2Info>, InfraError> {
    #[cfg(windows)]
    {
        list_windows_installed_apps_v2()
    }
    #[cfg(target_os = "macos")]
    {
        crate::platform::mac_power::list_mac_installed_apps_v2()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Ok(Vec::new())
    }
}
