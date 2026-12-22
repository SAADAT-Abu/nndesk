//! 首次身份移交与延迟 AdoptAndSync；只产出身份结果，不直接修改 Ready 状态。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_infrastructure::{HostServiceRequest, HostServiceResponse, HostServiceSnapshot};

use super::{ServiceHostClient, ipc, lock_unpoison};

/// 身份移交分支结果；`Restarting` 必须由收敛层继续等待新 Worker，不能当作成功在线。
pub(super) enum AdoptFlow {
    NotNeeded,
    Restarting,
    Updated(Box<HostServiceSnapshot>),
    Failed(String),
}

impl ServiceHostClient {
    /// 是否仍持有待补完的首次身份移交载荷。
    pub(super) fn has_pending_adopt(&self) -> bool {
        lock_unpoison(&self.pending_adopt).is_some()
    }

    /// 仅在目标 Endpoint 与身份同时确认后清空待移交缓存。
    pub(super) fn clear_pending_adopt(&self) {
        *lock_unpoison(&self.pending_adopt) = None;
    }

    /// 在持有 `mutation_lock` 时执行延迟身份移交，并把最新完整期望配置一起交给服务。
    pub(super) async fn adopt_pending_if_needed_locked(
        &self,
        snapshot: &HostServiceSnapshot,
    ) -> AdoptFlow {
        if snapshot.identity_adopted {
            if snapshot.endpoint_id == self.expected_endpoint_id {
                self.clear_pending_adopt();
                return AdoptFlow::NotNeeded;
            }
            return AdoptFlow::Failed(format!(
                "Service Endpoint {} does not match target {}; refusing the identity handover confirmation",
                snapshot.endpoint_id.short_label(),
                self.expected_endpoint_id.short_label()
            ));
        }
        let pending = lock_unpoison(&self.pending_adopt).clone();
        let Some(mut payload) = pending else {
            return AdoptFlow::NotNeeded;
        };
        // 重装或未清理状态目录时服务端可能保留更高 `config_revision`：在发送 `AdoptAndSync` 前将期望修订
        // 抬高至严格大于服务端已确认修订，保证单调修订不变量在跨重装/再移交场景下持续成立；
        // 同时与后续 `UpdateConfig` 共用同一份完整 `desired`，避免只携带硬编偏好。
        payload.config = {
            let mut connection = lock_unpoison(&self.connected_online);
            if connection.desired.revisioned
                && let Some(service_rev) = snapshot.config_revision
                && service_rev >= connection.desired.desired_config_revision
            {
                connection.desired.desired_config_revision = service_rev.saturating_add(1);
                connection.retry = Default::default();
            }
            connection.desired.full_patch()
        };
        *lock_unpoison(&self.pending_adopt) = Some(payload.clone());
        let mut wire_payload = payload.clone();
        if snapshot.config_revision.is_none() && self.allow_legacy_fallback {
            wire_payload.config = wire_payload.config.into_legacy_clear_compatible();
        }
        let send_res = match ipc::send_request(
            &self.pipe_name,
            &HostServiceRequest::AdoptAndSync(wire_payload.clone()),
            Duration::from_secs(3),
        )
        .await
        {
            Ok(HostServiceResponse::Error { message })
                if self.allow_legacy_fallback
                    && (wire_payload.config.unattended_secret_b64.is_unchanged()
                        || wire_payload.config.account_session_json.is_unchanged())
                    && (message.contains("版本化同步必须携带完整配置快照")
                        || message
                            .contains("Versioned sync must carry a full config snapshot")) =>
            {
                // 旧版带 revision 服务在 Vault 异常时拒绝 Unchanged：仅关闭 revisioned 并降级适配补丁重试。
                lock_unpoison(&self.connected_online).desired.revisioned = false;
                let mut legacy_payload = payload;
                legacy_payload.config = legacy_payload.config.into_legacy_clear_compatible();
                legacy_payload.config.config_revision = None;
                ipc::send_request(
                    &self.pipe_name,
                    &HostServiceRequest::AdoptAndSync(legacy_payload),
                    Duration::from_secs(3),
                )
                .await
            }
            other => other,
        };
        match send_res {
            Ok(HostServiceResponse::AdoptedRestarting) => AdoptFlow::Restarting,
            Ok(HostServiceResponse::Snapshot(updated)) => AdoptFlow::Updated(updated),
            Ok(HostServiceResponse::Error { message }) => AdoptFlow::Failed(message),
            Ok(other) => AdoptFlow::Failed(format!(
                "The system service returned an unexpected AdoptAndSync result: {other:?}"
            )),
            Err(err) => AdoptFlow::Failed(format!(
                "Failed to send AdoptAndSync to the system service: {err}"
            )),
        }
    }
}
