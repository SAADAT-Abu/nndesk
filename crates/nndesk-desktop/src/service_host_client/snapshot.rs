//! 权威快照受理、首次待移交快照隔离与重启期旧帧过滤。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use nndesk_infrastructure::HostServiceSnapshot;

use super::{
    ServiceHostClient, convergence::SnapshotApply, ipc, lock_unpoison, state::ConvergenceState,
};
use crate::runtime::WindowCommand;

impl ServiceHostClient {
    /// 应用权威快照；首次待移交快照和重启期旧 Worker 快照与真正的 Endpoint 拒绝严格分流。
    pub(super) fn apply_snapshot_and_notify(
        &self,
        fresh: HostServiceSnapshot,
        expected_epoch: Option<u64>,
        mark_connected: bool,
    ) -> SnapshotApply {
        let (
            incoming_changed,
            console_changed,
            connection_changed,
            endpoint_mismatch,
            deferred_adopt,
        ) = {
            let mut snapshot_guard = lock_unpoison(&self.snapshot);
            if let Some(expected) = expected_epoch
                && self.snapshot_epoch.load(Ordering::SeqCst) != expected
            {
                return SnapshotApply::Stale;
            }
            if lock_unpoison(&self.connected_online).restart_pending
                && (fresh.endpoint_id != self.expected_endpoint_id || !fresh.identity_adopted)
            {
                // Adopt 重启期间的旧 Worker/临时身份不得污染缓存、代次或 Endpoint 拒绝标记。
                return SnapshotApply::Stale;
            }
            let defer_first_adopt = fresh.endpoint_id != self.expected_endpoint_id
                && !fresh.identity_adopted
                && self.has_pending_adopt();
            if fresh.endpoint_id != self.expected_endpoint_id && !defer_first_adopt {
                let mut connection = lock_unpoison(&self.connected_online);
                let before = connection.state;
                if before != ConvergenceState::Disconnected {
                    connection.connection_gen = connection.connection_gen.saturating_add(1);
                }
                connection.state = ConvergenceState::Connected;
                connection.connection_failed = true;
                connection.restart_pending = false;
                connection.endpoint_rejected = true;
                connection.desired.synced_config_revision = 0;
                (false, false, before != connection.state, true, None)
            } else if defer_first_adopt {
                let mut connection = lock_unpoison(&self.connected_online);
                let before = connection.snapshot();
                if mark_connected && !connection.restart_pending {
                    connection.state = ConvergenceState::Connected;
                    connection.connection_failed = false;
                    connection.endpoint_rejected = false;
                    connection.desired.synced_config_revision = 0;
                }
                (
                    false,
                    false,
                    before != connection.snapshot(),
                    false,
                    Some(fresh),
                )
            } else {
                let inc_changed = snapshot_guard.incoming_controllers != fresh.incoming_controllers;
                let con_changed = snapshot_guard.endpoint_id != fresh.endpoint_id
                    || snapshot_guard.current_pin != fresh.current_pin
                    || snapshot_guard.relay_connected != fresh.relay_connected
                    || snapshot_guard.relay_url != fresh.relay_url
                    || snapshot_guard.host_name != fresh.host_name
                    || snapshot_guard.hardware_codec != fresh.hardware_codec
                    || snapshot_guard.config_revision != fresh.config_revision;
                *snapshot_guard = fresh.clone();
                self.snapshot_epoch.fetch_add(1, Ordering::SeqCst);
                let mut connection = lock_unpoison(&self.connected_online);
                let before = connection.state;
                connection.endpoint_rejected = false;
                if mark_connected {
                    connection.mark_transport_connected();
                    if !fresh.identity_adopted
                        && matches!(
                            connection.state,
                            ConvergenceState::IdentityVerified
                                | ConvergenceState::ConfigSynchronized
                                | ConvergenceState::Ready
                        )
                    {
                        connection.state = ConvergenceState::Connected;
                        connection.desired.synced_config_revision = 0;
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

    /// 读取并应用一份快照，供重测等已完成自身请求的操作使用；不绕过后续收敛入口。
    pub(super) async fn fetch_snapshot_and_apply_authoritative(
        &self,
        timeout: std::time::Duration,
    ) -> Result<HostServiceSnapshot, String> {
        let start_epoch = self.snapshot_epoch.load(Ordering::SeqCst);
        match ipc::get_snapshot(&self.pipe_name, timeout).await {
            Ok(snapshot) => {
                let rejected = snapshot.clone();
                match self.apply_snapshot_and_notify(snapshot, None, true) {
                    SnapshotApply::EndpointMismatch => Err(self.endpoint_mismatch_error(&rejected)),
                    SnapshotApply::DeferredAdopt(snapshot) => Ok(*snapshot),
                    SnapshotApply::Applied | SnapshotApply::Stale => Ok(self.snapshot()),
                }
            }
            Err(err) => {
                self.mark_offline_if_epoch_fresh(start_epoch);
                Err(format!("读取系统服务快照失败：{err}"))
            }
        }
    }
}
