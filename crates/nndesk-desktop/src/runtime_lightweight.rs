//! 免视频流轻量 Plane 0+3 会话池与按设备/会话隔离的传输解析（`DesktopRuntime` 子模块）：
//! - 优先按 `effective_device_id`（含一次性远程协助 `DeviceId(session_id.0)`）命中已打开会话的底层 `PeerTransport`；
//! - 未开启远程桌面窗口时自动按需建立 `decodable_codecs = []` 的纯 Plane 0+3 轻量 QUIC 会话（不拉起被控端 DXGI 屏幕采集与视频编码器），
//!   同时服务于独立文件传输、免桌面端口映射与独立远程持久化终端！
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, AuthMethod, ControlMessage, InstalledAppDescriptor, ShutdownDeadline,
    ViewerConnectRequest,
    ports::{
        storage::DeviceRepository,
        system::RemoteAppCatalogEntry,
        transport::{PeerAddress, PeerTransport, TransportEndpoint},
    },
    viewer::handshake::{execute_viewer_auth, execute_viewer_stream_negotiation},
};
use nndesk_domain::{AccessMode, DeviceId, EndpointIdentity, StreamProfile};
use tokio_util::sync::CancellationToken;

use super::{CachedFileTransport, DesktopRuntime};
use crate::shared_peer::{current_device_os, now_unix_us};

impl DesktopRuntime {
    /// 驱逐并回收指定节点的缓存轻量 Plane 0+3 连接。
    pub fn evict_file_transport(&self, endpoint_id: &EndpointIdentity) {
        let removed = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(endpoint_id);
        if let Some(entry) = removed {
            entry.cancel.cancel();
            let transport = entry.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = transport
                    .close("evict lightweight transport", deadline.as_instant())
                    .await;
            });
        }
    }

    /// 按设备主键检查 4 类消费者（活跃端口映射监听/启用规则、打开态终端窗、打开态文件传输窗、进行中文件传输任务）：
    /// 当全部消费者均为空时，立即关闭并驱逐该设备缓存的免视频轻量 `CachedFileTransport`。
    pub fn reclaim_idle_file_transport(&self, device_id: DeviceId) {
        let has_active_pf_listener = self
            .port_forward_runtime
            .active_count_for_session(nndesk_domain::SessionId(device_id.0), Some(device_id))
            > 0;
        if has_active_pf_listener {
            return;
        }
        let has_enabled_pf_rule = {
            let owners = self
                .port_forward_owners
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.port_forward
                .list_rules()
                .into_iter()
                .any(|rule| rule.enabled && owners.get(&rule.id) == Some(&device_id))
        };
        if has_enabled_pf_rule {
            return;
        }
        if self
            .active_terminal_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&device_id)
        {
            return;
        }
        if self
            .active_transfer_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&device_id)
        {
            return;
        }
        if self
            .transfer_manager
            .has_active_transfers_for_device(device_id)
        {
            return;
        }
        self.app_resources.with_idle_device(device_id, || {
            self.force_evict_file_transport_for_device(device_id);
            true
        });
    }

    /// 兼容入口：委托调用 `reclaim_idle_file_transport` 执行多消费者感知的空闲轻量连接回收。
    pub fn evict_file_transport_for_device(&self, device_id: DeviceId) {
        self.reclaim_idle_file_transport(device_id);
    }

    /// 强制驱逐并关闭指定设备的全部缓存免视频轻量连接，返回实际驱逐条数（供用户显式断开设备连接时使用）。
    pub fn force_evict_file_transport_for_device(&self, device_id: DeviceId) -> usize {
        let removed: Vec<CachedFileTransport> = {
            let mut guard = self
                .file_transports
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let matched_keys: Vec<EndpointIdentity> = guard
                .iter()
                .filter(|(_, entry)| entry.device_id == device_id)
                .map(|(ep, _)| ep.clone())
                .collect();
            matched_keys
                .into_iter()
                .filter_map(|ep| guard.remove(&ep))
                .collect()
        };
        let count = removed.len();
        for entry in removed {
            entry.cancel.cancel();
            let transport = entry.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = transport
                    .close("lightweight transport evicted", deadline.as_instant())
                    .await;
            });
        }
        count
    }

    /// 零阻塞读取指定设备在轻量 Plane 0+3 缓存连接中已获取的远端已安装应用列表。
    pub fn cached_lightweight_installed_apps(
        &self,
        device_id: DeviceId,
    ) -> Vec<InstalledAppDescriptor> {
        self.cached_lightweight_apps_v2(device_id)
            .into_iter()
            .map(Into::into)
            .collect()
    }

    /// 读取当前轻量连接的完整快照，断线后不复用已取消代次。
    pub fn cached_lightweight_apps_v2(&self, device_id: DeviceId) -> Vec<RemoteAppCatalogEntry> {
        let guard = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard
            .values()
            .find(|entry| entry.device_id == device_id && !entry.cancel.is_cancelled())
            .map(|entry| entry.catalog.cached())
            .unwrap_or_default()
    }

    /// 未开启远程桌面窗口时通过免视频轻量 Plane 0+3 会话查询目标设备已安装应用列表。
    pub async fn query_installed_apps_via_lightweight(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        Ok(self
            .query_apps_v2(device_id)
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// 按实际返回的连接选择接收泵，不能因存在非活跃会话而把轻量响应送错等待队列。
    pub async fn query_apps_v2(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        let _guard = self.app_resources.for_device(device_id).await;
        self.with_catalog(device_id, |catalog, transport| {
            Box::pin(async move { catalog.query(transport.as_ref()).await })
        })
        .await
    }

    /// 复用设备连接与目录锁，使单应用目录请求不会与其他应用查询相互回收。
    pub async fn query_standalone_apps(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        let _guard = self.app_resources.for_device(device_id).await;
        self.with_catalog(device_id, |catalog, transport| {
            Box::pin(async move { catalog.query_standalone(transport.as_ref()).await })
        })
        .await
    }

    /// 缓存命中不拨号；一次建链服务所有缺失图标批次。
    pub async fn query_app_icons(
        self: &Arc<Self>,
        device_id: DeviceId,
        paths: Vec<String>,
    ) -> Result<crate::app_catalog::Icons, String> {
        let mut cache = self.app_resources.for_device(device_id).await;
        crate::app_catalog::cached_icons(&mut cache, paths, |missing| async move {
            self.with_catalog(device_id, move |catalog, transport| {
                Box::pin(async move {
                    catalog
                        .request_icons(missing, |request| {
                            let transport = transport.clone();
                            async move { transport.send_control(&request).await }
                        })
                        .await
                })
            })
            .await
        })
        .await
    }

    /// 把请求绑定到实际接收泵，确保两类查询在失败时也回收空闲轻量连接。
    async fn with_catalog<Output>(
        self: &Arc<Self>,
        device_id: DeviceId,
        query: impl for<'request> FnOnce(
            &'request crate::app_catalog::AppCatalog,
            Arc<dyn PeerTransport>,
        ) -> std::pin::Pin<
            Box<dyn Future<Output = Result<Output, String>> + Send + 'request>,
        >,
    ) -> Result<Output, String> {
        let _lease = self.app_resource_lease(device_id);
        let (endpoint_id, transport, lightweight) = self
            .get_or_connect_file_transport(device_id)
            .await
            .map_err(|err| format!("Cannot connect to the remote app directory: {err}"))?;
        if !lightweight {
            let session = self
                .find_viewer_session_for_effective_device(device_id)
                .into_iter()
                .chain(self.active_sessions_for_device(device_id, endpoint_id.as_str()))
                .find(|session| {
                    session
                        .active_transport()
                        .is_some_and(|active| Arc::ptr_eq(&active, &transport))
                })
                .ok_or_else(|| "Desktop session disconnected".to_owned())?;
            session.catalog.capabilities.send_replace(
                session
                    .orchestrator
                    .remote_capabilities_ext()
                    .map(|info| info.feature_bits),
            );
            return query(&session.catalog, transport).await;
        }

        async {
            let catalog = {
                let guard = self
                    .file_transports
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let entry = guard
                    .get(&endpoint_id)
                    .filter(|entry| {
                        !entry.cancel.is_cancelled() && Arc::ptr_eq(&entry.transport, &transport)
                    })
                    .ok_or_else(|| "The lightweight session connection was disconnected. Please retry or fill in the app path manually".to_owned())?;
                Arc::clone(&entry.catalog)
            };
            query(&catalog, transport).await
        }
        .await
    }

    /// 查询取消时仍归还借用并尝试空闲回收，不让异常路径遗留轻量连接。
    pub(crate) fn app_resource_lease(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> crate::app_catalog::AppResourceLease {
        let runtime = Arc::downgrade(self);
        self.app_resources.lease(device_id, move || {
            if let Some(runtime) = runtime.upgrade() {
                runtime.reclaim_idle_file_transport(device_id);
            }
        })
    }

    /// 获取目标设备（或一次性协助会话）的 Plane 3 传输句柄：
    /// 1. **会话优先**：若存在匹配 `effective_device_id` / `device_id` 的活跃 `LiveViewerSession`，直接复用其 `SessionMultiplexer`；
    /// 2. **缓存复用**：若已有存活的免视频轻量 Plane 0+3 连接则直接返回；
    /// 3. **按需建链**：拨号建立 `decodable_codecs = []` 的免视频流轻量 Plane 0+3 QUIC 会话，并同步热替换关联的端口映射句柄。
    pub async fn get_or_connect_file_transport(
        self: &Arc<Self>,
        device_id: DeviceId,
    ) -> Result<(EndpointIdentity, Arc<dyn PeerTransport>, bool), String> {
        let _connection_guard = self.app_resources.connect_device(device_id).await;
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id)
            && let Some(transport) = session.active_transport()
        {
            return Ok((session.snapshot().target_endpoint, transport, false));
        }

        let device = match self
            .device_repo
            .get_device(device_id)
            .await
            .map_err(|err| err.to_string())?
        {
            Some(dev) => dev,
            None if let Some(dev) = self.resolve_device_record(device_id) => dev,
            None => self
                .directory
                .list_merged_devices()
                .await
                .map_err(|err| format!("Failed to query the target device: {err}"))?
                .into_iter()
                .find(|dev| dev.id == device_id)
                .ok_or_else(|| {
                    "The target device was not found or the one-time remote assistance session was disconnected. Please connect again".to_owned()
                })?,
        };
        let endpoint_id = device.endpoint_id.clone();

        if let Some(session) = self
            .active_sessions_for_device(device_id, endpoint_id.as_str())
            .into_iter()
            .rev()
            .find(|s| s.active_transport().is_some())
            && let Some(transport) = session.active_transport()
        {
            return Ok((endpoint_id, transport, false));
        }

        if self.is_local_self_endpoint(&endpoint_id) {
            return Err(
                "The target device points to this computer's own node. Establish a loopback desktop session with this computer's assist code first, then open file transfer, port forwarding or the remote terminal"
                    .to_owned(),
            );
        }

        if let Some(cached) = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&endpoint_id)
            .filter(|entry| !entry.cancel.is_cancelled())
            .map(|entry| Arc::clone(&entry.transport))
        {
            return Ok((endpoint_id, cached, true));
        }

        let mut peer_addr = PeerAddress::from_endpoint(endpoint_id.clone());
        peer_addr.direct_addrs = device.lan_addresses.clone();
        let cloud_hint = self.account_sync.peer_address_hint(endpoint_id.as_str());
        let mdns_lan_addrs = self
            .lan_discovery
            .as_ref()
            .and_then(|mdns| {
                mdns.discovered_peers_at(Instant::now())
                    .into_iter()
                    .find(|p| p.endpoint_id == endpoint_id)
            })
            .map(|p| p.addresses)
            .unwrap_or_default();
        crate::shared_peer::enrich_peer_address_with_hints(
            &mut peer_addr,
            cloud_hint.as_ref(),
            &mdns_lan_addrs,
        );

        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(12));
        let endpoint_port: Arc<dyn TransportEndpoint> = self.endpoint.clone();
        let transport: Arc<dyn PeerTransport> = Arc::from(
            endpoint_port
                .connect(peer_addr.clone(), deadline.as_instant())
                .await
                .map_err(|err| {
                    format!("Failed to establish the lightweight Plane 0+3 session: {err}")
                })?,
        );

        let settings = self.cached_settings();
        let mut light_profile = StreamProfile::balanced();
        light_profile.target_fps = 30;
        light_profile.audio_enabled = false;
        light_profile.clipboard_sync = false;
        let mut headless_caps = self.codec_report().viewer_capabilities();
        // 关键：清空 `supported_codecs` 显式告知被控端此会话为免视频流纯工具通道（仅启用 Plane 0 控制与 Plane 3 批量流）！
        headless_caps.supported_codecs.clear();

        let connect_req = ViewerConnectRequest {
            target: peer_addr,
            device_id: Some(device_id),
            access_mode: AccessMode::FullControl,
            profile: light_profile,
            auth_method: AuthMethod::TrustedPeerKey,
            credential: b"trusted-peer".to_vec(),
            capabilities: headless_caps,
            client_name: settings.device_name,
            client_os: current_device_os(),
        };

        let handshake = async {
            let granted = execute_viewer_auth(&transport, &connect_req, deadline).await?;
            if granted != AccessMode::FullControl {
                return Err(AppError::PermissionDenied(
                    "The peer only granted view permission, so file transfer, port forwarding and the remote terminal cannot be opened".to_owned(),
                ));
            }
            transport
                .send_control(&ControlMessage::PeerCapabilitiesExt {
                    feature_bits: nndesk_application::FEAT_APPS_CATALOG_V2
                        | nndesk_protocol::FEAT_APP_ICONS
                        | nndesk_protocol::FEAT_STANDALONE_APP_CATALOG,
                    hw_encode: false,
                    capture_backend: String::new(),
                })
                .await?;
            execute_viewer_stream_negotiation(&transport, &connect_req, deadline).await
        }
        .await;

        let bootstrap = match handshake {
            Ok(b) => b,
            Err(err) => {
                let _ = transport
                    .close(
                        "lightweight session handshake failed",
                        deadline.as_instant(),
                    )
                    .await;
                return Err(format!(
                    "Lightweight session channel authentication failed (if not paired and trusted yet, establish one remote control connection first): {err}"
                ));
            }
        };
        if let Some(real_host_name) = bootstrap.remote_host_name {
            self.heal_peer_device_name(endpoint_id.clone(), bootstrap.remote_os, real_host_name);
        }

        self.port_forward_runtime.rebind_transport_for_session(
            nndesk_domain::SessionId(device_id.0),
            Some(device_id),
            Arc::clone(&transport),
        );

        let cancel = CancellationToken::new();
        let catalog = Arc::new(crate::app_catalog::AppCatalog::new(
            bootstrap
                .remote_capabilities_ext
                .map(|info| info.feature_bits),
        ));
        let my_generation = self
            .file_transport_generation
            .fetch_add(1, Ordering::AcqRel);
        let previous = self
            .file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                endpoint_id.clone(),
                CachedFileTransport {
                    generation: my_generation,
                    device_id,
                    transport: Arc::clone(&transport),
                    cancel: cancel.clone(),
                    catalog: Arc::clone(&catalog),
                },
            );
        if let Some(old) = previous {
            old.cancel.cancel();
            let old_transport = old.transport;
            self.runtime_handle.spawn(async move {
                let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
                let _ = old_transport
                    .close("replaced lightweight transport", deadline.as_instant())
                    .await;
            });
        }

        let drain_cancel = cancel;
        let drain_transport = Arc::clone(&transport);
        let rt_weak = Arc::downgrade(self);
        let ep_for_drain = endpoint_id.clone();
        self.runtime_handle.spawn(async move {
            loop {
                tokio::select! {
                    _ = drain_cancel.cancelled() => break,
                    res = drain_transport.recv_video_frame() => {
                        if !matches!(res, Ok(Some(_))) {
                            break;
                        }
                    }
                    res = drain_transport.recv_control() => match res {
                        Ok(Some(ControlMessage::InstalledAppsList { apps })) => catalog.publish(apps),
                        Ok(Some(ControlMessage::AppsCatalogV2 { apps })) => catalog.publish(apps),
                        Ok(Some(ControlMessage::StandaloneApps { request_id, apps, error })) => catalog.publish_standalone(request_id, apps, error),
                        Ok(Some(ControlMessage::AppIconsResponse { icons })) => catalog.publish_icons(icons),
                        Ok(Some(ControlMessage::PeerCapabilitiesExt { feature_bits, .. })) => {
                            catalog.capabilities.send_replace(Some(feature_bits));
                        }
                        Ok(Some(ControlMessage::HostInfo {
                            host_os,
                            host_name,
                            ..
                        })) => {
                            if let Some(rt) = rt_weak.upgrade() {
                                rt.heal_peer_device_name(
                                    ep_for_drain.clone(),
                                    Some(host_os),
                                    host_name,
                                );
                            }
                        }
                        Ok(Some(ControlMessage::Ping { seq, client_ts_us })) => {
                            let _ = drain_transport
                                .send_control(&ControlMessage::Pong {
                                    seq,
                                    client_ts_us,
                                    host_rx_us: now_unix_us(),
                                })
                                .await;
                        }
                        Ok(Some(_)) => {}
                        _ => break,
                    },
                }
            }
            drain_cancel.cancel();
            if let Some(rt) = rt_weak.upgrade() {
                let mut guard = rt.file_transports.lock().unwrap_or_else(|p| p.into_inner());
                if guard
                    .get(&ep_for_drain)
                    .is_some_and(|entry| entry.generation == my_generation)
                {
                    guard.remove(&ep_for_drain);
                }
            }
        });

        Ok((endpoint_id, transport, true))
    }
}
