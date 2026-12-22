//! 口令派生加密主密钥文件后端（`PassphraseKeyFileProvider`）：
//! 使用 Argon2id v19 从口令与随机盐值派生 256-bit KEK，再以 XChaCha20-Poly1305 绑定 AAD 封装主密钥落盘。
//!
//! 设计约束：
//! - 严禁存储裸口令或裸主密钥，内存中所有口令与中间密钥切片均包裹 `Zeroizing`；
//! - 解封阶段严格校验 Argon2id 内存/迭代/并行度上限与文件大小上限，阻断篡改文件引发的 OOM DoS。
//!
//! @author kongweiguang

use std::{fs, io::ErrorKind, path::PathBuf};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    error::InfraError,
    security::key_provider::{
        MASTER_KEY_BYTES, MasterKeyProvider, VAULT_KEY_SCHEMA_VERSION, bytes_to_master_key,
        read_bounded_key_file,
    },
    storage::atomic::atomic_write_secret_file,
};

const XNONCE_BYTES: usize = 24;
const SALT_BYTES: usize = 16;
const MAX_KDF_MEMORY_KIB: u32 = 256 * 1024;
const MAX_KDF_ITERATIONS: u32 = 32;
const MAX_KDF_PARALLELISM: u32 = 16;
const KEY_WRAP_AAD: &[u8] = b"nndesk:master-key-wrap:v1";

/// 口令派生加密主密钥文件后端：使用 Argon2id 派生包装密钥，再以 XChaCha20-Poly1305 加密封装主密钥落盘。
pub struct PassphraseKeyFileProvider {
    key_path: PathBuf,
    passphrase: Zeroizing<Vec<u8>>,
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WrappedKeyFileDto {
    schema_version: u32,
    kdf: String,
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
    salt_b64: String,
    nonce_b64: String,
    wrapped_key_b64: String,
}

impl PassphraseKeyFileProvider {
    /// 构造口令保护的加密主密钥文件后端，默认采用 OWASP 推荐 Argon2id 参数。
    pub fn new(
        key_path: impl Into<PathBuf>,
        passphrase: impl AsRef<[u8]>,
    ) -> Result<Self, InfraError> {
        Self::with_params(key_path, passphrase, 19_456, 2, 1)
    }

    /// 允许按场景配置 Argon2id 参数（须满足安全下限与内存上限）构造口令保护主密钥后端。
    pub fn with_params(
        key_path: impl Into<PathBuf>,
        passphrase: impl AsRef<[u8]>,
        memory_kib: u32,
        iterations: u32,
        parallelism: u32,
    ) -> Result<Self, InfraError> {
        if passphrase.as_ref().is_empty() {
            return Err(InfraError::invalid_input(
                "passphrase",
                "The encrypted vault passphrase cannot be empty",
            ));
        }
        validate_kdf_params(memory_kib, iterations, parallelism)?;
        Ok(Self {
            key_path: key_path.into(),
            passphrase: Zeroizing::new(passphrase.as_ref().to_vec()),
            memory_kib,
            iterations,
            parallelism,
        })
    }
}

impl MasterKeyProvider for PassphraseKeyFileProvider {
    /// 使用 Argon2id 重新派生包装密钥并解封本地加密主密钥文件；口令错误时返回 `VaultKeyMismatch`。
    fn load_master_key(&self) -> Result<Option<Zeroizing<[u8; MASTER_KEY_BYTES]>>, InfraError> {
        let Some(raw) = read_bounded_key_file(&self.key_path)? else {
            return Ok(None);
        };
        let dto: WrappedKeyFileDto =
            toml::from_str(&raw).map_err(|_| InfraError::VaultCorrupt {
                reason: "The passphrase-protected master key file format is corrupted".to_owned(),
            })?;
        if dto.schema_version != VAULT_KEY_SCHEMA_VERSION || dto.kdf != "argon2id-v19" {
            return Err(InfraError::VaultCorrupt {
                reason: "Unsupported passphrase-protected master key version or KDF".to_owned(),
            });
        }
        let salt = BASE64
            .decode(&dto.salt_b64)
            .map_err(|_| InfraError::VaultCorrupt {
                reason: "Invalid master key salt Base64".to_owned(),
            })?;
        let nonce_bytes = BASE64
            .decode(&dto.nonce_b64)
            .map_err(|_| InfraError::VaultCorrupt {
                reason: "Invalid master key nonce Base64".to_owned(),
            })?;
        let nonce: [u8; XNONCE_BYTES] =
            nonce_bytes
                .try_into()
                .map_err(|_| InfraError::VaultCorrupt {
                    reason: "Invalid master key nonce length".to_owned(),
                })?;
        let wrapped =
            BASE64
                .decode(&dto.wrapped_key_b64)
                .map_err(|_| InfraError::VaultCorrupt {
                    reason: "Invalid master key ciphertext Base64".to_owned(),
                })?;

        let kek = derive_kek_argon2id(
            &self.passphrase,
            &salt,
            dto.memory_kib,
            dto.iterations,
            dto.parallelism,
        )?;
        let cipher =
            XChaCha20Poly1305::new_from_slice(kek.as_slice()).map_err(|_| InfraError::Crypto {
                reason: "Failed to initialize the master key unsealing cipher".to_owned(),
            })?;
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(
                    &XNonce::from(nonce),
                    Payload {
                        msg: wrapped.as_slice(),
                        aad: KEY_WRAP_AAD,
                    },
                )
                .map_err(|_| InfraError::VaultKeyMismatch {
                    reason: "Wrong passphrase or the master key file was tampered with".to_owned(),
                })?,
        );
        Ok(Some(bytes_to_master_key(&plaintext)?))
    }

    /// 使用随机盐值与 Argon2id 派生包装密钥，将 32 字节主密钥以 XChaCha20-Poly1305 封装后原子落盘。
    fn store_master_key(&self, key: &[u8; MASTER_KEY_BYTES]) -> Result<(), InfraError> {
        let mut salt = [0u8; SALT_BYTES];
        getrandom::fill(&mut salt).map_err(|err| InfraError::Crypto {
            reason: format!("Failed to generate the KDF random salt: {err}"),
        })?;
        let mut nonce = [0u8; XNONCE_BYTES];
        getrandom::fill(&mut nonce).map_err(|err| InfraError::Crypto {
            reason: format!("Failed to generate the sealing random nonce: {err}"),
        })?;
        let kek = derive_kek_argon2id(
            &self.passphrase,
            &salt,
            self.memory_kib,
            self.iterations,
            self.parallelism,
        )?;
        let cipher =
            XChaCha20Poly1305::new_from_slice(kek.as_slice()).map_err(|_| InfraError::Crypto {
                reason: "Failed to initialize the master key sealing cipher".to_owned(),
            })?;
        let wrapped = cipher
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: key.as_slice(),
                    aad: KEY_WRAP_AAD,
                },
            )
            .map_err(|_| InfraError::Crypto {
                reason: "Failed to seal the master key with encryption".to_owned(),
            })?;

        let dto = WrappedKeyFileDto {
            schema_version: VAULT_KEY_SCHEMA_VERSION,
            kdf: "argon2id-v19".to_owned(),
            memory_kib: self.memory_kib,
            iterations: self.iterations,
            parallelism: self.parallelism,
            salt_b64: BASE64.encode(salt),
            nonce_b64: BASE64.encode(nonce),
            wrapped_key_b64: BASE64.encode(wrapped),
        };
        let encoded = toml::to_string_pretty(&dto).map_err(|err| InfraError::Crypto {
            reason: format!("Failed to serialize the encrypted master key file: {err}"),
        })?;
        atomic_write_secret_file(&self.key_path, encoded.as_bytes())
    }

    /// 删除口令保护的主密钥文件；文件不存在时幂等返回成功。
    fn delete_master_key(&self) -> Result<(), InfraError> {
        match fs::remove_file(&self.key_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(InfraError::storage_io(
                "Deleting the encrypted master key file",
                err,
            )),
        }
    }

    /// 返回口令派生主密钥后端的脱敏标识名。
    fn provider_name(&self) -> &'static str {
        "passphrase-wrapped-key-file"
    }
}

/// 统一校验 Argon2id KDF 代价上限，防止恶意篡改密钥文件触发巨额内存分配 DoS。
fn validate_kdf_params(
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
) -> Result<Params, InfraError> {
    if memory_kib > MAX_KDF_MEMORY_KIB
        || iterations > MAX_KDF_ITERATIONS
        || parallelism > MAX_KDF_PARALLELISM
    {
        return Err(InfraError::VaultCorrupt {
            reason: format!(
                "The master key Argon2id cost parameters exceed the safety limit (m={memory_kib}, t={iterations}, p={parallelism})"
            ),
        });
    }
    Params::new(memory_kib, iterations, parallelism, Some(MASTER_KEY_BYTES)).map_err(|err| {
        InfraError::VaultCorrupt {
            reason: format!("Invalid master key Argon2id parameters: {err}"),
        }
    })
}

/// 使用 Argon2id v19 从口令与盐值派生 32 字节密钥封装密钥（KEK）。
fn derive_kek_argon2id(
    passphrase: &[u8],
    salt: &[u8],
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
) -> Result<Zeroizing<[u8; MASTER_KEY_BYTES]>, InfraError> {
    if salt.len() < 8 || salt.len() > 64 {
        return Err(InfraError::VaultCorrupt {
            reason: format!("Invalid master key KDF salt length ({} bytes)", salt.len()),
        });
    }
    let params = validate_kdf_params(memory_kib, iterations, parallelism)?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut kek = Zeroizing::new([0u8; MASTER_KEY_BYTES]);
    argon2
        .hash_password_into(passphrase, salt, kek.as_mut_slice())
        .map_err(|err| InfraError::Crypto {
            reason: format!("Argon2id key derivation failed: {err}"),
        })?;
    Ok(kek)
}
