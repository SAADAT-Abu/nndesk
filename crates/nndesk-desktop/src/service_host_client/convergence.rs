//! 唯一连接/身份/配置收敛入口。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    HostServiceConfigPatch, HostServiceRequest, HostServiceResponse, HostServiceSnapshot,
};
use tracing::debug;

use super::{
    ConnectionTransition, SNAPSHOT_ORDERING, ServiceHostClient, ipc, lock_unpoison,
    revision::RevisionProgress,
    state::{ConnectionState, ConvergenceState, SnapshotStamp, observable_config_matches},
};
use crate::runtime::WindowCommand;

/// 快照应用结果，区分过期响应与错误 Endpoint，避免调用方把拦截误判为普通旧帧。
pub(super) enum SnapshotApply {
    Applied,
    /// 首次移交前的临时身份快照；只用于驱动 Adopt，绝不进入对外快照缓存。
    DeferredAdopt(Box<HostServiceSnapshot>),
    Stale,
    EndpointMismatch,
}

/// 单次 `UpdateConfig` 发送错误分类，区分服务业务拒绝（可触发旧服务降级重试）与传输/协议失败。
enum UpdateConfigSendError {
    ServiceRejected(String),
    Failed(String),
}

impl ServiceHostClient {
    /// 兼容旧调用方的连接态入口；`true` 只标记传输连通，绝不能直接置 Ready。
    pub fn transition_connected_online(&self, online: bool) -> ConnectionTransition {
        let transition = self.transition_connected_online_locked(online);
        if transition.changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        transition
    }

    /// 在快照锁外更新连接态，返回真正的状态翻转而非仅在线布尔值变化；
    /// 状态发生翻转时同步递增 `snapshot_epoch`，使断线/重连前在途的旧轮询响应失效。
    fn transition_connected_online_locked(&self, online: bool) -> ConnectionTransition {
        let _snapshot_guard = lock_unpoison(&self.snapshot);
        let mut connection = lock_unpoison(&self.connected_online);
        let transition = transition_connection(&mut connection, online);
        if transition.changed {
            self.snapshot_epoch.fetch_add(1, SNAPSHOT_ORDERING);
        }
        transition
    }

    /// 仅在 `(snapshot_epoch, connection_gen)` 仍与请求发起前一致时翻转离线态，
    /// 防止旧轮询失败覆盖更新的成功变更、重连或 `endpoint_rejected` 状态。
    pub(super) fn mark_offline_if_stamp_fresh(&self, start_stamp: SnapshotStamp) -> bool {
        let transition = {
            let _snapshot_guard = lock_unpoison(&self.snapshot);
            let mut connection = lock_unpoison(&self.connected_online);
            if self.snapshot_epoch.load(SNAPSHOT_ORDERING) != start_stamp.epoch
                || connection.connection_gen != start_stamp.generation
                || connection.restart_pending
            {
                return false;
            }
            let transition = transition_connection(&mut connection, false);
            if transition.changed {
                self.snapshot_epoch.fetch_add(1, SNAPSHOT_ORDERING);
            }
            transition
        };
        if transition.changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        transition.changed
    }

    /// 成功完成一次变更回合后保活传输层并推进快照代次，但不替代完整配置确认。
    pub(super) fn mark_mutation_roundtrip_online(&self) -> ConnectionTransition {
        let transition = {
            let _snapshot_guard = lock_unpoison(&self.snapshot);
            self.snapshot_epoch.fetch_add(1, SNAPSHOT_ORDERING);
            let mut connection = lock_unpoison(&self.connected_online);
            transition_connection(&mut connection, true)
        };
        if transition.changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        transition
    }

    /// 记录用户最新完整配置意图；即使 IPC 失败或服务离线也先持久化在内存中等待收敛。
    pub(super) fn record_desired_patch(&self, patch: HostServiceConfigPatch) -> u64 {
        let revision = {
            let mut connection = lock_unpoison(&self.connected_online);
            connection.apply_desired_patch(patch)
        };
        let _ = self
            .window_cmd_tx
            .send(WindowCommand::RefreshConsoleSnapshots);
        revision
    }

    /// 统一收敛入口：调用方只提供可选的新鲜快照，状态转换全部在此完成。
    pub(super) async fn converge_entry(
        &self,
        fresh: Option<HostServiceSnapshot>,
        force: bool,
        timeout: std::time::Duration,
        fetch_first: bool,
    ) -> Result<HostServiceSnapshot, String> {
        let _guard = self.mutation_lock.lock().await;
        self.converge_locked(fresh, force, timeout, fetch_first)
            .await
    }

    /// 持有 `mutation_lock` 时执行身份移交、Endpoint 校验和完整配置 revision 收敛。
    pub(super) async fn converge_locked(
        &self,
        fresh: Option<HostServiceSnapshot>,
        force: bool,
        timeout: std::time::Duration,
        fetch_first: bool,
    ) -> Result<HostServiceSnapshot, String> {
        let has_fresh_snapshot = fresh.is_some();
        let mut current = match fresh {
            Some(snapshot) => {
                let rejected = snapshot.clone();
                match self.apply_snapshot_and_notify(snapshot, None, None, true) {
                    SnapshotApply::EndpointMismatch => {
                        return Err(self.endpoint_mismatch_error(&rejected));
                    }
                    SnapshotApply::DeferredAdopt(snapshot) => *snapshot,
                    SnapshotApply::Applied | SnapshotApply::Stale => self.snapshot(),
                }
            }
            None => self.snapshot(),
        };
        if !has_fresh_snapshot
            && (fetch_first
                || !self.is_transport_connected()
                || self.needs_fresh_identity_snapshot())
        {
            current = self.fetch_snapshot_and_apply_authoritative(timeout).await?;
        }
        self.ensure_identity_converged(&mut current).await?;

        // 最多追随数次并发修改；每轮都发送最新完整快照，避免旧增量覆盖新意图。
        for _ in 0..4 {
            let (revision, synced, mut revisioned, patch, generation, state) = {
                let connection = lock_unpoison(&self.connected_online);
                (
                    connection.desired.desired_config_revision,
                    connection.desired.synced_config_revision,
                    connection.desired.revisioned,
                    connection.desired.full_patch(),
                    connection.connection_gen,
                    connection.state,
                )
            };
            // 已确认修订绝不能因服务回读回退或回执消失而直接恢复 Ready。
            // 低修订会立即重新发送完整 desired；现代协议缺失回执则明确失败，旧版降级重新对账。
            let revision_receipt_matches = if revisioned {
                match current.config_revision {
                    Some(actual) if actual > revision => {
                        self.bump_desired_revision_floor(actual.saturating_add(1));
                        current = self.snapshot();
                        continue;
                    }
                    Some(actual) if actual < revision => {
                        self.mark_revision_unconfirmed(generation, actual, false);
                        false
                    }
                    Some(_) => true,
                    None if revision == synced => {
                        self.mark_revision_unconfirmed(generation, 0, self.allow_legacy_fallback);
                        if self.allow_legacy_fallback {
                            current = self.snapshot();
                            continue;
                        }
                        return Err("The service returned no config revision receipt; refusing to restore Ready".to_owned());
                    }
                    None => false,
                }
            } else {
                true
            };
            if revision == synced && revision_receipt_matches {
                if observable_config_matches(&current, &patch, false) {
                    if state != ConvergenceState::Ready {
                        self.mark_ready(generation);
                    }
                    if self.is_online() {
                        return Ok(self.snapshot());
                    }
                    return Err("The config revision was recorded but the identity or connection has not reached Ready yet".to_owned());
                }
                // 同修订号下若服务侧配置已漂移，先撤回已确认标记并向下走重试推送，绝不直接恢复 Ready。
                self.mark_revision_unconfirmed(generation, revision.saturating_sub(1), false);
            }

            // 旧版服务没有整份配置回读时，只有可观察字段明确匹配才允许免写；
            // 版本化服务始终走完整补丁和revision回执，防止漏同步非硬编字段。
            if !force && !revisioned && observable_config_matches(&current, &patch, true) {
                match self.complete_revision(generation, revision) {
                    RevisionProgress::Ready => return Ok(self.snapshot()),
                    RevisionProgress::Pending => {
                        current = self.snapshot();
                        continue;
                    }
                    RevisionProgress::Stale => {
                        return Err(
                            "The connection generation changed. Please retry config convergence"
                                .to_owned(),
                        );
                    }
                }
            }
            if !force && !self.retry_allowed(generation, revision) {
                return Err(
                    "Config sync is backing off; the latest revision is not confirmed yet"
                        .to_owned(),
                );
            }
            self.mark_syncing(generation);
            let wire_patch = if current.config_revision.is_none() && self.allow_legacy_fallback {
                patch.clone().into_legacy_clear_compatible()
            } else {
                patch.clone()
            };
            let send_res = match self.send_update_config_once(wire_patch, timeout).await {
                Err(UpdateConfigSendError::ServiceRejected(message))
                    if self.allow_legacy_fallback
                        && (patch.unattended_secret_b64.is_unchanged()
                            || patch.account_session_json.is_unchanged())
                        && (message.contains("版本化同步必须携带完整配置快照")
                            || message
                                .contains("Versioned sync must carry a full config snapshot")) =>
                {
                    // 旧版带 revision 服务在 Vault 异常时拒绝 Unchanged：仅关闭 revisioned 并下发适配补丁重试，
                    // 绝不把 Unchanged 转为 Clear 抹除服务侧已存密钥或会话。
                    lock_unpoison(&self.connected_online).desired.revisioned = false;
                    revisioned = false;
                    let mut legacy_patch = patch.clone().into_legacy_clear_compatible();
                    legacy_patch.config_revision = None;
                    self.send_update_config_once(legacy_patch, timeout).await
                }
                other => other,
            };
            if let Err(
                UpdateConfigSendError::ServiceRejected(message)
                | UpdateConfigSendError::Failed(message),
            ) = send_res
            {
                self.record_failure(generation, revision);
                return Err(message);
            }

            current = self
                .fetch_snapshot_and_apply_authoritative(ipc::IPC_CALL_TIMEOUT)
                .await?;
            self.ensure_identity_converged(&mut current).await?;
            let service_revision = current.config_revision;
            if revisioned {
                match service_revision {
                    Some(actual) if actual == revision => {}
                    Some(actual) if actual > revision => {
                        self.bump_desired_revision_floor(actual.saturating_add(1));
                        continue;
                    }
                    Some(actual) => {
                        self.record_failure(generation, revision);
                        return Err(format!(
                            "The revision #{actual} the service confirmed is lower than the expected #{revision}; the config has not converged"
                        ));
                    }
                    None if self.allow_legacy_fallback => {
                        // 旧服务无法提供revision回执，明确降级为旧版应答确认，不伪造协议能力。
                        lock_unpoison(&self.connected_online).desired.revisioned = false;
                    }
                    None => {
                        self.record_failure(generation, revision);
                        return Err("The service returned no config revision receipt; refusing to enter Ready".to_owned());
                    }
                }
            }
            if !observable_config_matches(&current, &patch, false) {
                self.record_failure(generation, revision);
                return Err("The config the service read back does not match the full expected snapshot; refusing to enter Ready".to_owned());
            }
            match self.complete_revision(generation, revision) {
                RevisionProgress::Ready => return Ok(self.snapshot()),
                RevisionProgress::Pending => current = self.snapshot(),
                RevisionProgress::Stale => {
                    return Err(
                        "The connection generation changed. Please retry config convergence"
                            .to_owned(),
                    );
                }
            }
        }
        Err("The config could not converge under concurrent changes. Please retry later".to_owned())
    }

    /// 后台轮询与手动刷新共用的单次入口；锁忙时只应用只读快照，不并发 Adopt 或写配置。
    pub(super) async fn refresh_snapshot_once(&self) -> bool {
        let start_stamp = self.capture_snapshot_stamp();
        let fresh =
            match ipc::get_snapshot(&self.pipe_name, std::time::Duration::from_millis(900)).await {
                Ok(snapshot) => snapshot,
                Err(_) => {
                    self.mark_offline_if_stamp_fresh(start_stamp);
                    return false;
                }
            };
        let Ok(_guard) = self.mutation_lock.clone().try_lock_owned() else {
            return match self.apply_snapshot_and_notify(
                fresh,
                Some(start_stamp.epoch),
                Some(start_stamp.generation),
                true,
            ) {
                SnapshotApply::EndpointMismatch => false,
                SnapshotApply::Stale => !lock_unpoison(&self.connected_online).endpoint_rejected,
                SnapshotApply::Applied | SnapshotApply::DeferredAdopt(_) => true,
            };
        };
        // 在进入收敛前先做 `(snapshot_epoch, connection_gen)` 校验；
        // 锁外等待期间跨越 `endpoint_rejected` 或重连的旧响应在此被丢弃，绝不覆盖新状态。
        let mut deferred_adopt = None;
        match self.apply_snapshot_and_notify(
            fresh,
            Some(start_stamp.epoch),
            Some(start_stamp.generation),
            true,
        ) {
            SnapshotApply::Stale => {
                return !lock_unpoison(&self.connected_online).endpoint_rejected;
            }
            SnapshotApply::EndpointMismatch => return false,
            SnapshotApply::DeferredAdopt(snapshot) => deferred_adopt = Some(*snapshot),
            SnapshotApply::Applied => {}
        }
        match self
            .converge_locked(deferred_adopt, false, ipc::IPC_CALL_TIMEOUT, false)
            .await
        {
            Ok(_) => true,
            Err(err) => {
                debug!("Background config convergence has not finished yet: {err}");
                !lock_unpoison(&self.connected_online).endpoint_rejected
            }
        }
    }

    /// 启动后台轻量轮询；所有轮询都经 `refresh_snapshot_once` 进入同一收敛入口。
    pub(super) fn spawn_background_poller(self: &std::sync::Arc<Self>) {
        let client = std::sync::Arc::clone(self);
        let cancel = self.poll_cancel.clone();
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(ipc::SNAPSHOT_POLL_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let _ = client.refresh_snapshot_once().await;
                    }
                }
            }
        });
    }

    /// 进入配置发送态；重启标记未清除时绝不调用此方法跳过身份等待。
    fn mark_syncing(&self, generation: u64) {
        let mut connection = lock_unpoison(&self.connected_online);
        if connection.connection_gen == generation
            && connection.state != ConvergenceState::Disconnected
            && !connection.restart_pending
        {
            connection.state = ConvergenceState::IdentityVerified;
            connection.connection_failed = false;
        }
    }

    /// 服务修订回退或回执消失时撤回已确认标记；旧版降级必须重新完成可观察字段对账。
    ///
    /// 设计约束：绝不在此处无条件清空 `retry` 退避状态，否则每次后台轮询都会把连续失败积累的
    /// 指数退避窗口抹零，导致持久拒绝下每秒高频轰击控制管道；仅当 `(connection_gen, revision)` 变化、
    /// 新修改入队或收敛成功时才重置退避。
    fn mark_revision_unconfirmed(
        &self,
        generation: u64,
        confirmed_floor: u64,
        legacy_fallback: bool,
    ) {
        let changed = {
            let mut connection = lock_unpoison(&self.connected_online);
            if connection.connection_gen != generation {
                false
            } else {
                let before = connection.snapshot();
                connection.desired.synced_config_revision = connection
                    .desired
                    .synced_config_revision
                    .min(confirmed_floor);
                if legacy_fallback {
                    connection.desired.revisioned = false;
                }
                if connection.state != ConvergenceState::Disconnected && !connection.restart_pending
                {
                    connection.state = ConvergenceState::IdentityVerified;
                }
                before != connection.snapshot()
            }
        };
        if changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
    }

    /// 检查当前连接代次是否因 Endpoint 拒绝或尚未核验而必须重新拉取新鲜服务快照。
    fn needs_fresh_identity_snapshot(&self) -> bool {
        lock_unpoison(&self.connected_online).needs_fresh_identity_snapshot()
    }

    /// 服务出现更新revision时抬高本地单调目标，避免旧完整快照覆盖新配置。
    ///
    /// 设计约束：仅当连接仍处于在线且未进入 `restart_pending` / `endpoint_rejected` 时推进，
    /// 防止断线重连竞态下在已断开或已拒绝状态上误推进期望修订或恢复连通态。
    fn bump_desired_revision_floor(&self, floor: u64) {
        let mut connection = lock_unpoison(&self.connected_online);
        if connection.state != ConvergenceState::Disconnected
            && !connection.restart_pending
            && !connection.endpoint_rejected
            && connection.desired.desired_config_revision < floor
        {
            connection.desired.desired_config_revision = floor;
            connection.state = ConvergenceState::IdentityVerified;
            connection.retry = Default::default();
        }
    }

    /// 判断后台退避窗口，_keys 包含连接代次和配置revision。
    fn retry_allowed(&self, generation: u64, revision: u64) -> bool {
        lock_unpoison(&self.connected_online).retry_allowed(generation, revision)
    }

    /// 记录失败并保留 desired，供后续轮询自动重试。
    fn record_failure(&self, generation: u64, revision: u64) {
        lock_unpoison(&self.connected_online).record_failure(generation, revision);
    }

    /// 发送单次 `UpdateConfig` 控制面请求并统一归类响应，便于降级重试与主路径共享错误处理。
    async fn send_update_config_once(
        &self,
        wire_patch: HostServiceConfigPatch,
        timeout: std::time::Duration,
    ) -> Result<(), UpdateConfigSendError> {
        let start_stamp = self.capture_snapshot_stamp();
        match ipc::send_request(
            &self.pipe_name,
            &HostServiceRequest::UpdateConfig(wire_patch),
            timeout,
        )
        .await
        {
            Ok(HostServiceResponse::Ok) => {
                self.mark_mutation_roundtrip_online();
                Ok(())
            }
            Ok(HostServiceResponse::Error { message }) => {
                Err(UpdateConfigSendError::ServiceRejected(message))
            }
            Ok(other) => Err(UpdateConfigSendError::Failed(format!(
                "Syncing the config to the system service returned an abnormal response: {other:?}"
            ))),
            Err(err) => {
                self.mark_offline_if_stamp_fresh(start_stamp);
                Err(UpdateConfigSendError::Failed(format!(
                    "Failed to sync the config to the system service: {err}"
                )))
            }
        }
    }
}

/// 对连接状态执行传输层切换，返回包含前状态和真正翻转的结果。
fn transition_connection(connection: &mut ConnectionState, online: bool) -> ConnectionTransition {
    let before = connection.state;
    let prev_online = before == ConvergenceState::Ready;
    if !online && connection.restart_pending {
        return ConnectionTransition {
            prev_online,
            changed: false,
        };
    }
    if online {
        connection.mark_transport_connected();
    } else {
        connection.mark_disconnected();
    }
    ConnectionTransition {
        prev_online,
        changed: before != connection.state,
    }
}

#[cfg(test)]
#[path = "../../tests/units/service_convergence_floor.rs"]
mod floor_tests;
