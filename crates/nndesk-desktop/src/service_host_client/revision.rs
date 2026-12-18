//! 配置 revision 确认与 Ready 最终门禁。
//!
//! @author kongweiguang

use super::{ServiceHostClient, lock_unpoison, state::ConvergenceState};
use crate::runtime::WindowCommand;

/// revision 完成结果；并发新修改会返回 Pending，旧连接响应会返回 Stale。
pub(super) enum RevisionProgress {
    Ready,
    Pending,
    Stale,
}

impl ServiceHostClient {
    /// 将已确认 revision 推进到 Ready；若期间有更新的 desired，则只记录旧 revision 并继续。
    pub(super) fn complete_revision(&self, generation: u64, revision: u64) -> RevisionProgress {
        let (progress, changed) = {
            let mut connection = lock_unpoison(&self.connected_online);
            if connection.connection_gen != generation {
                (RevisionProgress::Stale, false)
            } else {
                let before = connection.state;
                connection.desired.synced_config_revision =
                    connection.desired.synced_config_revision.max(revision);
                connection.record_success(generation, revision);
                if connection.desired.desired_config_revision == revision
                    && connection.desired.synced_config_revision >= revision
                    && matches!(
                        connection.state,
                        ConvergenceState::IdentityVerified | ConvergenceState::ConfigSynchronized
                    )
                    && !connection.restart_pending
                    && !connection.endpoint_rejected
                    && !connection.connection_failed
                {
                    connection.state = ConvergenceState::ConfigSynchronized;
                    connection.state = ConvergenceState::Ready;
                    connection.connection_failed = false;
                    (RevisionProgress::Ready, before != connection.state)
                } else {
                    if connection.state != ConvergenceState::Disconnected
                        && !connection.restart_pending
                        && !connection.endpoint_rejected
                    {
                        connection.state = ConvergenceState::IdentityVerified;
                    }
                    (RevisionProgress::Pending, before != connection.state)
                }
            }
        };
        if changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        progress
    }

    /// 无未确认修订但身份已校验时完成 Ready；重启中的状态绝不由此分支放行。
    pub(super) fn mark_ready(&self, generation: u64) {
        let changed = {
            let mut connection = lock_unpoison(&self.connected_online);
            if connection.connection_gen != generation
                || connection.restart_pending
                || connection.endpoint_rejected
                || connection.connection_failed
                || !matches!(
                    connection.state,
                    ConvergenceState::IdentityVerified | ConvergenceState::ConfigSynchronized
                )
            {
                false
            } else {
                let before = connection.state;
                connection.state = ConvergenceState::ConfigSynchronized;
                connection.state = ConvergenceState::Ready;
                before != connection.state
            }
        };
        if changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
    }
}
