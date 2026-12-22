//! 内存态 `UiAppBridge` 实现：用于集成测试与无网络环境下的真实领域状态闭环验证。
//!
//! 所有校验、状态机转移与 revision 乐观锁均真实执行，不伪造成功态。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_application::{
    RemotePowerAction,
    ports::{storage::AppSettings, system::PlatformPermissionState, transport::DiscoveredLanPeer},
};
use nndesk_domain::{
    Device, DeviceId, EndpointIdentity, QuickAppLaunchMode, QuickLaunchApp, QuickLaunchPreset,
    RegistrationError, SessionId, TransferDirection, TransferId, TransferState,
};
use uuid::Uuid;

use super::{
    AccountSessionSnapshot, AssistAuthMode, DriverChoiceOption, DriverReadiness,
    FsDirectoryListing, IncomingControllerSession, InstalledAppDescriptor, LocalNodeStatus,
    PeripheralDriverSnapshot, PortForwardRuleView, ServerProbeResult, SessionLaunchRequest,
    TransferProgressItem, UiAppBridge, UiExtraPreferences,
};

#[path = "bridge_memory_ext.rs"]
mod ext;
#[path = "bridge_memory_helpers.rs"]
mod helpers;
pub(super) use helpers::InMemoryBridgeState;

/// 内存态主控制台桥接实现，支持断言剪贴板、会话发起及设置乐观锁错误路径。
pub struct InMemoryUiBridge {
    pub(super) state: Mutex<InMemoryBridgeState>,
}

impl UiAppBridge for InMemoryUiBridge {
    fn local_node_status(&self) -> LocalNodeStatus {
        self.state
            .lock()
            .map(|g| g.node_status.clone())
            .unwrap_or_else(|_| {
                let fallback = EndpointIdentity::parse("nnd1local0000").unwrap_or_else(|_| {
                    unreachable!(
                        "The static identifier meets the length and character set constraints"
                    )
                });
                LocalNodeStatus::ready_direct(fallback)
            })
    }

    fn local_share_ticket(&self) -> String {
        self.read_or_default(|g| g.share_ticket.clone())
    }

    fn local_temporary_pin(&self) -> String {
        self.read_or_default(|g| g.temporary_pin.clone())
    }

    fn refresh_temporary_pin(&self) -> Result<String, String> {
        self.with_mut(|guard| {
            guard.pin_counter = guard.pin_counter.wrapping_add(1);
            let value =
                (100_000u32 + (guard.pin_counter.wrapping_mul(173_205) % 900_000)) % 1_000_000;
            let pin = format!("{value:06}");
            guard.temporary_pin = pin.clone();
            Ok(pin)
        })
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.last_copied = Some(text.to_owned());
            Ok(())
        })
    }

    fn devices(&self) -> Vec<Device> {
        self.read_or_default(|g| g.devices.clone())
    }

    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer> {
        self.read_or_default(|g| g.lan_peers.clone())
    }

    fn incoming_controllers(&self) -> Vec<IncomingControllerSession> {
        self.read_or_default(|g| g.incoming_controllers.clone())
    }

    fn disconnect_incoming_controller(&self, session_id: SessionId) -> Result<(), String> {
        self.with_mut(|g| ext::disconnect_incoming_controller(g, session_id))
    }

    fn disconnect_all_incoming_controllers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            g.incoming_controllers.clear();
            Ok(())
        })
    }

    fn transfers(&self) -> Vec<TransferProgressItem> {
        self.read_or_default(|g| g.transfers.clone())
    }

    fn settings(&self) -> AppSettings {
        self.read_or_default(|g| g.settings.clone())
    }

    fn save_settings(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        self.save_settings_checked(draft, expected_revision)
    }

    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String> {
        if request.target_input.trim().is_empty() && request.device_id.is_none() {
            return Err("Please enter the peer EndpointId or an assist ticket".to_owned());
        }
        self.with_mut(|guard| {
            if let Some(device_id) = request.device_id {
                *guard.active_sessions.entry(device_id).or_insert(0) += 1;
            }
            guard.launched_sessions.push(request);
            Ok(())
        })
    }

    fn wake_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.with_ref(|guard| ext::wake_device(guard, device_id))
    }

    fn rename_device(&self, device_id: DeviceId, new_name: String) -> Result<Device, String> {
        self.with_mut(|guard| ext::rename_device(guard, device_id, new_name))
    }

    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String> {
        self.with_mut(|guard| ext::toggle_favorite(guard, device_id))
    }

    fn toggle_recent_target_favorite(&self, target_input: &str) -> Result<Option<Device>, String> {
        self.with_mut(|g| ext::toggle_recent_target_favorite(g, target_input))
    }

    fn remove_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.with_mut(|guard| {
            let before = guard.devices.len();
            guard.devices.retain(|item| item.id != device_id);
            (guard.devices.len() != before)
                .then_some(())
                .ok_or_else(|| "Target device not found".to_owned())
        })
    }

    fn upsert_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        self.with_mut(|guard| ext::upsert_preset(guard, device_id, preset))
    }

    fn send_power_action(
        &self,
        device_id: DeviceId,
        _action: RemotePowerAction,
    ) -> Result<(), String> {
        self.ensure_device_exists(device_id)
    }

    fn open_terminal(&self, device_id: DeviceId) -> Result<(), String> {
        self.ensure_device_exists(device_id)
    }

    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String> {
        self.ensure_device_exists(device_id)
    }

    fn start_file_upload(
        &self,
        _device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.with_mut(|guard| ext::start_file_upload(guard, local_paths))
    }

    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.with_mut(|guard| {
            ext::transition_transfer(guard, transfer_id, TransferState::Cancelled)
        })
    }

    fn pause_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.with_mut(|guard| ext::transition_transfer(guard, transfer_id, TransferState::Paused))
    }

    fn resume_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.with_mut(|guard| {
            ext::transition_transfer(guard, transfer_id, TransferState::InProgress)
        })
    }

    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String> {
        self.with_mut(|guard| ext::retry_transfer(guard, transfer_id))
    }

    fn active_session_count(&self, device_id: &DeviceId) -> usize {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.active_sessions.get(device_id).copied())
            .unwrap_or(0)
    }

    fn focus_device_session(&self, device_id: &DeviceId) -> Result<(), String> {
        if self.active_session_count(device_id) == 0 {
            return Err("No active remote control window found for this device".to_owned());
        }
        Ok(())
    }

    fn disconnect_device_sessions(&self, device_id: &DeviceId) -> Result<(), String> {
        self.with_mut(|guard| {
            if guard.active_sessions.remove(device_id).unwrap_or(0) == 0 {
                return Err("No active remote control session to disconnect".to_owned());
            }
            Ok(())
        })
    }

    fn recent_assist_targets(&self) -> Vec<String> {
        self.read_or_default(|g| g.recent_assist_targets.clone())
    }

    fn save_recent_assist_targets(&self, targets: Vec<String>) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.recent_assist_targets = targets;
            Ok(())
        })
    }

    fn account_snapshot(&self) -> AccountSessionSnapshot {
        self.read_or_default(|g| g.account.clone())
    }

    fn login_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        self.with_mut(|guard| ext::login_account(guard, server_url, username, password))
    }

    fn register_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
        invite_code: Option<&str>,
    ) -> Result<AccountSessionSnapshot, RegistrationError> {
        if password.len() < 6 {
            return Err(RegistrationError::other(
                "The password must be at least 6 characters",
            ));
        }
        let _normalized_invite = invite_code.map(str::trim).filter(|s| !s.is_empty());
        self.login_account(server_url, username, password)
            .map_err(RegistrationError::other)
    }

    fn logout_account(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            ext::logout_account(guard);
            Ok(())
        })
    }

    fn sync_account_devices(&self) -> Result<usize, String> {
        self.with_mut(ext::sync_account_devices)
    }

    fn test_server_connection(&self, server_url: &str) -> Result<ServerProbeResult, String> {
        ext::test_server_connection(server_url)
    }

    fn probe_server_registration_policy(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        ext::probe_server_registration_policy(server_url)
    }

    fn ui_preferences(&self) -> UiExtraPreferences {
        self.read_or_default(|g| g.ui_prefs.clone())
    }

    fn save_ui_preferences(&self, prefs: UiExtraPreferences) -> Result<(), String> {
        self.with_mut(|guard| {
            ext::save_ui_preferences(guard, prefs);
            Ok(())
        })
    }

    fn unattended_password_configured(&self) -> bool {
        self.read_or_default(|g| g.unattended_password_configured)
    }

    /// 校验并写入或清空内存态固定无人值守密码（空串清除配置，非空按字符数校验最少 6 位）。
    fn set_unattended_password(&self, password: &str) -> Result<(), String> {
        let trimmed = password.trim();
        if trimmed.is_empty() {
            return self.with_mut(|guard| {
                guard.unattended_password_configured = false;
                Ok(())
            });
        }
        if trimmed.chars().count() < 6 {
            return Err("The unattended password must be at least 6 characters".to_owned());
        }
        self.with_mut(|guard| {
            guard.unattended_password_configured = true;
            Ok(())
        })
    }

    /// 在同一状态锁事务中清除无人值守密码，并按需将外部验证方式回退为仅临时验证码。
    fn clear_unattended_password_with_operation(
        &self,
        _operation_id: u64,
        fallback_to_pin_only: bool,
    ) -> Result<bool, String> {
        self.with_mut(|guard| {
            guard.unattended_password_configured = false;
            if fallback_to_pin_only
                || guard.ui_prefs.assist_auth_mode == AssistAuthMode::UnattendedOnly
            {
                guard.ui_prefs.assist_auth_mode = AssistAuthMode::PinOnly;
            }
            Ok(true)
        })
    }

    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        self.read_or_default(|g| g.port_forward_rules.clone())
    }

    fn port_forward_rules_for(&self, device_id: DeviceId) -> Vec<PortForwardRuleView> {
        self.filter_port_forward_rules(device_id)
    }

    fn add_port_forward_rule(
        &self,
        device_id: DeviceId,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.add_port_forward_rule_named(device_id, None, local_port, remote_host, remote_port)
    }

    fn add_port_forward_rule_named(
        &self,
        device_id: DeviceId,
        name: Option<String>,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.with_mut(|g| {
            ext::add_port_forward_rule(g, device_id, name, local_port, remote_host, remote_port)
        })
    }

    fn toggle_port_forward_rule(
        &self,
        device_id: DeviceId,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        self.with_mut(|guard| ext::toggle_port_forward_rule(guard, device_id, rule_id, enabled))
    }

    fn remove_port_forward_rule(&self, rule_id: Uuid) -> Result<(), String> {
        self.with_mut(|guard| ext::remove_port_forward_rule(guard, rule_id))
    }

    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        self.with_mut(|guard| ext::apply_custom_relay(guard, relay_url))
    }

    fn platform_permission_state(&self) -> PlatformPermissionState {
        self.read_or_default(|g| g.permission_state.clone())
    }

    fn open_permission_settings(&self, permission: &str) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.opened_permission_settings.push(permission.to_owned());
            Ok(())
        })
    }

    /// 在草稿上执行全部领域校验，模拟数据库事务的失败回滚。
    fn batch_add_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, String> {
        self.with_mut(|guard| {
            let device = guard
                .devices
                .iter_mut()
                .find(|device| device.id == device_id)
                .ok_or("Target device not found")?;
            let mut draft = device.clone();
            for app in apps {
                if app.launch_mode != mode
                    || (mode == QuickAppLaunchMode::StandaloneApp
                        && app.app_id.as_deref().is_none_or(|id| id.trim().is_empty()))
                {
                    return Err("App mode mismatch or missing remote directory identifier".into());
                }
                draft
                    .upsert_quick_app(app, chrono::Utc::now())
                    .map_err(|err| err.to_string())?;
            }
            device.clone_from(&draft);
            Ok(draft)
        })
    }

    /// 使用领域排列校验拒绝过期快照或跨页行号。
    fn reorder_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        ordered_ids: Vec<Uuid>,
    ) -> Result<Device, String> {
        self.with_mut(|guard| {
            let device = guard
                .devices
                .iter_mut()
                .find(|device| device.id == device_id)
                .ok_or("Target device not found")?;
            device
                .reorder_quick_apps_for_mode(mode, &ordered_ids, chrono::Utc::now())
                .map_err(|err| err.to_string())?;
            Ok(device.clone())
        })
    }

    /// 页签随设备保存，切换设备不共享临时偏好。
    fn set_device_last_app_tab(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
    ) -> Result<(), String> {
        self.with_mut(|guard| {
            let device = guard
                .devices
                .iter_mut()
                .find(|device| device.id == device_id)
                .ok_or("Target device not found")?;
            device.last_app_tab = mode;
            Ok(())
        })
    }

    fn upsert_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<Device, String> {
        self.with_mut(|guard| ext::upsert_quick_app(guard, device_id, app))
    }

    fn remove_quick_app(&self, device_id: DeviceId, app_id: Uuid) -> Result<Device, String> {
        self.with_mut(|guard| ext::remove_quick_app(guard, device_id, app_id))
    }

    fn list_remote_installed_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        self.with_ref(|guard| ext::list_remote_installed_apps(guard, device_id))
    }

    fn launch_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<(), String> {
        self.with_mut(|guard| ext::launch_quick_app(guard, device_id, app))
    }

    fn local_hostname(&self) -> String {
        self.state
            .lock()
            .map(|g| g.local_hostname.clone())
            .unwrap_or_else(|_| "This computer".to_owned())
    }

    fn list_local_roots(&self) -> Result<FsDirectoryListing, String> {
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.local_fs, ""))
    }

    fn list_local_dir(&self, path: &str) -> Result<FsDirectoryListing, String> {
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.local_fs, path))
    }

    fn create_local_dir(&self, parent_path: &str, name: &str) -> Result<String, String> {
        self.with_mut(|guard| ext::fs::create_fs_dir(&mut guard.local_fs, parent_path, name))
    }

    fn list_remote_roots(&self, device_id: DeviceId) -> Result<FsDirectoryListing, String> {
        self.ensure_device_exists(device_id)?;
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.remote_fs, ""))
    }

    fn list_remote_dir(
        &self,
        device_id: DeviceId,
        path: &str,
    ) -> Result<FsDirectoryListing, String> {
        self.ensure_device_exists(device_id)?;
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.remote_fs, path))
    }

    fn create_remote_dir(
        &self,
        device_id: DeviceId,
        parent_path: &str,
        name: &str,
    ) -> Result<String, String> {
        self.ensure_device_exists(device_id)?;
        self.with_mut(|guard| ext::fs::create_fs_dir(&mut guard.remote_fs, parent_path, name))
    }

    fn start_file_upload_to_dir(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
        remote_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.with_mut(|guard| {
            ext::fs::enqueue_dir_transfers(
                guard,
                device_id,
                TransferDirection::Upload,
                local_paths,
                remote_dir,
            )
        })
    }

    fn start_file_download_to_dir(
        &self,
        device_id: DeviceId,
        remote_paths: Vec<String>,
        local_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.with_mut(|guard| {
            ext::fs::enqueue_dir_transfers(
                guard,
                device_id,
                TransferDirection::Download,
                remote_paths,
                local_dir,
            )
        })
    }

    fn pause_all_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::pause_all_transfers(g);
            Ok(())
        })
    }

    fn resume_all_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::resume_all_transfers(g);
            Ok(())
        })
    }

    fn cancel_all_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::cancel_all_transfers(g);
            Ok(())
        })
    }

    fn clear_finished_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::clear_finished_transfers(g);
            Ok(())
        })
    }

    fn peripheral_driver_snapshot(&self) -> PeripheralDriverSnapshot {
        self.read_or_default(|g| g.peripheral_drivers.clone())
    }

    fn refresh_peripheral_drivers(&self) -> Result<PeripheralDriverSnapshot, String> {
        self.with_mut(|guard| {
            guard.peripheral_drivers.last_error = None;
            Ok(guard.peripheral_drivers.clone())
        })
    }

    fn install_virtual_display_driver(&self) -> Result<String, String> {
        self.with_mut(|guard| {
            if !guard.peripheral_drivers.virtual_display.can_install_bundled {
                let err = "The bundled virtual display driver installer was not found".to_owned();
                guard.peripheral_drivers.last_error = Some(err.clone());
                return Err(err);
            }
            guard.peripheral_drivers.virtual_display.readiness = DriverReadiness::Ready;
            guard.peripheral_drivers.virtual_display.driver_label = "MttVDD".to_owned();
            guard.peripheral_drivers.virtual_display.detail = "Ready · MttVDD".to_owned();
            guard.peripheral_drivers.virtual_display.can_install_bundled = false;
            guard
                .peripheral_drivers
                .virtual_display
                .managed_vdd_installed = true;
            if !guard
                .peripheral_drivers
                .virtual_display
                .available_drivers
                .iter()
                .any(|item| item.id == "mtt_vdd")
            {
                guard
                    .peripheral_drivers
                    .virtual_display
                    .available_drivers
                    .insert(
                        0,
                        DriverChoiceOption {
                            id: "mtt_vdd".to_owned(),
                            label: "Virtual Display Driver (MttVDD)".to_owned(),
                            detail: "Supports hot-plug and high refresh rate virtual displays"
                                .to_owned(),
                            ready: true,
                        },
                    );
            }
            guard.peripheral_drivers.last_error = None;
            Ok("The virtual display driver is installed and ready".to_owned())
        })
    }

    fn enable_steam_virtual_audio(&self) -> Result<String, String> {
        self.with_mut(|guard| {
            if !guard
                .peripheral_drivers
                .virtual_audio
                .can_enable_steam_audio
            {
                let err = "No Steam virtual sound card driver that can be enabled was found on this computer".to_owned();
                guard.peripheral_drivers.last_error = Some(err.clone());
                return Err(err);
            }
            guard.peripheral_drivers.virtual_audio.readiness = DriverReadiness::Ready;
            guard.peripheral_drivers.virtual_audio.driver_label = "Steam virtual sound card".to_owned();
            guard.peripheral_drivers.virtual_audio.detail = "Ready · Steam virtual sound card".to_owned();
            guard
                .peripheral_drivers
                .virtual_audio
                .can_enable_steam_audio = false;
            if !guard
                .peripheral_drivers
                .virtual_audio
                .available_drivers
                .iter()
                .any(|item| item.id == "steam_streaming")
            {
                guard
                    .peripheral_drivers
                    .virtual_audio
                    .available_drivers
                    .insert(
                        0,
                        DriverChoiceOption {
                            id: "steam_streaming".to_owned(),
                            label: "Steam virtual sound card · Steam Streaming Microphone".to_owned(),
                            detail: "Steam Streaming Microphone".to_owned(),
                            ready: true,
                        },
                    );
            }
            guard.peripheral_drivers.last_error = None;
            Ok("The Steam virtual sound card is enabled and ready".to_owned())
        })
    }

    fn open_external_driver_url(&self, url: &str) -> Result<(), String> {
        let trimmed = url.trim();
        if !trimmed.starts_with("https://") {
            return Err("Only secure HTTPS external driver pages may be opened".to_owned());
        }
        self.with_mut(|guard| {
            guard.opened_driver_urls.push(trimmed.to_owned());
            Ok(())
        })
    }

    fn update_status(&self) -> crate::bridge::UpdateStatusSnapshot {
        self.read_or_default(|g| g.update_status.clone())
    }

    fn check_for_updates(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            if !guard.update_status.configured {
                return Err(guard
                    .update_status
                    .unavailable_reason
                    .clone()
                    .unwrap_or_else(|| "This build has no update trust root configured".to_owned()));
            }
            match guard.update_status.phase {
                crate::bridge::UpdatePhase::Checking => Ok(()),
                crate::bridge::UpdatePhase::Downloading { .. } => {
                    Err("Downloading the update package. Please wait for the download to finish or cancel it first".to_owned())
                }
                crate::bridge::UpdatePhase::Installing { .. } => {
                    Err("Installing the update and preparing to restart, please wait".to_owned())
                }
                _ => {
                    guard.update_status.phase = crate::bridge::UpdatePhase::Checking;
                    Ok(())
                }
            }
        })
    }

    fn download_update(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            if !guard.update_status.can_self_install {
                return Err(guard
                    .update_status
                    .manual_update_reason
                    .clone()
                    .unwrap_or_else(|| {
                        "This installation type must be updated manually from the releases page"
                            .to_owned()
                    }));
            }
            match &guard.update_status.phase {
                crate::bridge::UpdatePhase::Available {
                    version,
                    size_bytes,
                    ..
                } => {
                    guard.update_status.phase = crate::bridge::UpdatePhase::Downloading {
                        version: version.clone(),
                        received_bytes: 0,
                        total_bytes: *size_bytes,
                    };
                    Ok(())
                }
                crate::bridge::UpdatePhase::Downloading { .. }
                | crate::bridge::UpdatePhase::ReadyToInstall { .. } => Ok(()),
                _ => Err("No update version to download".to_owned()),
            }
        })
    }

    fn cancel_update_download(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            if let crate::bridge::UpdatePhase::Downloading {
                version,
                total_bytes,
                ..
            } = &guard.update_status.phase
            {
                let ver = version.clone();
                let tag = nndesk_application::normalize_version_tag(&ver);
                let size = *total_bytes;
                guard.update_status.phase = crate::bridge::UpdatePhase::Available {
                    version: ver,
                    release_tag: tag,
                    notes: String::new(),
                    published_at: String::new(),
                    size_bytes: size,
                };
            }
            Ok(())
        })
    }

    fn install_update_and_restart(&self) -> Result<(), String> {
        self.with_mut(|guard| match &guard.update_status.phase {
            crate::bridge::UpdatePhase::ReadyToInstall { version, .. } => {
                let ver = version.clone();
                guard.install_restart_count = guard.install_restart_count.saturating_add(1);
                guard.update_status.phase = crate::bridge::UpdatePhase::Installing { version: ver };
                Ok(())
            }
            crate::bridge::UpdatePhase::Installing { .. } => Ok(()),
            _ => Err("No ready update package to install".to_owned()),
        })
    }

    fn open_releases_page(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.opened_releases_count = guard.opened_releases_count.saturating_add(1);
            Ok(())
        })
    }
}
