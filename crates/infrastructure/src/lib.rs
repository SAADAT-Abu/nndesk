//! NNDesk 基础设施适配 crate：SQLite 设备簿、乐观并发 TOML 设置、加密 Vault 与节点身份、
//! 跨平台双向防回环剪贴板（含 >4MiB 大图压缩/分块与文件列表）、Wake-on-LAN 魔术包、
//! IddCx 多槽位虚拟显示器、分辨率/DPI 记忆联动、防窥保护幕、虚拟麦克风崩溃安全路由与持久化 PTY 池。
//!
//! @author kongweiguang

#[cfg(feature = "desktop")]
pub mod cloud;
pub mod error;
pub mod paths;
pub mod platform;
pub mod security;
pub mod storage;
#[cfg(feature = "desktop")]
pub mod updater;

pub use error::InfraError;
pub use nndesk_application::ports::{
    audio::AudioEndpointPort,
    media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
    storage::{AppSettings, DeviceRepository, SecretVault, SettingsStore, ThemePreference},
    system::{
        AutoStartPort, ClipboardPayload, ClipboardPort, HostPlatformCapabilities,
        HostPowerControlPort, PermissionStatus, PlatformPermissionPort, PlatformPermissionState,
        RemotePowerAction, SleepInhibitPort, WakeOnLanPort,
    },
    terminal::{PersistentTerminalPort, TerminalOutputChunk},
};
pub use paths::{CONFIG_ROOT_ENV_VAR, DEV_DATA_DIR_NAME, DataDirLayout, RELEASE_DATA_DIR_NAME};
pub use platform::*;
#[cfg(feature = "desktop")]
pub use security::SystemKeyringMasterKeyProvider;
pub use security::file_access_guard::{
    AuthorizedRootDirectory, ConsoleIdentityProbe, canonical_compare_key,
    collect_restricted_root_directories, dir_modified_unix_secs, is_filesystem_root,
    normalize_display_path, resolve_authorized_root_directory,
};
pub use security::{
    Argon2Params, EncryptedSecretVault, FileAccessOperation, FileSessionTrust, HostFileAccessGuard,
    HostFileAccessPolicy, HybridMasterKeyProvider, LocalSealedKeyFileProvider,
    MAX_OFFERED_CLIPBOARD_FILES, MasterKeyProvider, MemoryMasterKeyProvider,
    NODE_IDENTITY_SEED_KEY, NodeIdentityStore, PassphraseKeyFileProvider,
    UNATTENDED_PASSWORD_HASH_KEY, UnattendedPasswordStore, VAULT_SCHEMA_VERSION,
    collect_default_forbidden_roots, hash_password_argon2id, is_path_within_root, seed_fingerprint,
    verify_password_argon2id,
};
pub use storage::{
    CURRENT_DEVICE_DB_SCHEMA_VERSION, SettingsRecoveryState, SqliteDeviceRepository,
    TomlSettingsStore, supported_settings_schema_version,
};
#[cfg(feature = "desktop")]
pub use updater::take_last_update_failure_notice;

/// 返回默认应用设置模板，供基础设施层存储首次初始化使用。
pub fn default_app_settings() -> AppSettings {
    AppSettings::default()
}
