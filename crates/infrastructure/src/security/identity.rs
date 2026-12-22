//! 本机长期 Ed25519 节点身份密钥（32 字节种子）与无人值守访问密码 Argon2id 哈希管理。
//!
//! 关键安全约束：
//! - 32 字节 Ed25519 种子仅在 `Zeroizing<[u8; 32]>` 中驻留并经 `SecretVault` 加密持久化；
//! - 无人值守密码严禁明文落盘，仅以带独立随机盐的 Argon2id v19 PHC 哈希串密文保存；
//! - 密码核验全程采用恒定时间字节比较，防止时序侧信道泄露。
//!
//! @author kongweiguang

use std::sync::Arc;

use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use nndesk_application::{AppError, ports::storage::SecretVault};
use tokio::task;
use zeroize::Zeroizing;

use crate::error::InfraError;

/// 本机长期 Ed25519 节点身份密钥（32 字节种子）在 `SecretVault` 中的标准键名。
pub const NODE_IDENTITY_SEED_KEY: &str = "node.ed25519.seed";

/// 无人值守访问密码 Argon2id PHC 哈希在 `SecretVault` 中的标准键名。
pub const UNATTENDED_PASSWORD_HASH_KEY: &str = "auth.unattended.argon2id";

/// Ed25519 节点身份种子固定字节长度。
pub const ED25519_SEED_BYTES: usize = 32;

const ARGON2_SALT_BYTES: usize = 16;
const ARGON2_OUTPUT_BYTES: usize = 32;
const MAX_PASSWORD_BYTES: usize = 4096;
/// 校验阶段对 PHC 参数施加合理内存上限（256 MiB），防止恶意篡改哈希引发 OOM DoS。
const MAX_VERIFY_MEMORY_KIB: u32 = 256 * 1024;
const MAX_VERIFY_ITERATIONS: u32 = 32;
const MAX_VERIFY_PARALLELISM: u32 = 16;

/// Argon2id 抗暴力破解代价参数配置。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Argon2Params {
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
}

impl Argon2Params {
    /// OWASP 推荐的桌面端生产级 Argon2id 基线参数（19 MiB 内存、2 轮迭代、1 并行度）。
    pub const fn production_default() -> Self {
        Self {
            memory_kib: 19_456,
            iterations: 2,
            parallelism: 1,
        }
    }

    /// 构造并校验自定义 Argon2id 参数，拒绝低于算法最低要求或过大的代价配置。
    pub fn new(memory_kib: u32, iterations: u32, parallelism: u32) -> Result<Self, InfraError> {
        if memory_kib > MAX_VERIFY_MEMORY_KIB
            || iterations > MAX_VERIFY_ITERATIONS
            || parallelism > MAX_VERIFY_PARALLELISM
        {
            return Err(InfraError::invalid_input(
                "argon2_params",
                "The Argon2id cost parameters exceed the safe runtime limit",
            ));
        }
        Params::new(
            memory_kib,
            iterations,
            parallelism,
            Some(ARGON2_OUTPUT_BYTES),
        )
        .map_err(|err| {
            InfraError::invalid_input(
                "argon2_params",
                format!("Invalid Argon2id parameters: {err}"),
            )
        })?;
        Ok(Self {
            memory_kib,
            iterations,
            parallelism,
        })
    }
}

impl Default for Argon2Params {
    fn default() -> Self {
        Self::production_default()
    }
}

/// 使用 Argon2id v19 与 16 字节密码学随机盐计算标准 PHC 哈希字符串（`$argon2id$v=19$...`）。
pub fn hash_password_argon2id(
    password: &str,
    params: Argon2Params,
) -> Result<Zeroizing<String>, InfraError> {
    validate_password_input(password)?;
    let validated = Argon2Params::new(params.memory_kib, params.iterations, params.parallelism)?;
    let mut salt = [0u8; ARGON2_SALT_BYTES];
    getrandom::fill(&mut salt).map_err(|err| InfraError::Crypto {
        reason: format!("Failed to generate the password salt: {err}"),
    })?;

    let derived = compute_argon2id(password.as_bytes(), &salt, validated)?;
    let salt_b64 = STANDARD_NO_PAD.encode(salt);
    let hash_b64 = STANDARD_NO_PAD.encode(derived.as_slice());
    let phc = format!(
        "$argon2id$v=19$m={},t={},p={}${salt_b64}${hash_b64}",
        validated.memory_kib, validated.iterations, validated.parallelism
    );
    Ok(Zeroizing::new(phc))
}

/// 按存储的 Argon2id v19 PHC 哈希字符串重新派生并以恒定时间比较候选密码。
pub fn verify_password_argon2id(password: &str, phc_hash: &str) -> Result<bool, InfraError> {
    if password.is_empty() || password.len() > MAX_PASSWORD_BYTES {
        return Ok(false);
    }
    let parsed = parse_phc_argon2id(phc_hash)?;
    let computed = compute_argon2id(password.as_bytes(), &parsed.salt, parsed.params)?;
    Ok(constant_time_eq(
        computed.as_slice(),
        parsed.expected_hash.as_slice(),
    ))
}

/// 基于 BLAKE3 为 32 字节 Ed25519 种子生成不可逆公开诊断指纹（绝不暴露原始种子字节）。
pub fn seed_fingerprint(seed: &[u8; ED25519_SEED_BYTES]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nndesk:ed25519-seed-fingerprint:v1:");
    hasher.update(seed);
    let digest = hasher.finalize();
    let hex = digest.to_hex();
    hex.as_str()[..16].to_owned()
}

/// 本机长期 Ed25519 节点身份种子管理器，依托 `SecretVault` 实现加密持久化与轮换。
#[derive(Clone)]
pub struct NodeIdentityStore {
    vault: Arc<dyn SecretVault>,
}

impl NodeIdentityStore {
    /// 绑定底层加密保险库构造节点身份管理器。
    pub fn new(vault: Arc<dyn SecretVault>) -> Self {
        Self { vault }
    }

    /// 读取已保存的 32 字节 Ed25519 种子；首次启动不存在时生成密码学随机种子并加密落盘。
    pub async fn load_or_create_seed(
        &self,
    ) -> Result<Zeroizing<[u8; ED25519_SEED_BYTES]>, AppError> {
        if let Some(existing) = self.load_seed().await? {
            return Ok(existing);
        }
        let seed = generate_random_seed()?;
        self.vault
            .store_secret(NODE_IDENTITY_SEED_KEY, seed.as_slice())
            .await?;
        Ok(seed)
    }

    /// 仅读取已存在的 32 字节 Ed25519 种子；不存在返回 `Ok(None)`，长度异常则 fail-closed。
    pub async fn load_seed(&self) -> Result<Option<Zeroizing<[u8; ED25519_SEED_BYTES]>>, AppError> {
        let Some(raw) = self.vault.load_secret(NODE_IDENTITY_SEED_KEY).await? else {
            return Ok(None);
        };
        let raw = Zeroizing::new(raw);
        let seed: [u8; ED25519_SEED_BYTES] = raw.as_slice().try_into().map_err(|_| {
            AppError::from(InfraError::VaultCorrupt {
                reason: format!(
                    "Invalid node Ed25519 seed length: expected {ED25519_SEED_BYTES} bytes, actual {} bytes",
                    raw.len()
                ),
            })
        })?;
        Ok(Some(Zeroizing::new(seed)))
    }

    /// 强制生成并覆盖保存新的 32 字节节点身份种子（用于显式重置本机节点身份）。
    pub async fn rotate_seed(&self) -> Result<Zeroizing<[u8; ED25519_SEED_BYTES]>, AppError> {
        let seed = generate_random_seed()?;
        self.vault
            .store_secret(NODE_IDENTITY_SEED_KEY, seed.as_slice())
            .await?;
        Ok(seed)
    }

    /// 删除已持久化的节点身份种子。
    pub async fn delete_seed(&self) -> Result<(), AppError> {
        self.vault.delete_secret(NODE_IDENTITY_SEED_KEY).await
    }
}

/// 无人值守访问密码管理器：所有 Argon2id CPU 密集计算调度至 Tokio 阻塞池，仅在 `SecretVault` 中密文存储哈希。
#[derive(Clone)]
pub struct UnattendedPasswordStore {
    vault: Arc<dyn SecretVault>,
    params: Argon2Params,
}

impl UnattendedPasswordStore {
    /// 使用生产级默认 Argon2id 参数构造无人值守密码管理器。
    pub fn new(vault: Arc<dyn SecretVault>) -> Self {
        Self {
            vault,
            params: Argon2Params::production_default(),
        }
    }

    /// 使用显式校验后的 Argon2id 参数构造管理器（便于按设备性能调优或加速隔离测试）。
    pub fn with_params(vault: Arc<dyn SecretVault>, params: Argon2Params) -> Self {
        Self { vault, params }
    }

    /// 设置或更新无人值守访问密码：计算 Argon2id 哈希并加密落盘，绝不持久化明文密码。
    pub async fn set_password(&self, plaintext_password: &str) -> Result<(), AppError> {
        let password = Zeroizing::new(plaintext_password.to_owned());
        let params = self.params;
        let phc = task::spawn_blocking(move || hash_password_argon2id(&password, params))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("Computing the unattended password Argon2id hash: {err}"),
            })?
            .map_err(AppError::from)?;
        self.vault
            .store_secret(UNATTENDED_PASSWORD_HASH_KEY, phc.as_bytes())
            .await
    }

    /// 校验候选密码是否匹配已保存的 Argon2id 哈希；尚未设置无人值守密码时返回 `Ok(false)`。
    pub async fn verify_password(&self, candidate: &str) -> Result<bool, AppError> {
        let Some(raw_hash) = self.vault.load_secret(UNATTENDED_PASSWORD_HASH_KEY).await? else {
            return Ok(false);
        };
        let mut raw_hash = Zeroizing::new(raw_hash);
        let phc = Zeroizing::new(String::from_utf8(std::mem::take(&mut *raw_hash)).map_err(
            |_| {
                AppError::from(InfraError::VaultCorrupt {
                    reason: "The unattended password hash is not valid UTF-8 PHC text".to_owned(),
                })
            },
        )?);
        let candidate = Zeroizing::new(candidate.to_owned());
        task::spawn_blocking(move || verify_password_argon2id(&candidate, &phc))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("Verifying the unattended password Argon2id hash: {err}"),
            })?
            .map_err(AppError::from)
    }

    /// 判断本机是否已配置无人值守访问密码。
    pub async fn is_configured(&self) -> Result<bool, AppError> {
        Ok(self
            .vault
            .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
            .await?
            .is_some())
    }

    /// 清除无人值守访问密码哈希。
    pub async fn clear_password(&self) -> Result<(), AppError> {
        self.vault.delete_secret(UNATTENDED_PASSWORD_HASH_KEY).await
    }
}

/// 解析后的标准 Argon2id PHC 结构。
struct ParsedPhc {
    params: Argon2Params,
    salt: Vec<u8>,
    expected_hash: Zeroizing<Vec<u8>>,
}

/// 校验用户输入的无人值守密码非空且在长度上限内。
fn validate_password_input(password: &str) -> Result<(), InfraError> {
    if password.is_empty() {
        return Err(InfraError::invalid_input(
            "password",
            "The unattended access password cannot be empty",
        ));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(InfraError::invalid_input(
            "password",
            format!(
                "The unattended access password cannot be longer than {MAX_PASSWORD_BYTES} bytes"
            ),
        ));
    }
    Ok(())
}

/// 执行 Argon2id v19 哈希派生，并将输出装入自动零化数组。
fn compute_argon2id(
    password: &[u8],
    salt: &[u8],
    params: Argon2Params,
) -> Result<Zeroizing<[u8; ARGON2_OUTPUT_BYTES]>, InfraError> {
    let argon_params = Params::new(
        params.memory_kib,
        params.iterations,
        params.parallelism,
        Some(ARGON2_OUTPUT_BYTES),
    )
    .map_err(|err| InfraError::Crypto {
        reason: format!("Failed to build the Argon2id parameters: {err}"),
    })?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, argon_params);
    let mut output = Zeroizing::new([0u8; ARGON2_OUTPUT_BYTES]);
    argon2
        .hash_password_into(password, salt, output.as_mut_slice())
        .map_err(|err| InfraError::Crypto {
            reason: format!("Failed to compute Argon2id: {err}"),
        })?;
    Ok(output)
}

/// 严格解析 `$argon2id$v=19$m=<m>,t=<t>,p=<p>$<salt>$<hash>` 格式字符串。
fn parse_phc_argon2id(phc: &str) -> Result<ParsedPhc, InfraError> {
    let parts: Vec<&str> = phc.split('$').collect();
    if parts.len() != 6 || !parts[0].is_empty() || parts[1] != "argon2id" || parts[2] != "v=19" {
        return Err(InfraError::VaultCorrupt {
            reason: "Invalid unattended password hash format (must be an Argon2id v=19 PHC string)"
                .to_owned(),
        });
    }

    let mut memory_kib = None;
    let mut iterations = None;
    let mut parallelism = None;
    for pair in parts[3].split(',') {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(InfraError::VaultCorrupt {
                reason: "Invalid Argon2id PHC parameter segment syntax".to_owned(),
            });
        };
        let parsed_value = value.parse::<u32>().map_err(|_| InfraError::VaultCorrupt {
            reason: "The Argon2id PHC parameters contain an invalid integer".to_owned(),
        })?;
        match key {
            "m" => memory_kib = Some(parsed_value),
            "t" => iterations = Some(parsed_value),
            "p" => parallelism = Some(parsed_value),
            _ => {
                return Err(InfraError::VaultCorrupt {
                    reason: format!("The Argon2id PHC contains an unknown parameter: {key}"),
                });
            }
        }
    }

    let params = Argon2Params::new(
        memory_kib.ok_or_else(|| InfraError::VaultCorrupt {
            reason: "The Argon2id PHC is missing the m parameter".to_owned(),
        })?,
        iterations.ok_or_else(|| InfraError::VaultCorrupt {
            reason: "The Argon2id PHC is missing the t parameter".to_owned(),
        })?,
        parallelism.ok_or_else(|| InfraError::VaultCorrupt {
            reason: "The Argon2id PHC is missing the p parameter".to_owned(),
        })?,
    )?;

    let salt = STANDARD_NO_PAD
        .decode(parts[4])
        .map_err(|_| InfraError::VaultCorrupt {
            reason: "Invalid Argon2id PHC salt Base64".to_owned(),
        })?;
    if salt.len() < 8 {
        return Err(InfraError::VaultCorrupt {
            reason: "The Argon2id PHC salt is shorter than 8 bytes".to_owned(),
        });
    }
    let expected_hash =
        Zeroizing::new(
            STANDARD_NO_PAD
                .decode(parts[5])
                .map_err(|_| InfraError::VaultCorrupt {
                    reason: "Invalid Argon2id PHC digest Base64".to_owned(),
                })?,
        );
    if expected_hash.len() != ARGON2_OUTPUT_BYTES {
        return Err(InfraError::VaultCorrupt {
            reason: format!(
                "Invalid Argon2id PHC digest length: expected {ARGON2_OUTPUT_BYTES} bytes, actual {} bytes",
                expected_hash.len()
            ),
        });
    }

    Ok(ParsedPhc {
        params,
        salt,
        expected_hash,
    })
}

/// 生成 32 字节密码学随机 Ed25519 种子并封装为 `Zeroizing`。
fn generate_random_seed() -> Result<Zeroizing<[u8; ED25519_SEED_BYTES]>, InfraError> {
    let mut seed = Zeroizing::new([0u8; ED25519_SEED_BYTES]);
    getrandom::fill(seed.as_mut_slice()).map_err(|err| InfraError::Crypto {
        reason: format!("Failed to generate the Ed25519 random seed: {err}"),
    })?;
    Ok(seed)
}

/// 恒定时间字节比较，避免认证核验暴露时序侧信道。
fn constant_time_eq(lhs: &[u8], rhs: &[u8]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}
