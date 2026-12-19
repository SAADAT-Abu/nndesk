//! 主控制台 UI 桥接根实现（`DesktopUiBridge`）：
//! - **彻底清零 `runtime_handle.block_on(...)`**：GPUI 主线程调用一律 0ms 读内存缓存或投递异步任务 + `WindowCommand` 增量刷新；
//! - 后台工作线程（`cx.background_executor()`）或无头单测线程采用 Tokio 安全的有界 `sync_channel` 等待；
//! - 打通免视频流轻量 Plane 0+3 独立文件传输、按 `device_id` 隔离的端口映射与持久化远程终端入口。
//!
//! @author kongweiguang

#[path = "ui_bridge_account_apps.rs"]
mod account_apps;
#[path = "ui_bridge_devices.rs"]
mod devices;
#[path = "ui_bridge_drivers.rs"]
mod drivers;
#[path = "ui_bridge_files_ports.rs"]
mod files_ports;
#[path = "ui_bridge_incoming.rs"]
mod incoming;
#[path = "ui_bridge_ports.rs"]
mod ports;
#[path = "ui_bridge_service.rs"]
mod service;
#[path = "ui_bridge_service_status.rs"]
mod service_status;
#[path = "ui_bridge_settings.rs"]
mod settings;
#[path = "ui_bridge_unattended.rs"]
mod unattended;

use std::sync::Arc;

pub use drivers::{
    map_driver_health_to_snapshot, map_driver_health_to_snapshot_with_prefs,
    sync_host_capabilities_from_driver_report, validate_external_driver_url,
};
use nndesk_application::{
    InstalledAppDescriptor, RemotePowerAction,
    ports::{storage::AppSettings, system::PlatformPermissionState, transport::DiscoveredLanPeer},
};
use nndesk_domain::{
    Device, DeviceId, LinkDiagReport, PeerNetEnvSnapshot, QuickAppLaunchMode, QuickLaunchApp,
    QuickLaunchPreset, RegistrationError, SessionId, TransferId,
};
use nndesk_ui::{
    AccountSessionSnapshot, ConsoleLinkDiagOutcome, FsDirectoryListing, HostServiceStatusSnapshot,
    IncomingControllerSession, LocalNetProbeSnapshot, LocalNodeStatus, PeripheralDriverSnapshot,
    PortForwardRuleView, ServerProbeResult, SessionLaunchRequest, TransferProgressItem,
    UiAppBridge, UiExtraPreferences, UpdateStatusSnapshot,
};
pub use ports::build_service_config_patch_for_ui_preferences;
pub(crate) use service::{await_off_gui, is_isolated_runtime, schedule_self_relaunch_and_quit};
pub use service::{map_host_service_state_to_snapshot, probe_host_service_snapshot};
use uuid::Uuid;

pub(super) use crate::runtime::map_ui_assist_auth_mode;
use crate::{
    file_browser_client::{create_local_dir, list_local_dir, list_local_roots, local_hostname},
    runtime::DesktopRuntime,
};

/// 注入 `MainConsoleView` 与 `FileTransferView` 的生产级 `UiAppBridge` 实现。
pub struct DesktopUiBridge {
    pub(crate) runtime: Arc<DesktopRuntime>,
}

impl DesktopUiBridge {
    /// 绑定桌面端组合根构造 `UiAppBridge` 实例。
    pub fn new(runtime: Arc<DesktopRuntime>) -> Arc<Self> {
        Arc::new(Self { runtime })
    }

    /// 按设备主键查找其 `EndpointIdentity` 字符串表示（零阻塞读内存缓存）。
    pub(crate) fn device_endpoint_str(&self, device_id: DeviceId) -> String {
        self.runtime
            .resolve_device_record(device_id)
            .map(|dev| dev.endpoint_id.as_str().to_owned())
            .unwrap_or_default()
    }
}

impl UiAppBridge for DesktopUiBridge {
    fn local_node_status(&self) -> LocalNodeStatus {
        self.local_node_status_impl()
    }

    fn local_share_ticket(&self) -> String {
        self.local_share_ticket_impl()
    }

    fn local_temporary_pin(&self) -> String {
        self.runtime.temporary_pin()
    }

    fn refresh_temporary_pin(&self) -> Result<String, String> {
        self.refresh_temporary_pin_impl()
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        self.copy_to_clipboard_impl(text)
    }

    fn devices(&self) -> Vec<Device> {
        self.devices_impl()
    }

    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer> {
        self.discovered_lan_peers_impl()
    }

    fn incoming_controllers(&self) -> Vec<IncomingControllerSession> {
        self.incoming_controllers_impl()
    }

    fn disconnect_incoming_controller(&self, session_id: SessionId) -> Result<(), String> {
        self.disconnect_incoming_controller_impl(session_id)
    }

    fn disconnect_all_incoming_controllers(&self) -> Result<(), String> {
        self.disconnect_all_incoming_controllers_impl()
    }

    fn transfers(&self) -> Vec<TransferProgressItem> {
        self.runtime.transfer_manager.list_progress_items()
    }

    fn settings(&self) -> AppSettings {
        self.runtime.cached_settings()
    }

    fn save_settings(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        self.save_settings_impl(draft, expected_revision)
    }

    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String> {
        self.runtime
            .launch_viewer_session(request)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    fn wake_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.wake_device_impl(device_id)
    }

    fn rename_device(&self, device_id: DeviceId, new_name: String) -> Result<Device, String> {
        self.rename_device_impl(device_id, new_name)
    }

    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String> {
        self.toggle_favorite_impl(device_id)
    }

    fn toggle_recent_target_favorite(&self, target_input: &str) -> Result<Option<Device>, String> {
        self.toggle_recent_target_favorite_impl(target_input)
    }

    fn remove_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.remove_device_impl(device_id)
    }

    fn upsert_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        self.upsert_preset_impl(device_id, preset)
    }

    fn send_power_action(
        &self,
        device_id: DeviceId,
        action: RemotePowerAction,
    ) -> Result<(), String> {
        self.send_power_action_impl(device_id, action)
    }

    fn open_terminal(&self, device_id: DeviceId) -> Result<(), String> {
        self.open_terminal_impl(device_id)
    }

    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String> {
        self.open_port_forward_impl(device_id)
    }

    fn start_file_upload(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.start_file_upload_to_dir_impl(device_id, local_paths, "/incoming".to_owned())
    }

    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.runtime.transfer_manager.cancel_transfer(transfer_id)
    }

    fn pause_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.runtime.transfer_manager.pause_transfer(transfer_id)
    }

    fn resume_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.runtime.transfer_manager.resume_transfer(transfer_id)
    }

    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String> {
        self.retry_transfer_impl(transfer_id)
    }

    fn active_session_count(&self, device_id: &DeviceId) -> usize {
        let target_ep = self.device_endpoint_str(*device_id);
        self.runtime
            .active_sessions_for_device(*device_id, &target_ep)
            .len()
    }

    fn focus_device_session(&self, device_id: &DeviceId) -> Result<(), String> {
        self.focus_device_session_impl(*device_id)
    }

    fn disconnect_device_sessions(&self, device_id: &DeviceId) -> Result<(), String> {
        self.disconnect_device_sessions_impl(*device_id)
    }

    fn recent_assist_targets(&self) -> Vec<String> {
        self.runtime.prefs.recent_assist_targets()
    }

    fn save_recent_assist_targets(&self, targets: Vec<String>) -> Result<(), String> {
        self.runtime.prefs.save_recent_assist_targets(targets)
    }

    fn account_snapshot(&self) -> AccountSessionSnapshot {
        self.runtime.account_sync.snapshot()
    }

    fn login_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        self.login_account_impl(server_url, username, password)
    }

    fn register_account(
        &self,
        server_url: &str,
        username: &str,
        password: &str,
        invite_code: Option<&str>,
    ) -> Result<AccountSessionSnapshot, RegistrationError> {
        self.register_account_impl(server_url, username, password, invite_code)
    }

    fn logout_account(&self) -> Result<(), String> {
        self.logout_account_impl()
    }

    fn sync_account_devices(&self) -> Result<usize, String> {
        self.sync_account_devices_impl()
    }

    fn test_server_connection(&self, server_url: &str) -> Result<ServerProbeResult, String> {
        self.test_server_connection_impl(server_url)
    }

    fn probe_server_registration_policy(
        &self,
        server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        self.probe_server_registration_policy_impl(server_url)
    }

    fn ui_preferences(&self) -> UiExtraPreferences {
        self.runtime.prefs.ui_preferences()
    }

    fn save_ui_preferences(&self, prefs: UiExtraPreferences) -> Result<(), String> {
        self.save_ui_preferences_impl(prefs)
    }

    fn hardware_codec_status(&self) -> nndesk_ui::HardwareCodecStatusSnapshot {
        self.runtime.hardware_codec_status()
    }

    fn reprobe_hardware_codecs(&self) -> Result<nndesk_ui::HardwareCodecStatusSnapshot, String> {
        self.reprobe_hardware_codecs_impl()
    }

    fn set_hardware_codec_enabled(
        &self,
        enabled: bool,
    ) -> Result<nndesk_ui::HardwareCodecStatusSnapshot, nndesk_ui::bridge::HardwareCodecSettingError>
    {
        self.set_hardware_codec_enabled_impl(enabled)
    }

    fn set_unattended_password(&self, password: &str) -> Result<(), String> {
        self.set_unattended_password_impl(password)
    }

    fn set_unattended_password_with_operation(
        &self,
        operation_id: u64,
        password: &str,
    ) -> Result<bool, String> {
        self.set_unattended_password_tracked_impl(operation_id, password)
    }

    fn clear_unattended_password_with_operation(
        &self,
        operation_id: u64,
        fallback_to_pin_only: bool,
    ) -> Result<bool, String> {
        self.clear_unattended_password_tracked_impl(operation_id, fallback_to_pin_only)
    }

    fn unattended_password_configured(&self) -> bool {
        self.unattended_password_configured_impl()
    }

    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        self.port_forward_rules_impl()
    }

    fn port_forward_rules_for(&self, device_id: DeviceId) -> Vec<PortForwardRuleView> {
        self.port_forward_rules_for_impl(device_id)
    }

    fn is_local_port_available(&self, local_port: u16) -> bool {
        self.is_local_port_available_impl(local_port)
    }

    fn add_port_forward_rule(
        &self,
        device_id: DeviceId,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.add_port_forward_rule_impl(device_id, local_port, remote_host, remote_port)
    }

    fn add_port_forward_rule_named(
        &self,
        device_id: DeviceId,
        name: Option<String>,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.add_port_forward_rule_named_impl(device_id, name, local_port, remote_host, remote_port)
    }

    fn toggle_port_forward_rule(
        &self,
        device_id: DeviceId,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        self.toggle_port_forward_rule_impl(device_id, rule_id, enabled)
    }

    fn remove_port_forward_rule(&self, rule_id: Uuid) -> Result<(), String> {
        self.remove_port_forward_rule_impl(rule_id)
    }

    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        self.apply_custom_relay_impl(relay_url)
    }

    fn platform_permission_state(&self) -> PlatformPermissionState {
        self.runtime.permission_checker.check_permissions()
    }

    fn open_permission_settings(&self, permission: &str) -> Result<(), String> {
        let _ = self
            .runtime
            .permission_checker
            .request_missing_permissions();
        self.runtime
            .permission_checker
            .open_permission_settings(permission)
            .map_err(|err| err.to_string())
    }

    /// 直接转交完整目录，避免旧描述符丢失检索字段。
    fn list_remote_apps_v2(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<nndesk_application::ports::system::RemoteAppCatalogEntry>, String> {
        DesktopUiBridge::list_remote_apps_v2(self, device_id)
    }

    /// 独立模式使用专用目录，保持与宿主可附着目标一致。
    fn list_remote_standalone_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<nndesk_application::ports::system::RemoteAppCatalogEntry>, String> {
        DesktopUiBridge::list_remote_standalone_apps(self, device_id)
    }

    /// 图标与目录独立，图标失败不阻塞勾选。
    fn fetch_remote_app_icons(
        &self,
        device_id: DeviceId,
        paths: Vec<String>,
    ) -> Result<std::collections::HashMap<String, Vec<u8>>, String> {
        DesktopUiBridge::fetch_remote_app_icons(self, device_id, paths)
    }

    /// 委托单笔事务，失败时选择器仍持有原始选择。
    fn batch_add_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, String> {
        DesktopUiBridge::batch_add_quick_apps(self, device_id, mode, apps)
    }

    /// 仅改动目标模式，禁止回写整份设备快照。
    fn reorder_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        ordered_ids: Vec<Uuid>,
    ) -> Result<Device, String> {
        DesktopUiBridge::reorder_quick_apps(self, device_id, mode, ordered_ids)
    }

    /// 以持久化成功作为页签切换的确认。
    fn set_device_last_app_tab(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
    ) -> Result<(), String> {
        DesktopUiBridge::set_device_last_app_tab(self, device_id, mode)
    }

    /// 独立会话拥有独立入口，不隐式复用桌面启动。
    fn launch_standalone_app(
        &self,
        device_id: DeviceId,
        app: QuickLaunchApp,
    ) -> Result<(), String> {
        DesktopUiBridge::launch_standalone_app(self, device_id, app)
    }

    fn upsert_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<Device, String> {
        self.upsert_quick_app_impl(device_id, app)
    }

    fn remove_quick_app(&self, device_id: DeviceId, app_id: Uuid) -> Result<Device, String> {
        self.remove_quick_app_impl(device_id, app_id)
    }

    fn list_remote_installed_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        self.list_remote_installed_apps_impl(device_id)
    }

    fn launch_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<(), String> {
        self.launch_quick_app_impl(device_id, app)
    }

    fn open_file_transfer_window(&self, device_id: DeviceId) -> Result<(), String> {
        self.open_file_transfer_window_impl(device_id)
    }

    fn local_hostname(&self) -> String {
        local_hostname()
    }

    fn list_local_roots(&self) -> Result<FsDirectoryListing, String> {
        list_local_roots()
    }

    fn list_local_dir(&self, path: &str) -> Result<FsDirectoryListing, String> {
        list_local_dir(path)
    }

    fn create_local_dir(&self, parent_path: &str, name: &str) -> Result<String, String> {
        create_local_dir(parent_path, name)
    }

    fn list_remote_roots(&self, device_id: DeviceId) -> Result<FsDirectoryListing, String> {
        self.list_remote_roots_impl(device_id)
    }

    fn list_remote_dir(
        &self,
        device_id: DeviceId,
        path: &str,
    ) -> Result<FsDirectoryListing, String> {
        self.list_remote_dir_impl(device_id, path)
    }

    fn create_remote_dir(
        &self,
        device_id: DeviceId,
        parent_path: &str,
        name: &str,
    ) -> Result<String, String> {
        self.create_remote_dir_impl(device_id, parent_path, name)
    }

    fn start_file_upload_to_dir(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
        remote_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.start_file_upload_to_dir_impl(device_id, local_paths, remote_dir)
    }

    fn start_file_download_to_dir(
        &self,
        device_id: DeviceId,
        remote_paths: Vec<String>,
        local_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.start_file_download_to_dir_impl(device_id, remote_paths, local_dir)
    }

    fn pause_all_transfers(&self) -> Result<(), String> {
        self.runtime.transfer_manager.pause_all()
    }
    fn resume_all_transfers(&self) -> Result<(), String> {
        self.runtime.transfer_manager.resume_all()
    }
    fn cancel_all_transfers(&self) -> Result<(), String> {
        self.runtime.transfer_manager.cancel_all()
    }
    fn clear_finished_transfers(&self) -> Result<(), String> {
        self.runtime.transfer_manager.clear_finished()
    }
    fn update_status(&self) -> UpdateStatusSnapshot {
        self.runtime.update_manager.status_snapshot()
    }
    fn check_for_updates(&self) -> Result<(), String> {
        self.runtime.update_manager.check_for_updates()
    }
    fn download_update(&self) -> Result<(), String> {
        self.runtime.update_manager.download_update()
    }
    fn cancel_update_download(&self) -> Result<(), String> {
        self.runtime.update_manager.cancel_download()
    }
    fn install_update_and_restart(&self) -> Result<(), String> {
        self.runtime.update_manager.install_and_restart()
    }
    fn open_releases_page(&self) -> Result<(), String> {
        self.runtime.update_manager.open_releases_page()
    }
    fn peripheral_driver_snapshot(&self) -> PeripheralDriverSnapshot {
        self.peripheral_driver_snapshot_impl()
    }
    fn refresh_peripheral_drivers(&self) -> Result<PeripheralDriverSnapshot, String> {
        self.refresh_peripheral_drivers_impl()
    }
    fn install_virtual_display_driver(&self) -> Result<String, String> {
        self.install_virtual_display_driver_impl()
    }
    fn enable_steam_virtual_audio(&self) -> Result<String, String> {
        self.enable_steam_virtual_audio_impl()
    }
    fn open_external_driver_url(&self, url: &str) -> Result<(), String> {
        self.open_external_driver_url_impl(url)
    }
    fn host_service_status(&self) -> HostServiceStatusSnapshot {
        self.host_service_status_impl()
    }
    fn enable_host_service(&self) -> Result<String, String> {
        self.enable_host_service_impl()
    }
    fn disable_host_service(&self) -> Result<String, String> {
        self.disable_host_service_impl()
    }
    fn retry_host_service_connection(&self) -> Result<HostServiceStatusSnapshot, String> {
        self.retry_host_service_connection_impl()
    }
    fn local_net_env_snapshot(&self) -> PeerNetEnvSnapshot {
        self.local_net_env_snapshot_impl()
    }
    fn local_net_probe_snapshot(&self) -> LocalNetProbeSnapshot {
        self.local_net_probe_snapshot_impl()
    }
    fn run_link_diagnostics(&self) -> Result<(LinkDiagReport, bool), String> {
        self.run_link_diagnostics_impl()
    }
    fn run_console_link_diagnostics(&self) -> Result<ConsoleLinkDiagOutcome, String> {
        self.run_console_link_diagnostics_impl()
    }
}
