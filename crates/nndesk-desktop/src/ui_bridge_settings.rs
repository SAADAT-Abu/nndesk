//! 核心设置乐观保存、中继热切换与后台服务配置同步。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::{
    storage::{AppSettings, SettingsStore},
    transport::{LanDiscovery, RelayPolicy},
};
use nndesk_transport::{CustomRelayHint, validate_relay_policy};
use tracing::warn;

use super::{DesktopUiBridge, await_off_gui};
use crate::{
    runtime::PendingSettingsSave,
    session_bridge::is_real_gui_thread,
    shared_peer::{current_device_os, resolve_effective_device_name},
};

impl DesktopUiBridge {
    /// 保存设置并应用自定义中继、自启动与主题广播（GPUI 主线程乐观零阻塞，测试线程确定性落盘）。
    ///
    /// 设计约束（O-01 根治）：GUI 线程在检查修订与更新乐观缓存的同时同步将任务按 FIFO 压入
    /// `settings_save_queue`，后台任务在 `settings_save_lock` 串行锁保护下按序落盘；
    /// 仅当 `saved.revision >= cached.revision` 时回写缓存，写入失败则从磁盘重读权威配置自愈，
    /// 彻底消除并发 `spawn` 乱序竞争造成的静默丢配置与假 revision 死锁。
    pub(super) fn save_settings_impl(
        &self,
        mut draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        draft.device_name = resolve_effective_device_name(&draft.device_name);
        validate_relay_policy(&draft.relay_policy).map_err(|err| err.to_string())?;
        draft
            .access_policy
            .validate()
            .map_err(|err| err.to_string())?;
        draft
            .default_profile
            .validate()
            .map_err(|err| err.to_string())?;

        if is_real_gui_thread() {
            let prev_cached = {
                let _queue = self
                    .runtime
                    .settings_save_queue
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let cached = self
                    .runtime
                    .cached_settings
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if cached.revision != expected_revision {
                    return Err(format!(
                        "设置修订号冲突：期望 #{expected_revision}，当前 #{}",
                        cached.revision
                    ));
                }
                cached.clone()
            };
            self.runtime
                .account_sync
                .update_base_policy_and_name_with_service_sync(
                    draft.access_policy.clone(),
                    draft.device_name.clone(),
                    false,
                )?;
            let optimistic = {
                let mut queue = self
                    .runtime
                    .settings_save_queue
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let mut cached = self
                    .runtime
                    .cached_settings
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if cached.revision != expected_revision {
                    let _ = self
                        .runtime
                        .account_sync
                        .update_base_policy_and_name_with_service_sync(
                            prev_cached.access_policy.clone(),
                            prev_cached.device_name.clone(),
                            false,
                        );
                    self.runtime
                        .host_orchestrator
                        .update_host_name(&prev_cached.device_name);
                    return Err(format!(
                        "设置修订号冲突：期望 #{expected_revision}，当前 #{}",
                        cached.revision
                    ));
                }
                let mut optimistic = draft.clone();
                optimistic.revision = expected_revision.saturating_add(1);
                *cached = optimistic.clone();
                queue.push_back(PendingSettingsSave {
                    draft,
                    expected_revision,
                    prev_launch_on_startup: prev_cached.launch_on_startup,
                });
                optimistic
            };
            self.runtime
                .notify_theme_changed(optimistic.theme, optimistic.reduce_motion);

            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                rt.wait_for_settings_saves_idle().await;
            });
            return Ok(optimistic);
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(10),
            async move {
                let _save_guard = rt.settings_save_lock.lock().await;
                rt.drain_settings_save_queue_locked().await;
                let prev_auto_start = rt.cached_settings().launch_on_startup;
                let auto_start_changed = prev_auto_start != draft.launch_on_startup;
                if auto_start_changed {
                    let prefs = Arc::clone(&rt.prefs);
                    let next_auto = draft.launch_on_startup;
                    tokio::task::spawn_blocking(move || prefs.apply_auto_start(next_auto))
                        .await
                        .map_err(|err| format!("后台执行开机自启同步任务异常：{err}"))??;
                }
                let saved = match rt
                    .settings_store
                    .save_if_revision_matches(&draft, expected_revision)
                    .await
                {
                    Ok(saved) => saved,
                    Err(err) => {
                        if auto_start_changed {
                            let prefs = Arc::clone(&rt.prefs);
                            if let Err(rollback_err) = tokio::task::spawn_blocking(move || {
                                prefs.apply_auto_start(prev_auto_start)
                            })
                            .await
                            .map_err(|e| format!("回滚开机自启同步任务异常：{e}"))
                            .and_then(|r| r)
                            {
                                warn!("设置写盘失败后回滚开机自启状态失败：{rollback_err}");
                            }
                        }
                        return Err(err.to_string());
                    }
                };
                rt.update_cached_settings_if_not_stale(&saved);
                rt.host_orchestrator.update_host_name(&saved.device_name);
                let relay_hint = match &saved.relay_policy {
                    RelayPolicy::Custom(urls) => rt.account_sync.custom_relay_hint_for(urls),
                    _ => CustomRelayHint::default(),
                };
                rt.endpoint
                    .apply_relay_policy_with_hint(saved.relay_policy.clone(), relay_hint)
                    .await
                    .map_err(|err| err.to_string())?;
                rt.account_sync
                    .update_base_policy_and_name_with_service_sync(
                        saved.access_policy.clone(),
                        saved.device_name.clone(),
                        false,
                    )?;
                if let Some(ref svc) = rt.service_host {
                    svc.update_config(nndesk_infrastructure::HostServiceConfigPatch {
                        device_name: Some(saved.device_name.clone()),
                        relay_policy: Some(saved.relay_policy.clone()),
                        access_policy: Some(saved.access_policy.clone()),
                        enable_lan_discovery: Some(saved.enable_lan_discovery),
                        ..nndesk_infrastructure::HostServiceConfigPatch::default()
                    })
                    .await?;
                } else if let Some(mdns) = &rt.lan_discovery {
                    let mdns_res = if saved.enable_lan_discovery {
                        mdns.start_advertising(&saved.device_name, current_device_os())
                            .await
                    } else {
                        mdns.stop_advertising().await
                    };
                    if let Err(err) = mdns_res {
                        warn!("更新局域网 mDNS 广播状态失败：{err}");
                    }
                }
                rt.notify_theme_changed(saved.theme, saved.reduce_motion);
                Ok(saved)
            },
        )
    }

    /// 校验并保存自定义中继，复用核心设置的revision与服务同步闭环。
    pub(super) fn apply_custom_relay_impl(&self, relay_url: &str) -> Result<AppSettings, String> {
        let trimmed = relay_url.trim().trim_end_matches('/').to_owned();
        let policy = RelayPolicy::Custom(vec![trimmed]);
        validate_relay_policy(&policy).map_err(|err| err.to_string())?;
        let current = self.runtime.cached_settings();
        let expected_rev = current.revision;
        let mut next = current;
        next.relay_policy = policy;
        self.save_settings_impl(next, expected_rev)
    }
}
