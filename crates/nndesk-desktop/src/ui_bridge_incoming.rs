//! 主控制台本机票据/剪贴板、「开始协助」最近连接星标持久化与入站被控会话桥接（`ui_bridge` 子模块）：
//! - `toggle_recent_target_favorite` 解析 `nnd1:` 票据或裸 `EndpointId`，已存设备切换 `favorite`，未存设备按票据真实计算机名（或局域网发现名 / 短码）创建 `favorite = true` 持久化设备并同步云端；
//! - `incoming_controllers` / `disconnect_incoming_controller` / `disconnect_all_incoming_controllers` 提供 GPUI 主线程 0ms 只读快照与异步踢出通知。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use nndesk_application::{
    clean_peer_display_name_for_os, default_device_display_name, is_placeholder_device_name,
    ports::{
        storage::DeviceRepository,
        system::{ClipboardPayload, ClipboardPort},
        transport::TransportEndpoint,
    },
};
use nndesk_domain::{Device, DeviceOs, SessionId};
use nndesk_ui::IncomingControllerSession;

use super::{DesktopUiBridge, await_off_gui};
use crate::{
    runtime::WindowCommand, session_bridge::is_real_gui_thread, shared_peer::current_device_os,
};

impl DesktopUiBridge {
    /// 生成携带本机生效设备名与操作系统的 `nnd1:` 分享票据（委派模式下自动编码系统服务 `H` 的节点地址）。
    pub(super) fn local_share_ticket_impl(&self) -> String {
        let settings = self.runtime.cached_settings();
        if let Some(ref svc) = self.runtime.service_host {
            let addr = svc.peer_address();
            let fallback = addr.endpoint_id.to_string();
            return self
                .runtime
                .directory
                .generate_share_ticket(addr, Some(settings.device_name), Some(current_device_os()))
                .unwrap_or(fallback);
        }
        match self.runtime.endpoint.local_peer_address() {
            Ok(addr) => self
                .runtime
                .directory
                .generate_share_ticket(addr, Some(settings.device_name), Some(current_device_os()))
                .unwrap_or_else(|_| self.runtime.endpoint.local_endpoint_id().to_string()),
            Err(_) => self.runtime.endpoint.local_endpoint_id().to_string(),
        }
    }

    /// 写入系统剪贴板文本（GPUI 主线程异步派发零阻塞，后台线程有界等待）。
    pub(super) fn copy_to_clipboard_impl(&self, text: &str) -> Result<(), String> {
        let payload = ClipboardPayload::Text(text.to_owned());
        if is_real_gui_thread() {
            let clip = Arc::clone(&self.runtime.clipboard);
            self.runtime.runtime_handle.spawn(async move {
                let _ = clip.write(&payload).await;
            });
            return Ok(());
        }
        let clip = Arc::clone(&self.runtime.clipboard);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(4),
            async move { clip.write(&payload).await.map_err(|e| e.to_string()) },
        )
    }

    /// 读取当前正在远控或观看本机的全部入站会话只读快照（0ms 纯内存读取）。
    pub(super) fn incoming_controllers_impl(&self) -> Vec<IncomingControllerSession> {
        self.runtime.incoming_controller_snapshots()
    }

    /// 主动断开单个正在远控本机的入站会话（GPUI 线程同步写入 `disconnecting_ids` 实现 0ms 乐观移除防连点报错）。
    pub(super) fn disconnect_incoming_controller_impl(
        &self,
        session_id: SessionId,
    ) -> Result<(), String> {
        if let Some(ref svc) = self.runtime.service_host {
            if is_real_gui_thread() {
                if !svc.mark_session_disconnecting(session_id) {
                    return Err(
                        "No matching inbound remote control session to disconnect".to_owned()
                    );
                }
                let _ = self
                    .runtime
                    .window_cmd_tx
                    .send(WindowCommand::SyncIncomingHostState);
                let svc_bg = Arc::clone(svc);
                let tx = self.runtime.window_cmd_tx.clone();
                self.runtime.runtime_handle.spawn(async move {
                    let _ = svc_bg.kick_session(session_id).await;
                    let _ = tx.send(WindowCommand::SyncIncomingHostState);
                });
                return Ok(());
            }
            let svc_bg = Arc::clone(svc);
            let tx = self.runtime.window_cmd_tx.clone();
            return await_off_gui(
                &self.runtime.runtime_handle,
                Duration::from_secs(6),
                async move {
                    svc_bg.kick_session(session_id).await?;
                    let _ = tx.send(WindowCommand::SyncIncomingHostState);
                    Ok(())
                },
            );
        }

        if is_real_gui_thread() {
            if !self
                .runtime
                .host_service
                .mark_session_disconnecting(session_id)
            {
                return Err("No matching inbound remote control session to disconnect".to_owned());
            }
            let _ = self
                .runtime
                .window_cmd_tx
                .send(WindowCommand::SyncIncomingHostState);
            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                let _ = rt
                    .host_service
                    .disconnect_incoming_session(
                        session_id,
                        "The host user disconnected the remote control connection",
                    )
                    .await;
                let _ = rt.window_cmd_tx.send(WindowCommand::SyncIncomingHostState);
            });
            return Ok(());
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                let removed = rt
                    .host_service
                    .disconnect_incoming_session(
                        session_id,
                        "The host user disconnected the remote control connection",
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                let _ = rt.window_cmd_tx.send(WindowCommand::SyncIncomingHostState);
                if removed {
                    Ok(())
                } else {
                    Err("No matching inbound remote control session to disconnect".to_owned())
                }
            },
        )
    }

    /// 主动断开全部正在远控本机的入站会话（GPUI 线程同步标记全部活跃桌面会话进入断开中状态）。
    pub(super) fn disconnect_all_incoming_controllers_impl(&self) -> Result<(), String> {
        if let Some(ref svc) = self.runtime.service_host {
            if is_real_gui_thread() {
                let _ = svc.mark_all_sessions_disconnecting();
                let _ = self
                    .runtime
                    .window_cmd_tx
                    .send(WindowCommand::SyncIncomingHostState);
                let svc_bg = Arc::clone(svc);
                let tx = self.runtime.window_cmd_tx.clone();
                self.runtime.runtime_handle.spawn(async move {
                    let _ = svc_bg.kick_all_sessions().await;
                    let _ = tx.send(WindowCommand::SyncIncomingHostState);
                });
                return Ok(());
            }
            let svc_bg = Arc::clone(svc);
            let tx = self.runtime.window_cmd_tx.clone();
            return await_off_gui(
                &self.runtime.runtime_handle,
                Duration::from_secs(6),
                async move {
                    svc_bg.kick_all_sessions().await?;
                    let _ = tx.send(WindowCommand::SyncIncomingHostState);
                    Ok(())
                },
            );
        }

        if is_real_gui_thread() {
            let _ = self.runtime.host_service.mark_all_sessions_disconnecting();
            let _ = self
                .runtime
                .window_cmd_tx
                .send(WindowCommand::SyncIncomingHostState);
            let rt = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                let _ = rt
                    .host_service
                    .disconnect_all_incoming_sessions(
                        "The host user disconnected all remote control connections",
                    )
                    .await;
                let _ = rt.window_cmd_tx.send(WindowCommand::SyncIncomingHostState);
            });
            return Ok(());
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                rt.host_service
                    .disconnect_all_incoming_sessions(
                        "The host user disconnected all remote control connections",
                    )
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())?;
                let _ = rt.window_cmd_tx.send(WindowCommand::SyncIncomingHostState);
                Ok(())
            },
        )
    }

    /// 将「最近连接」中的票据或 `EndpointId` 加入或取消收藏设备簿（尚未存在时新建 `favorite = true` 持久化设备）。
    pub(super) fn toggle_recent_target_favorite_impl(
        &self,
        target_input: &str,
    ) -> Result<Option<Device>, String> {
        let trimmed = target_input.trim();
        let token = trimmed.split_whitespace().next().unwrap_or(trimmed);
        if token.is_empty() {
            return Err("The target assist identifier cannot be empty".to_owned());
        }
        let ticket = self
            .runtime
            .directory
            .parse_connect_target(token)
            .map_err(|e| format!("Failed to parse the recent connection target: {e}"))?;
        let ep = ticket.address.endpoint_id.clone();
        if self.runtime.is_local_self_endpoint(&ep) {
            return Err("This computer cannot be added to the remote favorite devices".to_owned());
        }

        let lan_match = self
            .discovered_lan_peers_impl()
            .into_iter()
            .find(|p| p.endpoint_id == ep);
        let preferred_os = ticket
            .os
            .or_else(|| lan_match.as_ref().map(|p| p.os))
            .unwrap_or(DeviceOs::Unknown);
        let preferred_name = ticket
            .device_name
            .as_deref()
            .filter(|n| !is_placeholder_device_name(n))
            .map(|n| clean_peer_display_name_for_os(n, preferred_os))
            .or_else(|| {
                lan_match
                    .as_ref()
                    .filter(|p| !is_placeholder_device_name(&p.device_name))
                    .map(|p| clean_peer_display_name_for_os(&p.device_name, preferred_os))
            })
            .unwrap_or_else(|| default_device_display_name(preferred_os).to_owned());
        let direct_addrs = if !ticket.address.direct_addrs.is_empty() {
            ticket.address.direct_addrs.clone()
        } else {
            lan_match.map(|p| p.addresses).unwrap_or_default()
        };

        if is_real_gui_thread() {
            if let Some(existing) = self
                .runtime
                .cached_devices()
                .into_iter()
                .find(|d| d.endpoint_id == ep)
            {
                return self.toggle_favorite_impl(existing.id).map(Some);
            }
            let mut created = Device::new(preferred_name, ep.clone(), preferred_os, Utc::now())
                .map_err(|e| e.to_string())?;
            created.favorite = true;
            created.lan_addresses = direct_addrs;
            let mut next_list = self.runtime.cached_devices();
            next_list.push(created.clone());
            self.runtime.set_cached_devices(next_list);

            let rt = Arc::clone(&self.runtime);
            let to_save = created.clone();
            self.runtime.runtime_handle.spawn(async move {
                let target_dev = match rt.device_repo.find_by_endpoint(&ep).await {
                    Ok(Some(mut existing)) => {
                        existing.favorite = !existing.favorite;
                        existing
                    }
                    _ => to_save,
                };
                if rt
                    .device_repo
                    .save_device_details(&target_dev)
                    .await
                    .is_ok()
                {
                    rt.account_sync.sync_device_patch_best_effort(
                        target_dev.endpoint_id.as_str().to_owned(),
                        Some(target_dev.name),
                        Some(target_dev.favorite),
                    );
                }
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                let _ = rt
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
            return Ok(Some(created));
        }

        let rt = Arc::clone(&self.runtime);
        await_off_gui(
            &self.runtime.runtime_handle,
            Duration::from_secs(6),
            async move {
                let saved_dev = match rt
                    .device_repo
                    .find_by_endpoint(&ep)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    Some(existing) => rt
                        .directory
                        .set_favorite(existing.id, !existing.favorite)
                        .await
                        .map_err(|e| e.to_string())?,
                    None => {
                        let mut created =
                            Device::new(preferred_name, ep.clone(), preferred_os, Utc::now())
                                .map_err(|e| e.to_string())?;
                        created.favorite = true;
                        created.lan_addresses = direct_addrs;
                        rt.device_repo
                            .save_device(&created)
                            .await
                            .map_err(|e| e.to_string())?;
                        created
                    }
                };
                rt.account_sync.sync_device_patch_best_effort(
                    saved_dev.endpoint_id.as_str().to_owned(),
                    Some(saved_dev.name.clone()),
                    Some(saved_dev.favorite),
                );
                if let Ok(fresh) = rt.directory.list_merged_devices().await {
                    rt.set_cached_devices(fresh);
                }
                Ok(Some(saved_dev))
            },
        )
    }
}
