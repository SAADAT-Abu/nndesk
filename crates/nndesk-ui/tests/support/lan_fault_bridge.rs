//! LAN 会话启动故障注入桥接：仅改写 `open_session`，其余端口委托真实内存实现。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::{
    RemotePowerAction,
    ports::{storage::AppSettings, transport::DiscoveredLanPeer},
};
use nndesk_domain::{Device, DeviceId, QuickLaunchPreset, TransferId};
use nndesk_ui::{
    InMemoryUiBridge, LocalNodeStatus, SessionLaunchRequest, TransferProgressItem, UiAppBridge,
};

pub(crate) const INJECTED_OPEN_SESSION_ERROR: &str = "注入的 LAN 会话启动失败";

/// 仅让 `open_session` 失败的测试装饰器，避免测试桩改变无关界面状态。
pub(crate) struct OpenSessionFaultBridge {
    inner: Arc<InMemoryUiBridge>,
    pub(crate) attempts: Arc<Mutex<Vec<SessionLaunchRequest>>>,
}

impl OpenSessionFaultBridge {
    /// 包装内存桥接并创建独立的请求记录，供窗口断言后检查实际提交内容。
    pub(crate) fn new(inner: Arc<InMemoryUiBridge>) -> Self {
        Self {
            inner,
            attempts: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl UiAppBridge for OpenSessionFaultBridge {
    /// 转发本机节点快照。
    fn local_node_status(&self) -> LocalNodeStatus {
        self.inner.local_node_status()
    }

    /// 转发本机票据。
    fn local_share_ticket(&self) -> String {
        self.inner.local_share_ticket()
    }

    /// 转发临时验证码。
    fn local_temporary_pin(&self) -> String {
        self.inner.local_temporary_pin()
    }

    /// 转发验证码刷新。
    fn refresh_temporary_pin(&self) -> Result<String, String> {
        self.inner.refresh_temporary_pin()
    }

    /// 转发剪贴板写入。
    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        self.inner.copy_to_clipboard(text)
    }

    /// 转发设备簿快照。
    fn devices(&self) -> Vec<Device> {
        self.inner.devices()
    }

    /// 转发局域网发现快照。
    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer> {
        self.inner.discovered_lan_peers()
    }

    /// 转发传输任务快照。
    fn transfers(&self) -> Vec<TransferProgressItem> {
        self.inner.transfers()
    }

    /// 转发持久化设置。
    fn settings(&self) -> AppSettings {
        self.inner.settings()
    }

    /// 转发设置保存及乐观锁校验。
    fn save_settings(
        &self,
        draft: AppSettings,
        expected_revision: u64,
    ) -> Result<AppSettings, String> {
        self.inner.save_settings(draft, expected_revision)
    }

    /// 记录请求后返回确定性失败，且不调用底层成功路径。
    fn open_session(&self, request: SessionLaunchRequest) -> Result<(), String> {
        self.attempts
            .lock()
            .expect("open-session attempts mutex poisoned")
            .push(request);
        Err(INJECTED_OPEN_SESSION_ERROR.to_owned())
    }

    /// 转发局域网唤醒。
    fn wake_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.inner.wake_device(device_id)
    }

    /// 转发设备重命名。
    fn rename_device(&self, device_id: DeviceId, new_name: String) -> Result<Device, String> {
        self.inner.rename_device(device_id, new_name)
    }

    /// 转发设备收藏切换。
    fn toggle_favorite(&self, device_id: DeviceId) -> Result<Device, String> {
        self.inner.toggle_favorite(device_id)
    }

    /// 转发设备移除。
    fn remove_device(&self, device_id: DeviceId) -> Result<(), String> {
        self.inner.remove_device(device_id)
    }

    /// 转发快速启动预设保存。
    fn upsert_preset(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        self.inner.upsert_preset(device_id, preset)
    }

    /// 转发电源动作。
    fn send_power_action(
        &self,
        device_id: DeviceId,
        action: RemotePowerAction,
    ) -> Result<(), String> {
        self.inner.send_power_action(device_id, action)
    }

    /// 转发终端窗口打开。
    fn open_terminal(&self, device_id: DeviceId) -> Result<(), String> {
        self.inner.open_terminal(device_id)
    }

    /// 转发端口映射弹层打开。
    fn open_port_forward(&self, device_id: DeviceId) -> Result<(), String> {
        self.inner.open_port_forward(device_id)
    }

    /// 转发文件上传。
    fn start_file_upload(
        &self,
        device_id: DeviceId,
        local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.inner.start_file_upload(device_id, local_paths)
    }

    /// 转发传输取消。
    fn cancel_transfer(&self, transfer_id: TransferId) -> Result<(), String> {
        self.inner.cancel_transfer(transfer_id)
    }

    /// 转发传输重试。
    fn retry_transfer(&self, transfer_id: TransferId) -> Result<TransferProgressItem, String> {
        self.inner.retry_transfer(transfer_id)
    }
}
