//! 目标 Endpoint 校验与身份移交收敛；身份确认只是进入配置同步的前置条件。
//!
//! @author kongweiguang

use nndesk_infrastructure::HostServiceSnapshot;

use super::{
    SNAPSHOT_ORDERING, ServiceHostClient, adopt::AdoptFlow, convergence::SnapshotApply, ipc,
    lock_unpoison, state::ConvergenceState,
};

impl ServiceHostClient {
    /// 先完成必要的身份移交，再校验目标 Endpoint；已移交快照则立即校验，绝不把随机身份当成本机。
    pub(super) async fn ensure_identity_converged(
        &self,
        current: &mut HostServiceSnapshot,
    ) -> Result<(), String> {
        if current.identity_adopted {
            self.validate_endpoint(current)?;
        } else {
            if !self.has_pending_adopt() {
                self.mark_identity_failed();
                return Err("The background system service has not confirmed this computer's identity handover yet".to_owned());
            }
            match self.adopt_pending_if_needed_locked(current).await {
                AdoptFlow::NotNeeded => {}
                AdoptFlow::Updated(updated) => {
                    *current = self.apply_identity_snapshot(*updated)?;
                }
                AdoptFlow::Restarting => {
                    self.mark_adopt_restarting();
                    let waited = ipc::wait_for_adopted_snapshot(
                        &self.pipe_name,
                        &self.expected_endpoint_id,
                        ipc::ADOPT_RESPAWN_WAIT_BUDGET,
                    )
                    .await;
                    let Some(waited) = waited else {
                        self.mark_restart_failed();
                        return Err("Timed out waiting for the system service identity handover restart; not in Ready yet".to_owned());
                    };
                    *current = self.apply_identity_snapshot(waited)?;
                }
                AdoptFlow::Failed(err) => {
                    self.mark_identity_failed();
                    return Err(err);
                }
            }
        }
        self.validate_endpoint(current)?;
        if !current.identity_adopted {
            self.mark_identity_failed();
            return Err("The background system service identity is still not confirmed; refusing to enter Ready".to_owned());
        }
        self.clear_pending_adopt();
        let mut connection = lock_unpoison(&self.connected_online);
        connection.restart_pending = false;
        connection.endpoint_rejected = false;
        connection.snapshot_verified_gen = Some(connection.connection_gen);
        connection.identity_verified_gen = Some(connection.connection_gen);
        connection.mark_identity_verified();
        Ok(())
    }

    /// 移交响应只进入身份收敛链；临时未移交快照不得覆盖对外缓存。
    fn apply_identity_snapshot(
        &self,
        snapshot: HostServiceSnapshot,
    ) -> Result<HostServiceSnapshot, String> {
        let rejected = snapshot.clone();
        match self.apply_snapshot_and_notify(snapshot, None, None, true) {
            SnapshotApply::EndpointMismatch => Err(self.endpoint_mismatch_error(&rejected)),
            SnapshotApply::DeferredAdopt(snapshot) => Ok(*snapshot),
            SnapshotApply::Applied | SnapshotApply::Stale => Ok(self.snapshot()),
        }
    }

    /// 进入 Adopt 重启等待并递增快照代次，使等待前的旧响应全部失效。
    fn mark_adopt_restarting(&self) {
        let _snapshot_guard = lock_unpoison(&self.snapshot);
        let mut connection = lock_unpoison(&self.connected_online);
        connection.mark_restarting();
        self.snapshot_epoch.fetch_add(1, SNAPSHOT_ORDERING);
    }

    /// 重启等待超时后释放保护标记，允许后续轮询携带仍保留的 pending adopt 重试。
    fn mark_restart_failed(&self) {
        let _snapshot_guard = lock_unpoison(&self.snapshot);
        let mut connection = lock_unpoison(&self.connected_online);
        connection.state = ConvergenceState::Connected;
        connection.restart_pending = false;
        connection.endpoint_rejected = false;
        connection.snapshot_verified_gen = None;
        connection.identity_verified_gen = None;
        connection.connection_failed = true;
        connection.desired.synced_config_revision = 0;
        self.snapshot_epoch.fetch_add(1, SNAPSHOT_ORDERING);
    }

    /// 校验目标 Endpoint，失败时主动降级、递增连接与快照代次并清空已验证代次，返回可展示错误。
    fn validate_endpoint(&self, snapshot: &HostServiceSnapshot) -> Result<(), String> {
        if snapshot.endpoint_id == self.expected_endpoint_id {
            return Ok(());
        }
        {
            let _snapshot_guard = lock_unpoison(&self.snapshot);
            lock_unpoison(&self.connected_online).mark_endpoint_rejected();
            self.snapshot_epoch.fetch_add(1, SNAPSHOT_ORDERING);
        }
        Err(self.endpoint_mismatch_error(snapshot))
    }

    /// 构造 Endpoint 错误文本，统一使用短标签避免日志泄漏完整身份。
    pub(super) fn endpoint_mismatch_error(&self, snapshot: &HostServiceSnapshot) -> String {
        format!(
            "Service Endpoint {} does not match target {}; refusing to treat it as online",
            snapshot.endpoint_id.short_label(),
            self.expected_endpoint_id.short_label()
        )
    }

    /// 身份失败时保留连通诊断、递增快照代次、清空已验证代次并清除已确认修订。
    fn mark_identity_failed(&self) {
        let _snapshot_guard = lock_unpoison(&self.snapshot);
        let mut connection = lock_unpoison(&self.connected_online);
        connection.state = ConvergenceState::Connected;
        connection.connection_failed = true;
        connection.endpoint_rejected = false;
        connection.snapshot_verified_gen = None;
        connection.identity_verified_gen = None;
        connection.desired.synced_config_revision = 0;
        self.snapshot_epoch.fetch_add(1, SNAPSHOT_ORDERING);
    }
}
