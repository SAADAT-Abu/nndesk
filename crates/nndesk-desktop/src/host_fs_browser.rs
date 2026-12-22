//! 桌面内嵌被控端 Plane 3 远端文件浏览器处理器（盘符与常用快捷目录枚举、目录浏览与安全新建目录）。
//!
//! 设计约束：
//! - 严格校验 `AccessMode::FullControl && allow_file_transfer`，观看模式或策略禁用时回发协议级错误帧并关闭流；
//! - 所有文件系统阻塞 I/O 统一下沉至 `tokio::task::spawn_blocking`，避免慢速网络盘卡死 Tokio 异步调度器；
//! - `list_directory_blocking` 与 `create_directory_blocking` 均拒绝 `..` 路径穿越及 Windows 保留设备名。
//!
//! @author kongweiguang

use std::{
    cmp::Ordering as CmpOrdering,
    collections::HashSet,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};

use nndesk_application::ports::transport::BulkStream;
use nndesk_domain::AccessMode;
use nndesk_infrastructure::{
    AuthorizedRootDirectory, FileAccessOperation, HostFileAccessGuard, InfraError,
    canonical_compare_key, collect_restricted_root_directories, dir_modified_unix_secs,
    normalize_display_path, resolve_authorized_root_directory,
};
use nndesk_protocol::{BulkFrame, FileBrowserFrame, RemoteFsEntry, RemoteFsEntryKind};
use tokio_util::sync::CancellationToken;

use crate::host_bulk::sanitize_safe_file_name;

/// 处理单条 Plane 3 `FileBrowser` 批量流（无显式文件守卫兼容入口）。
pub async fn handle_file_browser_stream(
    stream: Box<dyn BulkStream>,
    granted_mode: AccessMode,
    allow_file_transfer: bool,
    cancel: CancellationToken,
) {
    handle_file_browser_stream_with_guard(stream, granted_mode, allow_file_transfer, None, cancel)
        .await;
}

/// 处理单条 Plane 3 `FileBrowser` 批量流：接入 `HostFileAccessGuard` 区分同账号免密与临时协助，并硬性隔离敏感目录。
pub async fn handle_file_browser_stream_with_guard(
    stream: Box<dyn BulkStream>,
    granted_mode: AccessMode,
    allow_file_transfer: bool,
    file_guard: Option<Arc<HostFileAccessGuard>>,
    cancel: CancellationToken,
) {
    if granted_mode != AccessMode::FullControl {
        reject_file_browser_request(
            &*stream,
            "View-only sessions cannot browse the host file system".to_owned(),
        )
        .await;
        let _ = stream.close().await;
        return;
    }
    if file_guard.is_none() && !allow_file_transfer {
        reject_file_browser_request(
            &*stream,
            "The host security settings have disabled file transfer and file browsing".to_owned(),
        )
        .await;
        let _ = stream.close().await;
        return;
    }

    loop {
        let frame = tokio::select! {
            _ = cancel.cancelled() => break,
            res = stream.recv_frame() => match res {
                Ok(Some(frame)) => frame,
                Ok(None) | Err(_) => break,
            }
        };

        let response = match frame {
            BulkFrame::FileBrowser(FileBrowserFrame::ListRoots) => {
                let guard = file_guard.clone();
                match tokio::task::spawn_blocking(move || {
                    list_roots_with_guard_blocking(guard.as_deref())
                })
                .await
                {
                    Ok(resp) => resp,
                    Err(err) => FileBrowserFrame::DirListing {
                        path: String::new(),
                        parent: None,
                        entries: Vec::new(),
                        error: Some(format!(
                            "The task enumerating host root directories failed: {err}"
                        )),
                    },
                }
            }
            BulkFrame::FileBrowser(FileBrowserFrame::ListDir { path }) => {
                let target = path.clone();
                let guard = file_guard.clone();
                match tokio::task::spawn_blocking(move || {
                    list_directory_with_guard_blocking(&target, guard.as_deref())
                })
                .await
                {
                    Ok(resp) => resp,
                    Err(err) => FileBrowserFrame::DirListing {
                        path,
                        parent: None,
                        entries: Vec::new(),
                        error: Some(format!("The task reading the host directory failed: {err}")),
                    },
                }
            }
            BulkFrame::FileBrowser(FileBrowserFrame::CreateDir { parent_path, name }) => {
                let fallback = parent_path.clone();
                let guard = file_guard.clone();
                match tokio::task::spawn_blocking(move || {
                    create_directory_with_guard_blocking(&parent_path, &name, guard.as_deref())
                })
                .await
                {
                    Ok(resp) => resp,
                    Err(err) => FileBrowserFrame::OpResult {
                        ok: false,
                        path: fallback,
                        error: Some(format!(
                            "The task creating the host directory failed: {err}"
                        )),
                    },
                }
            }
            _ => break,
        };

        if stream
            .send_frame(&BulkFrame::FileBrowser(response))
            .await
            .is_err()
        {
            break;
        }
    }

    let _ = stream.close().await;
}

/// 在权限不足或策略禁用时读取首帧并回发对应类型的拒绝响应，避免主控端文件面板超时挂起。
pub(crate) async fn reject_file_browser_request(stream: &dyn BulkStream, reason: String) {
    let Ok(Some(BulkFrame::FileBrowser(req))) = stream.recv_frame().await else {
        return;
    };
    let reply = match req {
        FileBrowserFrame::ListRoots => FileBrowserFrame::DirListing {
            path: String::new(),
            parent: None,
            entries: Vec::new(),
            error: Some(reason),
        },
        FileBrowserFrame::ListDir { path } => FileBrowserFrame::DirListing {
            path,
            parent: None,
            entries: Vec::new(),
            error: Some(reason),
        },
        FileBrowserFrame::CreateDir { parent_path, .. } => FileBrowserFrame::OpResult {
            ok: false,
            path: parent_path,
            error: Some(reason),
        },
        _ => return,
    };
    let _ = stream.send_frame(&BulkFrame::FileBrowser(reply)).await;
}

/// 枚举被控端“此电脑”盘符与真实存在的用户常用快捷目录（兼容无显式守卫调用）。
pub fn list_roots_blocking() -> FileBrowserFrame {
    list_roots_with_guard_blocking(None)
}

/// 将共享受限根目录结果转换为桌面端协议帧，保持与无头端相同的空结果和身份错误语义。
fn restricted_root_listing_result(
    result: Result<Vec<AuthorizedRootDirectory>, InfraError>,
) -> FileBrowserFrame {
    match result {
        Ok(directories) => {
            let entries: Vec<_> = directories
                .into_iter()
                .map(|directory| RemoteFsEntry {
                    name: directory.label,
                    path: directory.display_path,
                    kind: RemoteFsEntryKind::Directory,
                    size_bytes: 0,
                    modified_unix_secs: directory.modified_unix_secs,
                })
                .collect();
            if entries.is_empty() {
                FileBrowserFrame::DirListing {
                    path: String::new(),
                    parent: None,
                    entries,
                    error: Some(
                        "No usable authorized root directory found. Please make sure a user is signed in on the host, or refresh/reconnect and retry"
                            .to_owned(),
                    ),
                }
            } else {
                FileBrowserFrame::DirListing {
                    path: String::new(),
                    parent: None,
                    entries,
                    error: None,
                }
            }
        }
        Err(err) => FileBrowserFrame::DirListing {
            path: String::new(),
            parent: None,
            entries: Vec::new(),
            error: Some(HostFileAccessGuard::format_error_for_user(&err)),
        },
    }
}

/// 枚举被控端“此电脑”盘符与快捷目录；受限态空结果和身份漂移都显式返回错误。
pub fn list_roots_with_guard_blocking(guard: Option<&HostFileAccessGuard>) -> FileBrowserFrame {
    if let Some(guard) = guard
        && guard.allowed_roots().is_some()
    {
        return restricted_root_listing_result(collect_restricted_root_directories(guard));
    }
    if let Some(guard) = guard
        && let Err(err) = guard.check_list_roots_permitted()
    {
        return FileBrowserFrame::DirListing {
            path: String::new(),
            parent: None,
            entries: Vec::new(),
            error: Some(HostFileAccessGuard::format_error_for_user(&err)),
        };
    }
    match collect_root_entries(guard) {
        Ok(entries) if entries.is_empty() && guard.is_some() => FileBrowserFrame::DirListing {
            path: String::new(),
            parent: None,
            entries,
            error: Some(
                "No usable authorized root directory found. Please make sure a user is signed in on the host, or refresh/reconnect and retry"
                    .to_owned(),
            ),
        },
        Ok(entries) => FileBrowserFrame::DirListing {
            path: String::new(),
            parent: None,
            entries,
            error: None,
        },
        Err(err) => FileBrowserFrame::DirListing {
            path: String::new(),
            parent: None,
            entries: Vec::new(),
            error: Some(HostFileAccessGuard::format_error_for_user(&err)),
        },
    }
}

/// 列出指定目录的直接子项（无显式文件守卫兼容入口）。
pub fn list_directory_blocking(raw_path: &str) -> FileBrowserFrame {
    list_directory_with_guard_blocking(raw_path, None)
}

/// 列出指定目录的直接子项并经 `HostFileAccessGuard` 校验目录访问权限（自动隐去黑名单敏感子项）。
pub fn list_directory_with_guard_blocking(
    raw_path: &str,
    file_guard: Option<&HostFileAccessGuard>,
) -> FileBrowserFrame {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return list_roots_with_guard_blocking(file_guard);
    }

    let target = Path::new(trimmed);
    if target
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
        || trimmed.split(['/', '\\']).any(|seg| seg == "..")
    {
        return FileBrowserFrame::DirListing {
            path: trimmed.to_owned(),
            parent: None,
            entries: Vec::new(),
            error: Some(
                "Directory paths must not contain the relative parent component `..`".to_owned(),
            ),
        };
    }
    if let Some(guard) = file_guard
        && let Err(err) = guard.authorize(target, FileAccessOperation::ListDir)
    {
        return FileBrowserFrame::DirListing {
            path: trimmed.to_owned(),
            parent: None,
            entries: Vec::new(),
            error: Some(HostFileAccessGuard::format_error_for_user(&err)),
        };
    }

    let parent = compute_parent_path(target);
    let read_dir = match std::fs::read_dir(target) {
        Ok(iter) => iter,
        Err(err) => {
            return FileBrowserFrame::DirListing {
                path: trimmed.to_owned(),
                parent,
                entries: Vec::new(),
                error: Some(format!("Cannot read directory {trimmed}: {err}")),
            };
        }
    };

    let mut entries = Vec::new();
    for entry_res in read_dir {
        let Ok(entry) = entry_res else {
            continue;
        };
        let entry_path = entry.path();
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => match std::fs::symlink_metadata(&entry_path) {
                Ok(meta) => meta,
                Err(_) => continue,
            },
        };
        let is_dir = meta.is_dir();
        if let Some(guard) = file_guard {
            let check_op = if is_dir {
                FileAccessOperation::ListDir
            } else {
                FileAccessOperation::ReadDownload
            };
            if let Err(err) = guard.authorize(&entry_path, check_op) {
                if HostFileAccessGuard::is_identity_mismatch_error(&err) {
                    return FileBrowserFrame::DirListing {
                        path: trimmed.to_owned(),
                        parent: parent.clone(),
                        entries: Vec::new(),
                        error: Some(HostFileAccessGuard::format_error_for_user(&err)),
                    };
                }
                continue;
            }
        }
        let kind = if is_dir {
            RemoteFsEntryKind::Directory
        } else {
            RemoteFsEntryKind::File
        };
        let size_bytes = if is_dir { 0 } else { meta.len() };
        let modified_unix_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|dur| dur.as_secs().min(i64::MAX as u64) as i64)
            .unwrap_or(0);

        entries.push(RemoteFsEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry_path.to_string_lossy().into_owned(),
            kind,
            size_bytes,
            modified_unix_secs,
        });
    }

    entries.sort_by(compare_fs_entries);

    FileBrowserFrame::DirListing {
        path: trimmed.to_owned(),
        parent,
        entries,
        error: None,
    }
}

/// 在指定父目录下安全新建子文件夹（无显式文件守卫兼容入口）。
pub fn create_directory_blocking(parent_path: &str, name: &str) -> FileBrowserFrame {
    create_directory_with_guard_blocking(parent_path, name, None)
}

/// 在指定父目录下安全新建子文件夹：严格校验 `HostFileAccessGuard` 写入边界、拒绝 `..` 与保留设备名。
pub fn create_directory_with_guard_blocking(
    parent_path: &str,
    name: &str,
    file_guard: Option<&HostFileAccessGuard>,
) -> FileBrowserFrame {
    let trimmed_parent = parent_path.trim();
    if trimmed_parent.is_empty() {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: String::new(),
            error: Some("The parent directory path cannot be empty".to_owned()),
        };
    }

    let safe_name = match sanitize_safe_file_name(name) {
        Ok(valid) => valid,
        Err(err) => {
            return FileBrowserFrame::OpResult {
                ok: false,
                path: trimmed_parent.to_owned(),
                error: Some(err.to_string()),
            };
        }
    };

    let parent = Path::new(trimmed_parent);
    if parent
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some(
                "The parent directory path must not contain the relative parent component `..`"
                    .to_owned(),
            ),
        };
    }
    let target = parent.join(&safe_name);
    if target.parent() != Some(parent) {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some(format!(
                "The new directory path escapes the parent directory: {safe_name}"
            )),
        };
    }
    // 先完成 Guard 的语法、活体身份和写入边界校验，再探测父目录，避免身份失效时提前产生文件系统 I/O。
    if let Some(guard) = file_guard
        && let Err(err) = guard.authorize(&target, FileAccessOperation::WriteUpload)
    {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some(HostFileAccessGuard::format_error_for_user(&err)),
        };
    }
    if !parent.is_dir() {
        return FileBrowserFrame::OpResult {
            ok: false,
            path: trimmed_parent.to_owned(),
            error: Some(format!(
                "The target parent directory does not exist or is not a directory: {trimmed_parent}"
            )),
        };
    }

    match std::fs::create_dir(&target) {
        Ok(()) => FileBrowserFrame::OpResult {
            ok: true,
            path: target.to_string_lossy().into_owned(),
            error: None,
        },
        Err(err) => FileBrowserFrame::OpResult {
            ok: false,
            path: target.to_string_lossy().into_owned(),
            error: Some(format!("Failed to create the folder: {err}")),
        },
    }
}

/// 计算目录浏览器的上级路径：盘符根或系统根返回 `Some("")` 以便一键跳转回“此电脑”根目录。
fn compute_parent_path(path: &Path) -> Option<String> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            Some(parent.to_string_lossy().into_owned())
        }
        _ => Some(String::new()),
    }
}

/// 比较两条远端文件项顺序：盘符与文件夹始终排在普通文件之前，同类型按大小写不敏感字典序稳定排序。
fn compare_fs_entries(a: &RemoteFsEntry, b: &RemoteFsEntry) -> CmpOrdering {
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

/// 生成非服务态快捷目录候选，保留 `dirs` 平台目录优先及主目录子目录兜底行为。
fn quick_dir_candidates(home: &Path) -> Vec<(&'static str, PathBuf)> {
    let candidates: [(&str, Option<PathBuf>, &str); 6] = [
        ("Desktop", dirs::desktop_dir(), "Desktop"),
        ("Documents", dirs::document_dir(), "Documents"),
        ("Downloads", dirs::download_dir(), "Downloads"),
        ("Pictures", dirs::picture_dir(), "Pictures"),
        ("Videos", dirs::video_dir(), "Videos"),
        ("Music", dirs::audio_dir(), "Music"),
    ];
    candidates
        .into_iter()
        .map(|(label, resolved, fallback)| (label, resolved.unwrap_or_else(|| home.join(fallback))))
        .collect()
}

/// 采集非受限态根候选；受限态快照与允许根由基础设施共享辅助统一处理。
fn collect_root_entries(
    guard: Option<&HostFileAccessGuard>,
) -> Result<Vec<RemoteFsEntry>, InfraError> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    #[cfg(windows)]
    {
        if let Some(home) = dirs::home_dir() {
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
        if let Some(home) = dirs::home_dir() {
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

/// 授权并追加根候选；身份错误立即中止，其他拒绝只跳过当前候选。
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
