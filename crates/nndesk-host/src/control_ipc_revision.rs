//! 完整配置 revision 的请求校验、单调确认与快照读取。
//!
//! @author kongweiguang

use nndesk_infrastructure::HostServiceConfigPatch;

use crate::headless_host::HeadlessHostRuntime;

/// 校验版本化请求必须完整且不回退；普通旧版增量补丁返回 `None` 并保持兼容。
pub(crate) fn validate_request(
    host: &HeadlessHostRuntime,
    patch: &HostServiceConfigPatch,
) -> Result<Option<u64>, String> {
    let Some(revision) = patch.config_revision else {
        return Ok(None);
    };
    if !patch.is_complete_config_snapshot() {
        return Err(format!(
            "Rejecting a partial config that claims revision #{revision}: Versioned sync must carry a full config snapshot"
        ));
    }
    let current_revision = current(host);
    if revision < current_revision {
        return Err(format!(
            "Rejecting an expired config revision: requested #{revision}, service current #{current_revision}"
        ));
    }
    Ok(Some(revision))
}

/// 只有整份补丁全部执行成功后才调用本函数，将确认修订单调落盘。
pub(crate) fn confirm_applied(
    host: &HeadlessHostRuntime,
    revision: Option<u64>,
) -> Result<(), String> {
    let Some(revision) = revision else {
        return Ok(());
    };
    let mut prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
    if revision > prefs.config_revision {
        let mut candidate = prefs.clone();
        candidate.config_revision = revision;
        candidate.save_atomic(host.layout.root())?;
        *prefs = candidate;
    }
    Ok(())
}

/// 读取当前已确认修订；新服务即使尚未同步也返回 0，以区别于旧服务的 `None`。
pub(crate) fn current(host: &HeadlessHostRuntime) -> u64 {
    host.runtime_prefs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .config_revision
}
