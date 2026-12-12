//! macOS 已安装 `.app` 枚举（V1 描述符与 V2 目录条目）。
//!
//! 设计取舍：目录扫描与 V2 条目组装均接收显式根目录/快照，生产入口只负责注入真实 `/Applications`、
//! `~/Applications` 与运行快照，使全部逻辑可在任意平台用 tempdir 与假快照测试。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use nndesk_application::ports::system::InstalledAppDescriptor;

use super::{
    app_names::read_app_english_name,
    app_running::{MacRunningSnapshot, collect_running_snapshot, match_running_app},
};
use crate::{
    error::InfraError,
    platform::win_apps::{
        MAX_DISCOVERED_APPS, catalog_v2::AppCatalogEntryV2Info, infer_app_icon_key,
    },
};

/// 返回默认扫描根目录：`/Applications` 与当前用户 `~/Applications`。
pub fn default_mac_app_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join("Applications"));
    }
    roots
}

/// 扫描给定根目录下一层的 `.app` 包：按小写名称去重、稳定排序并截断至 `MAX_DISCOVERED_APPS`。
pub fn scan_mac_app_dirs(roots: &[PathBuf]) -> Vec<InstalledAppDescriptor> {
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_app = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
            if !is_app {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(path_str) = path.to_str() else {
                continue;
            };
            if seen.insert(name.to_ascii_lowercase()) {
                apps.push(InstalledAppDescriptor {
                    name: name.to_owned(),
                    executable_path: path_str.to_owned(),
                    icon_key: infer_app_icon_key(name, path_str),
                });
            }
        }
    }
    apps.sort_by_key(|app| app.name.to_ascii_lowercase());
    apps.truncate(MAX_DISCOVERED_APPS);
    apps
}

/// 枚举默认根目录下已安装的 `.app` 应用列表。
pub fn list_mac_installed_apps() -> Vec<InstalledAppDescriptor> {
    scan_mac_app_dirs(&default_mac_app_roots())
}

/// 将 V1 描述符与英文名解析器、运行快照组装为 V2 条目（纯组装，不触碰系统）。
pub fn build_mac_v2_entries(
    apps: Vec<InstalledAppDescriptor>,
    english_name: &dyn Fn(&Path) -> Option<String>,
    snapshot: &MacRunningSnapshot,
) -> Vec<AppCatalogEntryV2Info> {
    apps.into_iter()
        .map(|app| {
            let (is_running, window_titles) = match_running_app(&app.executable_path, snapshot);
            AppCatalogEntryV2Info {
                app_id: nndesk_application::ports::system::stable_app_id(&app.executable_path),
                english_name: english_name(Path::new(&app.executable_path)),
                name: app.name,
                executable_path: app.executable_path,
                icon_key: app.icon_key,
                is_running,
                window_titles,
            }
        })
        .collect()
}

/// 枚举 macOS 已安装应用 V2 目录（含英文名、运行状态与窗口标题）。
pub fn list_mac_installed_apps_v2() -> Result<Vec<AppCatalogEntryV2Info>, InfraError> {
    let apps = list_mac_installed_apps();
    let snapshot = collect_running_snapshot();
    Ok(build_mac_v2_entries(
        apps,
        &read_app_english_name,
        &snapshot,
    ))
}
