//! Parsing of the self-hosted server's unified error envelope and stable registration
//! classification.
//!
//! @author kongweiguang

use nndesk_domain::RegistrationErrorKind;
use reqwest::StatusCode;
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct ApiErrorEnvelope {
    error: ApiErrorDetail,
}

#[derive(Deserialize)]
pub(super) struct ApiErrorDetail {
    code: String,
    message: String,
    pub(super) retry_after_secs: Option<u64>,
}

/// HTTP layer errors are converted into domain errors at the registration interface boundary; other
/// interfaces keep consuming only `message`.
#[derive(Clone, Debug)]
pub(super) struct ServerRequestError {
    pub(super) message: String,
    pub(super) registration_kind: Option<RegistrationErrorKind>,
    pub(super) retry_after_secs: Option<u64>,
}

impl ServerRequestError {
    /// Builds a local error for when no HTTP response was received yet.
    pub(super) fn local(message: String) -> Self {
        Self {
            message,
            registration_kind: None,
            retry_after_secs: None,
        }
    }
}

/// Parses the unified error envelope, keeping the stable registration classification and retry
/// time; old non-JSON 403s are recognized for compatibility only once at the boundary.
pub(super) fn parse_server_error(status: StatusCode, body: &[u8]) -> ServerRequestError {
    if let Ok(env) = serde_json::from_slice::<ApiErrorEnvelope>(body) {
        let kind = classify_registration_error(&env.error.code, &env.error.message, status);
        let message = if kind.is_some() {
            env.error.message
        } else if let Some(retry) = env.error.retry_after_secs {
            format!(
                "{} (error code: {}, retry in {} seconds)",
                env.error.message, env.error.code, retry
            )
        } else {
            format!("{} ({})", env.error.message, env.error.code)
        };
        return ServerRequestError {
            message,
            registration_kind: kind,
            retry_after_secs: env.error.retry_after_secs,
        };
    }
    let raw = String::from_utf8_lossy(body);
    let kind = (status == StatusCode::FORBIDDEN)
        .then(|| classify_registration_error("", &raw, status))
        .flatten();
    ServerRequestError {
        message: if kind.is_some() {
            raw.into_owned()
        } else {
            format!(
                "The self-hosted server returned an unexpected status HTTP {}",
                status.as_u16()
            )
        },
        registration_kind: kind,
        retry_after_secs: None,
    }
}

/// Recognizes structured registration error codes; natural-language Chinese text is only used for
/// compatibility with old 403s without an error code, and no string matching leaks to the UI layer.
fn classify_registration_error(
    code: &str,
    message: &str,
    status: StatusCode,
) -> Option<RegistrationErrorKind> {
    match code.trim().to_ascii_lowercase().as_str() {
        "invite_code_invalid" => return Some(RegistrationErrorKind::InviteCodeInvalid),
        "registration_closed" => return Some(RegistrationErrorKind::RegistrationClosed),
        _ => {}
    }
    if status != StatusCode::FORBIDDEN || !code.trim().is_empty() {
        return None;
    }
    let lower = message.to_ascii_lowercase();
    if message.contains("邀请码无效")
        || message.contains("邀请码缺失")
        || lower.contains("invalid invite code")
        || lower.contains("invite code missing")
        || lower.contains("missing invite code")
    {
        Some(RegistrationErrorKind::InviteCodeInvalid)
    } else if message.contains("注册已关闭")
        || message.contains("已关闭新账号注册")
        || lower.contains("registration closed")
        || lower.contains("registration is closed")
    {
        Some(RegistrationErrorKind::RegistrationClosed)
    } else {
        None
    }
}
