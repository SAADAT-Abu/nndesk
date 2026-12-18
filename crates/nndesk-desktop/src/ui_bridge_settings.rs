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
    runtime::WindowCommand,
    session_bridge::is_real_gui_thread,
    shared_peer::{current_device_os, resolve_effective_device_name},
};

impl DesktopUiBridge {
    /// 保存设置并应用自定义中继、自启动与主题广播（GPUI 主线程乐观零阻塞，测试线程确定性落盘）。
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
            let current = self.runtime.cached_settings();
            if current.revision != expected_revision {
                return Err(format!(
                    "设置修订号冲突：期望 #{expected_revision}，当前 #{}",
                    current.revision
                ));
            }
            let mut optimistic = draft.clone();
            optimistic.revision = expected_revision.saturating_add(1);
            self.runtime.update_cached_settings(optimistic.clone());
            self.runtime
                .host_orchestrator
                .update_host_name(&optimistic.device_name);
            self.runtime
                .account_sync
                .update_base_policy_and_name_with_service_sync(
                    optimistic.access_policy.clone(),
                    optimistic.device_name.clone(),
                    false,
                )?;
            self.runtime
                .prefs
                .apply_auto_start(optimistic.launch_on_startup)?;
            self.runtime
                .notify_theme_changed(optimistic.theme, optimistic.reduce_motion);

            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                match rt
                    .settings_store
                    .save_if_revision_matches(&draft, expected_revision)
                    .await
                {
                    Ok(saved) => {
                        rt.update_cached_settings(saved.clone());
                        rt.host_orchestrator.update_host_name(&saved.device_name);
                        let relay_hint = match &saved.relay_policy {
                            RelayPolicy::Custom(urls) => {
                                rt.account_sync.custom_relay_hint_for(urls)
                            }
                            _ => CustomRelayHint::default(),
                        };
                        let _ = rt
                            .endpoint
                            .apply_relay_policy_with_hint(saved.relay_policy.clone(), relay_hint)
                            .await;
                        if let Some(ref svc) = rt.service_host {
                            svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                                device_name: Some(saved.device_name.clone()),
                                relay_policy: Some(saved.relay_policy.clone()),
                                access_policy: Some(saved.access_policy.clone()),
                                enable_lan_discovery: Some(saved.enable_lan_discovery),
                                ..nndesk_infrastructure::HostServiceConfigPatch::default()
                            });
                        } else if let Some(mdns) = &rt.lan_discovery {
                            let _ = if saved.enable_lan_discovery {
                                mdns.start_advertising(&saved.device_name, current_device_os())
                                    .await
                            } else {
                                mdns.stop_advertising().await
                            };
                        }
                        let _ = rt
                            .window_cmd_tx
                            .send(WindowCommand::RefreshConsoleSnapshots);
                    }
                    Err(err) => warn!("后台异步落盘设置失败：{err}"),
                }
            });
            return Ok(optimistic);
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(10),
            async move {
                let saved = rt
                    .settings_store
                    .save_if_revision_matches(&draft, expected_revision)
                    .await
                    .map_err(|err| err.to_string())?;
                rt.update_cached_settings(saved.clone());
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
                rt.prefs.apply_auto_start(saved.launch_on_startup)?;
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
