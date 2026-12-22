//! 无头被控端“此电脑”盘符/快捷目录解析与文件排序辅助（`fs_browser` 子模块）。
//!
//! @author kongweiguang

use std::{
    cmp::Ordering as CmpOrdering,
    collections::HashSet,
    path::{Path, PathBuf},
};

use nndesk_infrastructure::{
    HostFileAccessGuard, InfraError, canonical_compare_key, dir_modified_unix_secs,
    normalize_display_path, resolve_authorized_root_directory,
};
use nndesk_protocol::{RemoteFsEntry, RemoteFsEntryKind};

/// 计算目录浏览器的上级路径：盘符根或系统根返回 `Some("")` 以便跳转回“此电脑”根目录列表。
pub(super) fn compute_parent_path(path: &Path) -> Option<String> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            Some(parent.to_string_lossy().into_owned())
        }
        _ => Some(String::new()),
    }
}

/// 比较两条远端文件项顺序：盘符与文件夹始终排在普通文件之前，同类型按大小写不敏感字典序稳定排序。
pub(super) fn compare_fs_entries(a: &RemoteFsEntry, b: &RemoteFsEntry) -> CmpOrdering {
    let rank = |kind: RemoteFsEntryKind| match kind {
        RemoteFsEntryKind::Drive => 0u8,
        RemoteFsEntryKind::Directory => 1u8,
        RemoteFsEntryKind::File => 2u8,
    };
    rank(a.kind)
        .cmp(&rank(b.kind))
        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        .then_with(|| a.name.cmp(&b.name))
}

/// 解析当前交互用户主目录（Windows 优先 `USERPROFILE`，Unix 使用 `HOME`）。
pub(super) fn resolve_user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return Some(PathBuf::from(profile));
        }
        let drive = std::env::var("HOMEDRIVE").ok()?;
        let path = std::env::var("HOMEPATH").ok()?;
        let combined = format!("{drive}{path}");
        (!combined.trim().is_empty()).then(|| PathBuf::from(combined))
    }
    #[cfg(not(windows))]
    {
        std::env::var("HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    }
}

/// 只读展开构造期快照中的真实 Known Folder；缺失字段保持缺失，绝不按 Profile 拼接猜测目录。
#[cfg(windows)]
pub(super) fn known_user_quick_dirs(
    user_dirs: &nndesk_infrastructure::ActiveConsoleUserDirs,
) -> Vec<(&'static str, &Path)> {
    [
        ("Desktop", user_dirs.desktop.as_deref()),
        ("Documents", user_dirs.documents.as_deref()),
        ("Downloads", user_dirs.downloads.as_deref()),
        ("Pictures", user_dirs.pictures.as_deref()),
        ("Videos", user_dirs.videos.as_deref()),
        ("Music", user_dirs.music.as_deref()),
    ]
    .into_iter()
    .filter_map(|(label, path)| path.map(|path| (label, path)))
    .collect()
}

/// 生成非服务态的常用快捷目录候选，是否存在及是否授权统一由浏览器入口校验。
pub(super) fn quick_dir_candidates(home: &Path) -> Vec<(&'static str, PathBuf)> {
    const QUICK_DIRS: &[(&str, &str)] = &[
        ("Desktop", "Desktop"),
        ("Documents", "Documents"),
        ("Downloads", "Downloads"),
        ("Pictures", "Pictures"),
        ("Videos", "Videos"),
        ("Music", "Music"),
    ];
    QUICK_DIRS
        .iter()
        .map(|(label, subdir)| (*label, home.join(subdir)))
        .collect()
}

/// 采集非受限态根目录候选；受限态由基础设施共享辅助统一处理，此处仅保留平台盘符与主目录逻辑。
pub(super) fn collect_root_entries(
    guard: Option<&HostFileAccessGuard>,
) -> Result<Vec<RemoteFsEntry>, InfraError> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    #[cfg(windows)]
    {
        if let Some(user_dirs) = nndesk_infrastructure::resolve_active_console_user_known_dirs() {
            for (label, path) in known_user_quick_dirs(&user_dirs) {
                append_root_candidate(
                    guard,
                    false,
                    path,
                    label,
                    RemoteFsEntryKind::Directory,
                    &mut entries,
                    &mut seen,
                )?;
            }
        } else if let Some(home) = resolve_user_home_dir() {
            for (label, path) in quick_dir_candidates(&home) {
                append_root_candidate(
                    guard,
                    false,
                    &path,
                    label,
                    RemoteFsEntryKind::Directory,
                    &mut entries,
                    &mut seen,
                )?;
            }
        }
        // 只有非受限态才枚举盘符；受限态即使误配盘符根也不会进入此循环。
        for letter in b'A'..=b'Z' {
            let root = PathBuf::from(format!("{}:\\", letter as char));
            let label = root.to_string_lossy().into_owned();
            append_root_candidate(
                guard,
                false,
                &root,
                &label,
                RemoteFsEntryKind::Drive,
                &mut entries,
                &mut seen,
            )?;
        }
    }

    #[cfg(not(windows))]
    {
        append_root_candidate(
            guard,
            false,
            Path::new("/"),
            "/",
            RemoteFsEntryKind::Drive,
            &mut entries,
            &mut seen,
        )?;
        if let Some(home) = resolve_user_home_dir() {
            append_root_candidate(
                guard,
                false,
                &home,
                "Home",
                RemoteFsEntryKind::Directory,
                &mut entries,
                &mut seen,
            )?;
            for (label, path) in quick_dir_candidates(&home) {
                append_root_candidate(
                    guard,
                    false,
                    &path,
                    label,
                    RemoteFsEntryKind::Directory,
                    &mut entries,
                    &mut seen,
                )?;
            }
        }
    }
    Ok(entries)
}

/// 授权并追加单个根候选；普通拒绝仅跳过该候选，身份错误则立即向上传播以清空整次结果。
fn append_root_candidate(
    guard: Option<&HostFileAccessGuard>,
    restricted: bool,
    candidate: &Path,
    label: &str,
    kind: RemoteFsEntryKind,
    entries: &mut Vec<RemoteFsEntry>,
    seen: &mut HashSet<String>,
) -> Result<(), InfraError> {
    let Some(canonical) = resolve_authorized_root_directory(guard, candidate, restricted)? else {
        return Ok(());
    };
    if !seen.insert(canonical_compare_key(&canonical)) {
        return Ok(());
    }
    entries.push(RemoteFsEntry {
        name: label.to_owned(),
        path: normalize_display_path(&canonical),
        kind,
        size_bytes: 0,
        modified_unix_secs: if kind == RemoteFsEntryKind::Drive {
            0
        } else {
            dir_modified_unix_secs(&canonical)
        },
    });
    Ok(())
}
