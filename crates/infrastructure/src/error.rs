//! 基础设施层统一强类型错误定义与向应用层 `AppError` 的边界转换。
//!
//! @author kongweiguang

use nndesk_application::AppError;
use thiserror::Error;

/// NNDesk 基础设施适配层统一错误类型，避免将底层驱动或文件细节以裸字符串直接穿透。
#[derive(Debug, Error)]
pub enum InfraError {
    /// 参数或领域约束在适配层边界校验失败。
    #[error("基础设施参数无效（{field}）：{reason}")]
    InvalidInput { field: &'static str, reason: String },

    /// 文件系统或原子替换 I/O 故障。
    #[error("存储 I/O 失败（{context}）：{source}")]
    StorageIo {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },

    /// SQLite 数据库操作、事务或数据完整性故障。
    #[error("SQLite 设备库错误（{context}）：{detail}")]
    Database {
        context: &'static str,
        detail: String,
    },

    /// 配置文件损坏或无法解析，已进入安全恢复错误态且未覆盖原文件。
    #[error("配置文件已损坏（{path}）：{reason}；原文件已保留，请修复或备份后重试")]
    CorruptConfiguration { path: String, reason: String },

    /// 存储文件或数据库 schema 版本高于当前客户端支持上限，拒绝降级覆盖。
    #[error(
        "{target} 使用了未知的未来 schema 版本 v{found}（当前最高支持 v{supported}），已拒绝覆盖原数据"
    )]
    UnsupportedSchemaVersion {
        target: &'static str,
        found: u32,
        supported: u32,
    },

    /// 乐观并发 `revision` 不匹配或唯一键冲突。
    #[error("并发写入冲突：{reason}")]
    Conflict { reason: String },

    /// 加密、解密、随机源或密钥派生故障。
    #[error("加密安全操作失败：{reason}")]
    Crypto { reason: String },

    /// 系统密钥环（Credential Manager / Keychain / Secret Service）访问故障。
    #[error("系统密钥环访问失败：{reason}")]
    Keyring { reason: String },

    /// 本地加密 Vault 文件损坏或结构异常，拒绝静默覆盖。
    #[error("加密保险库数据异常：{reason}；原文件已保留")]
    VaultCorrupt { reason: String },

    /// 当前主密钥无法解密已有 Vault 条目或 AAD 校验失败。
    #[error("加密保险库主密钥不匹配或密文已被篡改：{reason}")]
    VaultKeyMismatch { reason: String },

    /// 系统剪贴板读写或图像转换故障。
    #[error("剪贴板操作失败：{reason}")]
    Clipboard { reason: String },

    /// Wake-on-LAN 魔术包构造或 UDP 广播发送故障。
    #[error("Wake-on-LAN 唤醒失败：{reason}")]
    WakeOnLan { reason: String },

    /// 虚拟显示器（超级屏）探测或生命周期管理故障。
    #[error("虚拟显示器操作失败：{reason}")]
    VirtualDisplay { reason: String },

    /// 操作会移除宿主机唯一活跃显示输出，防黑屏保护已拒绝执行。
    #[error("显示防黑屏保护拒绝：{reason}")]
    WouldBlackout { reason: String },

    /// 系统电源、锁屏、输入锁定或隐私黑屏控制失败。
    #[error("系统控制操作失败（{action}）：{reason}")]
    SystemControl {
        action: &'static str,
        reason: String,
    },

    /// 当前进程缺少执行特权系统控制动作所需的系统权限或提权上下文。
    #[error("系统控制权限不足（{action}）：{reason}")]
    PermissionDenied {
        action: &'static str,
        reason: String,
    },

    /// 当前平台或后端不支持该基础设施能力。
    #[error("当前平台或后端不支持该能力（{feature}）：{reason}")]
    Unsupported {
        feature: &'static str,
        reason: String,
    },

    /// 应用内自更新检查、签名校验、下载或安装替换失败。
    #[error("应用更新失败：{reason}")]
    Update { reason: String },

    /// Tokio 阻塞线程池任务异常中止。
    #[error("后台存储任务异常终止：{reason}")]
    TaskJoin { reason: String },
}

impl InfraError {
    /// 构造带字段名与原因的参数错误，统一适配层前置校验口径。
    pub fn invalid_input(field: &'static str, reason: impl Into<String>) -> Self {
        Self::InvalidInput {
            field,
            reason: reason.into(),
        }
    }

    /// 构造带语义上下文的存储 I/O 错误。
    pub fn storage_io(context: &'static str, source: std::io::Error) -> Self {
        Self::StorageIo { context, source }
    }

    /// 构造带语义上下文的数据库错误。
    pub fn database(context: &'static str, detail: impl Into<String>) -> Self {
        Self::Database {
            context,
            detail: detail.into(),
        }
    }
}

impl From<InfraError> for AppError {
    /// 将基础设施层强类型错误映射为应用层语义错误，保持并发冲突与媒体故障可精确区分。
    fn from(error: InfraError) -> Self {
        match error {
            InfraError::Conflict { reason } => AppError::Conflict(reason),
            InfraError::InvalidInput { .. } => AppError::InvalidState(error.to_string()),
            InfraError::VirtualDisplay { .. } => AppError::Media(error.to_string()),
            InfraError::WouldBlackout { reason } => AppError::Conflict(reason),
            InfraError::PermissionDenied { .. } => AppError::PermissionDenied(error.to_string()),
            InfraError::Unsupported { .. } => AppError::InvalidState(error.to_string()),
            InfraError::SystemControl { .. } => AppError::Internal(error.to_string()),
            InfraError::Update { .. } => AppError::Internal(error.to_string()),
            InfraError::StorageIo { .. }
            | InfraError::Database { .. }
            | InfraError::CorruptConfiguration { .. }
            | InfraError::UnsupportedSchemaVersion { .. }
            | InfraError::Crypto { .. }
            | InfraError::Keyring { .. }
            | InfraError::VaultCorrupt { .. }
            | InfraError::VaultKeyMismatch { .. }
            | InfraError::Clipboard { .. }
            | InfraError::WakeOnLan { .. } => AppError::Storage(error.to_string()),
            InfraError::TaskJoin { .. } => AppError::Internal(error.to_string()),
        }
    }
}
