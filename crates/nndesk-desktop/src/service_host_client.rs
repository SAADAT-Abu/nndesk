//! 桌面端委派被控客户端（`ServiceHostClient`）：
//! 当 Windows 后台系统服务（`NNDeskHostService`）已运行时，桌面端通过命名管道 `\\.\pipe\nndesk-host-ctrl-v1`
//! 委派全部被控职责给高权限系统服务 Worker，桌面自身以独立 `viewer_seed` 纯主控身份运行：
//! - 首次启动自动执行 `AdoptAndSync` 将老节点 32 字节 Ed25519 种子与全套设置平滑移交给服务，老设备 ID 零变化；
//! - 内存缓存最新 `HostServiceSnapshot`，保障 GPUI 主线程 0ms 零阻塞读取 PIN、节点状态与「本机被控中」列表；
//! - 后台 1s 轻量轮询同步入站主控会话变化并触发 `WindowCommand::SyncIncomingHostState` 驱动置顶胶囊窗。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crossbeam_channel::Sender;
use nndesk_application::ports::transport::PeerAddress;
use nndesk_domain::{EndpointIdentity, SessionId};
use nndesk_infrastructure::{
    HOST_CONTROL_PIPE_NAME, HostAssistAuthModeDto, HostIncomingControllerDto,
    HostServiceAdoptPayload, HostServiceConfigPatch, HostServiceRequest, HostServiceResponse,
    HostServiceSnapshot, encode_host_secret_b64, endpoint_id_from_ed25519_seed,
    send_host_control_request,
};
use nndesk_ui::{AssistAuthMode as UiAssistAuthMode, IncomingControllerSession};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::runtime::WindowCommand;

const INITIAL_PIPE_WAIT_BUDGET: Duration = Duration::from_secs(6);
const ADOPT_RESPAWN_WAIT_BUDGET: Duration = Duration::from_secs(8);
const IPC_CALL_TIMEOUT: Duration = Duration::from_secs(2);
const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// 对账失败后的首次退避与退避上限（2s → 4s → 8s → 16s → 30s）。
const RECONCILE_BACKOFF_BASE: Duration = Duration::from_secs(2);
const RECONCILE_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// 硬件编解码开关同步与强制重测等待超时：覆盖服务端 15s 隔离探针上限并保留传输余量。
pub const CODEC_PROBE_IPC_TIMEOUT: Duration = Duration::from_secs(20);

/// 连接在线态变更结果：显式区分变更前状态与是否翻转，避免把 `changed` 误当作 `was_online`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ConnectionTransition {
    pub prev_online: bool,
    pub changed: bool,
}

struct ConnectionState {
    online: bool,
    /// 每次离线→在线重连递增，用于隔离旧连接的旧版服务对账记录与退避状态。
    connection_gen: u64,
    connection_failed: bool,
}

#[derive(Default)]
struct ReconcileRetryState {
    key: Option<(u64, bool)>,
    consecutive_failures: u32,
    next_attempt_at: Option<std::time::Instant>,
}

enum AdoptFlow {
    NotNeeded,
    Restarting,
    Updated(Box<HostServiceSnapshot>),
    Failed(String),
}

struct ServiceHostClientInit {
    pipe_name: String,
    runtime_handle: tokio::runtime::Handle,
    initial_snapshot: HostServiceSnapshot,
    connected_online: bool,
    connection_failed: bool,
    pending_adopt: Option<HostServiceAdoptPayload>,
    desired_hardware_codec_enabled: Option<bool>,
    window_cmd_tx: Sender<WindowCommand>,
}

/// 桌面端连接系统服务被控端的控制面客户端与 0ms 内存快照缓存。
pub struct ServiceHostClient {
    pipe_name: String,
    runtime_handle: tokio::runtime::Handle,
    snapshot: Arc<Mutex<HostServiceSnapshot>>,
    /// 单调递增快照代次：防止较旧的后台轮询响应覆盖已完成热切换/重测返回的新快照。
    snapshot_epoch: Arc<AtomicU64>,
    connected_online: Arc<Mutex<ConnectionState>>,
    pending_adopt: Arc<Mutex<Option<HostServiceAdoptPayload>>>,
    disconnecting_ids: Arc<Mutex<HashSet<SessionId>>>,
    /// 最近一次用户期望的服务侧硬件编解码开关，用于断线重连后自动对账。
    desired_hardware_codec_enabled: Mutex<Option<bool>>,
    /// 旧版服务（缺失 `hardware_codec` DTO）已成功对账的 `(connection_gen, enabled)` 键，确保每连接/偏好最多写一次。
    reconciled_legacy_key: Mutex<Option<(u64, bool)>>,
    /// 失败对账的退避状态，防止持久错误/不匹配时每秒猛击控制管道。
    reconcile_retry: Mutex<ReconcileRetryState>,
    /// 串行化偏好同步、强制重测、重连移交与后台对账/身份移交，避免并发写与重复 AdoptAndSync。
    mutation_lock: Arc<tokio::sync::Mutex<()>>,
    window_cmd_tx: Sender<WindowCommand>,
    poll_cancel: CancellationToken,
}

impl ServiceHostClient {
    /// 启动时有界探测并连接系统服务控制管道，按需完成首次老身份移交（`AdoptAndSync`）后拉起后台 1s 同步循环。
    ///
    /// 设计取舍：当 SCM 已报告服务处于 `Running / StartPending` 但 4s 内管道仍未就绪时，
    /// 绝不回退启动重复内置被控端（彻底防脑裂），而是保留 `pending_adopt` 由后台 1s 轮询自动补完接管。
    pub async fn connect_and_adopt(
        runtime_handle: tokio::runtime::Handle,
        host_seed: [u8; 32],
        initial_host_name: String,
        initial_patch: HostServiceConfigPatch,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        let pipe_name = HOST_CONTROL_PIPE_NAME.to_owned();
        let desired_hardware_codec_enabled = initial_patch.hardware_codec_enabled;
        let fallback_ep = endpoint_id_from_ed25519_seed(&host_seed)
            .unwrap_or_else(|_| EndpointIdentity::parse("0".repeat(64)).expect("zero hex ep"));
        let adopt_payload = HostServiceAdoptPayload {
            node_seed_b64: encode_host_secret_b64(&host_seed),
            config: initial_patch.clone(),
        };

        let mut connected_online = false;
        let mut pending_adopt = Some(adopt_payload.clone());
        let mut initial_snapshot = HostServiceSnapshot {
            endpoint_id: fallback_ep.clone(),
            direct_addrs: Vec::new(),
            relay_url: None,
            relay_connected: false,
            observed_public_addrs: 0,
            relay_last_error: Some("正在连接后台系统服务…".to_owned()),
            host_name: initial_host_name,
            current_pin: "------".to_owned(),
            allow_incoming: true,
            allow_file_transfer: true,
            identity_adopted: false,
            incoming_controllers: Vec::new(),
            hardware_codec: None,
        };

        if let Some(snap) = wait_for_snapshot(&pipe_name, INITIAL_PIPE_WAIT_BUDGET).await {
            connected_online = true;
            if !snap.identity_adopted {
                info!("检测到系统服务尚未移交桌面端原节点身份，执行平滑 AdoptAndSync");
                match send_host_control_request(
                    &pipe_name,
                    &HostServiceRequest::AdoptAndSync(adopt_payload),
                    Duration::from_secs(3),
                )
                .await
                {
                    Ok(HostServiceResponse::AdoptedRestarting) => {
                        if let Some(respawned) = wait_for_adopted_snapshot(
                            &pipe_name,
                            &fallback_ep,
                            ADOPT_RESPAWN_WAIT_BUDGET,
                        )
                        .await
                        {
                            info!(
                                endpoint_id = %respawned.endpoint_id.short_label(),
                                "系统服务已完成身份移交并无缝重启就绪"
                            );
                            initial_snapshot = respawned;
                            pending_adopt = None;
                        } else {
                            warn!("等待系统服务身份移交重启超时，后台轮询将继续自动重连");
                            initial_snapshot = snap;
                        }
                    }
                    Ok(HostServiceResponse::Snapshot(updated)) => {
                        initial_snapshot = *updated;
                        pending_adopt = None;
                    }
                    Ok(other) => {
                        warn!("系统服务响应 AdoptAndSync 非预期结果：{other:?}");
                        initial_snapshot = snap;
                    }
                    Err(err) => {
                        warn!("发送 AdoptAndSync 到系统服务失败：{err}");
                        initial_snapshot = snap;
                    }
                }
            } else {
                pending_adopt = None;
                let _ = send_host_control_request(
                    &pipe_name,
                    &HostServiceRequest::UpdateConfig(initial_patch),
                    IPC_CALL_TIMEOUT,
                )
                .await;
                initial_snapshot = wait_for_snapshot(&pipe_name, Duration::from_millis(800))
                    .await
                    .unwrap_or(snap);
            }
        } else {
            warn!("4s 内暂未连通系统服务控制管道，桌面端以零脑裂委派模式启动并由后台自动重连");
        }

        let client = Self::assemble(ServiceHostClientInit {
            pipe_name,
            runtime_handle,
            initial_snapshot,
            connected_online,
            connection_failed: !connected_online,
            pending_adopt,
            desired_hardware_codec_enabled,
            window_cmd_tx,
        });
        client.spawn_background_poller();
        client
    }

    /// 供隔离单元测试构造绑定自定义管道与初始快照的委派客户端（不触碰真实系统管道）。
    pub fn from_test_snapshot(
        pipe_name: String,
        runtime_handle: tokio::runtime::Handle,
        initial_snapshot: HostServiceSnapshot,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        Self::assemble(ServiceHostClientInit {
            pipe_name,
            runtime_handle,
            initial_snapshot,
            connected_online: true,
            connection_failed: false,
            pending_adopt: None,
            desired_hardware_codec_enabled: None,
            window_cmd_tx,
        })
    }

    /// 供隔离集成测试构造带待移交身份载荷与既定偏好的委派客户端，验证重叠重试/移交串行化。
    pub fn from_test_snapshot_with_pending_adopt(
        pipe_name: String,
        runtime_handle: tokio::runtime::Handle,
        initial_snapshot: HostServiceSnapshot,
        pending_adopt: HostServiceAdoptPayload,
        desired_hardware_codec_enabled: Option<bool>,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        Self::assemble(ServiceHostClientInit {
            pipe_name,
            runtime_handle,
            initial_snapshot,
            connected_online: true,
            connection_failed: false,
            pending_adopt: Some(pending_adopt),
            desired_hardware_codec_enabled,
            window_cmd_tx,
        })
    }

    /// 统一装配控制面客户端字段，确保测试与生产构造路径连接态/代次/对账状态完全一致。
    fn assemble(init: ServiceHostClientInit) -> Arc<Self> {
        Arc::new(Self {
            pipe_name: init.pipe_name,
            runtime_handle: init.runtime_handle,
            snapshot: Arc::new(Mutex::new(init.initial_snapshot)),
            snapshot_epoch: Arc::new(AtomicU64::new(0)),
            connected_online: Arc::new(Mutex::new(ConnectionState {
                online: init.connected_online,
                connection_gen: u64::from(init.connected_online),
                connection_failed: init.connection_failed,
            })),
            pending_adopt: Arc::new(Mutex::new(init.pending_adopt)),
            disconnecting_ids: Arc::new(Mutex::new(HashSet::new())),
            desired_hardware_codec_enabled: Mutex::new(init.desired_hardware_codec_enabled),
            reconciled_legacy_key: Mutex::new(None),
            reconcile_retry: Mutex::new(ReconcileRetryState::default()),
            mutation_lock: Arc::new(tokio::sync::Mutex::new(())),
            window_cmd_tx: init.window_cmd_tx,
            poll_cancel: CancellationToken::new(),
        })
    }

    /// 0ms 读取内存缓存的最新系统服务运行快照。
    pub fn snapshot(&self) -> HostServiceSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 当前是否已与系统服务控制管道连通。
    pub fn is_online(&self) -> bool {
        self.connected_online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .online
    }

    /// 最近一次连接尝试失败后是否仍处于异常断开态（用于区分初始连接与重连失败提示）。
    pub fn connection_failed(&self) -> bool {
        self.connected_online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .connection_failed
    }

    /// 当前连接代次（每次离线→在线重连递增），供对账状态键隔离旧连接。
    pub fn connection_generation(&self) -> u64 {
        self.connected_online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .connection_gen
    }

    /// 0ms 返回系统服务持有的本机对外被控 `EndpointIdentity`。
    pub fn endpoint_id(&self) -> EndpointIdentity {
        self.snapshot().endpoint_id
    }

    /// 0ms 构造系统服务的 `PeerAddress`（供分享票据与自回环连接直连提示使用）。
    pub fn peer_address(&self) -> PeerAddress {
        let snap = self.snapshot();
        PeerAddress {
            endpoint_id: snap.endpoint_id,
            relay_url: snap.relay_url,
            direct_addrs: snap.direct_addrs,
        }
    }

    /// 0ms 读取系统服务当前的 6 位临时访问 PIN。
    pub fn temporary_pin(&self) -> String {
        self.snapshot().current_pin
    }

    /// 0ms 读取当前入站主控会话快照（过滤已乐观标记断开的 ID）。
    pub fn incoming_controllers(&self) -> Vec<IncomingControllerSession> {
        let disconnecting = self
            .disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        self.snapshot()
            .incoming_controllers
            .into_iter()
            .filter(|dto| !disconnecting.contains(&dto.session_id))
            .map(dto_to_incoming_session)
            .collect()
    }

    /// 在 GPUI 主线程同步将指定入站会话标记为正在断开（0ms 乐观摘除防连点）。
    pub fn mark_session_disconnecting(&self, session_id: SessionId) -> bool {
        let exists = self
            .snapshot()
            .incoming_controllers
            .iter()
            .any(|c| c.session_id == session_id);
        if !exists {
            return false;
        }
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session_id)
    }

    /// 在 GPUI 主线程同步将全部活跃入站会话标记为正在断开。
    pub fn mark_all_sessions_disconnecting(&self) -> Vec<SessionId> {
        let ids: Vec<SessionId> = self
            .snapshot()
            .incoming_controllers
            .into_iter()
            .map(|c| c.session_id)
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

    /// 异步请求系统服务轮换新的 6 位临时访问 PIN，并立即刷新本地内存快照。
    pub async fn rotate_pin(&self) -> Result<String, String> {
        match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::RotatePin,
            IPC_CALL_TIMEOUT,
        )
        .await
        {
            Ok(HostServiceResponse::PinRotated { pin }) => {
                {
                    let mut guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
                    guard.current_pin = pin.clone();
                    self.snapshot_epoch.fetch_add(1, Ordering::SeqCst);
                }
                let _ = self
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
                Ok(pin)
            }
            Ok(HostServiceResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("刷新系统服务临时 PIN 返回异常响应：{other:?}")),
            Err(err) => Err(format!("刷新系统服务临时 PIN 失败：{err}")),
        }
    }

    /// 异步将配置增量补丁推送至系统服务。
    pub async fn update_config(&self, patch: HostServiceConfigPatch) -> Result<(), String> {
        self.send_update_config_with_timeout(patch, IPC_CALL_TIMEOUT)
            .await
    }

    /// 以指定超时向系统服务发送增量配置补丁并维护带代次新鲜度的连接在线态。
    async fn send_update_config_with_timeout(
        &self,
        patch: HostServiceConfigPatch,
        timeout: Duration,
    ) -> Result<(), String> {
        let start_epoch = self.snapshot_epoch.load(Ordering::SeqCst);
        match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::UpdateConfig(patch),
            timeout,
        )
        .await
        {
            Ok(HostServiceResponse::Ok) => {
                self.mark_mutation_roundtrip_online();
                Ok(())
            }
            Ok(HostServiceResponse::Error { message }) => {
                self.mark_mutation_roundtrip_online();
                Err(message)
            }
            Ok(other) => Err(format!("同步配置到系统服务返回异常：{other:?}")),
            Err(err) => {
                self.mark_offline_if_epoch_fresh(start_epoch);
                Err(format!("同步配置到系统服务失败：{err}"))
            }
        }
    }

    /// 非阻塞后台推送配置增量补丁至系统服务（供 GPUI 主线程 0ms 调用）。
    pub fn push_config_async(self: &Arc<Self>, patch: HostServiceConfigPatch) {
        let client = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            if let Err(err) = client.update_config(patch).await {
                debug!("后台同步配置至系统服务失败：{err}");
            }
        });
    }

    /// 非阻塞同步云端账号会话 JSON 至系统服务（登录/恢复/中继元信息更新后调用）。
    pub fn push_account_session_async(self: &Arc<Self>, session_json: Option<String>) {
        self.push_config_async(HostServiceConfigPatch {
            account_session_json: Some(session_json),
            ..HostServiceConfigPatch::default()
        });
    }

    /// 异步通知系统服务立即清空云端会话并停止 30s 心跳（用于安全退出登录时序）。
    pub async fn clear_cloud_session(&self) -> Result<(), String> {
        match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::ClearCloudSession,
            IPC_CALL_TIMEOUT,
        )
        .await
        {
            Ok(HostServiceResponse::Ok) => Ok(()),
            Ok(HostServiceResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("清理系统服务云端会话返回异常：{other:?}")),
            Err(err) => Err(format!("清理系统服务云端会话失败：{err}")),
        }
    }

    /// 异步踢出单个入站主控会话并刷新本地缓存快照。
    pub async fn kick_session(&self, session_id: SessionId) -> Result<(), String> {
        let res = send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::KickSession { session_id },
            Duration::from_secs(4),
        )
        .await;
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session_id);
        let _ = self.refresh_snapshot_once().await;
        match res {
            Ok(HostServiceResponse::Ok) => Ok(()),
            Ok(HostServiceResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("断开系统服务入站会话返回异常：{other:?}")),
            Err(err) => Err(format!("断开系统服务入站会话失败：{err}")),
        }
    }

    /// 异步踢出全部入站主控会话并刷新本地缓存快照。
    pub async fn kick_all_sessions(&self) -> Result<(), String> {
        let res = send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::KickAllSessions,
            Duration::from_secs(4),
        )
        .await;
        self.disconnecting_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        let _ = self.refresh_snapshot_once().await;
        match res {
            Ok(HostServiceResponse::Ok) => Ok(()),
            Ok(HostServiceResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("断开全部系统服务入站会话返回异常：{other:?}")),
            Err(err) => Err(format!("断开全部系统服务入站会话失败：{err}")),
        }
    }

    /// 通知系统服务重新探测虚拟外设驱动并向在途会话热广播最新 `HostInfo`。
    pub fn refresh_drivers_and_broadcast_async(self: &Arc<Self>) {
        let client = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let _ = send_host_control_request(
                &client.pipe_name,
                &HostServiceRequest::RefreshDriversAndBroadcast,
                Duration::from_secs(4),
            )
            .await;
        });
    }

    /// 可等待地同步服务侧「硬件编解码加速」用户偏好：20s 超时覆盖隔离探针耗时，成功后立即回读权威快照。
    ///
    /// 先记录用户意图再串行获取 `mutation_lock`，即使 IPC 失败或另有在途操作也绝不丢失最终偏好；
    /// 若等待期间偏好再次变化，循环内始终以最新 `desired_hardware_codec_enabled` 为准。
    pub async fn sync_hardware_codec_preference_await(
        &self,
        enabled: bool,
    ) -> Result<HostServiceSnapshot, String> {
        self.set_desired_hardware_codec(enabled);
        let _guard = self.mutation_lock.lock().await;
        for _ in 0..4 {
            let Some(target) = self.desired_hardware_codec() else {
                return Ok(self.snapshot());
            };
            let key = (self.connection_generation(), target);
            let patch = HostServiceConfigPatch {
                hardware_codec_enabled: Some(target),
                ..HostServiceConfigPatch::default()
            };
            if let Err(err) = self
                .send_update_config_with_timeout(patch, CODEC_PROBE_IPC_TIMEOUT)
                .await
            {
                self.record_reconcile_failure(key);
                return Err(err);
            }
            let fresh = match self
                .fetch_snapshot_and_apply_authoritative(IPC_CALL_TIMEOUT)
                .await
            {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    self.record_reconcile_failure(key);
                    return Err(format!(
                        "硬件编解码开关已同步，但刷新系统服务快照失败：{err}"
                    ));
                }
            };
            if self.desired_hardware_codec() != Some(target) {
                // 等待 IPC 期间用户又切了偏好，继续以最新意图覆盖并在同一锁内收敛。
                continue;
            }
            if fresh.hardware_codec.is_none() {
                self.mark_legacy_reconciled(key);
                self.record_reconcile_success(key);
            } else if fresh.hardware_codec.as_ref().map(|hw| hw.user_enabled) == Some(target) {
                self.record_reconcile_success(key);
                *self
                    .reconciled_legacy_key
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = None;
            } else {
                self.record_reconcile_failure(key);
                return Err("后台系统服务未确认硬件编解码开关已生效".to_owned());
            }
            return Ok(fresh);
        }
        Ok(self.snapshot())
    }

    /// 可等待地请求系统服务强制重新探测硬件编解码能力（20s 超时），成功后立即回读权威快照。
    pub async fn reprobe_hardware_codecs_await(&self) -> Result<HostServiceSnapshot, String> {
        let _guard = self.mutation_lock.lock().await;
        let start_epoch = self.snapshot_epoch.load(Ordering::SeqCst);
        match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::ReprobeHardwareCodecs,
            CODEC_PROBE_IPC_TIMEOUT,
        )
        .await
        {
            Ok(HostServiceResponse::Ok) => {
                self.mark_mutation_roundtrip_online();
                self.fetch_snapshot_and_apply_authoritative(IPC_CALL_TIMEOUT)
                    .await
                    .map_err(|err| format!("系统服务重测已完成，但刷新快照失败：{err}"))
            }
            Ok(HostServiceResponse::Error { message }) => {
                self.mark_mutation_roundtrip_online();
                Err(format!("系统服务重新检测硬件编解码失败：{message}"))
            }
            Ok(other) => Err(format!("系统服务重新检测硬件编解码返回异常响应：{other:?}")),
            Err(err) => {
                self.mark_offline_if_epoch_fresh(start_epoch);
                Err(format!("请求系统服务重新检测硬件编解码失败：{err}"))
            }
        }
    }

    /// 设置页「重试连接」可等待入口：串行执行权威快照拉取、延迟身份移交与偏好对账，失败绝不骟报成功。
    pub async fn retry_connect_await(&self) -> Result<HostServiceSnapshot, String> {
        let _guard = self.mutation_lock.lock().await;
        let start_epoch = self.snapshot_epoch.load(Ordering::SeqCst);
        let fresh = match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::GetSnapshot,
            Duration::from_secs(4),
        )
        .await
        {
            Ok(HostServiceResponse::Snapshot(snap)) => *snap,
            Ok(other) => return Err(format!("后台系统服务返回异常响应：{other:?}")),
            Err(err) => {
                self.mark_offline_if_epoch_fresh(start_epoch);
                return Err(format!("连接后台系统服务失败：{err}"));
            }
        };
        let applied = self.apply_snapshot_and_notify(fresh, Some(start_epoch), true);
        if !applied {
            // 读取期间已有更新的后台/显式快照落地，不拿旧读取结果回退。
            self.transition_connected_online(true);
        }
        let baseline = self.snapshot();
        match self.adopt_pending_if_needed_locked(&baseline).await {
            AdoptFlow::Restarting => {
                self.transition_connected_online(true);
                return Err("后台系统服务正在重启以应用身份移交，请稍后重试".to_owned());
            }
            AdoptFlow::Updated(updated) => {
                self.apply_snapshot_and_notify(*updated, None, true);
            }
            AdoptFlow::NotNeeded => {}
            AdoptFlow::Failed(err) => {
                return Err(err);
            }
        }
        self.note_snapshot_codec_convergence(&self.snapshot());
        self.reconcile_desired_hardware_codec_locked(true).await?;
        self.note_snapshot_codec_convergence(&self.snapshot());
        if !self.is_online() {
            return Err("后台系统服务尚未连接，请稍后重试".to_owned());
        }
        Ok(self.snapshot())
    }

    /// 供测试与设置页立即执行一次与后台轮询完全同构的快照刷新。
    pub async fn refresh_snapshot_now(&self) -> bool {
        self.refresh_snapshot_once().await
    }

    /// 立即抓取并应用权威快照（用于热切换/重测/重连完成后的确定性刷新）。
    async fn fetch_snapshot_and_apply_authoritative(
        &self,
        timeout: Duration,
    ) -> Result<HostServiceSnapshot, String> {
        let start_epoch = self.snapshot_epoch.load(Ordering::SeqCst);
        match send_host_control_request(&self.pipe_name, &HostServiceRequest::GetSnapshot, timeout)
            .await
        {
            Ok(HostServiceResponse::Snapshot(snap)) => {
                self.apply_snapshot_and_notify(*snap, None, true);
                let snapshot = self.snapshot();
                self.note_snapshot_codec_convergence(&snapshot);
                Ok(snapshot)
            }
            Ok(other) => Err(format!("系统服务返回异常快照响应：{other:?}")),
            Err(err) => {
                self.mark_offline_if_epoch_fresh(start_epoch);
                Err(format!("读取系统服务快照失败：{err}"))
            }
        }
    }

    /// 公开的连接态切换入口：仅在实际翻转时发送一次控制台刷新命令。
    pub fn transition_connected_online(&self, online: bool) -> ConnectionTransition {
        let transition = self.transition_connected_online_locked(online);
        if transition.changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        transition
    }

    /// 持有控制面互斥时更新连接态/代次/失败标记（调用方保证与快照代次校验的锁顺序）。
    fn transition_connected_online_locked(&self, online: bool) -> ConnectionTransition {
        let mut guard = self
            .connected_online
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_online = guard.online;
        let changed = prev_online != online;
        if changed {
            guard.online = online;
            if online {
                guard.connection_gen = guard.connection_gen.saturating_add(1);
            }
        }
        guard.connection_failed = !online;
        ConnectionTransition {
            prev_online,
            changed,
        }
    }

    /// 仅在当前快照代次仍新鲜时翻转离线态，防止旧轮询错误覆盖更新的成功变更。
    fn mark_offline_if_epoch_fresh(&self, start_epoch: u64) -> bool {
        let transition = {
            let _snapshot_guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
            if self.snapshot_epoch.load(Ordering::SeqCst) != start_epoch {
                return false;
            }
            self.transition_connected_online_locked(false)
        };
        if transition.changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        transition.changed
    }

    /// 成功完成一次变更回合后在线并推进快照代次，使旧轮询的离线/快照响应自动失效。
    fn mark_mutation_roundtrip_online(&self) -> ConnectionTransition {
        let transition = {
            let _snapshot_guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
            self.snapshot_epoch.fetch_add(1, Ordering::SeqCst);
            self.transition_connected_online_locked(true)
        };
        if transition.changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        transition
    }

    /// 桌面端退出时仅停止本地轮询任务，绝不干扰后台持续运行的系统服务。
    pub fn shutdown(&self) {
        self.poll_cancel.cancel();
    }

    async fn refresh_snapshot_once(&self) -> bool {
        let start_epoch = self.snapshot_epoch.load(Ordering::SeqCst);
        let fresh = match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::GetSnapshot,
            Duration::from_millis(900),
        )
        .await
        {
            Ok(HostServiceResponse::Snapshot(snap)) => *snap,
            Ok(_) | Err(_) => {
                self.mark_offline_if_epoch_fresh(start_epoch);
                return false;
            }
        };

        let needs_adopt = !fresh.identity_adopted && self.has_pending_adopt();
        if needs_adopt {
            let Ok(_guard) = self.mutation_lock.clone().try_lock_owned() else {
                // 长变更占用互斥时轮询仍保持轻量：不阻塞等待，仅按代次应用最新只读快照。
                if self.apply_snapshot_and_notify(fresh, Some(start_epoch), true) {
                    self.note_snapshot_codec_convergence(&self.snapshot());
                }
                return true;
            };
            if self.apply_snapshot_and_notify(fresh, Some(start_epoch), true) {
                self.note_snapshot_codec_convergence(&self.snapshot());
            }
            let baseline = self.snapshot();
            match self.adopt_pending_if_needed_locked(&baseline).await {
                AdoptFlow::Restarting => {
                    self.transition_connected_online(true);
                    return true;
                }
                AdoptFlow::Updated(updated) => {
                    self.apply_snapshot_and_notify(*updated, None, true);
                }
                AdoptFlow::NotNeeded => {}
                AdoptFlow::Failed(err) => {
                    debug!("后台轮询延迟身份移交失败：{err}");
                }
            }
            self.note_snapshot_codec_convergence(&self.snapshot());
            if let Err(err) = self.reconcile_desired_hardware_codec_locked(false).await {
                debug!("后台轮询自动对账系统服务硬件编解码偏好失败：{err}");
            }
            return true;
        }

        if fresh.identity_adopted {
            self.clear_pending_adopt();
        }
        if !self.apply_snapshot_and_notify(fresh, Some(start_epoch), true) {
            // 轮询发出后已有更新的热切换/重测快照落地，丢弃旧响应避免回退。
            return true;
        }
        self.note_snapshot_codec_convergence(&self.snapshot());
        if let Ok(_guard) = self.mutation_lock.clone().try_lock_owned()
            && let Err(err) = self.reconcile_desired_hardware_codec_locked(false).await
        {
            debug!("后台轮询自动对账系统服务硬件编解码偏好失败：{err}");
        }
        true
    }

    /// 是否有待补完的首次身份移交载荷。
    fn has_pending_adopt(&self) -> bool {
        self.pending_adopt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// 已确认服务完成身份移交后立即清空待移交缓存（保留幂等）。
    fn clear_pending_adopt(&self) {
        *self.pending_adopt.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// 在持有 `mutation_lock` 时处理延迟的首次身份移交，发送前刷新最新硬件编解码偏好。
    async fn adopt_pending_if_needed_locked(&self, snapshot: &HostServiceSnapshot) -> AdoptFlow {
        let pending = {
            let mut guard = self.pending_adopt.lock().unwrap_or_else(|p| p.into_inner());
            if snapshot.identity_adopted {
                *guard = None;
                None
            } else {
                guard.clone()
            }
        };
        let Some(mut payload) = pending else {
            return AdoptFlow::NotNeeded;
        };
        if let Some(enabled) = self.desired_hardware_codec() {
            payload.config.hardware_codec_enabled = Some(enabled);
        }
        if let Some(stored) = self
            .pending_adopt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            stored.config = payload.config.clone();
        }
        match send_host_control_request(
            &self.pipe_name,
            &HostServiceRequest::AdoptAndSync(payload),
            Duration::from_secs(3),
        )
        .await
        {
            Ok(HostServiceResponse::AdoptedRestarting) => AdoptFlow::Restarting,
            Ok(HostServiceResponse::Snapshot(updated)) => {
                self.clear_pending_adopt();
                AdoptFlow::Updated(updated)
            }
            Ok(other) => {
                AdoptFlow::Failed(format!("系统服务响应 AdoptAndSync 非预期结果：{other:?}"))
            }
            Err(err) => AdoptFlow::Failed(format!("发送 AdoptAndSync 到系统服务失败：{err}")),
        }
    }

    fn desired_hardware_codec(&self) -> Option<bool> {
        *self
            .desired_hardware_codec_enabled
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 记录最新偏好；仅在目标值变化时清空旧版对账键与退避状态，避免同值重复重置。
    fn set_desired_hardware_codec(&self, enabled: bool) {
        let changed = {
            let mut guard = self
                .desired_hardware_codec_enabled
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let prev = *guard;
            *guard = Some(enabled);
            prev != Some(enabled)
        };
        if changed {
            *self
                .reconciled_legacy_key
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
            let mut retry = self
                .reconcile_retry
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            *retry = ReconcileRetryState {
                key: Some((self.connection_generation(), enabled)),
                consecutive_failures: 0,
                next_attempt_at: None,
            };
        }
    }

    fn legacy_reconciled_key(&self) -> Option<(u64, bool)> {
        *self
            .reconciled_legacy_key
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn mark_legacy_reconciled(&self, key: (u64, bool)) {
        *self
            .reconciled_legacy_key
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(key);
    }

    /// 根据连续失败次数计算指数退避（2s → 4s → 8s → 16s → 30s 封顶）。
    fn reconcile_backoff_delay(consecutive_failures: u32) -> Duration {
        let exponent = consecutive_failures.saturating_sub(1).min(4);
        let multiplier = 1u64 << exponent;
        let seconds = RECONCILE_BACKOFF_BASE
            .as_secs()
            .saturating_mul(multiplier)
            .min(RECONCILE_BACKOFF_MAX.as_secs());
        Duration::from_secs(seconds)
    }

    /// 判断当前连接代次与偏好的对账是否已过退避窗口；键变化时自动清零历史失败。
    fn reconcile_allowed_now(&self, key: (u64, bool)) -> bool {
        let mut state = self
            .reconcile_retry
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if state.key != Some(key) {
            *state = ReconcileRetryState {
                key: Some(key),
                consecutive_failures: 0,
                next_attempt_at: None,
            };
            return true;
        }
        state
            .next_attempt_at
            .is_none_or(|next| std::time::Instant::now() >= next)
    }

    fn record_reconcile_failure(&self, key: (u64, bool)) {
        let mut state = self
            .reconcile_retry
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if state.key != Some(key) {
            *state = ReconcileRetryState {
                key: Some(key),
                consecutive_failures: 0,
                next_attempt_at: None,
            };
        }
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        state.next_attempt_at = Some(
            std::time::Instant::now() + Self::reconcile_backoff_delay(state.consecutive_failures),
        );
    }

    fn record_reconcile_success(&self, key: (u64, bool)) {
        *self
            .reconcile_retry
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = ReconcileRetryState {
            key: Some(key),
            consecutive_failures: 0,
            next_attempt_at: None,
        };
    }

    /// 若权威快照中的现代 DTO 已与期望偏好一致，立刻结束退避并清空旧版对账键。
    fn note_snapshot_codec_convergence(&self, snapshot: &HostServiceSnapshot) {
        let Some(enabled) = self.desired_hardware_codec() else {
            return;
        };
        let Some(hw) = snapshot.hardware_codec.as_ref() else {
            return;
        };
        if hw.user_enabled == enabled {
            self.record_reconcile_success((self.connection_generation(), enabled));
            *self
                .reconciled_legacy_key
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
        }
    }

    /// 在已持有 `mutation_lock` 时自动维护服务侧硬件编解码偏好：
    /// 现代服务仅在 `user_enabled != desired` 时写入并回读验证；旧版服务每连接/偏好最多写一次。
    async fn reconcile_desired_hardware_codec_locked(
        &self,
        force_attempt: bool,
    ) -> Result<(), String> {
        let Some(enabled) = self.desired_hardware_codec() else {
            return Ok(());
        };
        let key = (self.connection_generation(), enabled);
        let snapshot = self.snapshot();
        let legacy_service = snapshot.hardware_codec.is_none();
        if legacy_service {
            if self.legacy_reconciled_key() == Some(key) {
                return Ok(());
            }
        } else if snapshot.hardware_codec.as_ref().map(|hw| hw.user_enabled) == Some(enabled) {
            self.record_reconcile_success(key);
            return Ok(());
        }
        if !force_attempt && !self.reconcile_allowed_now(key) {
            return Ok(());
        }
        let patch = HostServiceConfigPatch {
            hardware_codec_enabled: Some(enabled),
            ..HostServiceConfigPatch::default()
        };
        if let Err(err) = self
            .send_update_config_with_timeout(patch, CODEC_PROBE_IPC_TIMEOUT)
            .await
        {
            self.record_reconcile_failure(key);
            return Err(err);
        }
        let fresh = match self
            .fetch_snapshot_and_apply_authoritative(IPC_CALL_TIMEOUT)
            .await
        {
            Ok(snapshot) => snapshot,
            Err(err) => {
                self.record_reconcile_failure(key);
                return Err(err);
            }
        };
        match fresh.hardware_codec.as_ref().map(|hw| hw.user_enabled) {
            Some(value) if value == enabled => {
                self.record_reconcile_success(key);
                *self
                    .reconciled_legacy_key
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = None;
                Ok(())
            }
            None if legacy_service => {
                self.mark_legacy_reconciled(key);
                self.record_reconcile_success(key);
                Ok(())
            }
            Some(_) => {
                self.record_reconcile_failure(key);
                Err("系统服务未确认硬件编解码偏好已生效".to_owned())
            }
            None => {
                self.record_reconcile_failure(key);
                Err("系统服务快照缺失硬件编解码状态，无法确认偏好已生效".to_owned())
            }
        }
    }

    /// 仅在当前代次仍是最新时应用快照并同步在线态；返回 `false` 表示旧轮询响应已被丢弃。
    fn apply_snapshot_and_notify(
        &self,
        fresh: HostServiceSnapshot,
        expected_epoch: Option<u64>,
        mark_online: bool,
    ) -> bool {
        let (incoming_changed, console_changed, conn_transition) = {
            let mut guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(expected) = expected_epoch
                && self.snapshot_epoch.load(Ordering::SeqCst) != expected
            {
                return false;
            }
            let inc_changed = guard.incoming_controllers != fresh.incoming_controllers;
            let con_changed = guard.endpoint_id != fresh.endpoint_id
                || guard.current_pin != fresh.current_pin
                || guard.relay_connected != fresh.relay_connected
                || guard.relay_url != fresh.relay_url
                || guard.host_name != fresh.host_name
                || guard.hardware_codec != fresh.hardware_codec;
            *guard = fresh;
            self.snapshot_epoch.fetch_add(1, Ordering::SeqCst);
            let conn_transition =
                mark_online.then(|| self.transition_connected_online_locked(true));
            (inc_changed, con_changed, conn_transition)
        };
        if incoming_changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::SyncIncomingHostState);
        }
        if console_changed {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        if conn_transition.is_some_and(|transition| transition.changed) {
            let _ = self
                .window_cmd_tx
                .send(WindowCommand::RefreshConsoleSnapshots);
        }
        true
    }

    fn spawn_background_poller(self: &Arc<Self>) {
        let client = Arc::clone(self);
        let cancel = self.poll_cancel.clone();
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(SNAPSHOT_POLL_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let _ = client.refresh_snapshot_once().await;
                    }
                }
            }
        });
    }
}

/// 将 UI 层远程协助鉴权模式转换为控制面 DTO 枚举。
pub fn map_ui_auth_mode_to_dto(mode: UiAssistAuthMode) -> HostAssistAuthModeDto {
    match mode {
        UiAssistAuthMode::PinOnly => HostAssistAuthModeDto::PinOnly,
        UiAssistAuthMode::UnattendedOnly => HostAssistAuthModeDto::UnattendedOnly,
        UiAssistAuthMode::Both => HostAssistAuthModeDto::Both,
    }
}

fn dto_to_incoming_session(dto: HostIncomingControllerDto) -> IncomingControllerSession {
    IncomingControllerSession {
        session_id: dto.session_id,
        peer_endpoint: dto.peer_endpoint,
        client_name: dto.client_name,
        client_os: dto.client_os,
        access_mode: dto.access_mode,
        same_account: dto.same_account,
        connected_secs: dto.connected_secs,
    }
}

async fn wait_for_snapshot(pipe_name: &str, budget: Duration) -> Option<HostServiceSnapshot> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if let Ok(HostServiceResponse::Snapshot(snap)) = send_host_control_request(
            pipe_name,
            &HostServiceRequest::GetSnapshot,
            Duration::from_millis(700),
        )
        .await
        {
            return Some(*snap);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn wait_for_adopted_snapshot(
    pipe_name: &str,
    expected_endpoint_id: &EndpointIdentity,
    budget: Duration,
) -> Option<HostServiceSnapshot> {
    let deadline = tokio::time::Instant::now() + budget;
    // 先等待旧 Worker 优雅关闭管道，再精确核验新 Worker 已按目标移交种子上线，避免读到旧实例残留快照。
    tokio::time::sleep(Duration::from_millis(300)).await;
    loop {
        if let Ok(HostServiceResponse::Snapshot(snap)) = send_host_control_request(
            pipe_name,
            &HostServiceRequest::GetSnapshot,
            Duration::from_millis(700),
        )
        .await
            && snap.identity_adopted
            && snap.endpoint_id == *expected_endpoint_id
        {
            return Some(*snap);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
