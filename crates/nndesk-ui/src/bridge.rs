//! UI 层与应用层解耦桥接契约：定义主控制台窗口所需的纯同步/无运行时业务端口与共享值对象。
//!
//! 本模块严禁引入 `tokio`、`iroh`、`rusqlite` 或平台系统依赖；桌面端组合根（`nndesk-desktop`）
//! 通过实现 `UiAppBridge`、`SessionCommandBridge` 与 `TerminalSessionBridge` 注入真实服务。
//!
//! @author kongweiguang

use std::collections::HashMap;

pub use nndesk_application::ports::system::RemoteAppCatalogEntry;
pub use nndesk_application::{
    CursorShapeUpdate, DisplayModeDescriptor, HostPlatformCapabilities, InstalledAppDescriptor,
    MacKeyMapping, MacModifierTarget, RemoteFsEntry, RemoteFsEntryKind, SystemControlKind,
    UpdatePhase, UpdateStatusSnapshot,
};
use nndesk_application::{
    LinkDiagReport, PeerNetEnvSnapshot, RemotePowerAction,
    ports::{
        storage::AppSettings,
        system::{PermissionStatus, PlatformPermissionState},
        transport::DiscoveredLanPeer,
    },
};
use nndesk_domain::{
    Device, DeviceId, QuickAppLaunchMode, QuickLaunchApp, QuickLaunchPreset, SessionId, TransferId,
};
pub use nndesk_domain::{RegistrationError, RegistrationErrorKind};
use uuid::Uuid;

#[path = "bridge_memory.rs"]
mod memory;
#[path = "bridge_session.rs"]
mod session;
#[path = "bridge_types.rs"]
mod types;

pub use memory::InMemoryUiBridge;
pub use session::{AudioDeviceItem, SessionCommandBridge, ViewerCursorSnapshot};
pub use types::{
    AccountSessionSnapshot, AssistAuthMode, ConsoleLinkDiagOutcome, DriverChoiceOption,
    DriverReadiness, FsDirectoryListing, HardwareCodecMode, HardwareCodecSettingError,
    HardwareCodecSource, HardwareCodecStatusSnapshot, HostServiceStatusSnapshot,
    IncomingControllerSession, LocalNetProbeSnapshot, LocalNodeStatus, OfferedRemoteFilesSummary,
    PeripheralDriverSnapshot, PortForwardRuleView, RegistrationMode, ServerProbeResult,
    SessionLaunchRequest, SystemControlAck, TransferProgressItem, UiExtraPreferences,
    VirtualAudioDriverSummary, VirtualDisplayDriverSummary,
};

/// 主控制台窗口业务动作桥接接口，由组合根注入真实 `application` 服务实现。
pub trait UiAppBridge: Send + Sync {
    /// 未实现专用目录时明确拒绝，避免把不可独立附着的应用展示为可选项。
    fn list_remote_standalone_apps(
        &self,
        _device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        Err(
            "The remote version does not support the single app directory. Please upgrade"
                .to_owned(),
        )
    }
    /// 旧桥也能提供稳定标识，不能凭空补全窗口或运行状态。
    fn list_remote_apps_v2(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        self.list_remote_installed_apps(device_id)
            .map(|apps| apps.into_iter().map(Into::into).collect())
    }

    /// 缺少图标能力时保留语义图标，不将可选能力当作目录错误。
    fn fetch_remote_app_icons(
        &self,
        _device_id: DeviceId,
        _paths: Vec<String>,
    ) -> Result<HashMap<String, Vec<u8>>, String> {
        Ok(HashMap::new())
    }

    /// 批量保存必须整体提交，旧桥不可循环单写制造部分成功。
    fn batch_add_quick_apps(
        &self,
        _device_id: DeviceId,
        _mode: QuickAppLaunchMode,
        _apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, String> {
        Err("Adding apps in bulk is not supported in this environment".into())
    }

    /// 仅传当前模式的行主键，避免覆盖另一模式的并发修改。
    fn reorder_quick_apps(
        &self,
        _device_id: DeviceId,
        _mode: QuickAppLaunchMode,
        _ordered_ids: Vec<Uuid>,
    ) -> Result<Device, String> {
        Err("Reordering apps is not supported in this environment".into())
    }

    /// 设备偏好独立于应用列表，空列表也需记忆。
    fn set_device_last_app_tab(
        &self,
        _device_id: DeviceId,
        _mode: QuickAppLaunchMode,
    ) -> Result<(), String> {
        Err("Saving app tabs is not supported in this environment".into())
    }

    /// 单独窗口不可隐式降级成整桌面会话。
    fn launch_standalone_app(
        &self,
        _device_id: DeviceId,
        _app: QuickLaunchApp,
    ) -> Result<(), String> {
        Err("Opening separately is not available yet: the separate window session manager is not connected".into())
    }

    /// 返回本机节点状态胶囊数据与 `EndpointIdentity`。
    fn local_node_status(&self) -> LocalNodeStatus;
    /// 返回本机可分享的完整协助票据（`nnd1:...`）。
    fn local_share_ticket(&self) -> String;
    /// 返回当前生效的 6 位临时访问 PIN。
    fn local_temporary_pin(&self) -> String;
    /// 手动刷新 6 位临时访问 PIN 并返回最新值。
    fn refresh_temporary_pin(&self) -> Result<String, String>;
    /// 将指定文本复制到系统剪贴板（由基础设施层适配器执行）。
    fn copy_to_clipboard(&self, text: &str) -> Result<(), String>;
    /// 读取设备簿全部已配对远端设备快照（不包含本机）。
    fn devices(&self) -> Vec<Device>;
    /// 读取局域网 mDNS 自动发现的同网段节点列表。
    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer>;
    /// 读取当前正在远程控制或观看本机的全部入站会话快照。
    fn incoming_controllers(&self) -> Vec<IncomingControllerSession> {
        Vec::new()
    }
    /// 主动断开单个正在远控本机的入站会话。
    fn disconnect_incoming_controller(&self, _session_id: SessionId) -> Result<(), String> {
        Err("No matching inbound remote control session to disconnect".to_owned())
    }
    /// 主动断开全部正在远控本机的入站会话。
    fn disconnect_all_incoming_controllers(&self) -> Result<(), String> {
        Ok(())
    }
    /// 读取当前文件传输任务列表及其实时吞吐快照。
    fn transfers(&self) -> Vec<TransferProgressItem>;
    /// 读取当前持久化设置模型。
    fn settings(&self) -> AppSettings;
    /// 按乐观 `expected_revision` 门禁保存设置；冲突或 I/O 失败必须返回可读中文原因。
    fn save_settings(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String>;
    /// 修改本机对外显示的设备名称（同步更新设置、被控编排器、云端注册与 mDNS）。
    fn rename_local_device(&self, new_name: String) -> Result<AppSettings, String> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err("The computer name cannot be empty".to_owned());
        }
        let mut draft = self.settings();
        let rev = draft.revision;
        draft.device_name = trimmed.chars().take(64).collect();
        self.save_settings(draft, rev)
    }
    /// 启动独立远程桌面会话窗口。
    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String>;
    /// 向离线设备发送 Wake-on-LAN 局域网唤醒魔术包。
    fn wake_device(&self, device_id: DeviceId) -> Result<(), String>;
    /// 重命名指定设备并返回更新后的设备聚合。
    fn rename_device(&self, device_id: DeviceId, new_name: String) -> Result<Device, String>;
    /// 切换设备收藏状态并返回更新后的设备聚合。
    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String>;
    /// 将「最近连接」中的票据或 `EndpointId` 加入或取消收藏设备簿。
    fn toggle_recent_target_favorite(&self, _target_input: &str) -> Result<Option<Device>, String> {
        Ok(None)
    }
    /// 从设备簿移除指定设备。
    fn remove_device(&self, device_id: DeviceId) -> Result<(), String>;
    /// 新增或更新指定设备的快速启动预设。
    fn upsert_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String>;
    /// 向远端设备下发电源或锁屏指令。
    fn send_power_action(
        &self,
        device_id: DeviceId,
        action: RemotePowerAction,
    ) -> Result<(), String>;
    /// 打开指定设备的独立原生远程终端窗口（尚未建立会话时按需建轻量通道）。
    fn open_terminal(&self, device_id: DeviceId) -> Result<(), String>;
    /// 打开指定设备的端口映射管理弹框。
    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String>;
    /// 触发向目标设备上传本地文件。
    fn start_file_upload(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String>;
    /// 取消进行中的文件传输任务。
    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String>;
    /// 暂停/恢复进行中的文件传输任务。
    fn pause_transfer(&self, _transfer_id: TransferId) -> Result<(), String> {
        Err("The current transfer channel does not support pausing midway. Cancel and retry instead".to_owned())
    }
    fn resume_transfer(&self, _transfer_id: TransferId) -> Result<(), String> {
        Err("The current transfer channel does not support resuming paused tasks".to_owned())
    }
    /// 重试已失败或已取消的文件传输任务。
    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String>;
    /// 返回指定设备当前活跃远控会话窗口数量。
    fn active_session_count(&self, _device_id: &DeviceId) -> usize {
        0
    }
    /// 聚焦并前置展示指定设备已打开的远控会话窗口。
    fn focus_device_session(&self, _device_id: &DeviceId) -> Result<(), String> {
        Err("No active remote control window found for this device".to_owned())
    }
    /// 断开指定设备的全部活跃远控会话并清理窗口与传输资源。
    fn disconnect_device_sessions(&self, _device_id: &DeviceId) -> Result<(), String> {
        Err("No active remote control session to disconnect".to_owned())
    }
    /// 读取持久化的最近远程协助目标列表。
    fn recent_assist_targets(&self) -> Vec<String> {
        Vec::new()
    }
    /// 持久化保存最近远程协助目标列表。
    fn save_recent_assist_targets(&self, _targets: Vec<String>) -> Result<(), String> {
        Ok(())
    }
    /// 读取当前自建服务器账号登录态与设备同步摘要。
    fn account_snapshot(&self) -> AccountSessionSnapshot {
        AccountSessionSnapshot::default()
    }
    /// 登录自建 `nndesk-server` 账号并返回最新账号会话快照。
    fn login_account(
        &self,
        _server_url: &str,
        _username: &str,
        _password: &str,
    ) -> Result<AccountSessionSnapshot, String> {
        Err("No self-hosted server client is connected yet. Configure a server in Settings → Network or use a P2P direct connection".to_owned())
    }
    /// 在自建 `nndesk-server` 注册新账号并登录；邀请注册时携带可选邀请码。
    fn register_account(
        &self,
        _server_url: &str,
        _username: &str,
        _password: &str,
        _invite_code: Option<&str>,
    ) -> Result<AccountSessionSnapshot, RegistrationError> {
        Err(RegistrationError::other(
            "No self-hosted server client is connected yet, so accounts cannot be registered online",
        ))
    }
    /// 退出当前自建服务器账号并清理本地会话令牌。
    fn logout_account(&self) -> Result<(), String> {
        Ok(())
    }
    /// 立即向自建服务器同步账号下已绑定设备列表，返回同步到的设备数量。
    fn sync_account_devices(&self) -> Result<usize, String> {
        Err("Please sign in to your self-hosted server account before syncing devices".to_owned())
    }
    /// 探测自建 `nndesk-server` HTTP 连通性、往返延迟与中继节点状态。
    fn test_server_connection(&self, _server_url: &str) -> Result<ServerProbeResult, String> {
        Err("The server connectivity probe service is not connected".to_owned())
    }
    /// 只读探测自建 `nndesk-server` 注册策略（`registration_mode`）与内置中继通告；
    /// 严禁修改本地中继偏好、持久化会话或接管证书提示。
    fn probe_server_registration_policy(
        &self,
        _server_url: &str,
    ) -> Result<ServerProbeResult, String> {
        Err("The server registration policy probe service is not connected".to_owned())
    }
    /// 读取扩展界面偏好配置。
    fn ui_preferences(&self) -> UiExtraPreferences {
        UiExtraPreferences::default()
    }
    /// 保存扩展界面偏好配置。
    fn save_ui_preferences(&self, _prefs: UiExtraPreferences) -> Result<(), String> {
        Ok(())
    }
    /// 读取当前本机硬件编解码加速运行态及显卡驱动异常保护降级快照。
    fn hardware_codec_status(&self) -> HardwareCodecStatusSnapshot {
        HardwareCodecStatusSnapshot::default()
    }
    /// 在隔离探针中强制重新检测本机硬件编解码能力，并同步更新桌面端与系统服务能力声明。
    fn reprobe_hardware_codecs(&self) -> Result<HardwareCodecStatusSnapshot, String> {
        Ok(self.hardware_codec_status())
    }
    /// 协调持久化用户「硬件编解码加速」开关偏好并同步本机/后台系统服务；默认测试桩仅落盘偏好。
    fn set_hardware_codec_enabled(
        &self,
        enabled: bool,
    ) -> Result<HardwareCodecStatusSnapshot, HardwareCodecSettingError> {
        let mut prefs = self.ui_preferences();
        prefs.hardware_codec_enabled = enabled;
        self.save_ui_preferences(prefs)
            .map_err(HardwareCodecSettingError::local)?;
        Ok(self.hardware_codec_status())
    }
    /// 查询本机是否已配置固定无人值守密码（0ms 内存/快照查询；不返回密码明文）。
    fn unattended_password_configured(&self) -> bool {
        false
    }
    /// 安全写入固定无人值守访问密码。
    fn set_unattended_password(&self, _password: &str) -> Result<(), String> {
        Err(
            "The encrypted Vault unattended password storage service is not connected yet"
                .to_owned(),
        )
    }
    /// 带操作 ID 提交无人值守密码；返回 `true` 表示已同步完成，`false` 表示等待异步回执。
    /// 默认桥接沿用同步旧接口，桌面端再覆盖为 GUI 异步、测试线程同步的实现。
    fn set_unattended_password_with_operation(
        &self,
        _operation_id: u64,
        password: &str,
    ) -> Result<bool, String> {
        self.set_unattended_password(password).map(|_| true)
    }
    /// 清除无人值守密码，并在需要时于同一后端事务中将外部验证方式回退为仅临时验证码。
    fn clear_unattended_password_with_operation(
        &self,
        operation_id: u64,
        _fallback_to_pin_only: bool,
    ) -> Result<bool, String> {
        self.set_unattended_password_with_operation(operation_id, "")
    }
    /// 读取当前全部端口映射规则及其本地监听运行态快照。
    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        Vec::new()
    }
    /// 读取指定设备专属的端口映射规则列表（默认回退全局列表以保向后兼容）。
    fn port_forward_rules_for(&self, _device_id: DeviceId) -> Vec<PortForwardRuleView> {
        self.port_forward_rules()
    }
    /// 检查本地 `127.0.0.1:<local_port>` 当前是否可绑定。
    fn is_local_port_available(&self, local_port: u16) -> bool {
        local_port >= 1024
            && !self
                .port_forward_rules()
                .iter()
                .any(|item| item.rule.bind_port == local_port)
    }
    /// 从偏好端口出发推荐一个当前未冲突的非特权本地监听端口。
    fn recommend_available_local_port(&self, preferred: u16) -> u16 {
        types::recommend_nonprivileged_port(preferred, |port| self.is_local_port_available(port))
    }

    /// 新增并立即激活一条本地到远端的 TCP 端口映射规则。
    fn add_port_forward_rule(
        &self,
        _device_id: DeviceId,
        _local_port: u16,
        _remote_host: String,
        _remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        Err("The port forwarding tunnel service is not connected yet".to_owned())
    }

    /// 新增并立即激活一条可选自定义规则名称的本地到远端 TCP 端口映射规则（默认回退 `add_port_forward_rule`）。
    fn add_port_forward_rule_named(
        &self,
        device_id: DeviceId,
        _name: Option<String>,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.add_port_forward_rule(device_id, local_port, remote_host, remote_port)
    }

    /// 启停指定端口映射规则的本地监听隧道并返回最新状态快照。
    fn toggle_port_forward_rule(
        &self,
        _device_id: DeviceId,
        _rule_id: Uuid,
        _enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        Err("The port forwarding tunnel service is not connected yet".to_owned())
    }

    /// 停止并删除指定端口映射规则。
    fn remove_port_forward_rule(&self, _rule_id: Uuid) -> Result<(), String> {
        Err("The port forwarding tunnel service is not connected yet".to_owned())
    }

    /// 一键切换并持久化应用自建私有中继地址。
    fn apply_custom_relay(&self, relay_url: &str) -> Result<AppSettings, String> {
        let trimmed = relay_url.trim();
        if trimmed.is_empty() {
            return Err("The self-hosted relay address cannot be empty".to_owned());
        }
        let mut next = self.settings();
        let expected_revision = next.revision;
        next.relay_policy =
            nndesk_application::ports::transport::RelayPolicy::Custom(vec![trimmed.to_owned()]);
        self.save_settings(next, expected_revision)
    }

    /// 读取本机操作系统的录屏/输入注入/系统音频权限巡检状态。
    fn platform_permission_state(&self) -> PlatformPermissionState {
        PlatformPermissionState {
            screen_capture: PermissionStatus::Granted,
            input_injection: PermissionStatus::Granted,
            audio_capture: PermissionStatus::Granted,
            missing_permissions: Vec::new(),
            guidance: None,
        }
    }

    /// 打开对应权限的操作系统设置面板。
    fn open_permission_settings(&self, _permission: &str) -> Result<(), String> {
        Err("This platform cannot open the system permission settings yet. Please grant the permission manually in system settings".to_owned())
    }

    /// 新增或更新指定设备的快速启动远端应用。
    fn upsert_quick_app(
        &self,
        _device_id: DeviceId,
        _app: QuickLaunchApp,
    ) -> Result<Device, String> {
        Err("The quick launch app saving service is not connected yet".to_owned())
    }

    /// 从设备簿移除指定设备的快速启动远端应用。
    fn remove_quick_app(&self, _device_id: DeviceId, _app_id: Uuid) -> Result<Device, String> {
        Err("The quick launch app removal service is not connected yet".to_owned())
    }

    /// 查询目标设备已安装的桌面应用列表。
    fn list_remote_installed_apps(
        &self,
        _device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        Ok(Vec::new())
    }

    /// 一键连接并在目标设备上启动指定的快速启动应用。
    fn launch_quick_app(&self, _device_id: DeviceId, _app: QuickLaunchApp) -> Result<(), String> {
        Err("The remote quick launch app service is not connected yet".to_owned())
    }

    /// 打开指定设备的独立双栏文件传输窗口。
    fn open_file_transfer_window(&self, _device_id: DeviceId) -> Result<(), String> {
        Err("The separate file transfer window is not connected yet".to_owned())
    }

    /// 返回本机主机名。
    fn local_hostname(&self) -> String {
        "This computer".to_owned()
    }

    /// 列出本机“此电脑”盘符与常用快捷目录。
    fn list_local_roots(&self) -> Result<FsDirectoryListing, String> {
        Ok(FsDirectoryListing::default())
    }

    /// 列出本机指定目录下的直接子条目。
    fn list_local_dir(&self, _path: &str) -> Result<FsDirectoryListing, String> {
        Ok(FsDirectoryListing::default())
    }

    /// 在本机指定父目录下新建子文件夹。
    fn create_local_dir(&self, _parent_path: &str, _name: &str) -> Result<String, String> {
        Err("The local directory creation service is not connected yet".to_owned())
    }

    /// 列出远端设备“此电脑”盘符与常用快捷目录。
    fn list_remote_roots(&self, _device_id: DeviceId) -> Result<FsDirectoryListing, String> {
        Err("The remote file browsing service is not connected yet".to_owned())
    }

    /// 列出远端设备指定目录下的直接子条目。
    fn list_remote_dir(
        &self,
        _device_id: DeviceId,
        _path: &str,
    ) -> Result<FsDirectoryListing, String> {
        Err("The remote file browsing service is not connected yet".to_owned())
    }

    /// 读取应用内签名自更新状态快照。
    fn update_status(&self) -> UpdateStatusSnapshot {
        UpdateStatusSnapshot::default()
    }
    /// 触发一次异步签名更新清单检查。
    fn check_for_updates(&self) -> Result<(), String> {
        Err("This build does not include the in-app update service".to_owned())
    }
    /// 开始下载并校验最近一次检查命中的更新归档包。
    fn download_update(&self) -> Result<(), String> {
        Err("No update version to download".to_owned())
    }
    /// 取消进行中的更新包下载。
    fn cancel_update_download(&self) -> Result<(), String> {
        Ok(())
    }
    /// 应用已完成验签与解压的更新载荷并重启应用。
    fn install_update_and_restart(&self) -> Result<(), String> {
        Err("No ready update package to install".to_owned())
    }
    /// 在系统默认浏览器中打开官方 GitHub Releases 发布页。
    fn open_releases_page(&self) -> Result<(), String> {
        Err("This build cannot open the system browser directly".to_owned())
    }
    /// 读取本机虚拟显示器与虚拟麦克风驱动的只读健康状态快照。
    fn peripheral_driver_snapshot(&self) -> PeripheralDriverSnapshot {
        PeripheralDriverSnapshot::default()
    }
    /// 主动重新探测本机虚拟外设驱动状态并返回最新快照。
    fn refresh_peripheral_drivers(&self) -> Result<PeripheralDriverSnapshot, String> {
        Ok(self.peripheral_driver_snapshot())
    }
    /// 安装或修复随包附带的签名虚拟显示器驱动，返回可读中文结果摘要。
    fn install_virtual_display_driver(&self) -> Result<String, String> {
        Err("This build does not support one-click virtual display driver installation".to_owned())
    }
    /// 启用本机已安装的 Steam 官方 WHQL 虚拟音频驱动，返回可读中文结果摘要。
    fn enable_steam_virtual_audio(&self) -> Result<String, String> {
        Err("This build does not support enabling the Steam virtual sound card".to_owned())
    }
    /// 在系统默认浏览器中安全打开受控的外部驱动获取链接（如 VB-Cable 官方页）。
    fn open_external_driver_url(&self, _url: &str) -> Result<(), String> {
        Err("This build cannot open external driver pages directly".to_owned())
    }
    /// 在远端设备指定父目录下新建子文件夹。
    fn create_remote_dir(
        &self,
        _device_id: DeviceId,
        _parent_path: &str,
        _name: &str,
    ) -> Result<String, String> {
        Err("The remote directory creation service is not connected yet".to_owned())
    }
    /// 将选中的本机文件或文件夹上传到远端指定目录。
    fn start_file_upload_to_dir(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
        _remote_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.start_file_upload(device_id, local_paths)
    }
    /// 将选中的远端文件或文件夹下载到本机指定目录。
    fn start_file_download_to_dir(
        &self,
        _device_id: DeviceId,
        _remote_paths: Vec<String>,
        _local_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        Err("The remote file download service is not connected yet".to_owned())
    }
    /// 批量暂停/恢复/取消/清理传输任务。
    fn pause_all_transfers(&self) -> Result<(), String> {
        Ok(())
    }
    fn resume_all_transfers(&self) -> Result<(), String> {
        Ok(())
    }
    fn cancel_all_transfers(&self) -> Result<(), String> {
        Ok(())
    }
    fn clear_finished_transfers(&self) -> Result<(), String> {
        Ok(())
    }
    /// 读取本机网络环境快速快照（零网络开销，仅读取本机静态网卡 IPv6/TUN 与已缓存状态）。
    fn local_net_env_snapshot(&self) -> PeerNetEnvSnapshot {
        PeerNetEnvSnapshot::default()
    }
    /// 读取主控台本机单端预检完整快照（含是否已执行过公网 STUN 探测、耗时与反射地址）。
    fn local_net_probe_snapshot(&self) -> LocalNetProbeSnapshot {
        LocalNetProbeSnapshot {
            env: self.local_net_env_snapshot(),
            probed: false,
            probe_elapsed_ms: None,
            reflexive_addr: None,
            checked_at_label: None,
        }
    }
    /// 执行一次无感链路诊断（兼容旧签名）。
    fn run_link_diagnostics(&self) -> Result<(LinkDiagReport, bool), String> {
        Ok((
            LinkDiagReport {
                local_env: self.local_net_env_snapshot(),
                ..LinkDiagReport::default()
            },
            false,
        ))
    }
    /// 执行主控台无感链路诊断：有活跃远控会话时返回双端 `ActiveSession`，否则返回零伪造的本机 `LocalOnly`。
    fn run_console_link_diagnostics(&self) -> Result<ConsoleLinkDiagOutcome, String> {
        let (report, has_remote) = self.run_link_diagnostics()?;
        if has_remote {
            Ok(ConsoleLinkDiagOutcome::ActiveSession(report))
        } else {
            Ok(ConsoleLinkDiagOutcome::LocalOnly(LocalNetProbeSnapshot {
                env: report.local_env,
                probed: true,
                probe_elapsed_ms: None,
                reflexive_addr: None,
                checked_at_label: None,
            }))
        }
    }
    /// 读取本机 Windows 后台系统服务运行态快照（0ms 纯内存读取；非 Windows 返回 `supported = false`）。
    fn host_service_status(&self) -> HostServiceStatusSnapshot {
        HostServiceStatusSnapshot::default()
    }
    /// 触发受控 UAC 提权安装并启动 Windows 后台系统服务（完成后自动切换为服务委派模式）。
    fn enable_host_service(&self) -> Result<String, String> {
        Err("This platform does not support the Windows background system service".to_owned())
    }
    /// 触发受控 UAC 提权停用并卸载 Windows 后台系统服务（完成后自动切回普通单进程模式）。
    fn disable_host_service(&self) -> Result<String, String> {
        Err("This platform does not support the Windows background system service".to_owned())
    }
    /// 委派已启用但 IPC 断开时立即触发一次可等待重连与快照刷新（默认直接返回当前状态）。
    fn retry_host_service_connection(&self) -> Result<HostServiceStatusSnapshot, String> {
        Ok(self.host_service_status())
    }
}
