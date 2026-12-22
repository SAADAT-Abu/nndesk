//! 权威快照受理、首次待移交快照隔离与重启期旧帧过滤。
//!
//! @author kongweiguang

use nndesk_infrastructure::HostServiceSnapshot;

use super::{
    SNAPSHOT_ORDERING, ServiceHostClient, convergence::SnapshotApply, ipc, lock_unpoison,
    state::ConvergenceState,
};
use crate::runtime::WindowCommand;

impl ServiceHostClient {
    /// 应用权威快照；严格按 `(snapshot_epoch, connection_gen)` 隔离过期轮询响应，
    /// 并将首次待移交快照、重启期旧 Worker 快照与真正的 Endpoint 拒绝分流处理。
    pub(super) fn apply_snapshot_and_notify(
        &self,
        fresh: HostServiceSnapshot,
        expected_epoch: Option<u64>,
        expected_gen: Option<u64>,
        mark_connected: bool,
    ) -> SnapshotApply {
        let has_pending_adopt = self.has_pending_adopt();
        let (
            incoming_changed,
            console_changed,
            connection_changed,
            endpoint_mismatch,
            deferred_adopt,
        ) = {
            let mut snapshot_guard = lock_unpoison(&self.snapshot);
            let mut connection = lock_unpoison(&self.connected_online);
            if let Some(expected) = expected_epoch
                && self.snapshot_epoch.load(SNAPSHOT_ORDERING) != expected
            {
                return SnapshotApply::Stale;
            }
            if let Some(expected) = expected_gen
                && connection.connection_gen != expected
            {
                return SnapshotApply::Stale;
            }
            if connection.restart_pending
                && (fresh.endpoint_id != self.expected_endpoint_id || !fresh.identity_adopted)
            {
                // Adopt 重启期间的旧 Worker/临时身份不得污染缓存、代次或 Endpoint 拒绝标记。
                return SnapshotApply::Stale;
            }
            let defer_first_adopt = fresh.endpoint_id != self.expected_endpoint_id
                && !fresh.identity_adopted
                && has_pending_adopt;
            if fresh.endpoint_id != self.expected_endpoint_id && !defer_first_adopt {
                let before = connection.state;
                connection.mark_endpoint_rejected();
                self.snapshot_epoch.fetch_add(1, SNAPSHOT_ORDERING);
                (false, false, before != connection.state, true, None)
            } else if defer_first_adopt {
                let before = connection.snapshot();
                if mark_connected && !connection.restart_pending {
                    connection.state = ConvergenceState::Connected;
                    connection.connection_failed = false;
                    connection.endpoint_rejected = false;
                    connection.snapshot_verified_gen = None;
                    connection.identity_verified_gen = None;
                    connection.desired.synced_config_revision = 0;
                }
                let changed = before != connection.snapshot();
                if changed {
                    self.snapshot_epoch.fetch_add(1, SNAPSHOT_ORDERING);
                }
                (false, false, changed, false, Some(fresh))
            } else {
                let inc_changed = snapshot_guard.incoming_controllers != fresh.incoming_controllers;
                let con_changed = snapshot_guard.endpoint_id != fresh.endpoint_id
                    || snapshot_guard.current_pin != fresh.current_pin
                    || snapshot_guard.relay_connected != fresh.relay_connected
                    || snapshot_guard.relay_url != fresh.relay_url
                    || snapshot_guard.host_name != fresh.host_name
                    || snapshot_guard.hardware_codec != fresh.hardware_codec
                    || snapshot_guard.config_revision != fresh.config_revision
                    || snapshot_guard.assist_auth_mode != fresh.assist_auth_mode
                    || snapshot_guard.allow_same_account != fresh.allow_same_account
                    || snapshot_guard.unattended_password_configured
                        != fresh.unattended_password_configured;
                *snapshot_guard = fresh.clone();
                self.snapshot_epoch.fetch_add(1, SNAPSHOT_ORDERING);
                let before = connection.state;
                connection.endpoint_rejected = false;
                if mark_connected {
                    connection.mark_transport_connected();
                    connection.snapshot_verified_gen = Some(connection.connection_gen);
                    if !fresh.identity_adopted {
                        connection.identity_verified_gen = None;
                        if matches!(
                            connection.state,
                            ConvergenceState::IdentityVerified
                                | ConvergenceState::ConfigSynchronized
                                | ConvergenceState::Ready
                        ) {
                            connection.state = ConvergenceState::Connected;
                            connection.desired.synced_config_revision = 0;
                        }
                    } else {
                        connection.identity_verified_gen = Some(connection.connection_gen);
                    }
                }
                (
                    inc_changed,
                    con_changed,
                    before != connection.state,
                    false,
                    None,
                )
            }
        };
        if endpoint_mismatch {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
            return SnapshotApply::EndpointMismatch;
        }
        if let Some(snapshot) = deferred_adopt {
            if connection_changed {
                let _ = self
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            }
            return SnapshotApply::DeferredAdopt(Box::new(snapshot));
        }
        if incoming_changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::SyncIncomingHostState);
        }
        if console_changed || connection_changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        SnapshotApply::Applied
    }

    /// 读取并应用一份权威快照，供收敛主路径与重测等操作使用；
    /// 若往返期间连接代次已变化（例如发生重连或并发 `endpoint_rejected`），拒绝退回陈旧缓存快照。
    pub(super) async fn fetch_snapshot_and_apply_authoritative(
        &self,
        timeout: std::time::Duration,
    ) -> Result<HostServiceSnapshot, String> {
        let start_stamp = self.capture_snapshot_stamp();
        match ipc::get_snapshot(&self.pipe_name, timeout).await {
            Ok(snapshot) => {
                let rejected = snapshot.clone();
                match self.apply_snapshot_and_notify(
                    snapshot,
                    None,
                    Some(start_stamp.generation),
                    true,
                ) {
                    SnapshotApply::EndpointMismatch => Err(self.endpoint_mismatch_error(&rejected)),
                    SnapshotApply::Stale => Err("The connection generation changed; refusing to adopt an expired service snapshot".to_owned()),
                    SnapshotApply::DeferredAdopt(snapshot) => Ok(*snapshot),
                    SnapshotApply::Applied => Ok(self.snapshot()),
                }
            }
            Err(err) => {
                self.mark_offline_if_stamp_fresh(start_stamp);
                Err(format!("Failed to read the system service snapshot: {err}"))
            }
        }
    }
}
