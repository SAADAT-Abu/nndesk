//! `InMemoryUiBridge` 的内存虚拟文件系统与批量传输队列辅助模块。
//!
//! 拆离自 `bridge_memory_ext.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use std::collections::HashMap;

use chrono::Utc;
use nndesk_domain::{
    DEFAULT_TRANSFER_CHUNK_SIZE, DeviceId, TransferDirection, TransferState, TransferTask,
    TransferTaskSpec, TransportPathKind,
};

use super::super::InMemoryBridgeState;
use crate::bridge::{FsDirectoryListing, RemoteFsEntry, RemoteFsEntryKind, TransferProgressItem};

/// 构造内存态默认本机文件树（含「此电脑」根盘符与示例目录文件），供无磁盘测试稳定验证。
pub(in crate::bridge) fn default_local_fs() -> HashMap<String, Vec<RemoteFsEntry>> {
    let mut map = HashMap::new();
    map.insert(
        String::new(),
        vec![
            RemoteFsEntry {
                name: "Local Disk (C:)".to_owned(),
                path: r"C:\".to_owned(),
                kind: RemoteFsEntryKind::Drive,
                size_bytes: 0,
                modified_unix_secs: 0,
            },
            RemoteFsEntry {
                name: "Desktop".to_owned(),
                path: r"C:\Users\Local\Desktop".to_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: 1_735_000_000,
            },
            RemoteFsEntry {
                name: "Downloads".to_owned(),
                path: r"C:\Users\Local\Downloads".to_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: 1_735_000_000,
            },
        ],
    );
    map.insert(
        r"C:\".to_owned(),
        vec![RemoteFsEntry {
            name: "Users".to_owned(),
            path: r"C:\Users".to_owned(),
            kind: RemoteFsEntryKind::Directory,
            size_bytes: 0,
            modified_unix_secs: 1_735_000_000,
        }],
    );
    map.insert(
        r"C:\Users".to_owned(),
        vec![RemoteFsEntry {
            name: "Local".to_owned(),
            path: r"C:\Users\Local".to_owned(),
            kind: RemoteFsEntryKind::Directory,
            size_bytes: 0,
            modified_unix_secs: 1_735_000_000,
        }],
    );
    map.insert(
        r"C:\Users\Local".to_owned(),
        vec![
            RemoteFsEntry {
                name: "Desktop".to_owned(),
                path: r"C:\Users\Local\Desktop".to_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: 1_735_000_000,
            },
            RemoteFsEntry {
                name: "Downloads".to_owned(),
                path: r"C:\Users\Local\Downloads".to_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: 1_735_000_000,
            },
        ],
    );
    map.insert(
        r"C:\Users\Local\Desktop".to_owned(),
        vec![RemoteFsEntry {
            name: "release-notes.md".to_owned(),
            path: r"C:\Users\Local\Desktop\release-notes.md".to_owned(),
            kind: RemoteFsEntryKind::File,
            size_bytes: 4096,
            modified_unix_secs: 1_735_100_000,
        }],
    );
    map.insert(
        r"C:\Users\Local\Downloads".to_owned(),
        vec![RemoteFsEntry {
            name: "archive.zip".to_owned(),
            path: r"C:\Users\Local\Downloads\archive.zip".to_owned(),
            kind: RemoteFsEntryKind::File,
            size_bytes: 2_097_152,
            modified_unix_secs: 1_735_200_000,
        }],
    );
    map
}

/// 构造内存态默认远端文件树，供双栏文件传输浏览器与单测校验跨端列目录与新建文件夹闭环。
pub(in crate::bridge) fn default_remote_fs() -> HashMap<String, Vec<RemoteFsEntry>> {
    let mut map = HashMap::new();
    map.insert(
        String::new(),
        vec![
            RemoteFsEntry {
                name: "System Disk (C:)".to_owned(),
                path: r"C:\".to_owned(),
                kind: RemoteFsEntryKind::Drive,
                size_bytes: 0,
                modified_unix_secs: 0,
            },
            RemoteFsEntry {
                name: "Work Disk (D:)".to_owned(),
                path: r"D:\".to_owned(),
                kind: RemoteFsEntryKind::Drive,
                size_bytes: 0,
                modified_unix_secs: 0,
            },
            RemoteFsEntry {
                name: "Desktop".to_owned(),
                path: r"C:\Users\Remote\Desktop".to_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: 1_735_000_000,
            },
        ],
    );
    map.insert(
        r"C:\".to_owned(),
        vec![RemoteFsEntry {
            name: "Users".to_owned(),
            path: r"C:\Users".to_owned(),
            kind: RemoteFsEntryKind::Directory,
            size_bytes: 0,
            modified_unix_secs: 1_735_000_000,
        }],
    );
    map.insert(
        r"D:\".to_owned(),
        vec![RemoteFsEntry {
            name: "Work".to_owned(),
            path: r"D:\Work".to_owned(),
            kind: RemoteFsEntryKind::Directory,
            size_bytes: 0,
            modified_unix_secs: 1_735_000_000,
        }],
    );
    map.insert(
        r"D:\Work".to_owned(),
        vec![RemoteFsEntry {
            name: "report.pdf".to_owned(),
            path: r"D:\Work\report.pdf".to_owned(),
            kind: RemoteFsEntryKind::File,
            size_bytes: 524_288,
            modified_unix_secs: 1_735_300_000,
        }],
    );
    map.insert(
        r"C:\Users\Remote\Desktop".to_owned(),
        vec![RemoteFsEntry {
            name: "remote-log.txt".to_owned(),
            path: r"C:\Users\Remote\Desktop\remote-log.txt".to_owned(),
            kind: RemoteFsEntryKind::File,
            size_bytes: 16_384,
            modified_unix_secs: 1_735_400_000,
        }],
    );
    map
}

/// 读取内存文件树指定路径的目录快照并自动推导父目录路径。
pub(in crate::bridge) fn list_fs_dir(
    fs_tree: &HashMap<String, Vec<RemoteFsEntry>>,
    path: &str,
) -> Result<FsDirectoryListing, String> {
    let normalized = normalize_fs_path(path);
    let entries = fs_tree
        .get(&normalized)
        .cloned()
        .ok_or_else(|| format!("Directory does not exist: {path}"))?;
    let parent = compute_parent_path(&normalized);
    Ok(FsDirectoryListing {
        path: normalized,
        parent,
        entries,
    })
}

/// 在内存文件树指定父目录下创建新子文件夹，校验名称合法性与重名冲突。
pub(in crate::bridge) fn create_fs_dir(
    fs_tree: &mut HashMap<String, Vec<RemoteFsEntry>>,
    parent_path: &str,
    name: &str,
) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        return Err("Invalid folder name: it cannot contain path separators".to_owned());
    }
    let normalized_parent = normalize_fs_path(parent_path);
    if normalized_parent.is_empty() {
        return Err("Cannot create a folder directly in the “This PC” root view".to_owned());
    }
    let children = fs_tree
        .get_mut(&normalized_parent)
        .ok_or_else(|| format!("Parent directory does not exist: {parent_path}"))?;
    if children
        .iter()
        .any(|entry| entry.name.eq_ignore_ascii_case(trimmed))
    {
        return Err(format!("Folder “{trimmed}” already exists"));
    }
    let created_path = join_mock_path(&normalized_parent, trimmed);
    children.push(RemoteFsEntry {
        name: trimmed.to_owned(),
        path: created_path.clone(),
        kind: RemoteFsEntryKind::Directory,
        size_bytes: 0,
        modified_unix_secs: Utc::now().timestamp(),
    });
    fs_tree.entry(created_path.clone()).or_default();
    Ok(created_path)
}

/// 在内存态构造指定方向与目标目录的批量文件传输任务。
pub(in crate::bridge) fn enqueue_dir_transfers(
    state: &mut InMemoryBridgeState,
    device_id: DeviceId,
    direction: TransferDirection,
    source_paths: Vec<String>,
    target_dir: String,
) -> Result<Vec<TransferProgressItem>, String> {
    if !state.devices.iter().any(|item| item.id == device_id) {
        return Err("Target device not found".to_owned());
    }
    if source_paths.is_empty() {
        return Err("Please select at least one file to transfer".to_owned());
    }
    let target_trimmed = target_dir.trim();
    if target_trimmed.is_empty() {
        return Err("The target directory cannot be empty".to_owned());
    }
    let now = Utc::now();
    let mut created = Vec::new();
    for src in source_paths {
        let file_name = src
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("file.bin")
            .to_owned();
        let dest = join_mock_path(target_trimmed, &file_name);
        let (local_path, remote_path) = match direction {
            TransferDirection::Upload => (src, dest),
            TransferDirection::Download => (dest, src),
        };
        let task = TransferTask::new(
            TransferTaskSpec {
                direction,
                file_name,
                local_path,
                remote_path,
                total_bytes: 1_048_576,
                chunk_size: DEFAULT_TRANSFER_CHUNK_SIZE,
                expected_blake3: None,
            },
            now,
        )
        .map_err(|err| err.to_string())?;
        let item = TransferProgressItem {
            task,
            throughput_bytes_per_sec: 0,
            path_kind: TransportPathKind::DirectLan,
        };
        state.transfers.push(item.clone());
        created.push(item);
    }
    Ok(created)
}

/// 批量暂停全部处于 `InProgress` 状态的内存传输任务。
pub(in crate::bridge) fn pause_all_transfers(state: &mut InMemoryBridgeState) {
    let now = Utc::now();
    for item in &mut state.transfers {
        if item.task.state == TransferState::InProgress {
            let _ = item.task.transition_to(TransferState::Paused, now);
            item.throughput_bytes_per_sec = 0;
        }
    }
}

/// 批量恢复全部处于 `Paused` 状态的内存传输任务。
pub(in crate::bridge) fn resume_all_transfers(state: &mut InMemoryBridgeState) {
    let now = Utc::now();
    for item in &mut state.transfers {
        if item.task.state == TransferState::Paused {
            let _ = item.task.transition_to(TransferState::InProgress, now);
        }
    }
}

/// 批量取消全部未完结的内存传输任务。
pub(in crate::bridge) fn cancel_all_transfers(state: &mut InMemoryBridgeState) {
    let now = Utc::now();
    for item in &mut state.transfers {
        if matches!(
            item.task.state,
            TransferState::Queued
                | TransferState::InProgress
                | TransferState::Paused
                | TransferState::Verifying
        ) {
            let _ = item.task.transition_to(TransferState::Cancelled, now);
            item.throughput_bytes_per_sec = 0;
        }
    }
}

/// 清除全部已完成、已取消与已失败的内存传输记录。
pub(in crate::bridge) fn clear_finished_transfers(state: &mut InMemoryBridgeState) {
    state.transfers.retain(|item| {
        !matches!(
            item.task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        )
    });
}

/// 规整模拟目录路径（保留 Windows 盘符根如 `C:\`，去除普通子目录末尾分隔符）。
fn normalize_fs_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() == 3 && trimmed.as_bytes()[1] == b':' && trimmed.ends_with(['\\', '/']) {
        return format!("{}:\\", &trimmed[..1]);
    }
    if trimmed == "/" {
        return "/".to_owned();
    }
    trimmed.trim_end_matches(['\\', '/']).to_owned()
}

/// 推导内存模拟路径的上级目录；盘符根或 `/` 的上级为 `None`（回到「此电脑」）。
fn compute_parent_path(path: &str) -> Option<String> {
    if path.is_empty() || path == "/" {
        return None;
    }
    if path.len() == 3 && path.as_bytes()[1] == b':' && path.ends_with('\\') {
        return None;
    }
    let sep = if path.contains('\\') { '\\' } else { '/' };
    let idx = path.rfind(sep)?;
    let prefix = &path[..idx];
    if prefix.is_empty() {
        return Some("/".to_owned());
    }
    if prefix.len() == 2 && prefix.as_bytes()[1] == b':' {
        return Some(format!("{prefix}\\"));
    }
    Some(prefix.to_owned())
}

/// 拼接父目录与子名称，兼容 Windows 反斜杠与 Unix 正斜杠风格。
fn join_mock_path(parent: &str, name: &str) -> String {
    let sep = if parent.contains('\\') || parent.contains(':') {
        '\\'
    } else {
        '/'
    };
    if parent.ends_with(['\\', '/']) {
        format!("{parent}{name}")
    } else {
        format!("{parent}{sep}{name}")
    }
}
