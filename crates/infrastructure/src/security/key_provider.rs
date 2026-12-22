//! 主密钥提供者抽象及多后端实现：系统密钥环优先（`desktop` 特性）、口令派生加密文件、本地受限文件与测试内存后端。
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub use crate::security::passphrase_key::PassphraseKeyFileProvider;
use crate::{
    error::InfraError,
    storage::atomic::{atomic_write_secret_file, ensure_regular_or_missing},
};

/// 主密钥固定字节长度（256 bit）。
pub(crate) const MASTER_KEY_BYTES: usize = 32;

/// 本地主密钥文件当前 schema 版本号。
pub(crate) const VAULT_KEY_SCHEMA_VERSION: u32 = 1;

const VAULT_ALGORITHM: &str = "xchacha20poly1305";
#[cfg(feature = "desktop")]
const KEYRING_SERVICE_NAME: &str = "com.nndesk.secret-vault";
#[cfg(feature = "desktop")]
const KEYRING_ACCOUNT_NAME: &str = "master-key-v1";
const MAX_KEY_FILE_BYTES: u64 = 128 * 1024;

/// 主密钥存储后端抽象：支持系统密钥环优先、移动端硬件 Keystore 封装、口令派生加密文件、本地受限文件及测试内存隔离实现。
pub trait MasterKeyProvider: Send + Sync {
    /// 读取已持久化的 32 字节主密钥；尚未初始化时返回 `Ok(None)`。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError>;

    /// 持久化 32 字节主密钥。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError>;

    /// 删除已持久化的主密钥；不存在时按幂等成功处理。
    fn delete_master_key(&self) -> Result<(), InfraError>;

    /// 返回当前后端标识名，仅用于脱敏诊断日志。
    fn provider_name(&self) -> &'static str;
}

/// 基于 `keyring 4.2.0` 的桌面操作系统密钥环主密钥后端（Windows Credential Manager / macOS Keychain / Linux Secret Service）。
#[cfg(feature = "desktop")]
#[derive(Clone, Debug)]
pub struct SystemKeyringMasterKeyProvider {
    service: String,
    account: String,
}

#[cfg(feature = "desktop")]
impl SystemKeyringMasterKeyProvider {
    /// 使用 NNDesk 默认服务名与账号标识创建系统密钥环后端。
    pub fn default_nndesk() -> Self {
        Self::new(KEYRING_SERVICE_NAME, KEYRING_ACCOUNT_NAME)
    }

    /// 使用自定义服务名与账号标识创建系统密钥环后端（便于多实例或独立隔离测试）。
    pub fn new(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            account: account.into(),
        }
    }

    /// 构造底层的 `keyring::Entry` 实例。
    fn entry(&self) -> Result<keyring::Entry, InfraError> {
        keyring::Entry::new(&self.service, &self.account).map_err(|err| InfraError::Keyring {
            reason: err.to_string(),
        })
    }
}

#[cfg(feature = "desktop")]
impl MasterKeyProvider for SystemKeyringMasterKeyProvider {
    /// 从系统密钥环读取 32 字节主密钥并立即装入 `Zeroizing` 容器。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError> {
        let entry = self.entry()?;
        match entry.get_secret() {
            Ok(raw) => {
                let raw = Zeroizing::new(raw);
                Ok(Some(bytes_to_master_key(&raw)?))
            }
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(InfraError::Keyring {
                reason: err.to_string(),
            }),
        }
    }

    /// 将 32 字节主密钥写入系统密钥环。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError> {
        let entry = self.entry()?;
        entry.set_secret(key).map_err(|err| InfraError::Keyring {
            reason: err.to_string(),
        })
    }

    /// 从系统密钥环删除主密钥；条目不存在时幂等返回成功。
    fn delete_master_key(&self) -> Result<(), InfraError> {
        let entry = self.entry()?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(InfraError::Keyring {
                reason: err.to_string(),
            }),
        }
    }

    /// 返回操作系统密钥环后端的脱敏标识名。
    fn provider_name(&self) -> &'static str {
        "os-keyring"
    }
}

/// 本地文件主密钥后端（用于无桌面密钥环的纯服务环境或应用沙箱降级）；文件在 Unix/Android 上以 `0o600` 原子写入。
#[derive(Clone, Debug)]
pub struct LocalSealedKeyFileProvider {
    key_path: PathBuf,
}

impl LocalSealedKeyFileProvider {
    /// 绑定指定路径的本地主密钥文件（典型为 `<root>/vault.key`）。
    pub fn new(key_path: impl Into<PathBuf>) -> Self {
        Self {
            key_path: key_path.into(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalKeyFileDto {
    schema_version: u32,
    algorithm: String,
    created_at: String,
    master_key_b64: String,
}

impl MasterKeyProvider for LocalSealedKeyFileProvider {
    /// 读取并验证本地 `vault.key`，将解码后的 32 字节密钥立即放入 `Zeroizing`。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError> {
        let Some(raw) = read_bounded_key_file(&self.key_path)? else {
            return Ok(None);
        };
        let dto: LocalKeyFileDto = toml::from_str(&raw).map_err(|_| InfraError::VaultCorrupt {
            reason: "Invalid TOML structure in the local master key file".to_owned(),
        })?;
        if dto.schema_version != VAULT_KEY_SCHEMA_VERSION || dto.algorithm != VAULT_ALGORITHM {
            return Err(InfraError::VaultCorrupt {
                reason: format!(
                    "Unsupported local master key file version or algorithm (v{}, {})",
                    dto.schema_version, dto.algorithm
                ),
            });
        }
        let decoded = Zeroizing::new(BASE64.decode(&dto.master_key_b64).map_err(|_| {
            InfraError::VaultCorrupt {
                reason: "The local master key Base64 encoding is corrupted".to_owned(),
            }
        })?);
        Ok(Some(bytes_to_master_key(&decoded)?))
    }

    /// 以原子替换与所有者私有权限保存本地主密钥文件。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError> {
        let dto = LocalKeyFileDto {
            schema_version: VAULT_KEY_SCHEMA_VERSION,
            algorithm: VAULT_ALGORITHM.to_owned(),
            created_at: Utc::now().to_rfc3339(),
            master_key_b64: BASE64.encode(key),
        };
        let encoded =
            Zeroizing::new(
                toml::to_string_pretty(&dto).map_err(|err| InfraError::Crypto {
                    reason: format!("Failed to serialize the local master key file: {err}"),
                })?,
            );
        atomic_write_secret_file(&self.key_path, encoded.as_bytes())
    }

    /// 删除本地主密钥文件；不存在时幂等成功。
    fn delete_master_key(&self) -> Result<(), InfraError> {
        match fs::remove_file(&self.key_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(InfraError::storage_io(
                "Deleting the local master key file",
                err,
            )),
        }
    }

    /// 返回本地受限主密钥文件后端的脱敏标识名。
    fn provider_name(&self) -> &'static str {
        "local-key-file"
    }
}

/// 混合主密钥提供者：优先使用主密钥后端（如系统密钥环或硬件 Keystore），不可用时安全降级至备用后端。
pub struct HybridMasterKeyProvider {
    primary: Arc<dyn MasterKeyProvider>,
    fallback: Arc<dyn MasterKeyProvider>,
}

impl HybridMasterKeyProvider {
    /// 组合主后端与降级后端（如本地加密或受限密钥文件）。
    pub fn new(primary: Arc<dyn MasterKeyProvider>, fallback: Arc<dyn MasterKeyProvider>) -> Self {
        Self { primary, fallback }
    }
}

impl MasterKeyProvider for HybridMasterKeyProvider {
    /// 优先从主后端读取主密钥；若主后端不可用或未命中则回退检查降级后端。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError> {
        match self.primary.load_master_key() {
            Ok(Some(key)) => Ok(Some(key)),
            Ok(None) => self.fallback.load_master_key(),
            Err(err) => {
                tracing::warn!(
                    primary = self.primary.provider_name(),
                    fallback = self.fallback.provider_name(),
                    error = %err,
                    "主密钥主后端读取不可用，降级检查本地主密钥后端"
                );
                self.fallback.load_master_key()
            }
        }
    }

    /// 优先写入主后端；仅当主后端不可用时降级写入备用后端。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError> {
        match self.primary.store_master_key(key) {
            Ok(()) => Ok(()),
            Err(err) => {
                tracing::warn!(
                    primary = self.primary.provider_name(),
                    fallback = self.fallback.provider_name(),
                    error = %err,
                    "主密钥主后端写入不可用，降级写入本地主密钥后端"
                );
                self.fallback.store_master_key(key)
            }
        }
    }

    /// 清理两个后端中残留的主密钥；若主后端仍残留密钥却删除失败，显式向上报错。
    fn delete_master_key(&self) -> Result<(), InfraError> {
        let primary_res = self.primary.delete_master_key();
        self.fallback.delete_master_key()?;
        if let Err(primary_err) = primary_res {
            if matches!(self.primary.load_master_key(), Ok(Some(_))) {
                return Err(primary_err);
            }
            tracing::warn!(
                primary = self.primary.provider_name(),
                error = %primary_err,
                "主密钥主后端删除跳过（后端不可用或无残留条目）"
            );
        }
        Ok(())
    }

    /// 返回混合主密钥后端的脱敏标识名。
    fn provider_name(&self) -> &'static str {
        "hybrid-keyring-with-file-fallback"
    }
}

/// 纯内存主密钥提供者，供隔离测试与无盘运行使用，绝不触碰操作系统凭据管理器。
#[derive(Default)]
pub struct MemoryMasterKeyProvider {
    key: Mutex<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>>,
}

impl MemoryMasterKeyProvider {
    /// 创建空白内存主密钥提供者。
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用预置 32 字节主密钥初始化（用于测试密钥不匹配与重开解密场景）。
    pub fn with_key(key: [u8; MASTER_KEY_BYTES]) -> Self {
        Self {
            key: Mutex::new(Some(Zeroizing::new(key))),
        }
    }
}

impl MasterKeyProvider for MemoryMasterKeyProvider {
    /// 从内存锁读取预置或已写入的 32 字节主密钥副本。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError> {
        let guard = self.key.lock().map_err(|_| InfraError::Crypto {
            reason: "The in-memory master key lock is poisoned".to_owned(),
        })?;
        Ok(guard.as_ref().map(|item| Zeroizing::new(**item)))
    }

    /// 将 32 字节主密钥写入内存受保护槽位。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError> {
        let mut guard = self.key.lock().map_err(|_| InfraError::Crypto {
            reason: "The in-memory master key lock is poisoned".to_owned(),
        })?;
        *guard = Some(Zeroizing::new(*key));
        Ok(())
    }

    /// 清除内存中的主密钥并触发自动零化。
    fn delete_master_key(&self) -> Result<(), InfraError> {
        let mut guard = self.key.lock().map_err(|_| InfraError::Crypto {
            reason: "The in-memory master key lock is poisoned".to_owned(),
        })?;
        *guard = None;
        Ok(())
    }

    /// 返回纯内存主密钥后端标识名。
    fn provider_name(&self) -> &'static str {
        "memory"
    }
}

/// 读取并校验大小受限的普通主密钥文件，防止异常超大文件或符号链接触发 OOM。
pub(crate) fn read_bounded_key_file(
    path: &std::path::Path,
) -> Result<Option<Zeroizing<String>>, InfraError> {
    ensure_regular_or_missing(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.len() > MAX_KEY_FILE_BYTES => {
            return Err(InfraError::VaultCorrupt {
                reason: format!(
                    "The master key file size ({} bytes) exceeds the safety limit ({MAX_KEY_FILE_BYTES} bytes)",
                    meta.len()
                ),
            });
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(InfraError::storage_io(
                "Checking the master key file size",
                err,
            ));
        }
    }
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(Zeroizing::new(text))),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(InfraError::storage_io("Reading the master key file", err)),
    }
}

/// 将原始字节切片转换为定长 32 字节受 `Zeroizing` 保护的主密钥。
pub(crate) fn bytes_to_master_key(
    raw: &[u8],
) -> Result<Zeroizing<[u8; MASTER_KEY_BYTES]>, InfraError> {
    let array: [u8; MASTER_KEY_BYTES] = raw.try_into().map_err(|_| InfraError::VaultCorrupt {
        reason: format!(
            "Invalid master key length: expected {MASTER_KEY_BYTES} bytes, actual {} bytes",
            raw.len()
        ),
    })?;
    Ok(Zeroizing::new(array))
}
