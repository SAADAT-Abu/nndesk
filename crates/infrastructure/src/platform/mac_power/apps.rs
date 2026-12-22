//! macOS installed `.app` enumeration (V1 descriptors and V2 directory entries).
//!
//! Design trade-off: directory scanning and V2 entry assembly both take explicit root
//! directories/snapshots, and the production entry only injects the real `/Applications`,
//! `~/Applications` and running snapshot, so all logic can be tested on any platform with tempdirs
//! and fake snapshots.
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

/// Returns the default scan root directories: `/Applications` and the current user's
/// `~/Applications`.
pub fn default_mac_app_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join("Applications"));
    }
    roots
}

/// Scans `.app` bundles one level under the given root directories: deduplicated by lowercase name,
/// sorted stably and truncated to `MAX_DISCOVERED_APPS`.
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

/// Enumerates the installed `.app` list under the default root directories.
pub fn list_mac_installed_apps() -> Vec<InstalledAppDescriptor> {
    scan_mac_app_dirs(&default_mac_app_roots())
}

/// Assembles V1 descriptors with the English name resolver and running snapshot into V2 entries
/// (pure assembly, not touching the system).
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

/// Enumerates the macOS installed app V2 directory (with English names, running state and window
/// titles).
pub fn list_mac_installed_apps_v2() -> Result<Vec<AppCatalogEntryV2Info>, InfraError> {
    let apps = list_mac_installed_apps();
    let snapshot = collect_running_snapshot();
    Ok(build_mac_v2_entries(
        apps,
        &read_app_english_name,
        &snapshot,
    ))
}
