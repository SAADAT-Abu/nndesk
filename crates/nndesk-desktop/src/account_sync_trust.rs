//! 同账号受控主机设备簿合并、移动端 `controller_endpoint_ids` 免密信任白名单合成与入站握手按需刷新（`account_sync` 子模块）。
//!
//! 设计约束：
//! - `SqliteDeviceRepository` 仅写入受控桌面主机（`role == "host"`），严格剔除 `controller_endpoint_ids`
//!   及任何 `role == "controller"` / `os == "android" | "ios"` 条目，保证桌面设备列表零污染；
//! - `apply_effective_access_policy` 始终以纯净静态 `base_policy` 为基底叠加当前云端主机与移动端主控节点，
//!   当手机端退出登录（`DELETE /api/v1/devices/{id}`）后，下次心跳或入站预检自动将其从 `trusted_peers` 移除；
//! - `refresh_trust_for_incoming_peer` 通过 `sync_lock` 串行消重与短超时拉取，彻底消除 30s 心跳窗口内的竞态。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use chrono::{Local, Utc};
use nndesk_application::{
    clean_peer_display_name_for_os, is_placeholder_device_name,
    ports::{storage::DeviceRepository, transport::PeerAddress},
};
use nndesk_domain::{AccessMode, AccessPolicy, Device, EndpointIdentity, TrustRecord};
use tracing::{debug, warn};

use super::AccountSyncManager;
use crate::server_client::{
    PatchDeviceRequest, ServerDevicesListResponse, api_to_device_os, is_controller_device_view,
};

/// 入站握手触发按需同步的超时上限，兼顾局域网/公网快速响应与离线降级不拖慢 PIN 握手。
const PRE_HANDSHAKE_SYNC_TIMEOUT: Duration = Duration::from_millis(1_800);
/// 未知入站节点触发按需云端白名单拉取的最小去抖间隔。
const UNKNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(300);
/// 已知云端信任节点入站复核吊销状态的最小去抖间隔（合并同手机并发打开的多条轻量/桌面流）。
const KNOWN_PEER_SYNC_DEBOUNCE: Duration = Duration::from_millis(500);

/// 从运行时 `AccessPolicy` 中剔除由云端同账号同步动态注入的免密信任节点，
/// 防止跨进程移交策略时将动态条目污染为静态持久化白名单。
pub(crate) fn strip_dynamic_same_account_trusted_peers(mut policy: AccessPolicy) -> AccessPolicy {
    policy
        .trusted_peers
        .retain(|tp| !is_dynamic_same_account_peer_name(&tp.display_name));
    policy
}

impl AccountSyncManager {
    /// 将服务端返回的受控主机列表合并入本地 SQLite 设备簿，并提取同账号移动端主控白名单（绝不将手机写入设备簿）。
    /// 设计约束：所有写入前与提交时均校验 `expected_gen`，旧账号迟到的成功响应必须返回 `false` 且不得污染设备簿或动态信任。
    pub(super) async fn merge_cloud_devices(
        &self,
        expected_gen: u64,
        cloud: &ServerDevicesListResponse,
    ) -> Result<bool, String> {
        if !self.session_generation_matches(expected_gen) {
            return Ok(false);
        }
        let now = Utc::now();
        let existing = self
            .device_repo
            .list_devices()
            .await
            .map_err(|err| format!("Failed to read the local device list: {err}"))?;
        if !self.session_generation_matches(expected_gen) {
            return Ok(false);
        }
        let mut by_ep: HashMap<String, Device> = existing
            .into_iter()
            .map(|dev| (dev.endpoint_id.as_str().to_owned(), dev))
            .collect();

        let mut controller_endpoints = Vec::new();
        for raw_ctrl_id in &cloud.controller_endpoint_ids {
            let Ok(ep) = EndpointIdentity::parse(raw_ctrl_id) else {
                continue;
            };
            if self.is_self_endpoint(&ep) || controller_endpoints.contains(&ep) {
                continue;
            }
            controller_endpoints.push(ep);
        }

        let mut peer_hints = HashMap::new();
        let mut synced_endpoints = Vec::new();
        let mut remote_count = 0usize;
        for item in &cloud.devices {
            if !self.session_generation_matches(expected_gen) {
                return Ok(false);
            }
            let Ok(ep) = EndpointIdentity::parse(&item.endpoint_id) else {
                continue;
            };
            if self.is_self_endpoint(&ep) {
                // 心跳拉取时若发现云端本机条目仍为历史占位名（如旧版 NNDesk-Host 或截断短码），
                // 而本机已解析出真实计算机名，则主动异步回补云端，无需等待重启。
                if is_placeholder_device_name(&item.name) {
                    let local_name = self
                        .device_name
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone();
                    if !is_placeholder_device_name(&local_name) {
                        self.spawn_cloud_name_repair(ep.as_str().to_owned(), local_name);
                    }
                }
                continue;
            }
            if is_controller_device_view(item) {
                if !controller_endpoints.contains(&ep) {
                    controller_endpoints.push(ep);
                }
                continue;
            }

            remote_count += 1;
            synced_endpoints.push(ep.clone());
            peer_hints.insert(
                ep.as_str().to_owned(),
                PeerAddress {
                    endpoint_id: ep.clone(),
                    relay_url: item.relay_url.clone(),
                    direct_addrs: item.direct_addrs.clone(),
                },
            );

            let item_os = api_to_device_os(&item.os);
            let mut dev = match by_ep.remove(ep.as_str()) {
                Some(mut existing_dev) => {
                    existing_dev.os = item_os;
                    if is_placeholder_device_name(&item.name) {
                        if !is_placeholder_device_name(&existing_dev.name) {
                            self.spawn_cloud_name_repair(
                                ep.as_str().to_owned(),
                                existing_dev.name.clone(),
                            );
                        } else {
                            let friendly = clean_peer_display_name_for_os(&item.name, item_os);
                            let _ = existing_dev.rename(friendly, now);
                        }
                    } else {
                        let _ = existing_dev.rename(&item.name, now);
                    }
                    existing_dev.favorite = item.favorite;
                    existing_dev
                }
                None => {
                    let clean_name = clean_peer_display_name_for_os(&item.name, item_os);
                    match Device::new(clean_name, ep.clone(), item_os, now) {
                        Ok(mut created) => {
                            created.favorite = item.favorite;
                            created
                        }
                        Err(_) => continue,
                    }
                }
            };
            if let Some(mac) = item.wol_mac.as_deref()
                && let Ok(parsed_mac) = nndesk_domain::MacAddress::parse(mac)
            {
                let mut wol = nndesk_domain::WakeOnLanConfig::new(parsed_mac);
                if let Some(broadcast) = item.wol_broadcast.as_deref().map(str::trim)
                    && !broadcast.is_empty()
                {
                    wol.broadcast_addr = broadcast.to_owned();
                }
                dev.wol = Some(wol);
            }
            if item.online {
                dev.mark_online(item.direct_addrs.clone(), now);
            } else {
                dev.mark_offline(now);
            }
            if !self.session_generation_matches(expected_gen) {
                return Ok(false);
            }
            if let Err(err) = self.device_repo.save_device_details(&dev).await {
                warn!(endpoint = %ep.short_label(), "Failed to write cloud-synced devices to local SQLite: {err}");
            }
        }

        // 自愈兜底：若本地 SQLite 曾因历史原因残留与纯主控手机同 EndpointId 的条目，立即剔除。
        for ctrl_ep in &controller_endpoints {
            if !self.session_generation_matches(expected_gen) {
                return Ok(false);
            }
            if let Some(accidental) = by_ep.remove(ctrl_ep.as_str()) {
                let _ = self.device_repo.delete_device(accidental.id).await;
            }
        }

        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.session_generation.load(Ordering::SeqCst) != expected_gen || guard.session.is_none()
        {
            return Ok(false);
        }
        guard.peer_hints = peer_hints;
        guard.synced_endpoints = synced_endpoints;
        guard.controller_endpoints = controller_endpoints;
        guard.last_sync_count = remote_count;
        guard.last_synced_at = Some(Local::now().format("%H:%M:%S").to_string());
        guard.last_synced_instant = Some(Instant::now());
        Ok(true)
    }

    /// 核验当前登录会话仍存在且代次等于 `expected_gen`，防止旧账号成功响应在切换后提交动态信任。
    fn session_generation_matches(&self, expected_gen: u64) -> bool {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.session_generation.load(Ordering::SeqCst) == expected_gen && guard.session.is_some()
    }

    /// 在 `policy_apply_lock` 保护下将基础 `AccessPolicy` 与同账号免 PIN 信任节点合成后写入被控端编排器。
    pub(super) fn apply_effective_access_policy(&self) -> Result<(), String> {
        let _apply_guard = self
            .policy_apply_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.apply_effective_access_policy_locked()
    }

    /// 已持有 `policy_apply_lock` 时执行的有效访问策略合成与发布共享路径。
    /// 设计约束：每次合成先剔除保留标签的动态信任条目，确保切换/注销后旧账号设备无法以静态白名单残留。
    pub(super) fn apply_effective_access_policy_locked(&self) -> Result<(), String> {
        let mut policy = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        policy
            .trusted_peers
            .retain(|tp| !is_dynamic_same_account_peer_name(&tp.display_name));
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (signed_in, synced_eps, controller_eps) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.session.is_some(),
                guard.synced_endpoints.clone(),
                guard.controller_endpoints.clone(),
            )
        };

        if signed_in && allow_same {
            let now = Utc::now();
            for (ep, label) in synced_eps
                .into_iter()
                .map(|ep| (ep, "Same-account trusted device"))
                .chain(
                    controller_eps
                        .into_iter()
                        .map(|ep| (ep, "Same-account trusted mobile device")),
                )
            {
                if self.is_self_endpoint(&ep) {
                    continue;
                }
                if !policy
                    .trusted_peers
                    .iter()
                    .any(|tp| tp.peer_endpoint == ep && !tp.revoked)
                {
                    policy.trusted_peers.push(TrustRecord {
                        peer_endpoint: ep,
                        display_name: label.to_owned(),
                        granted_mode: AccessMode::FullControl,
                        trusted_at: now,
                        expires_at: None,
                        revoked: false,
                    });
                }
            }
        }

        self.host_orchestrator
            .update_access_policy(policy)
            .map_err(|err| format!("Failed to update the host access policy: {err}"))
    }

    /// 入站连接进入鉴权握手前按需刷新云端同账号信任白名单：
    /// 既解决手机刚登录尚未等到 30s 心跳时的首连免密，又确保手机刚退出登录 `DELETE` 吊销后即时撤销信任。
    pub async fn refresh_trust_for_incoming_peer(&self, peer: &EndpointIdentity) {
        if self.is_self_endpoint(peer) {
            return;
        }
        let allow_same = *self
            .allow_same_account
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !allow_same {
            return;
        }
        let is_statically_trusted = self
            .base_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .trusted_peers
            .iter()
            .any(|tp| &tp.peer_endpoint == peer && !tp.revoked);
        if is_statically_trusted {
            return;
        }
        let signed_in = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .is_some();
        if !signed_in {
            return;
        }

        let Ok(_sync_guard) =
            tokio::time::timeout(PRE_HANDSHAKE_SYNC_TIMEOUT, self.sync_lock.lock()).await
        else {
            return;
        };

        let (maybe_sess, expected_gen) = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(sess) = guard.session.clone() else {
                return;
            };
            let known_cloud =
                guard.synced_endpoints.contains(peer) || guard.controller_endpoints.contains(peer);
            let debounce = if known_cloud {
                KNOWN_PEER_SYNC_DEBOUNCE
            } else {
                UNKNOWN_PEER_SYNC_DEBOUNCE
            };
            if guard
                .last_synced_instant
                .is_some_and(|ts| ts.elapsed() < debounce)
            {
                return;
            }
            (sess, self.session_generation.load(Ordering::SeqCst))
        };

        match tokio::time::timeout(
            PRE_HANDSHAKE_SYNC_TIMEOUT,
            self.api
                .list_devices(&maybe_sess.server_url, &maybe_sess.token),
        )
        .await
        {
            Ok(Ok(cloud_resp)) => match self.merge_cloud_devices(expected_gen, &cloud_resp).await {
                Ok(true) => {
                    let _ = self.apply_effective_access_policy();
                }
                Ok(false) => {
                    debug!(
                        "The inbound precheck cloud response belongs to an expired account session generation; dropped"
                    );
                }
                Err(err) => {
                    debug!("Inbound precheck failed to merge the cloud allowlist: {err}");
                }
            },
            Ok(Err(err)) if err.contains("unauthorized") => {
                warn!(
                    "Inbound precheck found the desktop account token expired; cleaning up the expired session: {err}"
                );
                drop(_sync_guard);
                if let Err(clear_err) = self.clear_local_session_if_generation(expected_gen).await {
                    warn!(
                        "Inbound precheck failed to clear local credentials of the expired session: {clear_err}"
                    );
                }
            }
            Ok(Err(err)) => {
                debug!(
                    "Inbound precheck cannot refresh the cloud allowlist right now; using the latest cache: {err}"
                );
            }
            Err(_) => {
                debug!(
                    "Inbound precheck timed out refreshing the cloud allowlist; continuing the handshake with the latest cache"
                );
            }
        }
    }

    /// 当云端设备名仍为占位值而本地已知真实设备名时，异步将真实设备名回补至云端。
    fn spawn_cloud_name_repair(&self, endpoint_id: String, known_real_name: String) {
        let Some(sess) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session
            .clone()
        else {
            return;
        };
        let api = self.api.clone();
        self.runtime_handle.spawn(async move {
            let req = PatchDeviceRequest {
                name: Some(known_real_name),
                favorite: None,
            };
            if let Err(err) = api
                .patch_device(&sess.server_url, &sess.token, &endpoint_id, &req)
                .await
            {
                debug!(%endpoint_id, "Failed to backfill the cloud placeholder device name: {err}");
            }
        });
    }
}

/// Returns whether a trusted peer name marks a dynamic same-account entry.
///
/// Older builds wrote the Chinese names, so both languages are recognized to keep stripping entries
/// that were saved before the translation.
fn is_dynamic_same_account_peer_name(name: &str) -> bool {
    matches!(
        name,
        "同账号信任设备"
            | "同账号信任移动设备"
            | "Same-account trusted device"
            | "Same-account trusted mobile device"
    )
}
