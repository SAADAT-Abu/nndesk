//! 账号云同步、无人值守密码、设置持久化、快速启动远端应用与自更新桥接实现（`ui_bridge` 子模块）：
//! - GPUI 主线程不等待 I/O，应用编辑只发布已提交的设备快照；
//! - 在后台执行器或无头测试线程执行时通过 `sync_channel` 有界等待完成（全文件零 `block_on`）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    ControlMessage, InstalledAppDescriptor,
    ports::{
        storage::{AppSettings, SecretVault, SettingsStore},
        system::RemoteAppCatalogEntry,
        transport::{LanDiscovery, RelayPolicy},
    },
};
use nndesk_domain::{
    AccessMode, Device, DeviceDiscoverySource, DeviceId, QuickAppLaunchMode, QuickLaunchApp,
};
use nndesk_transport::{CustomRelayHint, validate_relay_policy};
use nndesk_ui::{AccountSessionSnapshot, ServerProbeResult, SessionLaunchRequest};
use tracing::warn;
use uuid::Uuid;

#[path = "ui_bridge_app_edit_wait.rs"]
mod app_edit_wait;

use super::{DesktopUiBridge, await_off_gui};
use crate::{
    runtime::{UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, WindowCommand},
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
                    let _ = svc
                        .update_config(nndesk_infrastructure::HostServiceConfigPatch {
                            device_name: Some(saved.device_name.clone()),
                            relay_policy: Some(saved.relay_policy.clone()),
                            access_policy: Some(saved.access_policy.clone()),
                            enable_lan_discovery: Some(saved.enable_lan_discovery),
                            ..nndesk_infrastructure::HostServiceConfigPatch::default()
                        })
                        .await;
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

    pub(super) fn set_unattended_password_impl(&self, password: &str) -> Result<(), String> {
        let trimmed = password.trim().to_owned();
        if !trimmed.is_empty() && trimmed.chars().count() < 6 {
            return Err("无人值守访问密码长度至少需要 6 位".to_owned());
        }
        if trimmed.is_empty() {
            self.runtime.host_orchestrator.set_unattended_secret(None);
            if let Some(ref svc) = self.runtime.service_host {
                svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                    unattended_secret_b64: Some(None),
                    ..nndesk_infrastructure::HostServiceConfigPatch::default()
                });
            }
        } else {
            self.runtime
                .host_orchestrator
                .set_unattended_secret(Some(trimmed.as_bytes().to_vec()));
            let auto_both = !self.runtime.prefs.has_explicit_ui_preferences();
            if auto_both {
                self.runtime
                    .host_orchestrator
                    .set_assist_auth_mode(nndesk_application::AssistAuthMode::Both);
            }
            if let Some(ref svc) = self.runtime.service_host {
                svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                    unattended_secret_b64: Some(Some(
                        nndesk_infrastructure::encode_host_secret_b64(trimmed.as_bytes()),
                    )),
                    assist_auth_mode: auto_both
                        .then_some(nndesk_infrastructure::HostAssistAuthModeDto::Both),
                    ..nndesk_infrastructure::HostServiceConfigPatch::default()
                });
            }
        }
        let rt = Arc::clone(&self.runtime);
        let fut = async move {
            if trimmed.is_empty() {
                rt.password_store
                    .clear_password()
                    .await
                    .map_err(|e| e.to_string())?;
                rt.vault
                    .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                    .await
                    .map_err(|e| e.to_string())
            } else {
                let secret = zeroize::Zeroizing::new(trimmed.as_bytes().to_vec());
                rt.password_store
                    .set_password(&trimmed)
                    .await
                    .map_err(|e| e.to_string())?;
                rt.vault
                    .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, secret.as_slice())
                    .await
                    .map_err(|e| e.to_string())
            }
        };
        if is_real_gui_thread() {
            self.runtime.runtime_handle.spawn(async move {
                if let Err(err) = fut.await {
                    warn!("后台持久化无人值守密码失败：{err}");
                }
            });
            Ok(())
        } else {
            await_off_gui(&self.runtime.runtime_handle, Duration::from_secs(10), fut)
        }
    }

    pub(super) fn login_account_impl(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        let user = username.to_owned();
        let pass = password.to_owned();
        let res = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move { sync.login(&url, &user, &pass).await },
        )?;
        self.runtime.trigger_background_devices_refresh();
        Ok(res)
    }

    pub(super) fn register_account_impl(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        let user = username.to_owned();
        let pass = password.to_owned();
        let res = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move { sync.register(&url, &user, &pass).await },
        )?;
        self.runtime.trigger_background_devices_refresh();
        Ok(res)
    }

    pub(super) fn logout_account_impl(&self) -> Result<(), String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(10),
            async move { sync.logout().await },
        )
    }

    pub(super) fn sync_account_devices_impl(&self) -> Result<usize, String> {
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(15),
            async move {
                let count = rt.account_sync.sync_devices().await?;
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(count)
            },
        )
    }

    pub(super) fn test_server_connection_impl(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        let sync = Arc::clone(&self.runtime.account_sync);
        let url = server_url.to_owned();
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(12),
            async move { sync.test_server_connection(&url).await },
        )
    }

    /// 单选和多选共享认领与提交逻辑，避免 LAN 条目因缺少父行而消失。
    pub(super) fn upsert_quick_app_impl(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<Device, String> {
        self.batch_add_quick_apps(device_id, app.launch_mode, vec![app])
    }

    /// 没有该行时向调用者返回真实错误，不把缓存中的缺失当作删除成功。
    pub(super) fn remove_quick_app_impl(
        &self,
        device_id: DeviceId,
        app_id: Uuid,
    ) -> Result<Device, String> {
        self.persist_apps(device_id, async move |directory, id| {
            directory.remove_quick_launch_app(id, app_id).await
        })
    }

    /// 多选按一笔事务处理，非法参数在投递前同步返回，避免无效输入触发设备认领。
    pub fn batch_add_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, String> {
        for app in &apps {
            if app.launch_mode != mode
                || (mode == QuickAppLaunchMode::StandaloneApp
                    && app.app_id.as_deref().is_none_or(|id| id.trim().is_empty()))
            {
                return Err("应用模式不匹配或缺少远端目录标识".into());
            }
            app.validate().map_err(|err| err.to_string())?;
        }
        self.persist_apps(device_id, async move |directory, id| {
            directory.batch_add_quick_apps(id, apps).await
        })
    }

    /// 拖动只传目标模式及其有序行号，避免搬运旧设备快照。
    pub fn reorder_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        ordered_ids: Vec<Uuid>,
    ) -> Result<Device, String> {
        self.persist_apps(device_id, async move |directory, id| {
            directory.reorder_quick_apps(id, mode, &ordered_ids).await
        })
    }

    /// 页签切换单独提交，不依赖任何一页已有条目。
    pub fn set_device_last_app_tab(
        &self,
        device_id: DeviceId,
        tab: QuickAppLaunchMode,
    ) -> Result<(), String> {
        self.persist_apps(device_id, async move |directory, id| {
            directory.set_device_last_app_tab(id, tab).await
        })
        .map(|_| ())
    }

    /// 等待锁时允许取消，开始写入后等待实际结果，避免超时后仍悄悄提交。
    fn persist_apps<F, Fut>(&self, device_id: DeviceId, apply: F) -> Result<Device, String>
    where
        F: FnOnce(Arc<nndesk_application::DeviceDirectoryService>, DeviceId) -> Fut
            + Send
            + 'static,
        Fut: Future<Output = Result<Device, nndesk_application::AppError>> + Send + 'static,
    {
        if is_real_gui_thread() {
            return Err("内部安全拦截：禁止在 GPUI 主渲染线程同步等待网络或磁盘 I/O".into());
        }
        let discovered = self
            .runtime
            .resolve_device_record(device_id)
            .filter(|dev| dev.discovery_source == DeviceDiscoverySource::LanMdns);
        let rt = Arc::clone(&self.runtime);
        let work = move |state: Arc<std::sync::atomic::AtomicU8>| async move {
            let _guard = rt.app_edit_lock.lock().await;
            if !app_edit_wait::begin_edit(&state) {
                return Err("等待后台异步操作响应超时".into());
            }
            let id = match discovered {
                Some(device) => rt
                    .directory
                    .ensure_device_persisted(&device)
                    .await
                    .map_err(|err| err.to_string())?,
                None => device_id,
            };
            let updated = apply(rt.directory.clone(), id)
                .await
                .map_err(|err| err.to_string())?;
            let mut cache = rt
                .cached_devices
                .write()
                .unwrap_or_else(|err| err.into_inner());
            if let Some(entry) = cache
                .iter_mut()
                .find(|entry| entry.endpoint_id == updated.endpoint_id)
            {
                entry.id = updated.id;
                entry.discovery_source = updated.discovery_source;
                entry.quick_apps.clone_from(&updated.quick_apps);
                entry.last_app_tab = updated.last_app_tab;
                entry.updated_at = updated.updated_at;
            } else {
                cache.push(updated.clone());
            }
            Ok(updated)
        };
        app_edit_wait::wait_for_edit(&self.runtime.runtime_handle, Duration::from_secs(12), work)
    }

    /// 旧界面继续使用基础描述符，底层仍优先请求增强目录。
    pub(super) fn list_remote_installed_apps_impl(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        Ok(self
            .list_remote_apps_v2(device_id)?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// 后台执行器负责建链和协议回退，GUI 仅可读取已发布的目录。
    pub fn list_remote_apps_v2(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        if is_real_gui_thread() {
            if let Some(session) = self
                .runtime
                .find_viewer_session_for_effective_device(device_id)
            {
                let cached = session.cached_apps_catalog_v2();
                if !cached.is_empty() {
                    return Ok(cached);
                }
            }
            let light_cached = self.runtime.cached_lightweight_apps_v2(device_id);
            if !light_cached.is_empty() {
                return Ok(light_cached);
            }
            return Err("内部安全拦截：请通过后台异步执行器扫描远端已安装应用列表".to_owned());
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(28),
            async move { rt.query_apps_v2(device_id).await },
        )
    }

    /// 网络查询必须离开 GUI 线程，失败不能回退到普通应用目录。
    pub fn list_remote_standalone_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        if is_real_gui_thread() {
            return Err("内部安全拦截：请通过后台异步执行器扫描远端单应用目录".to_owned());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(28),
            async move { rt.query_standalone_apps(device_id).await },
        )
    }

    /// 设备级注册表串行复用连接，避免重复点击并发创建多个鉴权会话。
    pub fn launch_standalone_app(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<(), String> {
        if app.app_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
            return Err("应用缺少稳定标识，请重新添加应用".into());
        }
        let target = self.device_endpoint_str(device_id);
        if self
            .runtime
            .active_sessions_for_device(device_id, &target)
            .into_iter()
            .any(|session| session.active_transport().is_some())
        {
            return Err("设备已有远程桌面会话，请先断开后再单独打开应用".into());
        }
        let mut sessions = self
            .runtime
            .standalone_sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(session) = sessions.get(&device_id) {
            return session.launch(app);
        }
        let session =
            crate::standalone_viewer::Session::start(Arc::clone(&self.runtime), device_id, app);
        sessions.insert(device_id, session);
        Ok(())
    }
    /// 图标属于可选资源，网络等待与批量缓存命中都只在后台执行。
    pub fn fetch_remote_app_icons(
        &self,
        device_id: DeviceId,
        paths: Vec<String>,
    ) -> Result<std::collections::HashMap<String, Vec<u8>>, String> {
        let runtime = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(28),
            async move { runtime.query_app_icons(device_id, paths).await },
        )
    }

    pub(super) fn launch_quick_app_impl(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        if let Some(session) = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep)
            .into_iter()
            .rev()
            .find(|s| {
                s.snapshot().access_mode == AccessMode::FullControl
                    && s.active_transport().is_some()
            })
            && let Some(transport) = session.active_transport()
        {
            let _ = self
                .runtime
                .window_command_sender()
                .send(WindowCommand::FocusSessionWindow {
                    session_id: session.session_id(),
                });
            self.runtime.runtime_handle.spawn(async move {
                if let Err(err) = transport
                    .send_control(&ControlMessage::LaunchRemoteApp {
                        name: app.name,
                        executable_path: app.executable_path,
                        args: app.args,
                    })
                    .await
                {
                    warn!("向活跃远控会话发送快速启动应用指令失败：{err}");
                }
            });
            return Ok(());
        }

        let device = self
            .runtime
            .resolve_device_record(device_id)
            .ok_or_else(|| "未找到目标设备记录，无法启动远端应用".to_owned())?;
        let request = SessionLaunchRequest {
            device_id: Some(device.id),
            target_input: device.endpoint_id.as_str().to_owned(),
            credential: None,
            access_mode: AccessMode::FullControl,
            profile: device.default_profile,
            preferred_display_id: None,
        };
        self.runtime
            .launch_viewer_session_with_app(request, Some(app))
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}
