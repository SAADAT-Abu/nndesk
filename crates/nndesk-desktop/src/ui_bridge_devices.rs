//! 主控制台本机节点状态、设备簿增删改、预设管理与会话聚焦/断开实现（`ui_bridge` 子模块）：
//! GPUI 主线程零阻塞乐观更新内存缓存并后台持久化，非 GUI 线程走有界 `await_off_gui`。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_application::{
    ControlMessage, RemotePowerAction, ShutdownDeadline, clean_peer_display_name_for_os,
    ports::transport::{DiscoveredLanPeer, RelayPolicy, TransportEndpoint},
};
use nndesk_domain::{AccessMode, Device, DeviceId, QuickLaunchPreset};
use nndesk_ui::LocalNodeStatus;
use tracing::warn;

use super::{DesktopUiBridge, await_off_gui};
use crate::{runtime::WindowCommand, session_bridge::is_real_gui_thread};

impl DesktopUiBridge {
    /// 读取设备列表（自动剔除本机自身节点）：GPUI 主线程 0ms 返回缓存并触发后台刷新，非 GUI 线程走有界查询。
    pub(super) fn devices_impl(&self) -> Vec<Device> {
        if is_real_gui_thread() {
            self.runtime.trigger_background_devices_refresh();
            return self.runtime.cached_devices();
        }
        let rt = Arc::clone(&self.runtime);
        if let Ok(fresh) = await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(5),
            async move {
                rt.directory
                    .list_merged_devices()
                    .await
                    .map_err(|e| e.to_string())
            },
        ) {
            self.runtime.set_cached_devices(fresh);
            return self.runtime.cached_devices();
        }
        self.runtime.cached_devices()
    }

    /// 读取局域网 mDNS 发现节点列表，过滤掉与本机（桌面 `V` 或委派系统服务 `H`）相同的网卡反射广播并清洗占位设备名。
    pub(super) fn discovered_lan_peers_impl(&self) -> Vec<DiscoveredLanPeer> {
        self.runtime
            .lan_discovery
            .as_ref()
            .map(|mdns| {
                mdns.discovered_peers_at(Instant::now())
                    .into_iter()
                    .filter(|p| !self.runtime.is_local_self_endpoint(&p.endpoint_id))
                    .map(|mut p| {
                        p.device_name = clean_peer_display_name_for_os(&p.device_name, p.os);
                        p
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 构建本机 P2P 节点与中继连通状态摘要（0ms 纯内存快照；委派模式下透传系统服务 `H` 状态）。
    pub(super) fn local_node_status_impl(&self) -> LocalNodeStatus {
        if let Some(ref svc) = self.runtime.service_host {
            let snap = svc.snapshot();
            let endpoint_id = snap.endpoint_id;
            let scm = self.host_service_status_impl();
            // 先于 `svc.is_online()` 校验 SCM 真实状态，避免服务被外部停止或卸载后仍残留陈旧在线提示。
            let scm_unavailable = scm.supported
                && (!scm.installed || scm.stopping || (!scm.running && !scm.starting));
            if scm_unavailable || !svc.is_online() {
                let (path_summary, detail_prefix) = if scm.supported && !scm.installed {
                    (
                        "Background system service not installed (restart required to switch back to normal mode)",
                        "The Windows background system service was uninstalled. Restart nnDesk to switch back to normal mode",
                    )
                } else if scm.supported && scm.stopping {
                    (
                        "Background system service disabling…",
                        "The Windows background system service is being disabled",
                    )
                } else if scm.supported && !scm.running && !scm.starting {
                    (
                        "Background system service stopped",
                        "The Windows background system service is not running. Re-enable or disable the service in Settings",
                    )
                } else {
                    (
                        "Connecting to the background system service…",
                        "The Windows background system service is initializing its control channel",
                    )
                };
                return LocalNodeStatus {
                    ready: false,
                    path_summary: path_summary.to_owned(),
                    detail_tooltip: format!(
                        "{detail_prefix}\nThis computer's EndpointId: {}",
                        endpoint_id.as_str()
                    ),
                    endpoint_id,
                };
            }
            let policy = self.runtime.cached_settings().relay_policy;
            let (ready, path_summary, detail_tooltip) = match policy {
                RelayPolicy::Disabled => (
                    true,
                    "System service ready · LAN direct only".to_owned(),
                    format!(
                        "Windows background system service online (supports wake from screen-off/lock screen unlock/UAC)\nPublic relay disabled\nThis computer's EndpointId: {}",
                        endpoint_id.as_str()
                    ),
                ),
                RelayPolicy::DefaultN0 => {
                    if snap.relay_connected {
                        let host = snap.relay_url.as_deref().unwrap_or("N0 default relay");
                        (
                            true,
                            "System service ready · N0 relay connected".to_owned(),
                            format!(
                                "Windows background system service online (supports wake from screen-off/lock screen unlock/UAC)\nPublic N0 relay connected: {host} ({} direct candidates)\nClick to copy this computer's EndpointId: {}",
                                snap.observed_public_addrs,
                                endpoint_id.as_str()
                            ),
                        )
                    } else if let Some(err) = snap.relay_last_error {
                        (
                            false,
                            "System service · N0 relay not connected".to_owned(),
                            format!(
                                "The background system service is online, but could not connect to the N0 public relay: {err}\nThis computer's EndpointId: {}",
                                endpoint_id.as_str()
                            ),
                        )
                    } else {
                        (
                            true,
                            "System service ready · connecting to N0 relay…".to_owned(),
                            format!(
                                "Windows background system service online, connecting to the N0 relay\nThis computer's EndpointId: {}",
                                endpoint_id.as_str()
                            ),
                        )
                    }
                }
                RelayPolicy::Custom(_) => {
                    if snap.relay_connected {
                        let host = snap.relay_url.as_deref().unwrap_or("Custom relay");
                        (
                            true,
                            "System service ready · self-hosted relay connected".to_owned(),
                            format!(
                                "Windows background system service online (supports wake from screen-off/lock screen unlock/UAC)\nCustom private relay connected: {host} ({} direct candidates)\nClick to copy this computer's EndpointId: {}",
                                snap.observed_public_addrs,
                                endpoint_id.as_str()
                            ),
                        )
                    } else if let Some(err) = snap.relay_last_error {
                        (
                            false,
                            "System service · retrying self-hosted relay".to_owned(),
                            format!(
                                "The background system service is online, but the custom relay connection failed: {err}\nThis computer's EndpointId: {}",
                                endpoint_id.as_str()
                            ),
                        )
                    } else {
                        (
                            true,
                            "System service ready · connecting to self-hosted relay…".to_owned(),
                            format!(
                                "Windows background system service online, connecting to the custom relay\nThis computer's EndpointId: {}",
                                endpoint_id.as_str()
                            ),
                        )
                    }
                }
            };
            return LocalNodeStatus {
                ready,
                path_summary,
                detail_tooltip,
                endpoint_id,
            };
        }

        let endpoint_id = self.runtime.endpoint.local_endpoint_id();
        if self.runtime.endpoint.is_closed() {
            return LocalNodeStatus {
                ready: false,
                path_summary: "P2P node offline".to_owned(),
                detail_tooltip: format!("This computer's EndpointId: {}", endpoint_id.as_str()),
                endpoint_id,
            };
        }

        let policy = self.runtime.endpoint.relay_policy();
        let relay = self.runtime.endpoint.relay_connection_snapshot();
        let (ready, path_summary, detail_tooltip) = match policy {
            RelayPolicy::Disabled => (
                true,
                "P2P ready · LAN direct only".to_owned(),
                format!(
                    "Public relay disabled (LAN direct only)\nThis computer's EndpointId: {}",
                    endpoint_id.as_str()
                ),
            ),
            RelayPolicy::DefaultN0 => {
                if relay.connected {
                    let host = relay
                        .home_relay_url
                        .as_deref()
                        .unwrap_or("N0 default relay");
                    (
                        true,
                        "P2P ready · N0 relay connected".to_owned(),
                        format!(
                            "Public N0 relay connected: {host} ({} public direct candidates probed)\nClick to copy this computer's EndpointId: {}",
                            relay.observed_public_addrs,
                            endpoint_id.as_str()
                        ),
                    )
                } else if let Some(err) = relay.last_error {
                    (
                        false,
                        "N0 relay not connected · LAN only".to_owned(),
                        format!(
                            "Could not connect to the overseas default N0 public relay: {err}\nFor connections across home networks, switch to a self-hosted relay in “Settings → Network”\nThis computer's EndpointId: {}",
                            endpoint_id.as_str()
                        ),
                    )
                } else {
                    (
                        false,
                        "Connecting to the N0 public relay…".to_owned(),
                        format!(
                            "Probing the overseas N0 public relay in the background\nThis computer's EndpointId: {}",
                            endpoint_id.as_str()
                        ),
                    )
                }
            }
            RelayPolicy::Custom(_) => {
                if relay.connected {
                    let host = relay.home_relay_url.as_deref().unwrap_or("Custom relay");
                    (
                        true,
                        "P2P ready · self-hosted relay connected".to_owned(),
                        format!(
                            "Custom private relay connected: {host} ({} public direct candidates probed)\nClick to copy this computer's EndpointId: {}",
                            relay.observed_public_addrs,
                            endpoint_id.as_str()
                        ),
                    )
                } else if let Some(err) = relay.last_error {
                    (
                        false,
                        "Self-hosted relay not connected · retrying".to_owned(),
                        format!(
                            "Custom relay connection failed: {err}\nThis computer's EndpointId: {}",
                            endpoint_id.as_str()
                        ),
                    )
                } else {
                    (
                        false,
                        "Connecting to the self-hosted relay…".to_owned(),
                        format!(
                            "Connecting to the custom private relay\nThis computer's EndpointId: {}",
                            endpoint_id.as_str()
                        ),
                    )
                }
            }
        };

        LocalNodeStatus {
            ready,
            path_summary,
            detail_tooltip,
            endpoint_id,
        }
    }

    /// 发送局域网 WoL 幻数据包唤醒目标设备。
    pub(super) fn wake_device_impl(&self, device_id: DeviceId) -> Result<(), String> {
        if is_real_gui_thread() {
            let dev = self
                .runtime
                .resolve_device_record(device_id)
                .ok_or_else(|| "Target device not found".to_owned())?;
            if dev.wol.is_none() {
                return Err("This device has no WoL MAC address recorded, so a LAN wake packet cannot be sent".to_owned());
            }
            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                let _ = rt.directory.wake_device(device_id).await;
            });
            return Ok(());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(5),
            async move {
                rt.directory
                    .wake_device(device_id)
                    .await
                    .map_err(|e| e.to_string())
            },
        )
    }

    /// 重命名设备簿记录并异步同步云端。
    pub(super) fn rename_device_impl(
        &self,
        device_id: DeviceId,
        new_name: String,
    ) -> Result<Device, String> {
        if is_real_gui_thread() {
            let mut list = self.runtime.cached_devices();
            let dev = list
                .iter_mut()
                .find(|d| d.id == device_id)
                .ok_or_else(|| "Target device not found".to_owned())?;
            dev.rename(new_name.clone(), chrono::Utc::now())
                .map_err(|e| e.to_string())?;
            let updated = dev.clone();
            self.runtime.set_cached_devices(list);
            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                if let Ok(saved) = rt.directory.rename_device(device_id, new_name).await {
                    rt.account_sync.sync_device_patch_best_effort(
                        saved.endpoint_id.as_str().to_owned(),
                        Some(saved.name),
                        None,
                    );
                }
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
            return Ok(updated);
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                let updated = rt
                    .directory
                    .rename_device(device_id, new_name)
                    .await
                    .map_err(|e| e.to_string())?;
                rt.account_sync.sync_device_patch_best_effort(
                    updated.endpoint_id.as_str().to_owned(),
                    Some(updated.name.clone()),
                    None,
                );
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(updated)
            },
        )
    }

    /// 切换设备收藏置顶状态并异步同步云端。
    pub(super) fn toggle_favorite_impl(&self, device_id: DeviceId) -> Result<Device, String> {
        if is_real_gui_thread() {
            let mut list = self.runtime.cached_devices();
            let dev = list
                .iter_mut()
                .find(|d| d.id == device_id)
                .ok_or_else(|| "Target device not found".to_owned())?;
            let next_fav = !dev.favorite;
            dev.favorite = next_fav;
            let updated = dev.clone();
            self.runtime.set_cached_devices(list);
            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                if let Ok(saved) = rt.directory.set_favorite(device_id, next_fav).await {
                    rt.account_sync.sync_device_patch_best_effort(
                        saved.endpoint_id.as_str().to_owned(),
                        None,
                        Some(saved.favorite),
                    );
                }
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
            return Ok(updated);
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                let current = nndesk_application::ports::storage::DeviceRepository::get_device(
                    &*rt.device_repo,
                    device_id,
                )
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "Target device not found".to_owned())?;
                let updated = rt
                    .directory
                    .set_favorite(device_id, !current.favorite)
                    .await
                    .map_err(|e| e.to_string())?;
                rt.account_sync.sync_device_patch_best_effort(
                    updated.endpoint_id.as_str().to_owned(),
                    None,
                    Some(updated.favorite),
                );
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(updated)
            },
        )
    }

    /// 从设备簿移除设备并异步同步云端删除。
    pub(super) fn remove_device_impl(&self, device_id: DeviceId) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        if is_real_gui_thread() {
            let mut list = self.runtime.cached_devices();
            list.retain(|d| d.id != device_id);
            self.runtime.set_cached_devices(list);
            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                let _ = rt.directory.delete_device(device_id).await;
                if !target_ep.is_empty() {
                    rt.account_sync.sync_device_delete_best_effort(target_ep);
                }
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
            return Ok(());
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                rt.directory
                    .delete_device(device_id)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())?;
                if !target_ep.is_empty() {
                    rt.account_sync.sync_device_delete_best_effort(target_ep);
                }
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(())
            },
        )
    }

    /// 新增或更新设备快捷启动预设。
    pub(super) fn upsert_preset_impl(
        &self,
        device_id: DeviceId,
        preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        if is_real_gui_thread() {
            let mut list = self.runtime.cached_devices();
            let dev = list
                .iter_mut()
                .find(|d| d.id == device_id)
                .ok_or_else(|| "Target device not found".to_owned())?;
            dev.upsert_preset(preset.clone(), chrono::Utc::now())
                .map_err(|e| e.to_string())?;
            let updated = dev.clone();
            self.runtime.set_cached_devices(list);
            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                let _ = rt
                    .directory
                    .upsert_quick_launch_preset(device_id, preset)
                    .await;
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
            return Ok(updated);
        }
        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                let updated = rt
                    .directory
                    .upsert_quick_launch_preset(device_id, preset)
                    .await
                    .map_err(|e| e.to_string())?;
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(updated)
            },
        )
    }

    /// 向已连接设备的远端会话发送电源或安全组合键指令。
    pub(super) fn send_power_action_impl(
        &self,
        device_id: DeviceId,
        action: RemotePowerAction,
    ) -> Result<(), String> {
        let session = self
            .runtime
            .find_viewer_session_for_effective_device(device_id)
            .ok_or_else(|| "Please establish a remote desktop session with this device before running power commands".to_owned())?;
        if session.snapshot().access_mode == AccessMode::ViewOnly {
            return Err("View-only mode: remote power commands are not allowed".to_owned());
        }
        let transport = session
            .active_transport()
            .ok_or_else(|| "The current session is not connected yet".to_owned())?;
        self.runtime.runtime_handle.spawn(async move {
            if let Err(err) = transport
                .send_control(&ControlMessage::PowerAction(action))
                .await
            {
                warn!("Failed to send the remote power command asynchronously: {err}");
            }
        });
        Ok(())
    }

    /// 激活前置目标设备的活跃远控窗口。
    pub(super) fn focus_device_session_impl(&self, device_id: DeviceId) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        let session = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep)
            .into_iter()
            .last()
            .ok_or_else(|| "No active remote control window found for this device".to_owned())?;
        let _ = self
            .runtime
            .window_command_sender()
            .send(WindowCommand::FocusSessionWindow {
                session_id: session.session_id(),
            });
        Ok(())
    }

    /// 断开并关闭目标设备的全部远控窗口及缓存的免视频轻量 Plane 0+3 连接。
    pub(super) fn disconnect_device_sessions_impl(
        &self,
        device_id: DeviceId,
    ) -> Result<(), String> {
        let target_ep = self.device_endpoint_str(device_id);
        let sessions = self
            .runtime
            .active_sessions_for_device(device_id, &target_ep);
        let evicted_lightweight = self
            .runtime
            .force_evict_file_transport_for_device(device_id);
        if sessions.is_empty() && evicted_lightweight == 0 {
            return Err("No active remote control session to disconnect".to_owned());
        }
        let tx = self.runtime.window_command_sender();
        for session in sessions {
            let sid = session.session_id();
            self.runtime.remove_viewer_session(sid);
            let _ = tx.send(WindowCommand::CloseSessionWindow { session_id: sid });
            self.runtime.runtime_handle.spawn(async move {
                let _ = session
                    .disconnect_and_stop(
                        "User disconnected all remote control sessions from the main console",
                        ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                    )
                    .await;
            });
        }
        Ok(())
    }
}
