//! 原子文件落盘工具：同目录独占临时文件写入 + `sync_all` + 原子替换，确保异常中断绝不破坏原文件。
//!
//! @author kongweiguang

use std::{
    fs::{self, OpenOptions},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use uuid::Uuid;

use crate::error::InfraError;

/// Windows 上瞬时杀毒扫描或短句柄占用导致 `rename` 返回拒绝访问时的最大有界重试次数。
#[cfg(windows)]
const WINDOWS_RENAME_MAX_RETRIES: u32 = 8;

/// 将常规配置字节原子写入目标路径：写入同目录唯一临时文件并刷盘后替换目标，失败时清理临时文件且保留原文件。
pub fn atomic_write_file(target: &Path, content: &[u8]) -> Result<(), InfraError> {
    atomic_write_inner(target, content, false)
}

/// 将敏感凭据或加密保险库字节原子写入目标路径，在 Unix 上强制设置 `0o600` 所有者私有权限。
pub fn atomic_write_secret_file(target: &Path, content: &[u8]) -> Result<(), InfraError> {
    atomic_write_inner(target, content, true)
}

/// 校验目标路径不是符号链接或目录，避免跟随外部符号链接覆写非预期系统文件。
pub fn ensure_regular_or_missing(path: &Path) -> Result<(), InfraError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(InfraError::invalid_input(
                    "path",
                    "The target path is not a regular file (refusing to write to a directory or symbolic link)",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(InfraError::storage_io(
            "Checking the target file metadata",
            error,
        )),
    }
}

/// 原子写入核心实现：通过同卷临时文件 + `sync_all` + `rename` 避免部分写入损坏原文件。
fn atomic_write_inner(
    target: &Path,
    content: &[u8],
    restrict_owner_only: bool,
) -> Result<(), InfraError> {
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| {
            InfraError::invalid_input("target", "The target file path has no parent directory")
        })?;

    fs::create_dir_all(parent)
        .map_err(|err| InfraError::storage_io("Creating the target parent directory", err))?;
    ensure_regular_or_missing(target)?;

    let staging_path = build_staging_path(parent, target);
    let write_result = write_and_sync_staging(&staging_path, content, restrict_owner_only);
    if let Err(err) = write_result {
        cleanup_staging(&staging_path);
        return Err(err);
    }

    if let Err(err) = rename_with_platform_retry(&staging_path, target) {
        cleanup_staging(&staging_path);
        return Err(InfraError::storage_io(
            "Atomically replacing the target file",
            err,
        ));
    }

    sync_parent_dir(parent);
    Ok(())
}

/// 在目标同目录下生成唯一临时文件名，保证 `rename` 位于同一文件系统卷内。
fn build_staging_path(parent: &Path, target: &Path) -> PathBuf {
    let stem = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("nndesk");
    parent.join(format!(".{stem}.{}.tmp", Uuid::new_v4()))
}

/// 独占新建临时文件、写入完整内容并调用 `sync_all` 确保数据落盘后再关闭句柄。
fn write_and_sync_staging(
    staging_path: &Path,
    content: &[u8],
    restrict_owner_only: bool,
) -> Result<(), InfraError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if restrict_owner_only {
            options.mode(0o600);
        }
    }
    #[cfg(not(unix))]
    let _ = restrict_owner_only;

    let mut file = options
        .open(staging_path)
        .map_err(|err| InfraError::storage_io("Creating the temporary staging file", err))?;
    file.write_all(content)
        .map_err(|err| InfraError::storage_io("Writing the temporary staging file", err))?;
    file.sync_all()
        .map_err(|err| InfraError::storage_io("Syncing the temporary staging file to disk", err))?;
    Ok(())
}

/// 执行原子重命名替换；在 Windows 上对短暂共享冲突执行有界退避重试，避免瞬时句柄占用误失败。
fn rename_with_platform_retry(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut attempt = 0u32;
        loop {
            match fs::rename(source, destination) {
                Ok(()) => return Ok(()),
                Err(error)
                    if attempt < WINDOWS_RENAME_MAX_RETRIES
                        && (error.kind() == ErrorKind::PermissionDenied
                            || matches!(error.raw_os_error(), Some(5 | 32))) =>
                {
                    attempt += 1;
                    thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
                }
                Err(error) => return Err(error),
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (thread::sleep, Duration::from_millis);
        fs::rename(source, destination)
    }
}

/// 尽力同步父目录元数据（Unix 保证目录项持久可见；Windows 目录不支持 `sync_all` 则安全忽略）。
fn sync_parent_dir(parent: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir) = fs::File::open(parent)
            && let Err(err) = dir.sync_all()
        {
            tracing::warn!(error = %err, "同步配置父目录元数据失败");
        }
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
    }
}

/// 失败回退时尽力清理残留临时文件，避免目录堆积半成品；清理失败仅记告警。
fn cleanup_staging(staging_path: &Path) {
    if let Err(err) = fs::remove_file(staging_path)
        && err.kind() != ErrorKind::NotFound
    {
        tracing::warn!(error = %err, "清理临时暂存文件失败");
    }
}
