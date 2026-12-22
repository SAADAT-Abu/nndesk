//! 被控端入站远控会话快照投影、0ms 乐观踢出与单/全量主动断开实现（`host_service` 子模块）：
//! - `incoming_controller_snapshots` 严格过滤免视频轻量 Plane 0+3 会话（`!supported_codecs.is_empty()`）与正在踢出的 `disconnecting_ids`，确保后台应用扫描或独立文件通道不误触发「本机被控中」；
//! - `mark_session_disconnecting` / `mark_all_sessions_disconnecting` 支持 GPUI 主线程 0ms 乐观摘除快照，防连点报错；
//! - `disconnect_incoming_session` / `disconnect_all_incoming_sessions` 先尽力发 `ControlMessage::SessionClosing`，再断编排器并回收采集编码泵与防休眠句柄。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, ControlMessage, ShutdownDeadline, clean_peer_display_name_for_os,
    ports::transport::PeerTransport,
};
use nndesk_domain::SessionId;
use nndesk_transport::IrohPeerTransport;
use nndesk_ui::IncomingControllerSession;
use tracing::warn;

use super::{HostRuntimeService, PreHandshakeHook, ServiceAdoptPatchBuilder};

impl HostRuntimeService {
    /// 注册入站握手前置钩子（用于同账号手机刚登录或刚退出吊销时按需即时同步免密信任白名单）。
    pub fn set_pre_handshake_hook(&self, hook: PreHandshakeHook) {
        *self
            .pre_handshake_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    /// 绑定当前实例的数据配置根目录（用于单会话 `HostFileAccessGuard` 精确保护 `vault`/`settings`/`devices.sqlite`）。
    pub fn set_config_root(&self, root: std::path::PathBuf) {
        *self.config_root.lock().unwrap_or_else(|p| p.into_inner()) = Some(root);
    }

    /// 绑定具象 `SystemVirtualDisplayPort`，供无头主机入站鉴权通过后按需自动挂载并 15 秒延迟回收主虚拟屏。
    pub fn set_system_virtual_display(
        &self,
        port: Arc<nndesk_infrastructure::SystemVirtualDisplayPort>,
    ) {
        self.headless_display.set_port(port);
    }

    /// 仅在入站视频会话鉴权通过后核验是否存在活跃显示器；若为无头主机则自动挂载虚拟主屏并同步拓扑。
    pub(super) async fn prepare_headless_display_after_auth(
        &self,
        record: &mut nndesk_application::HostSessionRecord,
        effective_deps: &mut super::HostRuntimeDeps,
        peer: &dyn PeerTransport,
    ) -> Result<(), AppError> {
        super::headless_display::prepare_headless_display_after_auth(
            &self.headless_display,
            &self.deps.orchestrator,
            record,
            effective_deps,
            peer,
        )
        .await
    }

    /// 会话断开或媒体启动失败时始终释放无头虚拟主屏引用；末个会话归零后在锁内实时探测常驻开关决定是否延迟回收。
    pub(super) fn release_headless_display_for_session(&self, session_id: SessionId) {
        let orchestrator = Arc::clone(&self.deps.orchestrator);
        let orchestrator_keep = Arc::clone(&self.deps.orchestrator);
        self.headless_display.release_session_with_keep_probe(
            session_id,
            move || orchestrator_keep.keep_virtual_displays_on_disconnect(),
            self.cancel.clone(),
            move || {
                orchestrator
                    .active_sessions()
                    .into_iter()
                    .filter(|r| !r.peer_capabilities.supported_codecs.is_empty())
                    .count()
            },
        );
    }

    /// 关闭「断开远控后保留虚拟显示器」后触发暂缓回收的空闲无头主虚拟屏回收检查。
    pub fn reclaim_deferred_headless_display_if_idle(&self) -> bool {
        let orchestrator = Arc::clone(&self.deps.orchestrator);
        let orchestrator_keep = Arc::clone(&self.deps.orchestrator);
        self.headless_display.schedule_deferred_reclaim_if_idle(
            self.cancel.clone(),
            move || {
                orchestrator
                    .active_sessions()
                    .into_iter()
                    .filter(|r| !r.peer_capabilities.supported_codecs.is_empty())
                    .count()
            },
            move || orchestrator_keep.keep_virtual_displays_on_disconnect(),
        )
    }

    /// 清理已不在编排器活跃表或已触发取消令牌的历史会话句柄。
    pub(super) async fn reap_stale_sessions(&self) {
        let orchestrator_ids: HashSet<SessionId> = self
            .deps
            .orchestrator
            .active_sessions()
            .into_iter()
            .map(|rec| rec.session_id)
            .collect();
        let (stale, desktop_count): (Vec<crate::host_pumps::RunningHostSession>, usize) = {
            let mut guard = self.active_sessions.lock().await;
            self.starting_peers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|sid, _| orchestrator_ids.contains(sid));
            let stale_ids: Vec<SessionId> = guard
                .iter()
                .filter(|(sid, sess)| !orchestrator_ids.contains(sid) || sess.is_cancelled())
                .map(|(sid, _)| *sid)
                .collect();
            let drained = stale_ids
                .into_iter()
                .filter_map(|sid| guard.remove(&sid))
                .collect();
            let count = guard.values().filter(|s| !s.is_video_free()).count();
            (drained, count)
        };
        self.sync_sleep_inhibition(desktop_count);
        let had_stale = !stale.is_empty();
        for session in stale {
            let sid = session.session_id();
            session
                .shutdown_for_reconnect(ShutdownDeadline::from_timeout(
                    super::SESSION_RECLAIM_TIMEOUT,
                ))
                .await;
            self.release_headless_display_for_session(sid);
        }
        if had_stale {
            self.notify_sessions_changed();
        }
    }

    /// 绑定跨进程共享视口自适应控制器（支持网络闪断 120s 宽限期与提权移交系统服务平滑续接）。
    pub fn set_viewport_fit_controller(
        &self,
        ctrl: Arc<nndesk_infrastructure::HostViewportFitController>,
    ) {
        *self.viewport_fit.lock().unwrap_or_else(|p| p.into_inner()) = Some(ctrl);
    }

    /// 绑定具象 `SystemClipboardPort`，供内嵌被控端检测文件剪贴板并下发 `RemoteFilesOffered`。
    pub fn set_system_clipboard(&self, clip: Arc<nndesk_infrastructure::SystemClipboardPort>) {
        *self
            .system_clipboard
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(clip);
    }

    /// 绑定主窗口控制指令发送端，供生产环境远程一键提权确认后自动调度延迟自重启并优雅退出切换至服务托管态。
    pub fn set_window_command_sender(
        &self,
        tx: crossbeam_channel::Sender<crate::runtime::WindowCommand>,
    ) {
        *self.window_cmd_tx.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
    }

    /// 绑定远程提权切换托管前的完整 `HostServiceConfigPatch` 异步采集器（同步无人值守密钥、账号会话、同账号控制与局域网发现）。
    pub fn set_service_adopt_patch_builder(&self, builder: ServiceAdoptPatchBuilder) {
        *self
            .service_adopt_patch_builder
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(builder);
    }

    /// 注册远控画布拖放落点目录探测回调，用于将 `/@drop/...` 精准落盘至资源管理器活动目录或桌面。
    pub fn set_drop_target_resolver(&self, resolver: crate::host_bulk::DropTargetDirResolver) {
        *self
            .drop_target_resolver
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(resolver);
    }

    /// 采集单会话管线启动所需的宿主回调与并发守卫快照。
    pub(super) fn snapshot_pump_hooks(&self) -> crate::host_pumps::SessionPumpHooks {
        crate::host_pumps::SessionPumpHooks {
            config_root: self
                .config_root
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            viewport_fit: self
                .viewport_fit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            drop_target_resolver: self
                .drop_target_resolver
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            system_clipboard: self
                .system_clipboard
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            preferred_virtual_mic: Arc::clone(&self.preferred_virtual_mic),
            elevation_in_progress: Arc::clone(&self.elevation_in_progress),
            window_cmd_tx: self
                .window_cmd_tx
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            service_adopt_patch_builder: self
                .service_adopt_patch_builder
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        }
    }

    /// 设置本机用户在「设置 → 驱动」选定的默认首选虚拟麦克风标识（热更新免重启，全部在途与新会话即时可见）。
    pub fn set_preferred_virtual_mic(&self, preferred: Option<String>) {
        let normalized = preferred
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
        *self
            .preferred_virtual_mic
            .write()
            .unwrap_or_else(|p| p.into_inner()) = normalized;
    }

    /// 返回当前仍持有活跃媒体管线与后台泵的入站会话数量。
    pub async fn active_session_count(&self) -> usize {
        self.active_sessions.lock().await.len()
    }

    /// 向当前所有已通过握手且未取消的活跃入站会话（含刚完成握手正在初始化媒体管线的会话）有界广播一条 `ControlMessage`。
    pub async fn broadcast_control_to_active_sessions(&self, msg: &ControlMessage) -> usize {
        let peers: Vec<Arc<IrohPeerTransport>> = {
            let guard = self.active_sessions.lock().await;
            let disconnecting = self
                .disconnecting_ids
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let mut by_id: HashMap<SessionId, Arc<IrohPeerTransport>> = self
                .starting_peers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .filter(|(sid, _)| !disconnecting.contains(sid))
                .map(|(sid, peer)| (*sid, Arc::clone(peer)))
                .collect();
            for (sid, sess) in guard.iter() {
                if sess.is_cancelled() || disconnecting.contains(sid) {
                    by_id.remove(sid);
                } else {
                    by_id.insert(*sid, Arc::clone(sess.peer()));
                }
            }
            by_id.into_values().collect()
        };
        let mut sent = 0usize;
        for peer in peers {
            if matches!(
                tokio::time::timeout(Duration::from_secs(2), peer.send_control(msg)).await,
                Ok(Ok(()))
            ) {
                sent += 1;
            }
        }
        sent
    }

    /// 向当前所有未取消的活跃入站会话热广播最新 `ControlMessage::HostInfo`，
    /// 使已连接远控会话在被控端装完虚拟屏或启用虚拟声卡后无需重连即可立即解锁能力。
    pub async fn broadcast_host_info(&self) -> usize {
        let msg = ControlMessage::HostInfo {
            host_os: crate::shared_peer::current_device_os(),
            host_name: self.deps.orchestrator.host_name(),
            capabilities: self.deps.orchestrator.platform_capabilities(),
        };
        self.broadcast_control_to_active_sessions(&msg).await
    }

    /// 依据当前非免视频桌面远控连接数自动开启或释放 `SleepInhibitPort`（空闲轻量连接不阻止系统休眠）。
    pub(super) fn sync_sleep_inhibition(&self, active_desktop_count: usize) {
        let Some(ref inhibitor) = self.deps.sleep_inhibitor else {
            return;
        };
        let want_inhibit = active_desktop_count > 0;
        if inhibitor.is_inhibited() == want_inhibit {
            return;
        }
        let reason = if want_inhibit {
            "nnDesk keeps the system awake and the screen on during active remote control connections"
        } else {
            "All nnDesk remote control sessions have ended; restoring the normal system sleep policy"
        };
        if let Err(err) = inhibitor.set_inhibited(want_inhibit, reason) {
            warn!(
                want_inhibit,
                "Failed to sync the host sleep inhibition state: {err}"
            );
        }
    }

    /// 触发入站远控会话状态变更钩子（驱动桌面置顶胶囊窗显隐与主控制台「本机被控中」切换）。
    pub(super) fn notify_sessions_changed(&self) {
        if let Some(ref cb) = self.deps.on_sessions_changed {
            cb();
        }
    }

    /// 在 GPUI 主线程同步将指定桌面入站会话标记为正在断开，使紧随其后的快照读取 0ms 立即将其剔除。
    pub fn mark_session_disconnecting(&self, session_id: SessionId) -> bool {
        let is_active_desktop = self
            .deps
            .orchestrator
            .active_sessions()
            .into_iter()
            .any(|rec| {
                rec.session_id == session_id && !rec.peer_capabilities.supported_codecs.is_empty()
            });
        if !is_active_desktop {
            return false;
        }
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session_id)
    }

    /// 在 GPUI 主线程同步将当前全部活跃桌面入站会话标记为正在断开，返回被标记的会话 ID 列表。
    pub fn mark_all_sessions_disconnecting(&self) -> Vec<SessionId> {
        let ids: Vec<SessionId> = self
            .deps
            .orchestrator
            .active_sessions()
            .into_iter()
            .filter(|rec| !rec.peer_capabilities.supported_codecs.is_empty())
            .map(|rec| rec.session_id)
            .collect();
        if !ids.is_empty() {
            let mut guard = self
                .disconnecting_ids
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for &sid in &ids {
                guard.insert(sid);
            }
        }
        ids
    }

    /// 读取当前所有活跃桌面远控/观看入站会话只读快照（排除免视频轻量连接与已发起踢出的会话，按 `accepted_at` 升序排列）。
    pub fn incoming_controller_snapshots(&self) -> Vec<IncomingControllerSession> {
        let now = Utc::now();
        let disconnecting: HashSet<SessionId> = self
            .disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut records: Vec<_> = self
            .deps
            .orchestrator
            .active_sessions()
            .into_iter()
            .filter(|rec| {
                !rec.peer_capabilities.supported_codecs.is_empty()
                    && !disconnecting.contains(&rec.session_id)
            })
            .collect();
        records.sort_by_key(|rec| rec.accepted_at);
        records
            .into_iter()
            .map(|record| {
                let connected_secs = now
                    .signed_duration_since(record.accepted_at)
                    .num_seconds()
                    .max(0) as u64;
                IncomingControllerSession {
                    session_id: record.session_id,
                    peer_endpoint: record.peer_endpoint.clone(),
                    client_name: clean_peer_display_name_for_os(
                        &record.client_name,
                        record.client_os,
                    ),
                    client_os: record.client_os,
                    access_mode: record.granted_mode,
                    same_account: record.auth_method == AuthMethod::TrustedPeerKey,
                    connected_secs,
                }
            })
            .collect()
    }

    /// 主动断开单个正在远控本机的入站会话，停掉其采集编码管线并按需释放防休眠。
    pub async fn disconnect_incoming_session(
        &self,
        session_id: SessionId,
        reason: &str,
    ) -> Result<bool, AppError> {
        let requested_session_id = session_id;
        let session_id = self
            .deps
            .orchestrator
            .revoke_standalone_session(session_id)
            .await
            .unwrap_or(session_id);
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session_id);
        let peer_opt: Option<Arc<IrohPeerTransport>> = {
            let guard = self.active_sessions.lock().await;
            guard
                .get(&session_id)
                .map(|s| Arc::clone(s.peer()))
                .or_else(|| {
                    self.starting_peers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&session_id)
                        .cloned()
                })
        };
        if let Some(peer) = peer_opt {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                peer.send_control(&ControlMessage::SessionClosing {
                    reason: reason.to_owned(),
                }),
            )
            .await;
        }
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let orch_res = self
            .deps
            .orchestrator
            .revoke_session(session_id, reason, deadline)
            .await;
        let pump_removed = self.reclaim_session(session_id).await;
        if requested_session_id != session_id {
            self.reclaim_session(requested_session_id).await;
        }
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&requested_session_id);
        let orch_removed = orch_res?;
        if orch_removed && !pump_removed {
            self.notify_sessions_changed();
        }
        Ok(orch_removed || pump_removed)
    }

    /// 主动断开全部正在远控本机的桌面入站会话，返回成功踢出的会话数量。
    pub async fn disconnect_all_incoming_sessions(&self, reason: &str) -> Result<usize, AppError> {
        let ids: Vec<SessionId> = self
            .deps
            .orchestrator
            .active_sessions()
            .into_iter()
            .filter(|r| r.owns_interactive_slot())
            .map(|r| r.session_id)
            .collect();
        {
            let mut guard = self
                .disconnecting_ids
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for &sid in &ids {
                guard.insert(sid);
            }
        }
        let mut count = 0usize;
        for sid in ids {
            if self.disconnect_incoming_session(sid, reason).await? {
                count += 1;
            }
        }
        Ok(count)
    }
}
