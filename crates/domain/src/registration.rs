//! 自建服务器账号注册领域错误：跨基础设施、桌面桥接与 UI 共享稳定分类，避免各层猜测自然语言。
//!
//! @author kongweiguang

use std::fmt;

/// 注册失败的稳定机器可读分类；`Other` 保留原始可读消息供通用错误横幅展示。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RegistrationErrorKind {
    /// 邀请码缺失、无效或已失效。
    InviteCodeInvalid,
    /// 服务端已关闭新账号注册。
    RegistrationClosed,
    /// 网络、鉴权或其他未分类失败。
    #[default]
    Other,
}

impl RegistrationErrorKind {
    /// 返回与服务端结构化错误码一致的规范标识，供诊断与回归测试断言，不参与 UI 文案拼接。
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::InviteCodeInvalid => "invite_code_invalid",
            Self::RegistrationClosed => "registration_closed",
            Self::Other => "other",
        }
    }
}

/// 跨层传递的注册错误；已知分类由 UI 统一本地化，`message` 仅作为原始诊断与 `Other` 回退。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistrationError {
    pub kind: RegistrationErrorKind,
    pub message: String,
    pub retry_after_secs: Option<u64>,
}

impl RegistrationError {
    /// 构造带稳定分类的错误，调用方不得把密码或邀请码明文写入 `message`。
    pub fn new(
        kind: RegistrationErrorKind,
        message: impl Into<String>,
        retry_after_secs: Option<u64>,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_secs,
        }
    }

    /// 将无结构分类的本地/网络错误包装为通用注册失败。
    pub fn other(message: impl Into<String>) -> Self {
        Self::new(RegistrationErrorKind::Other, message, None)
    }
}

impl From<String> for RegistrationError {
    /// 供通用有界等待辅助函数把超时等本地失败转换为通用注册错误。
    fn from(message: String) -> Self {
        Self::other(message)
    }
}

impl fmt::Display for RegistrationError {
    /// 显示原始可读消息；已知分类的面向用户文案由 UI 根据 `kind` 单独生成。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RegistrationError {}
