//! 已验签更新清单（`UpdateManifestV1`）解析、SemVer 版本策略、平台匹配与官方下载源校验。
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::error::InfraError;

/// 官方最新签名清单地址（GitHub Releases `latest` 通道）。
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/kongweiguang/nndesk/releases/latest/download/nndesk-update-manifest.json";
/// 官方发布归档允许的下载 URL 前缀（严格防重定向到非官方域或任意路径）。
pub const ALLOWED_DOWNLOAD_URL_PREFIX: &str =
    "https://github.com/kongweiguang/nndesk/releases/download/";
/// 官方 GitHub Releases 手动下载兜底页。
pub const OFFICIAL_RELEASES_PAGE_URL: &str = "https://github.com/kongweiguang/nndesk/releases";
/// 单个发布归档最大允许字节数（512 MiB）。
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// 受支持的发布包产物格式（Windows 仅允许管理员安装程序 `windows-setup-exe`，保留 macOS/Linux 原有格式）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateArchiveFormat {
    WindowsSetupExe,
    MacosAppTarGz,
    LinuxAppImage,
    TarGz,
}

impl UpdateArchiveFormat {
    /// 解析清单中的产物格式字符串并强制校验其与目标平台键一致，拒绝跨平台混配及已废弃的 Windows 便携 `.zip`。
    fn parse_for_platform(raw: &str, platform_key: &str) -> Result<Self, InfraError> {
        let parsed = match raw {
            "windows-setup-exe" => Self::WindowsSetupExe,
            "macos-app-tar-gz" => Self::MacosAppTarGz,
            "linux-app-image" => Self::LinuxAppImage,
            "tar.gz" => Self::TarGz,
            other => {
                return Err(InfraError::Update {
                    reason: format!("Unsupported update package format: {other}"),
                });
            }
        };
        let allowed = if platform_key.starts_with("windows-") {
            matches!(parsed, Self::WindowsSetupExe)
        } else if platform_key.starts_with("macos-") {
            matches!(parsed, Self::MacosAppTarGz | Self::TarGz)
        } else if platform_key.starts_with("linux-") {
            matches!(parsed, Self::LinuxAppImage | Self::TarGz)
        } else {
            false
        };
        if !allowed {
            return Err(InfraError::Update {
                reason: format!(
                    "The update package format for platform {platform_key} does not match: {raw}"
                ),
            });
        }
        Ok(parsed)
    }

    /// 返回对应的文件后缀（不含前导点），供暂存文件名构造与日志展示使用。
    pub fn file_extension(self) -> &'static str {
        match self {
            Self::WindowsSetupExe => "exe",
            Self::MacosAppTarGz => "app.tar.gz",
            Self::LinuxAppImage => "AppImage",
            Self::TarGz => "tar.gz",
        }
    }

    /// 构造受控的本地暂存文件名，避免直接使用远端 URL 尾部路径引入目录穿越风险。
    pub fn staged_filename(self, release_tag: &str, platform_key: &str) -> String {
        match self {
            Self::WindowsSetupExe => format!("nnDesk-{release_tag}-{platform_key}-setup.exe"),
            Self::MacosAppTarGz => format!("nnDesk-{release_tag}-{platform_key}.app.tar.gz"),
            Self::LinuxAppImage => format!("nnDesk-{release_tag}-{platform_key}.AppImage"),
            Self::TarGz => format!("nnDesk-{release_tag}-{platform_key}.tar.gz"),
        }
    }
}

/// 清单内单个目标平台的归档元数据。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePlatformAsset {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub archive_format: String,
}

/// 经 Ed25519 签名的 `nndesk` 更新清单（v1）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateManifestV1 {
    pub schema_version: u8,
    pub app: String,
    pub version: String,
    pub release_tag: String,
    pub published_at: String,
    pub notes: String,
    #[serde(default)]
    pub paused: bool,
    pub platforms: BTreeMap<String, UpdatePlatformAsset>,
}

/// 已通过签名、版本策略、平台与 URL 校验的可下载更新发布候选。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedUpdateRelease {
    pub version: String,
    pub release_tag: String,
    pub published_at: String,
    pub notes: String,
    pub platform_key: String,
    pub download_url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub archive_format: UpdateArchiveFormat,
}

/// 返回当前编译目标对应的发布平台键；未列入四平台矩阵时返回 `None`。
pub const fn current_platform_key() -> Option<&'static str> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some("windows-x86_64")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some("macos-aarch64")
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Some("macos-x86_64")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some("linux-x86_64")
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    {
        None
    }
}

/// 解析已通过 Ed25519 验签的原始载荷字节，按 SemVer、暂停开关、平台匹配与下载源白名单决定是否可更新。
///
/// 返回 `Ok(None)` 表示当前已是最新版本或服务端已暂停该版本推送；格式异常或安全校验不通过返回 `Err`。
pub fn parse_and_validate_manifest(
    payload_bytes: &[u8],
    current_version: &str,
    platform_key: &str,
    allowed_url_prefix: &str,
) -> Result<Option<VerifiedUpdateRelease>, InfraError> {
    let manifest: UpdateManifestV1 =
        serde_json::from_slice(payload_bytes).map_err(|error| InfraError::Update {
            reason: format!("Invalid update manifest JSON structure: {error}"),
        })?;
    if manifest.schema_version != 1 {
        return Err(InfraError::Update {
            reason: format!(
                "Unsupported update manifest version: v{}",
                manifest.schema_version
            ),
        });
    }
    if manifest.app != "nndesk" {
        return Err(InfraError::Update {
            reason: format!(
                "The update manifest app identifier does not match: {}",
                manifest.app
            ),
        });
    }

    let current = Version::parse(current_version.trim()).map_err(|error| InfraError::Update {
        reason: format!("Invalid current version number format ({current_version}): {error}"),
    })?;
    let remote = Version::parse(manifest.version.trim()).map_err(|error| InfraError::Update {
        reason: format!(
            "Invalid remote version number format ({}): {error}",
            manifest.version
        ),
    })?;
    let expected_tag = format!("v{}", manifest.version.trim());
    if manifest.release_tag != expected_tag {
        return Err(InfraError::Update {
            reason: format!(
                "The update manifest release_tag ({}) does not match the version number ({})",
                manifest.release_tag, manifest.version
            ),
        });
    }

    if manifest.paused || remote <= current {
        return Ok(None);
    }

    let asset = manifest
        .platforms
        .get(platform_key)
        .ok_or_else(|| InfraError::Update {
            reason: format!("The release manifest has no build artifact for the current platform ({platform_key})"),
        })?;

    let archive_format =
        UpdateArchiveFormat::parse_for_platform(&asset.archive_format, platform_key)?;
    validate_asset_url(&asset.url, &manifest.release_tag, allowed_url_prefix)?;
    validate_sha256_hex(&asset.sha256)?;
    if asset.size == 0 || asset.size > MAX_ARCHIVE_BYTES {
        return Err(InfraError::Update {
            reason: format!(
                "The update package size is out of the allowed range ({} bytes, limit {MAX_ARCHIVE_BYTES} bytes)",
                asset.size
            ),
        });
    }

    Ok(Some(VerifiedUpdateRelease {
        version: manifest.version,
        release_tag: manifest.release_tag,
        published_at: manifest.published_at,
        notes: manifest.notes,
        platform_key: platform_key.to_owned(),
        download_url: asset.url.clone(),
        sha256: asset.sha256.to_ascii_lowercase(),
        size_bytes: asset.size,
        archive_format,
    }))
}

/// 严格校验归档下载地址必须位于允许前缀与目标 `release_tag` 之下，拒绝查询参数、片段与路径穿越。
fn validate_asset_url(
    url: &str,
    release_tag: &str,
    allowed_url_prefix: &str,
) -> Result<(), InfraError> {
    let normalized_prefix = format!(
        "{}/{}/",
        allowed_url_prefix.trim_end_matches('/'),
        release_tag
    );
    if !url.starts_with(&normalized_prefix) {
        return Err(InfraError::Update {
            reason: format!(
                "The update package download URL is not under a trusted release path: {url}"
            ),
        });
    }
    let tail = &url[normalized_prefix.len()..];
    if tail.is_empty()
        || tail.contains('/')
        || tail.contains('\\')
        || tail.contains("..")
        || tail.contains('?')
        || tail.contains('#')
    {
        return Err(InfraError::Update {
            reason: format!("The update package file name contains illegal path characters: {url}"),
        });
    }
    Ok(())
}

/// 校验 SHA-256 摘要必须为 64 位十六进制字符串。
fn validate_sha256_hex(hex: &str) -> Result<(), InfraError> {
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(InfraError::Update {
            reason: format!("Invalid update package SHA-256 digest format: {hex}"),
        });
    }
    Ok(())
}
