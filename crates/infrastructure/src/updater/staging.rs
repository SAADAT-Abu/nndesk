//! 更新清单拉取、带进度与取消的归档流式下载、SHA-256 完整性校验与隔离目录安全解压。
//!
//! @author kongweiguang

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ed25519_dalek::VerifyingKey;
use reqwest::Client;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    error::InfraError,
    updater::{
        envelope::{MAX_ENVELOPE_BYTES, parse_and_verify_envelope},
        manifest::{UpdateArchiveFormat, VerifiedUpdateRelease, parse_and_validate_manifest},
    },
};

const MANIFEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MANIFEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// 解压并通过路径与符号链接安全校验后的便携式二进制载荷（兼容历史便携归档）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedUpdatePayload {
    pub version: String,
    pub release_tag: String,
    pub staging_dir: PathBuf,
    pub desktop_binary: PathBuf,
    pub host_binary: Option<PathBuf>,
}

/// 已通过 SHA-256 与格式/结构安全校验、等待应用安装的更新载荷。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreparedUpdatePayload {
    /// Windows 管理员 Inno Setup 安装程序（校验 PE 头部，无需解压）。
    WindowsInstaller {
        version: String,
        release_tag: String,
        staging_dir: PathBuf,
        installer_path: PathBuf,
    },
    /// macOS 已隔离解压并校验完毕的 `nnDesk.app` Bundle。
    MacosAppBundle {
        version: String,
        release_tag: String,
        staging_dir: PathBuf,
        app_bundle_path: PathBuf,
    },
    /// Linux 已校验 ELF 头部的单文件 `AppImage`。
    LinuxAppImage {
        version: String,
        release_tag: String,
        staging_dir: PathBuf,
        appimage_path: PathBuf,
    },
    /// 兼容历史便携压缩包解压出的双二进制载荷。
    PortableBinaries(ExtractedUpdatePayload),
}

impl PreparedUpdatePayload {
    /// 返回本次待安装更新的 SemVer 版本号。
    pub fn version(&self) -> &str {
        match self {
            Self::WindowsInstaller { version, .. }
            | Self::MacosAppBundle { version, .. }
            | Self::LinuxAppImage { version, .. } => version,
            Self::PortableBinaries(inner) => &inner.version,
        }
    }

    /// 返回本次待安装更新的 Git Release 标签。
    pub fn release_tag(&self) -> &str {
        match self {
            Self::WindowsInstaller { release_tag, .. }
            | Self::MacosAppBundle { release_tag, .. }
            | Self::LinuxAppImage { release_tag, .. } => release_tag,
            Self::PortableBinaries(inner) => &inner.release_tag,
        }
    }

    /// 返回本次更新隔离暂存根目录路径，便于取消或失败时统一清理。
    pub fn staging_dir(&self) -> &Path {
        match self {
            Self::WindowsInstaller { staging_dir, .. }
            | Self::MacosAppBundle { staging_dir, .. }
            | Self::LinuxAppImage { staging_dir, .. } => staging_dir,
            Self::PortableBinaries(inner) => &inner.staging_dir,
        }
    }
}

/// 构造更新器专用 HTTPS 客户端（统一注入 rustls-ring 与明确超时策略）。
pub fn build_updater_http_client(for_download: bool) -> Result<Client, InfraError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut builder = Client::builder()
        .user_agent(format!("nnDesk/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(if for_download {
            DOWNLOAD_CONNECT_TIMEOUT
        } else {
            MANIFEST_CONNECT_TIMEOUT
        });
    if for_download {
        builder = builder.read_timeout(DOWNLOAD_READ_TIMEOUT);
    } else {
        builder = builder.timeout(MANIFEST_REQUEST_TIMEOUT);
    }
    builder.build().map_err(|error| InfraError::Update {
        reason: format!("Failed to initialize the update HTTP client: {error}"),
    })
}

/// 从远端拉取签名清单、完成 Ed25519 严格验签，并校验 SemVer 与目标平台发布元数据。
pub async fn fetch_signed_manifest(
    client: &Client,
    manifest_url: &str,
    verifying_key: &VerifyingKey,
    current_version: &str,
    platform_key: &str,
    allowed_url_prefix: &str,
) -> Result<Option<VerifiedUpdateRelease>, InfraError> {
    let mut response =
        client
            .get(manifest_url)
            .send()
            .await
            .map_err(|error| InfraError::Update {
                reason: format!("Failed to fetch the update manifest: {error}"),
            })?;
    if !response.status().is_success() {
        return Err(InfraError::Update {
            reason: format!(
                "The update source returned an unexpected HTTP status: {}",
                response.status()
            ),
        });
    }

    let mut raw_bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| InfraError::Update {
        reason: format!("Failed to read the update manifest response stream: {error}"),
    })? {
        if raw_bytes.len().saturating_add(chunk.len()) > MAX_ENVELOPE_BYTES {
            return Err(InfraError::Update {
                reason: format!(
                    "The update manifest response exceeds the safe size limit ({MAX_ENVELOPE_BYTES} bytes)"
                ),
            });
        }
        raw_bytes.extend_from_slice(&chunk);
    }

    let verified = parse_and_verify_envelope(&raw_bytes, verifying_key)?;
    parse_and_validate_manifest(
        &verified.raw_payload,
        current_version,
        platform_key,
        allowed_url_prefix,
    )
}

/// 将目标发布归档流式下载到隔离暂存目录，实时上报字节进度，并在落盘阶段强制校验精确字节数与 SHA-256。
pub async fn download_and_verify_archive<F>(
    client: &Client,
    release: &VerifiedUpdateRelease,
    staging_root: &Path,
    cancel_flag: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<(PathBuf, PathBuf), InfraError>
where
    F: FnMut(u64, u64),
{
    if cancel_flag.load(Ordering::Acquire) {
        return Err(InfraError::Update {
            reason: "The update package download was cancelled".to_owned(),
        });
    }

    let staging_dir = staging_root.join(format!("{}-{}", release.version, Uuid::new_v4()));
    fs::create_dir_all(&staging_dir)
        .map_err(|error| InfraError::storage_io("create_update_staging_dir", error))?;

    let archive_name = release
        .archive_format
        .staged_filename(&release.release_tag, &release.platform_key);
    let archive_path = staging_dir.join(archive_name);

    let result = async {
        let mut response = client
            .get(&release.download_url)
            .send()
            .await
            .map_err(|error| InfraError::Update {
                reason: format!("Failed to download the update package: {error}"),
            })?;
        if !response.status().is_success() {
            return Err(InfraError::Update {
                reason: format!("The update package download returned an unexpected HTTP status: {}", response.status()),
            });
        }

        let mut file = fs::File::create(&archive_path)
            .map_err(|error| InfraError::storage_io("create_update_archive", error))?;
        let mut hasher = Sha256::new();
        let mut received: u64 = 0;

        on_progress(0, release.size_bytes);
        while let Some(chunk) = response.chunk().await.map_err(|error| InfraError::Update {
            reason: format!("Failed to read the update package download stream: {error}"),
        })? {
            if cancel_flag.load(Ordering::Acquire) {
                return Err(InfraError::Update {
                    reason: "The update package download was cancelled".to_owned(),
                });
            }
            received = received.saturating_add(chunk.len() as u64);
            if received > release.size_bytes {
                return Err(InfraError::Update {
                    reason: format!(
                        "The downloaded byte count ({received}) exceeds the size declared in the signed manifest ({}); aborted",
                        release.size_bytes
                    ),
                });
            }
            file.write_all(&chunk)
                .map_err(|error| InfraError::storage_io("write_update_archive", error))?;
            hasher.update(&chunk);
            on_progress(received, release.size_bytes);
        }

        file.sync_all()
            .map_err(|error| InfraError::storage_io("sync_update_archive", error))?;

        if received != release.size_bytes {
            return Err(InfraError::Update {
                reason: format!(
                    "The update package is incomplete: actual {received} bytes, expected {} bytes",
                    release.size_bytes
                ),
            });
        }

        let actual_sha256 = encode_hex_lower(&hasher.finalize());
        if actual_sha256 != release.sha256 {
            return Err(InfraError::Update {
                reason: format!(
                    "The update package SHA-256 check failed (actual {actual_sha256}, expected {})",
                    release.sha256
                ),
            });
        }
        Ok(())
    }
    .await;

    if let Err(error) = result {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(error);
    }

    Ok((staging_dir, archive_path))
}

/// 按发布产物格式完成最终结构安全校验或隔离解压，产出可直接交付安装器的 `PreparedUpdatePayload`。
pub fn prepare_update_payload(
    artifact_path: &Path,
    release: &VerifiedUpdateRelease,
    staging_dir: &Path,
) -> Result<PreparedUpdatePayload, InfraError> {
    match release.archive_format {
        UpdateArchiveFormat::WindowsSetupExe => {
            verify_file_magic(artifact_path, b"MZ", "Windows installer PE header")?;
            Ok(PreparedUpdatePayload::WindowsInstaller {
                version: release.version.clone(),
                release_tag: release.release_tag.clone(),
                staging_dir: staging_dir.to_path_buf(),
                installer_path: artifact_path.to_path_buf(),
            })
        }
        UpdateArchiveFormat::LinuxAppImage => {
            verify_file_magic(artifact_path, b"\x7fELF", "Linux AppImage ELF header")?;
            Ok(PreparedUpdatePayload::LinuxAppImage {
                version: release.version.clone(),
                release_tag: release.release_tag.clone(),
                staging_dir: staging_dir.to_path_buf(),
                appimage_path: artifact_path.to_path_buf(),
            })
        }
        UpdateArchiveFormat::MacosAppTarGz => {
            let app_bundle_path =
                extract_and_validate_macos_app_bundle(artifact_path, staging_dir)?;
            Ok(PreparedUpdatePayload::MacosAppBundle {
                version: release.version.clone(),
                release_tag: release.release_tag.clone(),
                staging_dir: staging_dir.to_path_buf(),
                app_bundle_path,
            })
        }
        UpdateArchiveFormat::TarGz => {
            let extracted = extract_and_validate_binaries(artifact_path, release, staging_dir)?;
            Ok(PreparedUpdatePayload::PortableBinaries(extracted))
        }
    }
}

/// 读取文件起始字节校验魔数（如 Windows PE `MZ` 或 Linux ELF `\x7fELF`），拦截异常产物文件。
fn verify_file_magic(path: &Path, expected_prefix: &[u8], label: &str) -> Result<(), InfraError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| InfraError::storage_io("stat_staged_artifact", error))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(InfraError::Update {
            reason: format!(
                "The update package artifact is not a regular file: {}",
                path.display()
            ),
        });
    }
    let mut file = fs::File::open(path)
        .map_err(|error| InfraError::storage_io("open_staged_artifact", error))?;
    let mut header = vec![0u8; expected_prefix.len()];
    file.read_exact(&mut header)
        .map_err(|_| InfraError::Update {
            reason: format!("The update package content is too short and lacks a valid {label}"),
        })?;
    if header.as_slice() != expected_prefix {
        return Err(InfraError::Update {
            reason: format!(
                "The update package file header does not match the expected {label}; installation refused"
            ),
        });
    }
    Ok(())
}

/// 将已校验的 macOS `.app.tar.gz` 隔离解压，禁止任何符号链接并核验 `nnDesk.app` 必需入口文件。
fn extract_and_validate_macos_app_bundle(
    archive_path: &Path,
    staging_dir: &Path,
) -> Result<PathBuf, InfraError> {
    let extract_dir = staging_dir.join("extracted");
    if extract_dir.exists() {
        fs::remove_dir_all(&extract_dir)
            .map_err(|error| InfraError::storage_io("clean_macos_extract_dir", error))?;
    }
    fs::create_dir_all(&extract_dir)
        .map_err(|error| InfraError::storage_io("create_macos_extract_dir", error))?;

    run_archive_extract(
        archive_path,
        UpdateArchiveFormat::MacosAppTarGz,
        &extract_dir,
    )?;
    reject_symlinks_recursive(&extract_dir)?;

    let mut top_apps = Vec::new();
    for entry in fs::read_dir(&extract_dir)
        .map_err(|error| InfraError::storage_io("read_macos_extract_dir", error))?
    {
        let entry =
            entry.map_err(|error| InfraError::storage_io("iter_macos_extract_dir", error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| InfraError::storage_io("stat_macos_top_entry", error))?;
        if meta.is_dir()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("nnDesk.app"))
        {
            top_apps.push(path);
        }
    }

    if top_apps.len() != 1 {
        return Err(InfraError::Update {
            reason: format!(
                "The macOS update package should contain exactly one top-level nnDesk.app directory, found {}",
                top_apps.len()
            ),
        });
    }
    let bundle = top_apps.remove(0);
    let plist = bundle.join("Contents/Info.plist");
    let main_bin = bundle.join("Contents/MacOS/nnDesk");
    if !plist.is_file() || !main_bin.is_file() {
        return Err(InfraError::Update {
            reason: "The nnDesk.app in the macOS update package is missing Contents/Info.plist or Contents/MacOS/nnDesk"
                .to_owned(),
        });
    }
    Ok(bundle)
}

/// 递归扫描目录树，发现任何符号链接立即拒绝以防路径穿越与越权覆盖。
fn reject_symlinks_recursive(dir: &Path) -> Result<(), InfraError> {
    for entry in
        fs::read_dir(dir).map_err(|error| InfraError::storage_io("read_extracted_dir", error))?
    {
        let entry = entry.map_err(|error| InfraError::storage_io("iter_extracted_dir", error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| InfraError::storage_io("stat_extracted_entry", error))?;
        if meta.file_type().is_symlink() {
            return Err(InfraError::Update {
                reason: format!(
                    "The update package contains a disallowed symbolic link: {}",
                    path.display()
                ),
            });
        }
        if meta.is_dir() {
            reject_symlinks_recursive(&path)?;
        }
    }
    Ok(())
}

/// 将已通过 SHA-256 校验的 Unix 便携发布归档（`.tar.gz`）解压到全新子目录，严禁符号链接并精确定位目标二进制。
///
/// 约束：Windows 已彻底废弃便携包更新路径，传入 `windows-*` 平台键直接拒绝。
pub fn extract_and_validate_binaries(
    archive_path: &Path,
    release: &VerifiedUpdateRelease,
    staging_dir: &Path,
) -> Result<ExtractedUpdatePayload, InfraError> {
    if release.platform_key.starts_with("windows-") {
        return Err(InfraError::Update {
            reason: "Windows now uses the administrator installer only; portable archive updates are not supported".to_owned(),
        });
    }

    let extract_dir = staging_dir.join("extracted");
    if extract_dir.exists() {
        fs::remove_dir_all(&extract_dir)
            .map_err(|error| InfraError::storage_io("clean_extract_dir", error))?;
    }
    fs::create_dir_all(&extract_dir)
        .map_err(|error| InfraError::storage_io("create_extract_dir", error))?;

    run_archive_extract(archive_path, release.archive_format, &extract_dir)?;

    let (desktop_name, host_name) = ("nndesk-desktop", "nndesk-host");

    let mut desktop_binary = None;
    let mut host_binary = None;
    scan_extracted_tree(
        &extract_dir,
        desktop_name,
        host_name,
        &mut desktop_binary,
        &mut host_binary,
    )?;

    let desktop_binary = desktop_binary.ok_or_else(|| InfraError::Update {
        reason: format!(
            "The main program executable was not found in the update package: {desktop_name}"
        ),
    })?;

    Ok(ExtractedUpdatePayload {
        version: release.version.clone(),
        release_tag: release.release_tag.clone(),
        staging_dir: staging_dir.to_path_buf(),
        desktop_binary,
        host_binary,
    })
}

/// 调用 `tar -xzf` 解压已校验的 Unix `.tar.gz` / macOS `.app.tar.gz` 更新包。
fn run_archive_extract(
    archive_path: &Path,
    format: UpdateArchiveFormat,
    extract_dir: &Path,
) -> Result<(), InfraError> {
    let output = match format {
        UpdateArchiveFormat::TarGz | UpdateArchiveFormat::MacosAppTarGz => Command::new("tar")
            .arg("-xzf")
            .arg(archive_path)
            .arg("-C")
            .arg(extract_dir)
            .output(),
        UpdateArchiveFormat::WindowsSetupExe | UpdateArchiveFormat::LinuxAppImage => {
            return Err(InfraError::Update {
                reason: "The single-file installer format needs no archive extraction".to_owned(),
            });
        }
    }
    .map_err(|error| InfraError::Update {
        reason: format!("Failed to start the archive extraction tool: {error}"),
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(InfraError::Update {
            reason: format!(
                "Extracting the update package failed (exit code {:?}): {stderr}",
                output.status.code()
            ),
        });
    }
    Ok(())
}

/// 递归扫描解压目录：发现任何符号链接立即拒绝，并定位普通常规主程序与可选 host 二进制。
fn scan_extracted_tree(
    dir: &Path,
    desktop_name: &str,
    host_name: &str,
    desktop_binary: &mut Option<PathBuf>,
    host_binary: &mut Option<PathBuf>,
) -> Result<(), InfraError> {
    let entries = fs::read_dir(dir)
        .map_err(|error| InfraError::storage_io("read_extracted_update_dir", error))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| InfraError::storage_io("iter_extracted_update_dir", error))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| InfraError::storage_io("stat_extracted_entry", error))?;
        if meta.file_type().is_symlink() {
            return Err(InfraError::Update {
                reason: format!(
                    "The update package contains a disallowed symbolic link: {}",
                    path.display()
                ),
            });
        }
        if meta.is_dir() {
            scan_extracted_tree(&path, desktop_name, host_name, desktop_binary, host_binary)?;
        } else if meta.is_file() {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.eq_ignore_ascii_case(desktop_name) && desktop_binary.is_none() {
                *desktop_binary = Some(path);
            } else if name.eq_ignore_ascii_case(host_name) && host_binary.is_none() {
                *host_binary = Some(path);
            }
        }
    }
    Ok(())
}

/// 将 32 字节 SHA-256 摘要格式化为 64 位小写十六进制字符串。
fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}
