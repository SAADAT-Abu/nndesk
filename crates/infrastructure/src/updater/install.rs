//! 运行态安装形态探测模块：识别 Windows 管理员 Inno Setup 安装（`HKLM`）、历史每用户 Inno 安装（`HKCU` 迁移态）、
//! macOS `.app` Bundle、Linux `AppImage`、系统包管理器（`.deb`）与开发/只读态，决定应用内是否允许自动安装升级。
//!
//! 设计原因：
//! - Windows 已统一为系统级管理员安装版（`Program Files\nnDesk`），普通用户态运行 UI 对安装目录天然无写入权限，
//!   因此对 `WindowsInnoMachine` 绝不能用 `is_dir_writable` 拦截，而是由更新器通过 UAC 提权执行静默覆盖安装；
//! - 保留对历史 `HKCU` 卸载注册表项的识别（`WindowsInnoLegacyUser`），使老版本用户可直接通过应用内升级平滑迁移至系统目录；
//! - Windows 端彻底废弃便携版原地自替换，开发态或未安装副本统一降级为 `ManualOnly` 提示，避免破坏本地调试或产生多份残留；
//! - Linux `.deb` 由系统包管理器托管，若应用内强行替换 `/usr/bin/nndesk` 会破坏 `dpkg` 状态，
//!   因此只允许检查更新并引导至 Release 页面手动升级；
//! - macOS 只读 DMG 挂载卷内的 `.app` 无法就地替换，提前降级为只读提示，避免下载完才失败。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use uuid::Uuid;

/// NNDesk Windows 管理员 Inno Setup 固定 AppId（与 `resources/windows/nndesk.iss` 严格一致）。
pub const WINDOWS_INNO_APP_ID: &str = "{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}";

/// NNDesk Windows 管理员 Inno Setup `AppMutex` 命名互斥体（与 `resources/windows/nndesk.iss` 严格一致）。
/// 使用 `Global\` 命名空间确保跨会话与 UAC 提权态安装/卸载器均可准确感知运行中的 `nnDesk.exe`。
pub const WINDOWS_INNO_APP_MUTEX: &str = r"Global\nnDesk_Running_Mutex";

/// NNDesk Windows Inno Setup 卸载注册表子键（正式版位于 `HKLM`，历史每用户版位于 `HKCU`）。
pub const WINDOWS_INNO_UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}_is1";

/// Windows 安装器运行互斥体 RAII 守卫：在桌面端运行（含常驻托盘）期间持有全局命名内核互斥体，
/// 进程优雅退出时关闭句柄，确保手动双击安装/卸载器准确感知运行中实例，而应用内静默升级在退出后无缝衔接。
pub struct WindowsAppMutexGuard {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for WindowsAppMutexGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: 句柄由 `CreateMutexW` 创建且由本守卫独占，在 Drop 时精确关闭一次。
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.handle) };
        }
    }
}

/// 持有与 `resources/windows/nndesk.iss` 中 `AppMutex` 严格一致的全局命名互斥体（非 Windows 返回 `None`）。
pub fn acquire_windows_installer_app_mutex() -> Option<WindowsAppMutexGuard> {
    #[cfg(windows)]
    {
        acquire_windows_named_mutex(WINDOWS_INNO_APP_MUTEX)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 创建指定名称的 Windows 命名互斥体并返回 RAII 守卫（供生产与隔离单元测试复用）。
#[cfg(windows)]
pub fn acquire_windows_named_mutex(mutex_name: &str) -> Option<WindowsAppMutexGuard> {
    use windows::{Win32::System::Threading::CreateMutexW, core::PCWSTR};

    let wide: Vec<u16> = mutex_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` 为 NUL 结尾只读 UTF-16 字符串，不请求初始所有权仅用于存活标记。
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }.ok()?;
    (!handle.is_invalid()).then_some(WindowsAppMutexGuard { handle })
}

/// 当前运行中的 NNDesk 安装形态，用于选择应用内升级策略或只读手动提示。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CurrentInstallKind {
    /// Windows 系统级管理员 Inno Setup 正式安装态（`HKLM`），通过 UAC 提权静默覆盖升级并按原用户权限重启。
    WindowsInnoMachine { install_dir: PathBuf },
    /// Windows 历史每用户 Inno Setup 安装态（`HKCU`），升级时提权静默迁移至系统管理员目录并清理旧版残留。
    WindowsInnoLegacyUser { install_dir: PathBuf },
    /// macOS 可写目录内的 `.app` Bundle（如 `/Applications/nnDesk.app`），支持原子替换 Bundle 并重启。
    MacosAppBundle { bundle_path: PathBuf },
    /// Linux 可写目录内的 `AppImage` 单文件运行态，支持同目录原子替换 `$APPIMAGE` 并重启。
    LinuxAppImage { appimage_path: PathBuf },
    /// macOS / Linux 可写目录内的裸二进制运行态（Windows 已废弃便携自替换，不再返回此变体）。
    Portable { install_dir: PathBuf },
    /// 受系统包管理器、只读挂载卷托管或 Windows 开发/未安装运行态：可检查更新但禁止应用内自替换。
    ManualOnly { reason: String },
}

impl CurrentInstallKind {
    /// 返回当前安装形态是否允许应用内下载并触发安装/升级流程。
    pub fn can_self_install(&self) -> bool {
        !matches!(self, Self::ManualOnly { .. })
    }

    /// 当当前安装形态仅支持手动升级时，返回面向用户的中文说明。
    pub fn manual_update_reason(&self) -> Option<&str> {
        match self {
            Self::ManualOnly { reason } => Some(reason.as_str()),
            _ => None,
        }
    }
}

/// 探测当前进程的实际安装形态（读取 `current_exe`、平台安装登记与目录可写性）。
pub fn detect_current_install_kind() -> CurrentInstallKind {
    let Ok(current_exe) = std::env::current_exe() else {
        return CurrentInstallKind::ManualOnly {
            reason: "Cannot resolve the current program path. Go to GitHub Releases to download the new version manually".to_owned(),
        };
    };

    #[cfg(windows)]
    {
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

        let machine_dir = read_windows_inno_install_dir_from_hive(HKEY_LOCAL_MACHINE);
        let legacy_user_dir = read_windows_inno_install_dir_from_hive(HKEY_CURRENT_USER);
        detect_windows_install_kind(
            &current_exe,
            machine_dir.as_deref(),
            legacy_user_dir.as_deref(),
        )
    }
    #[cfg(target_os = "macos")]
    {
        detect_macos_install_kind(&current_exe)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let appimage_env = std::env::var_os("APPIMAGE").map(PathBuf::from);
        detect_linux_install_kind(&current_exe, appimage_env.as_deref())
    }
}

/// 测试指定目录是否允许当前用户创建与删除常规文件，避免在只读卷或受保护目录中途失败。
pub fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".nndesk-write-probe-{}", Uuid::new_v4()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 依据 `current_exe` 与 `HKLM`（系统管理员安装）及历史 `HKCU`（旧每用户安装）登记目录判定 Windows 安装形态。
///
/// 设计约束与取舍：
/// - 优先匹配 `HKLM` 管理员安装态；`Program Files\nnDesk` 对普通用户态桌面端天然只读，
///   故绝不校验 `is_dir_writable`，升级写入由 UAC 提权后的 Inno 安装程序完成；
/// - 其次匹配历史 `HKCU` 每用户安装态（`WindowsInnoLegacyUser`），支持老用户一键提权迁移至管理员安装版；
/// - 其余路径（如 `cargo run` 开发构建或任意拷贝副本）一律返回 `ManualOnly`，彻底移除 Windows 便携自替换分支。
pub fn detect_windows_install_kind(
    current_exe: &Path,
    machine_install_dir: Option<&Path>,
    legacy_user_install_dir: Option<&Path>,
) -> CurrentInstallKind {
    if current_exe.parent().is_none() {
        return CurrentInstallKind::ManualOnly {
            reason: "Cannot resolve the current program's directory. Go to GitHub Releases to update manually".to_owned(),
        };
    }

    if let Some(reg_dir) = machine_install_dir
        && windows_installed_binary_matches(current_exe, reg_dir)
    {
        let resolved_dir = fs::canonicalize(reg_dir).unwrap_or_else(|_| reg_dir.to_path_buf());
        return CurrentInstallKind::WindowsInnoMachine {
            install_dir: strip_windows_verbatim_prefix(resolved_dir),
        };
    }

    if let Some(reg_dir) = legacy_user_install_dir
        && windows_installed_binary_matches(current_exe, reg_dir)
    {
        let resolved_dir = fs::canonicalize(reg_dir).unwrap_or_else(|_| reg_dir.to_path_buf());
        return CurrentInstallKind::WindowsInnoLegacyUser {
            install_dir: strip_windows_verbatim_prefix(resolved_dir),
        };
    }

    CurrentInstallKind::ManualOnly {
        reason: "This is a development or uninstalled runtime. Run the official installer to install or upgrade".to_owned(),
    }
}

/// 依据 `current_exe` 判定 macOS `.app` Bundle 安装态、只读 DMG 卷或裸二进制态。
pub fn detect_macos_install_kind(current_exe: &Path) -> CurrentInstallKind {
    if let Some(bundle_path) = resolve_macos_app_bundle_path(current_exe) {
        let Some(parent) = bundle_path.parent() else {
            return CurrentInstallKind::ManualOnly {
                reason: "Cannot resolve the app's parent directory. Go to GitHub Releases to download the DMG and update manually"
                    .to_owned(),
            };
        };
        if is_dir_writable(parent) {
            return CurrentInstallKind::MacosAppBundle { bundle_path };
        }
        return CurrentInstallKind::ManualOnly {
            reason:
                "nnDesk is running from a read-only disk image or a directory without write permission. Drag it into “Applications” before updating, or go to the releases page to download the DMG"
                    .to_owned(),
        };
    }

    match current_exe.parent() {
        Some(parent) if is_dir_writable(parent) => CurrentInstallKind::Portable {
            install_dir: parent.to_path_buf(),
        },
        _ => CurrentInstallKind::ManualOnly {
            reason: "There is no write permission on the program directory. Go to GitHub Releases to download the DMG and update manually".to_owned(),
        },
    }
}

/// 依据 `current_exe` 与 `APPIMAGE` 环境变量判定 Linux `AppImage`、系统包管理器（`.deb`）或便携态。
pub fn detect_linux_install_kind(
    current_exe: &Path,
    appimage_env: Option<&Path>,
) -> CurrentInstallKind {
    if let Some(appimage_path) = appimage_env.filter(|path| !path.as_os_str().is_empty()) {
        let Ok(meta) = fs::symlink_metadata(appimage_path) else {
            return CurrentInstallKind::ManualOnly {
                reason: "The current AppImage file path is invalid. Go to GitHub Releases to download the new version manually"
                    .to_owned(),
            };
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return CurrentInstallKind::ManualOnly {
                reason: "The current AppImage path is not a replaceable regular file. Go to GitHub Releases to update manually"
                    .to_owned(),
            };
        }
        let Some(parent) = appimage_path.parent() else {
            return CurrentInstallKind::ManualOnly {
                reason: "Cannot resolve the AppImage's directory. Go to GitHub Releases to update manually".to_owned(),
            };
        };
        if is_dir_writable(parent) {
            return CurrentInstallKind::LinuxAppImage {
                appimage_path: appimage_path.to_path_buf(),
            };
        }
        return CurrentInstallKind::ManualOnly {
            reason: "There is no write permission on the AppImage's directory. Move it to your user directory or go to the releases page to update manually"
                .to_owned(),
        };
    }

    if is_linux_system_managed_path(current_exe) {
        return CurrentInstallKind::ManualOnly {
            reason: "This version was installed by the system package manager (DEB). Go to GitHub Releases to download the new package and upgrade"
                .to_owned(),
        };
    }

    match current_exe.parent() {
        Some(parent) if is_dir_writable(parent) => CurrentInstallKind::Portable {
            install_dir: parent.to_path_buf(),
        },
        _ => CurrentInstallKind::ManualOnly {
            reason: "There is no write permission on the program directory. Go to GitHub Releases to download the new version manually".to_owned(),
        },
    }
}

/// 从 `current_exe` 向上解析 macOS `<App>.app` 根目录（匹配 `*.app/Contents/MacOS/<exe>`）。
pub fn resolve_macos_app_bundle_path(current_exe: &Path) -> Option<PathBuf> {
    let macos_dir = current_exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    let bundle_name = bundle_dir.file_name()?.to_str()?;
    bundle_name
        .to_ascii_lowercase()
        .ends_with(".app")
        .then(|| bundle_dir.to_path_buf())
}

/// 判断 Linux 可执行路径是否位于系统包管理器托管目录（如 `/usr/`、`/bin/`、`/sbin/`、`/opt/`）。
pub fn is_linux_system_managed_path(executable: &Path) -> bool {
    const SYSTEM_PREFIXES: &[&str] = &["/usr", "/bin", "/sbin", "/opt", "/lib", "/lib64"];
    SYSTEM_PREFIXES
        .iter()
        .any(|prefix| executable.starts_with(Path::new(prefix)))
}

/// 解码 Windows 注册表 UTF-16LE `REG_SZ` 目录文本（自动去除 NUL 终止符与成对首尾引号）。
pub fn decode_windows_registry_dir(utf16_units: &[u16]) -> Option<PathBuf> {
    let end = utf16_units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(utf16_units.len());
    let mut slice = &utf16_units[..end];
    if slice.first() == Some(&u16::from(b'"')) || slice.last() == Some(&u16::from(b'"')) {
        if slice.len() < 2
            || slice.first() != Some(&u16::from(b'"'))
            || slice.last() != Some(&u16::from(b'"'))
        {
            return None;
        }
        slice = &slice[1..slice.len() - 1];
    }
    if slice.is_empty() {
        return None;
    }
    let text = String::from_utf16(slice).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// 核验 Windows 可执行文件名为 `nnDesk.exe` 且其真实父目录与 Inno 注册表 `InstallLocation` 一致。
fn windows_installed_binary_matches(executable: &Path, registered_dir: &Path) -> bool {
    let is_nndesk_exe = executable
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("nnDesk.exe"));
    if !is_nndesk_exe {
        return false;
    }
    let Some(parent) = executable.parent() else {
        return false;
    };
    let Ok(actual_dir) = fs::canonicalize(parent) else {
        return false;
    };
    let Ok(expected_dir) = fs::canonicalize(registered_dir) else {
        return false;
    };
    actual_dir == expected_dir
}

/// 剥离 Windows `fs::canonicalize` 返回的 `\\?\` 长路径前缀，确保 Inno `/DIR=` 与外部命令行兼容。
fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(stripped) = text.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path
    }
}

/// 从指定 Windows 注册表根键（`HKEY_LOCAL_MACHINE` 或 `HKEY_CURRENT_USER`）读取 Inno Setup 登记的
/// `InstallLocation` 字符串；未安装、类型不符或超长时返回 `None`。
#[cfg(windows)]
fn read_windows_inno_install_dir_from_hive(
    hive: windows::Win32::System::Registry::HKEY,
) -> Option<PathBuf> {
    use std::ffi::c_void;

    use windows::{
        Win32::{
            Foundation::ERROR_SUCCESS,
            System::Registry::{RRF_RT_REG_SZ, RegGetValueW},
        },
        core::PCWSTR,
    };

    const MAX_REG_VALUE_BYTES: u32 = 64 * 1024;
    let subkey: Vec<u16> = WINDOWS_INNO_UNINSTALL_SUBKEY
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let value_name: Vec<u16> = "InstallLocation\0".encode_utf16().collect();

    let mut byte_len: u32 = 0;
    // SAFETY: 指针均指向以 NUL 结尾的只读 UTF-16 缓冲；首次调用仅查询目标字符串长度。
    let status = unsafe {
        RegGetValueW(
            hive,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut byte_len),
        )
    };
    if status != ERROR_SUCCESS
        || byte_len == 0
        || byte_len > MAX_REG_VALUE_BYTES
        || !byte_len.is_multiple_of(2)
    {
        return None;
    }

    let mut buffer = vec![0u16; (byte_len / 2) as usize];
    // SAFETY: 缓冲区字节容量严格等于首次查询返回的 `byte_len`，写入边界受 Win32 API 校验。
    let status = unsafe {
        RegGetValueW(
            hive,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            Some(&mut byte_len),
        )
    };
    if status != ERROR_SUCCESS || byte_len == 0 || (byte_len as usize) > buffer.len() * 2 {
        return None;
    }

    decode_windows_registry_dir(&buffer)
}
