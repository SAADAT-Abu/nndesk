//! 强确认凭据失败后的 desired 配置精确回滚。
//!
//! @author kongweiguang

use nndesk_infrastructure::{HostServiceConfigPatch, PatchValue};

use super::{
    ServiceHostClient, lock_unpoison,
    state::{ConvergenceState, DesiredConfigState, normalize_secret_patch},
};
use crate::runtime::WindowCommand;

impl ServiceHostClient {
    /// 强确认凭据失败后的精确回滚；有更新 revision 时仅恢复仍残留的失败凭据字段。
    ///
    /// 设计约束（A-06 / P1-02 根治）：
    /// - 恢复 checkpoint 的凭据字段后，必须将 `desired_config_revision` 推进到更高补偿修订
    ///   （`current_desired.max(revision).saturating_add(1)`），并保留
    ///   `synced_config_revision = synced_config_revision.min(revision.saturating_sub(1))`，
    ///   状态退回 `IdentityVerified`，从而强制下一次收敛把旧密码重新下发给服务并等待新修订确认后再恢复 `Ready`；
    /// - 若启动时因本地 Vault 读取异常导致 `checkpoint.config.unattended_secret_b64` 为 `Unchanged`，
    ///   必须优先采用调用方从本地事务检查点推导的 `rollback_secret_patch`（`Set` 或 `Clear`），
    ///   绝不允许回滚成 `Unchanged` 而把失败的新密码残留在系统服务上。
    pub(super) fn rollback_unattended_config(
        &self,
        revision: u64,
        patch: &HostServiceConfigPatch,
        checkpoint: DesiredConfigState,
        rollback_secret_patch: Option<PatchValue<String>>,
    ) {
        let explicit_secret_rollback = rollback_secret_patch
            .map(normalize_secret_patch)
            .filter(|p| !p.is_unchanged());
        {
            let mut connection = lock_unpoison(&self.connected_online);
            let mut restored = false;
            let current_desired = connection.desired.desired_config_revision;
            if current_desired == revision {
                connection.desired.config = checkpoint.config;
                if let Some(secret_patch) = explicit_secret_rollback {
                    connection.desired.config.unattended_secret_b64 = secret_patch;
                }
                restored = true;
            } else {
                if connection.desired.config.unattended_secret_b64 == patch.unattended_secret_b64 {
                    connection.desired.config.unattended_secret_b64 = explicit_secret_rollback
                        .unwrap_or_else(|| checkpoint.config.unattended_secret_b64.clone());
                    restored = true;
                }
                if patch.assist_auth_mode.is_some()
                    && connection.desired.config.assist_auth_mode == patch.assist_auth_mode
                {
                    connection.desired.config.assist_auth_mode = checkpoint.config.assist_auth_mode;
                    restored = true;
                }
            }
            if restored {
                connection.desired.desired_config_revision =
                    current_desired.max(revision).saturating_add(1);
                connection.desired.synced_config_revision = connection
                    .desired
                    .synced_config_revision
                    .min(revision.saturating_sub(1));
                if matches!(
                    connection.state,
                    ConvergenceState::Ready | ConvergenceState::ConfigSynchronized
                ) {
                    connection.state = ConvergenceState::IdentityVerified;
                }
                connection.retry = Default::default();
            }
        }
        let _ = self
            .window_cmd_tx
            .send(WindowCommand::RefreshConsoleSnapshots);
    }
}
