//! 被控端文件访问边界的路径语法校验、规范化解析与跨平台比较键辅助模块（由 `file_access_guard.rs` 复用）。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs,
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

use super::{FileAccessOperation, HostFileAccessGuard};
use crate::error::InfraError;

/// 跨平台组件级路径包含判定（消除 `C:\Windows` 误拦 `C:\WindowsBackup` 等前缀误伤，兼容 `\\?\` 前缀与 `/` `\`）。
pub fn is_path_within_root(candidate: &Path, root: &Path) -> bool {
    let cand_key = canonical_compare_key(candidate);
    let root_key = canonical_compare_key(root);
    is_key_within_root(&cand_key, &root_key)
}

/// 纯语法层前置路径校验：在触碰任何磁盘或网络解析前拦截 `..`、NUL、Windows UNC/DeviceNS/非磁盘 Verbatim、
/// 驱动器相对路径（如 `C:foo`）与 NTFS 备用数据流（ADS `:`），从源头阻断 SMB/NTLM 凭据外泄与黑名单绕过。
pub(super) fn validate_raw_path_syntax(path: &Path) -> Result<(), InfraError> {
    let raw = path.to_string_lossy();
    if raw.contains('\0') {
        return Err(InfraError::PermissionDenied {
            action: "file_access",
            reason: "The path contains an illegal null byte; access refused".to_owned(),
        });
    }
    if path
        .components()
        .any(|comp| matches!(comp, Component::ParentDir))
    {
        return Err(InfraError::PermissionDenied {
            action: "file_access",
            reason: "The path contains a parent directory traversal segment (..); access refused"
                .to_owned(),
        });
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let mut comps = path.components();
        if let Some(Component::Prefix(prefix)) = comps.next() {
            match prefix.kind() {
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) => {
                    if !matches!(comps.next(), Some(Component::RootDir)) {
                        return Err(InfraError::PermissionDenied {
                            action: "file_access",
                            reason: "Drive-relative paths without a root directory are not allowed"
                                .to_owned(),
                        });
                    }
                }
                Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _) => {
                    return Err(InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "Access to UNC network share paths is not allowed (prevents SMB/NTLM credential leaks)".to_owned(),
                    });
                }
                Prefix::DeviceNS(_) | Prefix::Verbatim(_) => {
                    return Err(InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "Access to the Windows device namespace or non-disk Verbatim paths is not allowed".to_owned(),
                    });
                }
            }
        } else if raw.starts_with(r"\\") || raw.starts_with("//") {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "Access to UNC network share or device namespace paths is not allowed"
                    .to_owned(),
            });
        }
        for comp in path.components() {
            if let Component::Normal(seg) = comp
                && seg.to_string_lossy().contains(':')
            {
                return Err(InfraError::PermissionDenied {
                    action: "file_access",
                    reason:
                        "Access to paths containing NTFS alternate data streams (:) is not allowed"
                            .to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// 解析目标路径的真实规范路径：
/// - 读与列目录要求目标存在并直接 `fs::canonicalize`（自动解析全部符号链接/联接点）；
/// - 写入时若目标已存在直接 `fs::canonicalize`（拦截覆盖符号链接指向敏感目录），否则向上定位最近已存在
///   祖先目录做 `fs::canonicalize` 并仅拼接普通文件名尾段。
pub(super) fn resolve_canonical_target(
    raw_path: &Path,
    operation: FileAccessOperation,
) -> Result<PathBuf, InfraError> {
    match operation {
        FileAccessOperation::ListDir | FileAccessOperation::ReadDownload => {
            fs::canonicalize(raw_path).map_err(|err| InfraError::PermissionDenied {
                action: "file_access",
                reason: format!("Cannot resolve the target path (it does not exist or there is no access permission): {err}"),
            })
        }
        FileAccessOperation::WriteUpload => {
            if raw_path.symlink_metadata().is_ok() {
                return fs::canonicalize(raw_path).map_err(|err| InfraError::PermissionDenied {
                    action: "file_access",
                    reason: format!("Cannot resolve the existing write target (it may be a dangling symbolic link): {err}"),
                });
            }
            let mut tail = Vec::new();
            let mut cursor = raw_path;
            while !cursor.exists() {
                let name = cursor
                    .file_name()
                    .ok_or_else(|| InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "The write target has no valid existing parent directory".to_owned(),
                    })?;
                tail.push(name.to_os_string());
                cursor = cursor
                    .parent()
                    .ok_or_else(|| InfraError::PermissionDenied {
                        action: "file_access",
                        reason: "The write target path has no valid ancestor directory".to_owned(),
                    })?;
            }
            let mut resolved =
                fs::canonicalize(cursor).map_err(|err| InfraError::PermissionDenied {
                    action: "file_access",
                    reason: format!("Cannot normalize the write parent directory: {err}"),
                })?;
            for segment in tail.into_iter().rev() {
                resolved.push(segment);
            }
            Ok(resolved)
        }
    }
}

/// 将根目录清单统一规范化（存在则 `canonicalize`，不存在也保留文本规范键以便预先拉黑尚未创建的目录）。
pub(super) fn normalize_root_list(roots: &[PathBuf]) -> Vec<String> {
    let mut keys = Vec::new();
    for root in roots {
        if root.as_os_str().is_empty() {
            continue;
        }
        let raw_key = canonical_compare_key(root);
        if !raw_key.is_empty() && !keys.contains(&raw_key) {
            keys.push(raw_key);
        }
        if let Ok(canon) = fs::canonicalize(root) {
            let canon_key = canonical_compare_key(&canon);
            if !canon_key.is_empty() && !keys.contains(&canon_key) {
                keys.push(canon_key);
            }
        }
    }
    keys
}

/// 将路径转为跨平台一致的比较键：剥离 Windows `\\?\` 扩展前缀、统一正斜杠、去除尾斜杠，
/// 并在默认大小写不敏感平台（Windows 与 macOS APFS）统一转小写，防大写变体绕过黑名单。
pub fn canonical_compare_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!("//{rest}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or_else(|| raw.into_owned());
    let unified = stripped.replace('\\', "/");
    let trimmed = if unified.len() > 1 {
        unified.trim_end_matches('/').to_owned()
    } else {
        unified
    };
    #[cfg(any(windows, target_os = "macos"))]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        trimmed
    }
}

/// 识别盘符根及系统根，供服务态允许根校验和根枚举共同拒绝错误配置的盘符入口。
pub fn is_filesystem_root(path: &Path) -> bool {
    use std::path::Prefix;

    let mut components = path.components();
    match components.next() {
        Some(Component::RootDir) => {}
        Some(Component::Prefix(prefix)) => {
            if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
                return false;
            }
            if !matches!(components.next(), Some(Component::RootDir)) {
                return false;
            }
        }
        _ => return false,
    }
    components.next().is_none()
}

/// 剥离 Windows `\\?\` 扩展前缀并还原 UNC 展示形式，保证 UI 回传路径可直接用于后续请求。
pub fn normalize_display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned()
    }
}

/// 解析一个根目录候选；身份错误必须向上传播，普通未授权或不存在候选则返回 `None`。
///
/// 该辅助只返回 canonical 路径；受限态的标签、去重和元数据由下方共享收集逻辑处理，非受限态仍由前端组装协议条目。
pub fn resolve_authorized_root_directory(
    guard: Option<&HostFileAccessGuard>,
    candidate: &Path,
    restricted: bool,
) -> Result<Option<PathBuf>, InfraError> {
    let canonical = if let Some(guard) = guard {
        match guard.authorize(candidate, FileAccessOperation::ListDir) {
            Ok(path) => path,
            Err(err) if HostFileAccessGuard::is_identity_mismatch_error(&err) => {
                return Err(err);
            }
            Err(_) => return Ok(None),
        }
    } else {
        match fs::canonicalize(candidate) {
            Ok(path) => path,
            Err(_) => return Ok(None),
        }
    };
    if !canonical.is_dir() || (restricted && is_filesystem_root(&canonical)) {
        return Ok(None);
    }
    Ok(Some(canonical))
}

/// 受限态根目录的中立描述；协议 crate 不依赖基础设施，因此由各前端再转换成线缆条目。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorizedRootDirectory {
    /// 面向用户的目录标签。
    pub label: String,
    /// 剥离 Windows 扩展前缀后的回传路径。
    pub display_path: String,
    /// 在本次授权紧后采集的目录修改时间，避免收集后再次产生身份竞态窗口。
    pub modified_unix_secs: i64,
}

/// 采集受限态根目录：先做根枚举许可校验，再消费构造期快照和允许根，身份错误整次返回。
pub fn collect_restricted_root_directories(
    guard: &HostFileAccessGuard,
) -> Result<Vec<AuthorizedRootDirectory>, InfraError> {
    guard.check_list_roots_permitted()?;
    if guard.allowed_roots().is_none() {
        return Err(InfraError::PermissionDenied {
            action: "file_access",
            reason: "No restricted root directory is configured for this session; root enumeration refused".to_owned(),
        });
    }
    let mut directories = Vec::new();
    let mut seen = HashSet::new();

    // 快照 Profile 可能是 8.3 短路径或符号链接别名，必须先经 Guard 授权与 canonicalize 再生成比较键。
    #[cfg(feature = "desktop")]
    let profile_key = match guard
        .system_user_dirs()
        .and_then(|dirs| dirs.profile.as_deref())
    {
        Some(profile) => resolve_authorized_root_directory(Some(guard), profile, true)?
            .map(|canonical| canonical_compare_key(&canonical)),
        None => None,
    };
    #[cfg(not(feature = "desktop"))]
    let profile_key: Option<String> = None;

    #[cfg(feature = "desktop")]
    if let Some(user_dirs) = guard.system_user_dirs() {
        let candidates = [
            ("Desktop", user_dirs.desktop.as_deref()),
            ("Documents", user_dirs.documents.as_deref()),
            ("Downloads", user_dirs.downloads.as_deref()),
            ("Pictures", user_dirs.pictures.as_deref()),
            ("Videos", user_dirs.videos.as_deref()),
            ("Music", user_dirs.music.as_deref()),
        ];
        for (label, candidate) in candidates
            .into_iter()
            .filter_map(|(label, candidate)| candidate.map(|path| (label, path)))
        {
            push_restricted_root_directory(
                guard,
                candidate,
                Some(label),
                None,
                &mut directories,
                &mut seen,
            )?;
        }
    }

    for root in guard.allowed_roots().unwrap_or(&[]) {
        push_restricted_root_directory(
            guard,
            root,
            None,
            profile_key.as_deref(),
            &mut directories,
            &mut seen,
        )?;
    }
    Ok(directories)
}

/// 将单个受限候选授权、去重并转成中立目录描述；身份错误不得被过滤成普通缺失。
fn push_restricted_root_directory(
    guard: &HostFileAccessGuard,
    candidate: &Path,
    fixed_label: Option<&str>,
    profile_key: Option<&str>,
    directories: &mut Vec<AuthorizedRootDirectory>,
    seen: &mut HashSet<String>,
) -> Result<(), InfraError> {
    let Some(canonical) = resolve_authorized_root_directory(Some(guard), candidate, true)? else {
        return Ok(());
    };
    if !seen.insert(canonical_compare_key(&canonical)) {
        return Ok(());
    }
    let label = fixed_label
        .map(str::to_owned)
        .unwrap_or_else(|| restricted_root_label(&canonical, profile_key));
    let display_path = normalize_display_path(&canonical);
    let modified_unix_secs = dir_modified_unix_secs(&canonical);
    directories.push(AuthorizedRootDirectory {
        label,
        display_path,
        modified_unix_secs,
    });
    Ok(())
}

/// 为已授权 canonical 允许根生成可读标签，优先匹配已规范化 Profile 键和公共目录。
fn restricted_root_label(root: &Path, profile_key: Option<&str>) -> String {
    if profile_key.is_some_and(|profile_key| canonical_compare_key(root) == profile_key) {
        return "Home".to_owned();
    }
    if root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("public"))
    {
        return "Public".to_owned();
    }
    root.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("Authorized folder")
        .to_owned()
}

/// 读取目录修改时间；元数据失败时返回 0，不把权限或短暂 I/O 错误伪装成身份错误。
pub fn dir_modified_unix_secs(path: &Path) -> i64 {
    fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

/// 按路径段边界判断 `candidate_key` 是否等于或位于 `root_key` 之下。
pub(super) fn is_key_within_root(candidate_key: &str, root_key: &str) -> bool {
    if root_key.is_empty() {
        return false;
    }
    if candidate_key == root_key {
        return true;
    }
    if root_key == "/" {
        return candidate_key.starts_with('/');
    }
    candidate_key
        .strip_prefix(root_key)
        .is_some_and(|rest| rest.starts_with('/'))
}
