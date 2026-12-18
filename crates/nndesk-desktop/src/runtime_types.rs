//! 桌面端组合根窗口命令枚举、基础状态访问器与鉴权/主屏辅助推导（`runtime` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender};
use nndesk_application::{
    AssistAuthMode as AppAssistAuthMode, AuthMethod, is_placeholder_device_name,
    ports::{
        media::{DisplayInfo, VirtualDisplaySpec},
        storage::{AppSettings, DeviceRepository, ThemePreference},
        transport::TransportEndpoint,
    },
};
use nndesk_domain::{Device, DeviceId, DeviceOs, EndpointIdentity, SessionId};
use nndesk_ui::{AssistAuthMode as UiAssistAuthMode, UiAppBridge};

use super::DesktopRuntime;
use crate::{
    device_hygiene::{extract_local_physical_unicast_ips, is_ghost_local_device},
    shared_peer::current_device_os,
    ui_bridge::DesktopUiBridge,
    viewer_session::LiveViewerSession,
};

/// 桌面端组合根发往 GPUI 前台窗口线程的原生窗口动作指令。
pub enum WindowCommand {
    Standalone(Box<crate::windowing::StandaloneCommand>),
    OpenSessionWindow {
        session: Arc<LiveViewerSession>,
    },
    OpenSecondaryDisplayWindow {
        session: Arc<LiveViewerSession>,
        display_id: u16,
    },
    CloseSecondaryDisplayWindow {
        session_id: SessionId,
        display_id: u16,
    },
    FocusSessionWindow {
        session_id: SessionId,
    },
    CloseSessionWindow {
        session_id: SessionId,
    },
    FocusConsoleWindow,
    OpenConsoleShortcutSettings,
    RefreshConsoleSnapshots,
    /// 后台配置同步的最终结果，携带本次 desired revision 供 UI 精确恢复错误。
    ConfigSyncResult {
        revision: u64,
        result: Result<(), String>,
    },
    /// 无人值守密码后台操作的最终结果；操作 ID 防止旧回执覆盖新输入。
    UnattendedPasswordResult {
        operation_id: u64,
        cleared: bool,
        result: Result<(), String>,
    },
    AppEditFailed(String),
    RefreshTransferSnapshots,
    OpenFileTransferWindow {
        device_id: DeviceId,
    },
    OpenTerminalWindow {
        device_id: DeviceId,
    },
    OpenConsoleFileDrawer {
        device_id: Option<DeviceId>,
    },
    OpenConsolePortForwardDrawer {
        device_id: Option<DeviceId>,
    },
    RefreshAllThemes {
        preference: ThemePreference,
        reduce_motion: bool,
    },
    /// 在 GPUI 主线程同步操作系统光标显隐状态，防止后台线程 Drop 会话桥接时 Windows `ShowCursor` 跨线程失效。
    SyncSystemCursorVisibility,
    /// 入站远控会话数变化时同步桌面置顶「本机被控中」胶囊窗与主控制台被控视图。
    SyncIncomingHostState,
    /// 从桌面被控置顶胶囊点击「详情」唤醒主控制台并展开「本机被控中」面板。
    OpenBeingControlledConsole,
    /// Windows 低级键盘钩子捕获本地保留快捷键后，在 GPUI 主线程派发给对应会话窗口执行。
    SessionLocalShortcut {
        session_id: SessionId,
        secondary_display_id: Option<u16>,
        action: nndesk_ui::LocalShortcutAction,
    },
    QuitApplication,
}

/// 将 UI 层远程协助鉴权模式枚举映射为应用层 `HostSessionOrchestrator` 使用的 `AssistAuthMode`。
pub fn map_ui_assist_auth_mode(mode: UiAssistAuthMode) -> AppAssistAuthMode {
    match mode {
        UiAssistAuthMode::PinOnly => AppAssistAuthMode::TempPinOnly,
        UiAssistAuthMode::UnattendedOnly => AppAssistAuthMode::UnattendedOnly,
        UiAssistAuthMode::Both => AppAssistAuthMode::Both,
    }
}

/// 针对启动连接凭据推导首选与备选鉴权方式（6 位数字首选临时 PIN 并配置无人值守密码回退）。
pub fn resolve_launch_auth_strategy(
    credential: Option<&str>,
) -> (AuthMethod, Option<AuthMethod>, Vec<u8>) {
    match credential.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) if secret.len() == 6 && secret.bytes().all(|b| b.is_ascii_digit()) => (
            AuthMethod::TemporaryPin,
            Some(AuthMethod::UnattendedPassword),
            secret.as_bytes().to_vec(),
        ),
        Some(password) => (
            AuthMethod::UnattendedPassword,
            None,
            password.as_bytes().to_vec(),
        ),
        None => (AuthMethod::TrustedPeerKey, None, b"trusted-peer".to_vec()),
    }
}

/// 依据服务端 `AuthChallenge.methods` 清单与用户输入凭据智能选择匹配鉴权方式。
pub fn select_auth_method_for_challenge(
    credential: Option<&str>,
    allowed_methods: &[AuthMethod],
) -> Option<AuthMethod> {
    match credential.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) if secret.len() == 6 && secret.bytes().all(|b| b.is_ascii_digit()) => {
            if allowed_methods.contains(&AuthMethod::TemporaryPin) {
                Some(AuthMethod::TemporaryPin)
            } else if allowed_methods.contains(&AuthMethod::UnattendedPassword) {
                Some(AuthMethod::UnattendedPassword)
            } else {
                None
            }
        }
        Some(_) => allowed_methods
            .contains(&AuthMethod::UnattendedPassword)
            .then_some(AuthMethod::UnattendedPassword),
        None => allowed_methods
            .contains(&AuthMethod::TrustedPeerKey)
            .then_some(AuthMethod::TrustedPeerKey),
    }
}

/// 从本机已探测显示器列表中提取主屏物理分辨率与刷新率，供超级屏「跟随当前显示屏」使用。
pub fn primary_local_display_spec(displays: &[DisplayInfo]) -> Option<VirtualDisplaySpec> {
    let primary = displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())?;
    if primary.width == 0 || primary.height == 0 {
        return None;
    }
    Some(VirtualDisplaySpec::super_screen(
        primary.width,
        primary.height,
        primary.refresh_hz.max(30),
    ))
}

impl DesktopRuntime {
    /// 取出原生窗口命令接收端。
    pub fn take_window_command_receiver(&self) -> Option<Receiver<WindowCommand>> {
        self.window_cmd_rx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 克隆原生窗口命令发送端。
    pub fn window_command_sender(&self) -> Sender<WindowCommand> {
        self.window_cmd_tx.clone()
    }

    /// 判断当前桌面端是否处于 Windows 后台系统服务委派模式。
    pub fn is_service_delegated(&self) -> bool {
        self.service_host.is_some()
    }

    /// 返回本机对外作为被控端使用的有效 `EndpointIdentity`（委派模式返回系统服务 `H`，单进程模式返回本进程 `V`）。
    pub fn effective_host_endpoint_id(&self) -> EndpointIdentity {
        self.service_host
            .as_ref()
            .map(|svc| svc.endpoint_id())
            .unwrap_or_else(|| self.endpoint.local_endpoint_id())
    }

    /// 判断指定 `EndpointIdentity` 是否归属本机自身（涵盖桌面主控端 `V` 与委派系统服务被控端 `H`）。
    pub fn is_local_self_endpoint(&self, ep: &EndpointIdentity) -> bool {
        *ep == self.endpoint.local_endpoint_id()
            || self
                .service_host
                .as_ref()
                .is_some_and(|svc| svc.endpoint_id() == *ep)
    }

    /// 0ms 读取当前全部正在远控/观看本机的活跃入站主控会话（委派模式读取系统服务快照，否则读取内置宿主）。
    pub fn incoming_controller_snapshots(&self) -> Vec<nndesk_ui::IncomingControllerSession> {
        if let Some(ref svc) = self.service_host {
            return svc.incoming_controllers();
        }
        self.host_service.incoming_controller_snapshots()
    }

    /// 构造注入 `MainConsoleView` 的真实 `UiAppBridge` 句柄。
    pub fn ui_bridge(self: &Arc<Self>) -> Arc<dyn UiAppBridge> {
        DesktopUiBridge::new(Arc::clone(self))
    }

    /// 返回当前已缓存的最新应用设置快照。
    pub fn cached_settings(&self) -> AppSettings {
        self.cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 原子更新内存缓存的应用设置快照。
    pub fn update_cached_settings(&self, settings: AppSettings) {
        *self
            .cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = settings;
    }

    /// 动态更新被控端远程协助文件传输开关。
    pub fn set_allow_file_transfer(&self, allow: bool) {
        self.allow_file_transfer.store(allow, Ordering::Relaxed);
    }

    /// 热更新首选驱动并独立异步同步服务，供既有单字段调用方使用。
    pub fn apply_preferred_drivers(
        &self,
        preferred_display: Option<String>,
        preferred_audio: Option<String>,
    ) {
        self.apply_preferred_drivers_with_service_sync(preferred_display, preferred_audio, true);
    }

    /// 热更新宿主机默认首选驱动；完整偏好保存可禁用内部推送以合并为单次配置提交。
    pub(crate) fn apply_preferred_drivers_with_service_sync(
        &self,
        preferred_display: Option<String>,
        preferred_audio: Option<String>,
        push_to_service: bool,
    ) {
        self.virtual_display
            .set_preferred_driver(preferred_display.clone());
        self.host_service
            .set_preferred_virtual_mic(preferred_audio.clone());
        if push_to_service && let Some(ref svc) = self.service_host {
            svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                preferred_virtual_display: nndesk_infrastructure::PatchValue::from_clearable(
                    preferred_display.clone(),
                ),
                preferred_virtual_audio: nndesk_infrastructure::PatchValue::from_clearable(
                    preferred_audio.clone(),
                ),
                ..nndesk_infrastructure::HostServiceConfigPatch::default()
            });
        }
        if let Some(report) = self
            .cached_driver_report
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            let projected = crate::ui_bridge::map_driver_health_to_snapshot_with_prefs(
                &report,
                preferred_display.as_deref(),
                preferred_audio.as_deref(),
            );
            *self
                .cached_peripheral_drivers
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = projected;
        }
    }

    /// 通知全部已打开的 GPUI 窗口立即同步最新浅/深/跟随系统主题。
    pub fn notify_theme_changed(&self, preference: ThemePreference, reduce_motion: bool) {
        let _ = self.window_cmd_tx.send(WindowCommand::RefreshAllThemes {
            preference,
            reduce_motion,
        });
    }

    /// 读取内存缓存的最新合并设备列表（GPUI 主线程 0ms 无阻塞读取）。
    pub fn cached_devices(&self) -> Vec<Device> {
        self.cached_devices
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 过滤掉与本机 `EndpointIdentity` 相同的记录以及高置信度本机旧密钥幽灵记录，
    /// 并仅从本地 SQLite 异步清理残留条目（绝不向云端发起删除请求，彻底杜绝跨局域网同网段误伤）。
    pub(crate) fn filter_out_self_devices(&self, devices: Vec<Device>) -> Vec<Device> {
        let effective_host_id = self.effective_host_endpoint_id();
        let local_os = current_device_os();
        let local_name = self.cached_settings().device_name;
        let local_ips = self
            .endpoint
            .local_peer_address()
            .map(|addr| extract_local_physical_unicast_ips(&addr.direct_addrs))
            .unwrap_or_default();

        let mut kept = Vec::with_capacity(devices.len());
        let mut stale_self_ids = Vec::new();
        let mut ghost_ids = Vec::new();
        let mut sanitized_legacy = Vec::new();
        for mut dev in devices {
            if self.is_local_self_endpoint(&dev.endpoint_id) {
                stale_self_ids.push(dev.id);
                continue;
            }
            if is_ghost_local_device(&dev, &effective_host_id, local_os, &local_name, &local_ips) {
                ghost_ids.push(dev.id);
                continue;
            }
            let cleaned = nndesk_application::clean_peer_display_name_for_os(&dev.name, dev.os);
            if dev.name != cleaned {
                dev.name = cleaned;
                sanitized_legacy.push(dev.clone());
            }
            kept.push(dev);
        }

        if !stale_self_ids.is_empty() || !ghost_ids.is_empty() || !sanitized_legacy.is_empty() {
            let repo = Arc::clone(&self.device_repo);
            self.runtime_handle.spawn(async move {
                for id in stale_self_ids {
                    let _ = repo.delete_device(id).await;
                }
                for id in ghost_ids {
                    let _ = repo.delete_device(id).await;
                }
                for dev in sanitized_legacy {
                    if let Err(err) = repo.save_device_details(&dev).await {
                        tracing::warn!("保存设备名称失败：{err}");
                    }
                }
            });
        }
        kept
    }

    /// 收到远端 `HostInfo.host_name` 后自动自愈会话标题与 SQLite/云端占位设备名（绝不覆盖用户手动设置的自定义名）。
    pub fn heal_peer_device_name(
        self: &Arc<Self>,
        peer_endpoint: EndpointIdentity,
        peer_os: Option<DeviceOs>,
        real_host_name: String,
    ) {
        let trimmed = real_host_name.trim();
        if is_placeholder_device_name(trimmed) {
            return;
        }
        let clean: String = trimmed.chars().take(64).collect();

        let matching_sessions: Vec<Arc<LiveViewerSession>> = self
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|s| {
                let snap = s.snapshot();
                !snap.phase.is_terminal() && snap.target_endpoint == peer_endpoint
            })
            .cloned()
            .collect();
        for session in matching_sessions {
            let cur = session.device_name();
            if (is_placeholder_device_name(&cur) || cur == peer_endpoint.short_label())
                && session.update_device_name(clean.clone())
            {
                session.notify_all_session_windows();
            }
        }

        let rt = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            if let Ok(Some(mut dev)) = rt.device_repo.find_by_endpoint(&peer_endpoint).await
                && is_placeholder_device_name(&dev.name)
                && dev.rename(clean.clone(), chrono::Utc::now()).is_ok()
            {
                if let Some(os) = peer_os {
                    dev.os = os;
                }
                if rt.device_repo.save_device_details(&dev).await.is_ok() {
                    if let Ok(fresh) = rt.directory.list_merged_devices().await {
                        rt.set_cached_devices(fresh);
                    }
                    let _ = rt
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                    rt.account_sync.sync_device_patch_best_effort(
                        peer_endpoint.as_str().to_owned(),
                        Some(clean),
                        None,
                    );
                }
            }
        });
    }

    /// 用最新合并设备列表原子刷新内存缓存（自动剔除本机自身节点）并更新时间水位。
    pub fn set_cached_devices(&self, devices: Vec<Device>) {
        let filtered = self.filter_out_self_devices(devices);
        *self
            .cached_devices
            .write()
            .unwrap_or_else(|p| p.into_inner()) = filtered;
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
    }

    /// 异步从 SQLite + mDNS 合并刷新设备缓存并在变化时唤醒主控制台。
    pub fn trigger_background_devices_refresh(self: &Arc<Self>) {
        let should_refresh = self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .elapsed()
            >= Duration::from_millis(450);
        if !should_refresh {
            return;
        }
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
        let rt = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let _guard = rt.app_edit_lock.lock().await;
            if let Ok(raw_fresh) = rt.directory.list_merged_devices().await {
                let fresh = rt.filter_out_self_devices(raw_fresh);
                let changed = {
                    let prev = rt.cached_devices.read().unwrap_or_else(|p| p.into_inner());
                    *prev != fresh
                };
                *rt.cached_devices.write().unwrap_or_else(|p| p.into_inner()) = fresh;
                if changed {
                    let _ = rt
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                }
            }
        });
    }

    /// 查找指定设备主键对应的设备记录（优先读取内存缓存，无阻塞零 `block_on`）。
    pub fn resolve_device_record(&self, device_id: DeviceId) -> Option<Device> {
        if let Some(dev) = self
            .cached_devices()
            .into_iter()
            .find(|dev| dev.id == device_id)
        {
            return Some(dev);
        }
        // 若为一次性远程协助会话（无持久化 Device），合成临时描述以供文件传输/终端窗口正常展示标题与目标端点。
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id) {
            let snap = session.snapshot();
            if let Ok(temp_dev) = Device::new(
                session.device_name(),
                snap.target_endpoint,
                snap.remote_os.unwrap_or_else(current_device_os),
                chrono::Utc::now(),
            ) {
                return Some(Device {
                    id: device_id,
                    ..temp_dev
                });
            }
        }
        None
    }

    /// 按设备主键或一次性远程协助会话解析窗口展示名称。
    pub fn resolve_device_display_name(&self, device_id: DeviceId) -> String {
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id) {
            return session.device_name();
        }
        self.resolve_device_record(device_id)
            .map(|dev| dev.name)
            .unwrap_or_else(|| "远端设备".to_owned())
    }

    /// 标记指定设备的独立持久化远程终端窗口已打开（引用计数持有轻量 Plane 0+3 连接）。
    pub fn mark_terminal_window_open(&self, device_id: DeviceId) {
        self.active_terminal_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(device_id);
    }

    /// 标记指定设备的独立持久化远程终端窗口已关闭，并在无其余消费者时立即回收空闲轻量连接。
    pub fn mark_terminal_window_closed(&self, device_id: DeviceId) {
        self.active_terminal_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&device_id);
        self.reclaim_idle_file_transport(device_id);
    }

    /// 标记指定设备的独立双栏文件传输窗口已打开（引用计数持有轻量 Plane 0+3 连接）。
    pub fn mark_transfer_window_open(&self, device_id: DeviceId) {
        self.active_transfer_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(device_id);
    }

    /// 标记指定设备的独立双栏文件传输窗口已关闭，并在无其余消费者时立即回收空闲轻量连接。
    pub fn mark_transfer_window_closed(&self, device_id: DeviceId) {
        self.active_transfer_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&device_id);
        self.reclaim_idle_file_transport(device_id);
    }

    /// 返回当前缓存的独立轻量 Plane 0+3 连接数量。
    pub fn cached_file_transport_count(&self) -> usize {
        self.file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }
}
