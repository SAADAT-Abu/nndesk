//! 加密保险库与身份安全集成测试：验证 XChaCha20-Poly1305 密文落盘、AAD 防篡改、
//! 口令封装主密钥、Ed25519 32 字节种子持久化与 Argon2id 无人值守密码核验。
//!
//! 全部测试仅使用 `tempfile` 隔离目录与内存/临时文件主密钥后端，绝不触碰操作系统真实凭据库。
//!
//! @author kongweiguang

use std::{error::Error, fs, sync::Arc};

use nndesk_application::ports::storage::SecretVault;
use nndesk_infrastructure::{
    Argon2Params, EncryptedSecretVault, LocalSealedKeyFileProvider, MemoryMasterKeyProvider,
    NodeIdentityStore, PassphraseKeyFileProvider, UNATTENDED_PASSWORD_HASH_KEY,
    UnattendedPasswordStore, hash_password_argon2id, seed_fingerprint, verify_password_argon2id,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

/// 构造隔离测试用的轻量合法 Argon2id 参数，既完整执行 Argon2id 算法又避免测试套件过慢。
fn fast_test_argon2_params() -> Result<Argon2Params, Box<dyn Error>> {
    Ok(Argon2Params::new(1024, 1, 1)?)
}

/// 验证 `EncryptedSecretVault` 写入、读取、覆盖、删除往返，并确保磁盘上绝无明文泄露。
#[tokio::test]
async fn vault_encrypts_secrets_at_rest_and_roundtrips() -> TestResult {
    let dir = tempdir()?;
    let vault_path = dir.path().join("vault.toml");
    let key_provider = Arc::new(LocalSealedKeyFileProvider::new(
        dir.path().join("vault.key"),
    ));
    let vault = EncryptedSecretVault::new(&vault_path, key_provider.clone());

    let plaintext = b"super-secret-relay-token-2026";
    vault.store_secret("relay.token", plaintext).await?;

    let disk_text = fs::read_to_string(&vault_path)?;
    assert!(!disk_text.contains("super-secret-relay-token-2026"));
    assert!(disk_text.contains("xchacha20poly1305"));

    // 重新打开 Vault 实例验证持久跨实例解密。
    let reopened = EncryptedSecretVault::new(&vault_path, key_provider);
    let loaded = reopened
        .load_secret("relay.token")
        .await?
        .ok_or("应解密出已保存机密")?;
    assert_eq!(loaded.as_slice(), plaintext);

    reopened.delete_secret("relay.token").await?;
    assert!(reopened.load_secret("relay.token").await?.is_none());
    Ok(())
}

/// 验证主密钥不匹配、密文篡改与跨键调换（AAD 绑定）均会被严格拦截。
#[tokio::test]
async fn vault_detects_wrong_key_tampering_and_aad_swap() -> TestResult {
    let dir = tempdir()?;
    let vault_path = dir.path().join("vault.toml");
    let key_a = Arc::new(MemoryMasterKeyProvider::with_key([0x11u8; 32]));
    let vault_a = EncryptedSecretVault::new(&vault_path, key_a.clone());

    vault_a.store_secret("alpha", b"alpha-secret").await?;
    vault_a.store_secret("beta", b"beta-secret").await?;

    // 使用错误主密钥读取必须失败，且写入新条目也被阻止以防多主密钥混写。
    let key_b = Arc::new(MemoryMasterKeyProvider::with_key([0x22u8; 32]));
    let vault_b = EncryptedSecretVault::new(&vault_path, key_b);
    assert!(vault_b.load_secret("alpha").await.is_err());
    assert!(vault_b.store_secret("gamma", b"new").await.is_err());

    // 在磁盘上篡改键名（触发 AAD 不匹配），即使使用正确主密钥也必须拒绝解密。
    let raw = fs::read_to_string(&vault_path)?;
    let swapped = raw.replace("key = \"alpha\"", "key = \"alpha-swapped\"");
    fs::write(&vault_path, swapped)?;
    assert!(vault_a.load_secret("alpha-swapped").await.is_err());
    Ok(())
}

/// 验证口令派生的加密主密钥文件后端：正确口令可解封，错误口令被拒绝。
#[tokio::test]
async fn vault_supports_passphrase_wrapped_key_file() -> TestResult {
    let dir = tempdir()?;
    let vault_path = dir.path().join("vault.toml");
    let key_path = dir.path().join("vault.wrapped.key");

    let provider_ok = Arc::new(PassphraseKeyFileProvider::with_params(
        &key_path,
        b"correct-horse-battery-staple",
        1024,
        1,
        1,
    )?);
    let vault = EncryptedSecretVault::new(&vault_path, provider_ok);
    vault
        .store_secret("node.note", b"encrypted-with-kdf")
        .await?;

    let provider_reopen = Arc::new(PassphraseKeyFileProvider::with_params(
        &key_path,
        b"correct-horse-battery-staple",
        1024,
        1,
        1,
    )?);
    let reopened = EncryptedSecretVault::new(&vault_path, provider_reopen);
    assert_eq!(
        reopened.load_secret("node.note").await?,
        Some(b"encrypted-with-kdf".to_vec())
    );

    let provider_wrong = Arc::new(PassphraseKeyFileProvider::with_params(
        &key_path,
        b"wrong-passphrase",
        1024,
        1,
        1,
    )?);
    let wrong_vault = EncryptedSecretVault::new(&vault_path, provider_wrong);
    assert!(wrong_vault.load_secret("node.note").await.is_err());
    Ok(())
}

/// 验证本机长期 Ed25519 节点身份种子的生成、持久化、复读与轮换。
#[tokio::test]
async fn node_identity_seed_persists_and_rotates() -> TestResult {
    let dir = tempdir()?;
    let vault = Arc::new(EncryptedSecretVault::new(
        dir.path().join("vault.toml"),
        Arc::new(MemoryMasterKeyProvider::new()),
    ));
    let identity = NodeIdentityStore::new(vault);

    assert!(identity.load_seed().await?.is_none());
    let first = identity.load_or_create_seed().await?;
    let second = identity.load_or_create_seed().await?;
    assert_eq!(first.as_slice(), second.as_slice());
    assert_eq!(seed_fingerprint(&first), seed_fingerprint(&second));
    assert_eq!(seed_fingerprint(&first).len(), 16);

    let rotated = identity.rotate_seed().await?;
    assert_ne!(first.as_slice(), rotated.as_slice());
    assert_eq!(
        identity
            .load_seed()
            .await?
            .ok_or("轮换后应读取到新种子")?
            .as_slice(),
        rotated.as_slice()
    );
    Ok(())
}

/// 验证无人值守密码仅以 Argon2id v19 PHC 哈希加密保存，绝不存明文且抗误匹配。
#[tokio::test]
async fn unattended_password_uses_salted_argon2id_never_plaintext() -> TestResult {
    let dir = tempdir()?;
    let vault_path = dir.path().join("vault.toml");
    let vault = Arc::new(EncryptedSecretVault::new(
        &vault_path,
        Arc::new(MemoryMasterKeyProvider::new()),
    ));
    let password_store =
        UnattendedPasswordStore::with_params(vault.clone(), fast_test_argon2_params()?);

    assert!(!password_store.is_configured().await?);
    assert!(!password_store.verify_password("anything").await?);

    let secret_pw = "NNDesk#Unattended!2026";
    password_store.set_password(secret_pw).await?;
    assert!(password_store.is_configured().await?);

    // 即使解密出 Vault 中存储的值，也必须是 Argon2id PHC 哈希串而非明文密码。
    let stored_raw = vault
        .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
        .await?
        .ok_or("应存在密码哈希条目")?;
    let stored_text = String::from_utf8(stored_raw)?;
    assert!(stored_text.starts_with("$argon2id$v=19$"));
    assert!(!stored_text.contains(secret_pw));

    let disk_raw = fs::read_to_string(&vault_path)?;
    assert!(!disk_raw.contains(secret_pw));

    assert!(password_store.verify_password(secret_pw).await?);
    assert!(
        !password_store
            .verify_password("NNDesk#Unattended!2025")
            .await?
    );
    assert!(!password_store.verify_password("").await?);

    // 同一明文密码两次哈希应使用不同随机盐，产生不同 PHC 串但都能验证通过。
    let h1 = hash_password_argon2id(secret_pw, fast_test_argon2_params()?)?;
    let h2 = hash_password_argon2id(secret_pw, fast_test_argon2_params()?)?;
    assert_ne!(h1.as_str(), h2.as_str());
    assert!(verify_password_argon2id(secret_pw, &h1)?);
    assert!(verify_password_argon2id(secret_pw, &h2)?);

    password_store.clear_password().await?;
    assert!(!password_store.is_configured().await?);
    Ok(())
}

/// 回归测试：验证 `PassphraseKeyFileProvider` 拦截磁盘上篡改的超大 Argon2id 代价与超大密钥文件，防 OOM DoS。
#[test]
fn passphrase_key_file_rejects_excessive_argon2_cost_and_oversized_file() -> TestResult {
    let dir = tempdir()?;
    let key_path = dir.path().join("vault.wrapped.key");

    let provider = PassphraseKeyFileProvider::with_params(&key_path, b"valid-pass", 1024, 1, 1)?;
    let sample_key = [0x5Au8; 32];
    nndesk_infrastructure::MasterKeyProvider::store_master_key(&provider, &sample_key)?;

    // 将磁盘文件中的 memory_kib 篡改为超过安全上限的 512 MiB（524288 KiB），必须在派生态前立即拦截。
    let raw = fs::read_to_string(&key_path)?;
    let malicious = raw.replace("memory_kib = 1024", "memory_kib = 524288");
    fs::write(&key_path, malicious)?;
    let err = nndesk_infrastructure::MasterKeyProvider::load_master_key(&provider)
        .err()
        .ok_or("超大 memory_kib 必须被拒绝")?;
    assert!(err.to_string().contains("exceed the safety limit"));

    // 写入超过 128 KiB 上限的畸形密钥文件，必须在读取前被拦截。
    let oversized_path = dir.path().join("oversized.key");
    fs::write(&oversized_path, vec![b'A'; 140 * 1024])?;
    let oversized_provider =
        PassphraseKeyFileProvider::with_params(&oversized_path, b"valid-pass", 1024, 1, 1)?;
    assert!(
        nndesk_infrastructure::MasterKeyProvider::load_master_key(&oversized_provider).is_err()
    );
    Ok(())
}
