//! macOS `.app` Bundle 同卷原子替换、Linux `AppImage` 原地原子替换与 Unix 便携二进制替换实现。
//!
//! @author kongweiguang

#[cfg(not(windows))]
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[cfg(not(windows))]
use uuid::Uuid;

#[cfg(not(windows))]
use super::old_backup_path;
#[cfg(not(windows))]
use crate::{
    error::InfraError,
    updater::{install::is_dir_writable, staging::ExtractedUpdatePayload},
};

/// 校验目标父目录可写并返回父目录切片，供 Unix 原地替换统一复用。
#[cfg(not(windows))]
fn require_writable_parent<'a>(
    target: &'a Path,
    missing_parent_msg: &'static str,
    readonly_msg: &'static str,
) -> Result<&'a Path, InfraError> {
    let parent = target.parent().ok_or_else(|| InfraError::Update {
        reason: missing_parent_msg.to_owned(),
    })?;
    if !is_dir_writable(parent) {
        return Err(InfraError::Update {
            reason: readonly_msg.to_owned(),
        });
    }
    Ok(parent)
}

/// 在同父目录拷贝生成 `0755` 临时可执行文件，供 Linux `AppImage` 与 Unix 便携二进制原子替换复用。
#[cfg(not(windows))]
fn stage_executable_copy(src: &Path, parent: &Path, prefix: &str) -> Result<PathBuf, InfraError> {
    use std::os::unix::fs::PermissionsExt;
    let incoming = parent.join(format!("{prefix}{}", Uuid::new_v4()));
    fs::copy(src, &incoming).map_err(|err| InfraError::storage_io("copy_staged_binary", err))?;
    fs::set_permissions(&incoming, fs::Permissions::from_mode(0o755))
        .map_err(|err| InfraError::storage_io("chmod_incoming_binary", err))?;
    Ok(incoming)
}

/// 将已准备好的同卷临时目标以 `.old` 备份方式原子替换为 `target_path`，替换失败时自动恢复备份。
#[cfg(not(windows))]
fn swap_target_with_old_backup(
    incoming_path: &Path,
    target_path: &Path,
    op: &'static str,
) -> Result<(), InfraError> {
    let backup = old_backup_path(target_path);
    if let Ok(meta) = fs::symlink_metadata(&backup)
        && !meta.file_type().is_symlink()
    {
        let _ = if meta.is_dir() {
            fs::remove_dir_all(&backup)
        } else {
            fs::remove_file(&backup)
        };
    }
    fs::rename(target_path, &backup).map_err(|error| InfraError::storage_io(op, error))?;
    if let Err(error) = fs::rename(incoming_path, target_path) {
        let _ = fs::rename(&backup, target_path);
        let _ = if incoming_path.is_dir() {
            fs::remove_dir_all(incoming_path)
        } else {
            fs::remove_file(incoming_path)
        };
        return Err(InfraError::storage_io(op, error));
    }
    Ok(())
}

/// 在 macOS 下对目标 `.app` Bundle 执行同父目录原子替换（失败自动回滚）并用 `open -n` 重启新版。
#[cfg(target_os = "macos")]
pub(in crate::updater) fn apply_macos_app_bundle_and_relaunch(
    staged_bundle: &Path,
    staging_dir: &Path,
    target_bundle: &Path,
) -> Result<(), InfraError> {
    let target_meta = fs::symlink_metadata(target_bundle)
        .map_err(|error| InfraError::storage_io("stat_target_app_bundle", error))?;
    if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
        return Err(InfraError::Update {
            reason: "The current nnDesk.app path is not a replaceable regular app directory. Go to the releases page to download the DMG and update manually"
                .to_owned(),
        });
    }
    let parent = require_writable_parent(
        target_bundle,
        "Cannot resolve the parent directory of nnDesk.app",
        "There is no write permission on the app's directory. Move nnDesk.app to “Applications” first, then update",
    )?;
    let incoming = parent.join(format!(".nnDesk.app.incoming-{}", Uuid::new_v4()));
    if let Err(err) = copy_dir_recursive_no_symlinks(staged_bundle, &incoming) {
        let _ = fs::remove_dir_all(&incoming);
        return Err(err);
    }
    swap_target_with_old_backup(&incoming, target_bundle, "replace_current_app_bundle")?;
    ensure_unix_executable(&target_bundle.join("Contents/MacOS/nnDesk"));
    ensure_unix_executable(&target_bundle.join("Contents/MacOS/nndesk-host"));
    spawn_unix_relaunch_after_exit(target_bundle, true).map_err(|error| InfraError::Update {
        reason: format!("The app was replaced but restarting the new version failed. Reopen nnDesk manually: {error}"),
    })?;
    let _ = fs::remove_dir_all(staging_dir);
    Ok(())
}

/// 在 Linux 下将新版 `AppImage` 同目录原子替换到 `$APPIMAGE`（失败自动回滚）并重新拉起。
#[cfg(all(unix, not(target_os = "macos")))]
pub(in crate::updater) fn apply_linux_appimage_and_relaunch(
    staged_appimage: &Path,
    staging_dir: &Path,
    target_appimage: &Path,
) -> Result<(), InfraError> {
    let target_meta = fs::symlink_metadata(target_appimage)
        .map_err(|error| InfraError::storage_io("stat_target_appimage", error))?;
    if target_meta.file_type().is_symlink() || !target_meta.is_file() {
        return Err(InfraError::Update {
            reason: "The current AppImage path is not a replaceable regular file. Go to the releases page to update manually".to_owned(),
        });
    }
    let parent = require_writable_parent(
        target_appimage,
        "Cannot resolve the parent directory of the AppImage",
        "There is no write permission on the AppImage's directory. Go to the releases page to update manually",
    )?;
    let incoming = stage_executable_copy(staged_appimage, parent, ".nndesk-appimage-incoming-")?;
    swap_target_with_old_backup(&incoming, target_appimage, "replace_current_appimage")?;
    spawn_unix_relaunch_after_exit(target_appimage, false).map_err(|error| InfraError::Update {
        reason: format!("The AppImage was replaced but restarting the new version failed. Reopen nnDesk manually: {error}"),
    })?;
    let _ = fs::remove_dir_all(staging_dir);
    Ok(())
}

/// 递归复制普通目录树（拒绝符号链接并保留文件可执行权限），用于 macOS 同卷准备 `.app` 副本。
#[cfg(target_os = "macos")]
pub(in crate::updater) fn copy_dir_recursive_no_symlinks(
    src: &Path,
    dst: &Path,
) -> Result<(), InfraError> {
    fs::create_dir_all(dst)
        .map_err(|error| InfraError::storage_io("create_incoming_bundle_dir", error))?;
    for entry in
        fs::read_dir(src).map_err(|err| InfraError::storage_io("read_staged_bundle", err))?
    {
        let entry = entry.map_err(|error| InfraError::storage_io("iter_staged_bundle", error))?;
        let (from, to) = (entry.path(), dst.join(entry.file_name()));
        let meta = fs::symlink_metadata(&from)
            .map_err(|error| InfraError::storage_io("stat_staged_bundle_entry", error))?;
        if meta.file_type().is_symlink() {
            return Err(InfraError::Update {
                reason: format!(
                    "The app bundle contains a disallowed symbolic link: {}",
                    from.display()
                ),
            });
        }
        if meta.is_dir() {
            copy_dir_recursive_no_symlinks(&from, &to)?;
        } else if meta.is_file() {
            fs::copy(&from, &to)
                .map_err(|error| InfraError::storage_io("copy_staged_bundle_file", error))?;
            let _ = fs::set_permissions(&to, meta.permissions());
        }
    }
    Ok(())
}

/// Unix 便携二进制原地原子替换并拉起新版进程（兼容历史便携压缩包）。
#[cfg(not(windows))]
pub(in crate::updater) fn apply_unix_portable_in_place_and_relaunch(
    payload: &ExtractedUpdatePayload,
    current_exe: &Path,
) -> Result<(), InfraError> {
    let parent = require_writable_parent(
        current_exe,
        "Cannot resolve the current program's parent directory",
        "There is no write permission on the program install directory. Go to the releases page to replace it manually",
    )?;
    let incoming = stage_executable_copy(&payload.desktop_binary, parent, ".nndesk-incoming-")?;
    swap_target_with_old_backup(&incoming, current_exe, "replace_current_desktop")?;

    if let Some(host_src) = &payload.host_binary
        && let Ok(host_tmp) = stage_executable_copy(host_src, parent, ".nndesk-host-incoming-")
    {
        let host_dst = parent.join("nndesk-host");
        if host_dst.exists() {
            let _ = swap_target_with_old_backup(&host_tmp, &host_dst, "replace_current_host");
        } else if fs::rename(&host_tmp, &host_dst).is_err() {
            let _ = fs::remove_file(&host_tmp);
        }
    }

    spawn_unix_relaunch_after_exit(current_exe, false).map_err(|error| InfraError::Update {
        reason: format!("The replacement finished but restarting the new version failed. Reopen nnDesk manually: {error}"),
    })?;
    let _ = fs::remove_dir_all(&payload.staging_dir);
    Ok(())
}

/// 返回 Unix 脱离重启脚本（使用 `$1` PID 与 `$2` 目标路径位置参数，严禁字符串拼接以杜绝注入）。
pub fn unix_relaunch_wait_script(open_macos_bundle: bool) -> &'static str {
    if open_macos_bundle {
        "i=0; while kill -0 \"$1\" 2>/dev/null && [ \"$i\" -lt 150 ]; do sleep 0.1; i=$((i+1)); done; exec open -n \"$2\""
    } else {
        "i=0; while kill -0 \"$1\" 2>/dev/null && [ \"$i\" -lt 150 ]; do sleep 0.1; i=$((i+1)); done; exec \"$2\""
    }
}

/// 通过 `/bin/sh -c` 启动脱离等待子进程：待当前进程退出后再拉起新版，并清理旧 AppImage 挂载环境变量。
#[cfg(not(windows))]
fn spawn_unix_relaunch_after_exit(
    target_path: &Path,
    open_macos_bundle: bool,
) -> std::io::Result<()> {
    let pid = std::process::id().to_string();
    Command::new("/bin/sh")
        .arg("-c")
        .arg(unix_relaunch_wait_script(open_macos_bundle))
        .arg("nndesk-relaunch")
        .arg(pid)
        .arg(target_path)
        .env_remove("APPDIR")
        .env_remove("APPIMAGE")
        .env_remove("ARGV0")
        .env_remove("OWD")
        .spawn()?;
    Ok(())
}

/// 确保 Unix 目标常规可执行文件具备 `0755` 权限（文件不存在时静默跳过）。
#[cfg(target_os = "macos")]
fn ensure_unix_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
    }
}
