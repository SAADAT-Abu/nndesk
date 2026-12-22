//! 跨平台更新安装分发入口、历史残留回收（`.old`/`.stale`/`.app.old`/暂存目录）与安全打开 Release 页面。
//!
//! 设计取舍：
//! - Windows 正式管理员安装态与历史每用户迁移态统一由非提权协调脚本通过 `ProcessStartInfo(Verb = "runas")`
//!   唤起 UAC 执行校验过的 Inno Setup 静默覆盖，完成后由原普通用户令牌协调脚本按 4 级优先级重启新版 GUI，防 UIPI 拖放失效；
//! - macOS `.app` 安装态在同父目录原子替换整个 `.app` Bundle 并 `open -n` 重启；
//! - Linux `AppImage` 在同父目录原子替换 `$APPIMAGE` 并重启，系统包管理器（`.deb`）显式拒绝自覆盖；
//! - 所有清理逻辑均严格跳过符号链接，只回收本更新器目录、`.old` 备份与 `.stale/*.old` 历史热替换残留。
//!
//! @author kongweiguang

#[path = "apply_platform.rs"]
pub mod platform;

#[cfg(not(windows))]
use std::process::Command;
use std::{fs, path::Path};

use crate::{
    error::InfraError,
    updater::{
        install::{CurrentInstallKind, is_dir_writable, resolve_macos_app_bundle_path},
        staging::{ExtractedUpdatePayload, PreparedUpdatePayload},
    },
};

#[cfg(windows)]
pub use platform::spawn_windows_installer_helper_for_pid;
pub use platform::{render_windows_installer_script, unix_relaunch_wait_script};

/// 启动时清理历史更新遗留的 `.old` 备份、Windows `.stale/*.old` 热替换残留、macOS `.app.old`、
/// Linux `$APPIMAGE.old` 以及暂存/脚本目录。
pub fn cleanup_stale_update_files(updates_root: &Path, current_exe: Option<&Path>) {
    if let Some(exe_path) = current_exe {
        cleanup_old_sibling_file(exe_path);
        if let Some(parent) = exe_path.parent() {
            let host_name = if cfg!(windows) {
                "nndesk-host.exe"
            } else {
                "nndesk-host"
            };
            cleanup_old_sibling_file(&parent.join(host_name));
            cleanup_stale_helper_dir(parent);
        }
        if let Some(bundle_path) = resolve_macos_app_bundle_path(exe_path) {
            cleanup_old_sibling_dir(&bundle_path);
        }
    }

    if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|val| !val.is_empty()) {
        cleanup_old_sibling_file(Path::new(&appimage));
    }

    for sub in ["staging", "apply"] {
        let dir = updates_root.join(sub);
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.file_type().is_symlink() && meta.is_dir() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// 检测目标可执行文件所在目录是否允许当前用户写入（避免只读挂载目录在安装中途失败）。
pub fn is_install_dir_writable(exe_path: &Path) -> bool {
    exe_path.parent().is_some_and(is_dir_writable)
}

/// 按已校验更新载荷与当前安装形态执行对应升级替换与新版重启；返回 `Ok(())` 后调用方应立即优雅退出。
pub fn apply_prepared_update_and_relaunch(
    payload: &PreparedUpdatePayload,
    current_exe: &Path,
    install_kind: &CurrentInstallKind,
    updates_root: &Path,
) -> Result<(), InfraError> {
    if let CurrentInstallKind::ManualOnly { reason } = install_kind {
        return Err(InfraError::Update {
            reason: reason.clone(),
        });
    }

    match payload {
        PreparedUpdatePayload::WindowsInstaller {
            installer_path,
            staging_dir,
            ..
        } => {
            #[cfg(windows)]
            {
                // 管理员安装态传入既有安装目录做原地覆盖；历史每用户迁移态传 None 让安装器迁入默认系统目录 `{autopf}\nnDesk`。
                let target_install_dir = match install_kind {
                    CurrentInstallKind::WindowsInnoMachine { install_dir } => {
                        Some(install_dir.as_path())
                    }
                    CurrentInstallKind::WindowsInnoLegacyUser { .. } => None,
                    _ => {
                        return Err(InfraError::Update {
                            reason: "This runtime form cannot run the Windows installer. Go to the releases page to upgrade manually"
                                .to_owned(),
                        });
                    }
                };
                platform::spawn_windows_installer_helper(
                    installer_path,
                    staging_dir,
                    current_exe,
                    target_install_dir,
                    updates_root,
                )
            }
            #[cfg(not(windows))]
            {
                let _ = (installer_path, staging_dir, current_exe, updates_root);
                Err(InfraError::Update {
                    reason: "The Windows installer cannot run on non-Windows platforms".to_owned(),
                })
            }
        }
        PreparedUpdatePayload::MacosAppBundle {
            app_bundle_path,
            staging_dir,
            ..
        } => {
            #[cfg(target_os = "macos")]
            {
                let CurrentInstallKind::MacosAppBundle { bundle_path } = install_kind else {
                    return Err(InfraError::Update {
                        reason: "This is not a standard nnDesk.app bundle. Go to the releases page to download the DMG update"
                            .to_owned(),
                    });
                };
                platform::apply_macos_app_bundle_and_relaunch(
                    app_bundle_path,
                    staging_dir,
                    bundle_path,
                )
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (app_bundle_path, staging_dir);
                Err(InfraError::Update {
                    reason: ".app update packages cannot be applied on non-macOS platforms"
                        .to_owned(),
                })
            }
        }
        PreparedUpdatePayload::LinuxAppImage {
            appimage_path,
            staging_dir,
            ..
        } => {
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                let CurrentInstallKind::LinuxAppImage {
                    appimage_path: target_appimage,
                } = install_kind
                else {
                    return Err(InfraError::Update {
                        reason: "This is not running as an AppImage. Go to the releases page to download the matching package and upgrade manually"
                            .to_owned(),
                    });
                };
                platform::apply_linux_appimage_and_relaunch(
                    appimage_path,
                    staging_dir,
                    target_appimage,
                )
            }
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            {
                let _ = (appimage_path, staging_dir);
                Err(InfraError::Update {
                    reason: "AppImage update packages cannot be applied on non-Linux platforms"
                        .to_owned(),
                })
            }
        }
        PreparedUpdatePayload::PortableBinaries(extracted) => {
            #[cfg(windows)]
            {
                let _ = extracted;
                Err(InfraError::Update {
                    reason: "Windows now uses the administrator installer only; in-place replacement with the portable archive is not supported. Run the official installer"
                        .to_owned(),
                })
            }
            #[cfg(not(windows))]
            {
                apply_extracted_update_and_relaunch(extracted, current_exe, updates_root)
            }
        }
    }
}

/// 将已校验解压的便携二进制载荷应用到当前可执行文件目录并拉起新版进程（仅 Unix 保留，Windows 已废弃便携版）。
pub fn apply_extracted_update_and_relaunch(
    payload: &ExtractedUpdatePayload,
    current_exe: &Path,
    updates_root: &Path,
) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        let _ = (payload, current_exe, updates_root);
        Err(InfraError::Update {
            reason:
                "Windows now uses the administrator installer only; in-place replacement with the portable archive is not supported. Run the official installer"
                    .to_owned(),
        })
    }
    #[cfg(not(windows))]
    {
        let _ = updates_root;
        let exe_meta = fs::symlink_metadata(current_exe)
            .map_err(|error| InfraError::storage_io("stat_current_exe", error))?;
        if exe_meta.file_type().is_symlink() || !exe_meta.is_file() {
            return Err(InfraError::Update {
                reason: "The current program path is not a replaceable regular file. Go to the releases page to update manually".to_owned(),
            });
        }
        if !is_install_dir_writable(current_exe) {
            return Err(InfraError::Update {
                reason: "There is no write permission on the program install directory. Run with suitable permissions or go to the releases page to replace it manually"
                    .to_owned(),
            });
        }
        platform::apply_unix_portable_in_place_and_relaunch(payload, current_exe)
    }
}

/// 在系统默认浏览器中安全打开受信任的 HTTPS 发布页 URL（拒绝非 `https://` 协议）。
///
/// 设计取舍：Windows 下直接调用 Win32 `ShellExecuteW("open", ...)` 而非 `cmd /C start`，
/// 避免 GUI 进程闪现黑色 CMD 窗口、杜绝 Shell 元字符解析风险且不阻塞调用线程。
pub fn open_url_in_browser(url: &str) -> Result<(), InfraError> {
    if !url.starts_with("https://") || url.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(InfraError::Update {
            reason: "Refused to open a link that is not HTTPS or contains control characters"
                .to_owned(),
        });
    }

    #[cfg(windows)]
    {
        use windows::{
            Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
            core::PCWSTR,
        };

        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: 宽字符串均以 NUL 结尾且在同步调用期间有效；`ShellExecuteW` 返回值 > 32 表示成功。
        let hinst = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = hinst.0 as usize;
        if code <= 32 {
            return Err(InfraError::Update {
                reason: format!(
                    "Failed to launch the system browser (ShellExecuteW returned {code})"
                ),
            });
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        #[cfg(target_os = "macos")]
        let status = Command::new("open").arg(url).status();
        #[cfg(all(unix, not(target_os = "macos")))]
        let status = Command::new("xdg-open").arg(url).status();

        let status = status.map_err(|error| InfraError::Update {
            reason: format!("Failed to launch the system browser: {error}"),
        })?;
        if !status.success() {
            return Err(InfraError::Update {
                reason: format!(
                    "The system browser returned a non-zero exit code: {:?}",
                    status.code()
                ),
            });
        }
        Ok(())
    }
}

/// 仅删除与指定文件同名的 `.old` 常规备份文件，绝不跟随符号链接。
fn cleanup_old_sibling_file(binary_path: &Path) {
    let backup = platform::old_backup_path(binary_path);
    let Ok(meta) = fs::symlink_metadata(&backup) else {
        return;
    };
    if !meta.file_type().is_symlink() && meta.is_file() {
        let _ = fs::remove_file(&backup);
    }
}

/// 仅删除与指定目录同名的 `.old` 常规备份目录（如 macOS `nnDesk.app.old`），绝不跟随符号链接。
fn cleanup_old_sibling_dir(dir_path: &Path) {
    let backup = platform::old_backup_path(dir_path);
    let Ok(meta) = fs::symlink_metadata(&backup) else {
        return;
    };
    if !meta.file_type().is_symlink() && meta.is_dir() {
        let _ = fs::remove_dir_all(&backup);
    }
}

/// 清理安装目录下 `.stale/` 内由 Windows 热替换被占用 `nndesk-host.exe` 留下的已释放 `.old` 文件。
fn cleanup_stale_helper_dir(install_dir: &Path) {
    let stale_dir = install_dir.join(".stale");
    let Ok(stale_meta) = fs::symlink_metadata(&stale_dir) else {
        return;
    };
    if stale_meta.file_type().is_symlink() || !stale_meta.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(&stale_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("old"))
        {
            let _ = fs::remove_file(&path);
        }
    }
    let _ = fs::remove_dir(&stale_dir);
}
