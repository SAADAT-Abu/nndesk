//! 强确认凭据失败后的 desired 配置精确回滚。
//!
//! @author kongweiguang

use nndesk_infrastructure::HostServiceConfigPatch;

use super::{
    ServiceHostClient, lock_unpoison,
    state::{ConvergenceState, DesiredConfigState},
};
use crate::runtime::WindowCommand;

impl ServiceHostClient {
    /// 强确认凭据失败后的精确回滚；有更新 revision 时仅恢复仍残留的失败凭据字段。
    pub(super) fn rollback_unattended_config(
        &self,
        revision: u64,
        patch: &HostServiceConfigPatch,
        checkpoint: DesiredConfigState,
    ) {
        {
            let mut connection = lock_unpoison(&self.connected_online);
            let mut restored = false;
            if connection.desired.desired_config_revision == revision {
                connection.desired = checkpoint.clone();
                restored = true;
            } else {
                if connection.desired.config.unattended_secret_b64 == patch.unattended_secret_b64 {
                    connection.desired.config.unattended_secret_b64 =
                        checkpoint.config.unattended_secret_b64.clone();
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
