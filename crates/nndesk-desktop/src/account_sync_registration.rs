//! 自建服务器注册策略只读探测与邀请码注册用例。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_domain::RegistrationError;
use nndesk_ui::{AccountSessionSnapshot, RegistrationMode, ServerProbeResult};

use super::AccountSyncManager;
use crate::server_client::ServerApiClient;

impl AccountSyncManager {
    /// 只读探测自建服务器注册策略（`GET /api/v1/health`），不写回证书提示/中继偏好也不改动会话。
    pub async fn probe_server_registration_policy(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let (health, latency_ms) = self.api.health(server_url).await?;
        let effective_qad_port =
            health.effective_qad_port_for(health.relay_url.as_deref().unwrap_or_default());
        let registration_mode = RegistrationMode::parse(&health.registration_mode);
        let relay_status = match (&health.relay_url, effective_qad_port) {
            (Some(url), Some(port)) => {
                format!("Self-hosted relay ready: {url} (QAD UDP {port})")
            }
            (Some(url), None) => format!("Self-hosted relay ready: {url}"),
            (None, _) => "Directory only mode (built-in relay not enabled)".to_owned(),
        };
        Ok(ServerProbeResult {
            latency_ms,
            relay_status,
            relay_url: health.relay_url,
            relay_quic_port: effective_qad_port,
            registration_mode,
            embedded_relay_enabled: health.embedded_relay_enabled,
        })
    }

    /// 登录自建服务器账号：加密落盘 Token、同步中继地址、绑定本机设备并拉取账号设备清单。
    pub async fn login(
        self: &Arc<Self>,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let normalized_url = ServerApiClient::normalize_base_url(server_url)?;
        let auth = self.api.login(&normalized_url, username, password).await?;
        self.finish_auth_session(normalized_url, auth.user.username, auth.token)
            .await
    }

    /// 在自建服务器注册新账号并直接完成登录、设备注册与同步。
    /// 邀请码仅做空白裁剪与空串过滤并直接透传，绝不记录明文密码或邀请码日志。
    pub async fn register(
        self: &Arc<Self>,
        server_url: &str,
        username: &str,
        password: &str,
        invite_code: Option<&str>,
    ) -> Result<AccountSessionSnapshot, RegistrationError> {
        let normalized_url =
            ServerApiClient::normalize_base_url(server_url).map_err(RegistrationError::other)?;
        let normalized_invite = invite_code.map(str::trim).filter(|code| !code.is_empty());
        let auth = self
            .api
            .register(&normalized_url, username, password, normalized_invite)
            .await?;
        self.finish_auth_session(normalized_url, auth.user.username, auth.token)
            .await
            .map_err(RegistrationError::other)
    }
}
