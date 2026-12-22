//! `InMemoryUiBridge` 构造、互斥锁封装及面向外置测试夹具的状态注入与断言检查方法。
//!
//! 拆离自 `bridge_memory.rs` 以保持单文件 `<500` 行高内聚。
//!
//! @author kongweiguang

use std::{collections::HashMap, sync::Mutex};

use chrono::Utc;
use nndesk_application::ports::{
    storage::AppSettings,
    system::{PermissionStatus, PlatformPermissionState},
    transport::{DiscoveredLanPeer, RelayPolicy},
};
use nndesk_domain::{
    Device, DeviceId, EndpointIdentity, QuickLaunchApp, TransferId, TransferState,
};

use uuid::Uuid;

use super::{
    AccountSessionSnapshot, InMemoryUiBridge, IncomingControllerSession, InstalledAppDescriptor,
    LocalNodeStatus, PeripheralDriverSnapshot, PortForwardRuleView, SessionLaunchRequest,
    TransferProgressItem, UiExtraPreferences, ext,
};
use crate::bridge::RemoteFsEntry;

pub(crate) struct InMemoryBridgeState {
    pub(crate) node_status: LocalNodeStatus,
    pub(crate) share_ticket: String,
    pub(crate) temporary_pin: String,
    pub(crate) pin_counter: u32,
    pub(crate) devices: Vec<Device>,
    pub(crate) lan_peers: Vec<DiscoveredLanPeer>,
    pub(crate) incoming_controllers: Vec<IncomingControllerSession>,
    pub(crate) transfers: Vec<TransferProgressItem>,
    pub(crate) port_forward_rules: Vec<PortForwardRuleView>,
    pub(crate) port_forward_owners: HashMap<Uuid, DeviceId>,
    pub(crate) settings: AppSettings,
    pub(crate) last_copied: Option<String>,
    pub(crate) launched_sessions: Vec<SessionLaunchRequest>,
    pub(crate) active_sessions: HashMap<DeviceId, usize>,
    pub(crate) recent_assist_targets: Vec<String>,
    pub(crate) account: AccountSessionSnapshot,
    pub(crate) ui_prefs: UiExtraPreferences,
    pub(crate) unattended_password_configured: bool,
    pub(crate) fail_next_settings_save: Option<String>,
    pub(crate) permission_state: PlatformPermissionState,
    pub(crate) opened_permission_settings: Vec<String>,
    pub(crate) remote_installed_apps: Vec<InstalledAppDescriptor>,
    pub(crate) launched_quick_apps: Vec<(DeviceId, QuickLaunchApp)>,
    pub(crate) local_hostname: String,
    pub(crate) local_fs: HashMap<String, Vec<RemoteFsEntry>>,
    pub(crate) remote_fs: HashMap<String, Vec<RemoteFsEntry>>,
    pub(crate) peripheral_drivers: PeripheralDriverSnapshot,
    pub(crate) opened_driver_urls: Vec<String>,
    pub(crate) update_status: crate::bridge::UpdateStatusSnapshot,
    pub(crate) opened_releases_count: usize,
    pub(crate) install_restart_count: usize,
}

impl InMemoryUiBridge {
    /// 按给定本机节点标识、设备列表、局域网发现列表与设置创建内存桥接实例。
    pub fn new(
        local_endpoint: EndpointIdentity,
        devices: Vec<Device>,
        lan_peers: Vec<DiscoveredLanPeer>,
        settings: AppSettings,
    ) -> Self {
        let share_ticket = format!("nnd1:{}", local_endpoint.as_str());
        Self {
            state: Mutex::new(InMemoryBridgeState {
                node_status: LocalNodeStatus::ready_direct(local_endpoint),
                share_ticket,
                temporary_pin: "847291".to_owned(),
                pin_counter: 1,
                devices,
                lan_peers,
                incoming_controllers: Vec::new(),
                transfers: Vec::new(),
                port_forward_rules: Vec::new(),
                port_forward_owners: HashMap::new(),
                settings,
                last_copied: None,
                launched_sessions: Vec::new(),
                active_sessions: HashMap::new(),
                recent_assist_targets: Vec::new(),
                account: AccountSessionSnapshot::default(),
                ui_prefs: UiExtraPreferences::default(),
                unattended_password_configured: false,
                fail_next_settings_save: None,
                permission_state: PlatformPermissionState {
                    screen_capture: PermissionStatus::Granted,
                    input_injection: PermissionStatus::Granted,
                    audio_capture: PermissionStatus::Granted,
                    missing_permissions: Vec::new(),
                    guidance: None,
                },
                opened_permission_settings: Vec::new(),
                remote_installed_apps: ext::default_remote_installed_apps(),
                launched_quick_apps: Vec::new(),
                local_hostname: "NNDesk-Local-PC".to_owned(),
                local_fs: ext::fs::default_local_fs(),
                remote_fs: ext::fs::default_remote_fs(),
                peripheral_drivers: PeripheralDriverSnapshot::default(),
                opened_driver_urls: Vec::new(),
                update_status: crate::bridge::UpdateStatusSnapshot::default(),
                opened_releases_count: 0,
                install_restart_count: 0,
            }),
        }
    }

    /// 获取可变状态锁并执行闭包，统一收敛互斥锁异常为可读中文错误。
    pub(super) fn with_mut<T>(
        &self,
        f: impl FnOnce(&mut InMemoryBridgeState) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "Internal state lock unavailable".to_owned())?;
        f(&mut guard)
    }

    /// 获取只读状态锁并读取快照，锁异常时安全回退 `Default`。
    pub(super) fn read_or_default<T: Default>(
        &self,
        f: impl FnOnce(&InMemoryBridgeState) -> T,
    ) -> T {
        self.state.lock().map(|g| f(&g)).unwrap_or_default()
    }

    /// 获取只读状态锁并执行闭包，统一收敛互斥锁异常。
    pub(super) fn with_ref<T>(
        &self,
        f: impl FnOnce(&InMemoryBridgeState) -> Result<T, String>,
    ) -> Result<T, String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "Internal state lock unavailable".to_owned())?;
        f(&guard)
    }

    /// 校验设备是否存在于内存设备列表中，不存在时返回标准中文错误。
    pub(super) fn ensure_device_exists(&self, device_id: DeviceId) -> Result<(), String> {
        self.with_ref(|guard| {
            guard
                .devices
                .iter()
                .any(|d| d.id == device_id)
                .then_some(())
                .ok_or_else(|| "Target device not found".to_owned())
        })
    }

    /// 执行 `AppSettings` 乐观锁保存与自定义中继非空校验。
    pub(super) fn save_settings_checked(
        &self,
        mut draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        self.with_mut(|guard| {
            if let Some(err) = guard.fail_next_settings_save.take() {
                return Err(err);
            }
            if guard.settings.revision != expected_revision {
                return Err(format!(
                    "Config version conflict (expected {}, current {}). Please retry",
                    expected_revision, guard.settings.revision
                ));
            }
            if matches!(&draft.relay_policy, RelayPolicy::Custom(urls) if urls.is_empty()) {
                return Err("The custom private relay list cannot be empty".to_owned());
            }
            draft.revision = expected_revision.saturating_add(1);
            guard.settings = draft.clone();
            Ok(draft)
        })
    }

    /// 按设备筛选归属该设备的端口映射规则副本。
    pub(super) fn filter_port_forward_rules(
        &self,
        device_id: DeviceId,
    ) -> Vec<PortForwardRuleView> {
        self.state
            .lock()
            .map(|guard| {
                guard
                    .port_forward_rules
                    .iter()
                    .filter(|item| {
                        guard
                            .port_forward_owners
                            .get(&item.rule.id)
                            .is_none_or(|owner| *owner == device_id)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 注入平台权限巡检快照，供测试验证远程协助页权限引导条的显示与授权后自动消失。
    pub fn set_permission_state(&self, state: PlatformPermissionState) {
        if let Ok(mut guard) = self.state.lock() {
            guard.permission_state = state;
        }
    }

    /// 返回测试期间通过 `open_permission_settings` 请求打开的系统权限标识列表。
    pub fn opened_permission_settings(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|g| g.opened_permission_settings.clone())
            .unwrap_or_default()
    }

    /// 读取最近一次经桥接复制到剪贴板的文本，供测试断言交互闭环。
    pub fn last_copied(&self) -> Option<String> {
        self.state.lock().ok().and_then(|g| g.last_copied.clone())
    }

    /// 读取已经发起的全部远程会话请求记录。
    pub fn launched_sessions(&self) -> Vec<SessionLaunchRequest> {
        self.state
            .lock()
            .map(|g| g.launched_sessions.clone())
            .unwrap_or_default()
    }

    /// 注入下一次保存设置时的错误原因，用于验证设置页异常提示与草稿保留。
    pub fn inject_settings_save_error(&self, message: Option<String>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.fail_next_settings_save = message;
        }
    }

    /// 覆盖内存桥接返回的远端已安装应用列表，供测试验证快速启动应用挑选与空态提示。
    pub fn set_remote_installed_apps(&self, apps: Vec<InstalledAppDescriptor>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.remote_installed_apps = apps;
        }
    }

    /// 注入模拟的当前入站被控会话列表，供测试验证「本机被控中」展开/折叠与踢出闭环。
    pub fn set_incoming_controllers(&self, controllers: Vec<IncomingControllerSession>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.incoming_controllers = controllers;
        }
    }

    /// 读取测试期间经 `launch_quick_app` 触发的全部快速启动调用记录。
    pub fn launched_quick_apps(&self) -> Vec<(DeviceId, QuickLaunchApp)> {
        self.state
            .lock()
            .map(|g| g.launched_quick_apps.clone())
            .unwrap_or_default()
    }

    /// 注入本机虚拟外设驱动快照，供测试验证设置页「虚拟外设与驱动」状态展示与动作触发闭环。
    pub fn set_peripheral_driver_snapshot(&self, snapshot: PeripheralDriverSnapshot) {
        if let Ok(mut guard) = self.state.lock() {
            guard.peripheral_drivers = snapshot;
        }
    }

    /// 返回测试期间通过 `open_external_driver_url` 请求打开的全部外部驱动 URL 记录。
    pub fn opened_driver_urls(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|g| g.opened_driver_urls.clone())
            .unwrap_or_default()
    }

    /// 注入应用内签名自更新状态快照，供测试验证顶栏按需更新图标、非阻塞浮层与「关于」页交互闭环。
    pub fn set_update_status(&self, status: crate::bridge::UpdateStatusSnapshot) {
        if let Ok(mut guard) = self.state.lock() {
            guard.update_status = status;
        }
    }

    /// 返回测试期间请求打开官方 GitHub Releases 页面的累计次数。
    pub fn opened_releases_count(&self) -> usize {
        self.read_or_default(|g| g.opened_releases_count)
    }

    /// 返回测试期间触发“重启并安装更新”的累计次数。
    pub fn install_restart_count(&self) -> usize {
        self.read_or_default(|g| g.install_restart_count)
    }

    /// 将指定内存传输任务推进到 `InProgress` 并写入已传字节与吞吐率。
    pub fn advance_transfer_to_in_progress(
        &self,
        transfer_id: TransferId,
        transferred_bytes: u64,
        throughput_bytes_per_sec: u64,
    ) -> Result<(), String> {
        self.with_mut(|guard| {
            let item = guard
                .transfers
                .iter_mut()
                .find(|entry| entry.task.id == transfer_id)
                .ok_or_else(|| "Target transfer task not found".to_owned())?;
            let now = Utc::now();
            if item.task.state == TransferState::Queued {
                item.task
                    .transition_to(TransferState::InProgress, now)
                    .map_err(|e| e.to_string())?;
            }
            item.task
                .record_progress(transferred_bytes, now)
                .map_err(|e| e.to_string())?;
            item.throughput_bytes_per_sec = throughput_bytes_per_sec;
            Ok(())
        })
    }

    /// 将指定内存传输任务依状态机严格经 `Verifying` 推进至 `Completed` 终态。
    pub fn complete_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.with_mut(|guard| {
            let item = guard
                .transfers
                .iter_mut()
                .find(|entry| entry.task.id == transfer_id)
                .ok_or_else(|| "Target transfer task not found".to_owned())?;
            let now = Utc::now();
            if item.task.state == TransferState::Queued {
                item.task
                    .transition_to(TransferState::InProgress, now)
                    .map_err(|e| e.to_string())?;
            }
            let total = item.task.total_bytes;
            item.task
                .record_progress(total, now)
                .map_err(|e| e.to_string())?;
            item.task
                .transition_to(TransferState::Verifying, now)
                .map_err(|e| e.to_string())?;
            item.task
                .finish_verification([7u8; 32], now)
                .map_err(|e| e.to_string())?;
            item.throughput_bytes_per_sec = 0;
            Ok(())
        })
    }
}
