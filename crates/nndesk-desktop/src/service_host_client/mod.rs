//! 桌面端委派被控客户端：把系统服务连接、身份校验与完整配置收敛收敛到统一状态机。
//!
//! 传输连通不等于在线：只有目标 Endpoint、身份和完整配置均确认后才进入 `Ready`。
//!
//! @author kongweiguang

mod adopt;
mod api;
mod convergence;
mod identity;
mod ipc;
mod revision;
mod rollback;
mod snapshot;
mod state;

pub use ipc::CODEC_PROBE_IPC_TIMEOUT;
pub use state::{ConfigConvergenceSnapshot, ConvergenceState};

use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use crossbeam_channel::Sender;
use nndesk_application::ports::transport::PeerAddress;
use nndesk_domain::{EndpointIdentity, SessionId};
use nndesk_infrastructure::{
    HostAssistAuthModeDto, HostIncomingControllerDto, HostServiceAdoptPayload,
    HostServiceConfigPatch, HostServiceSnapshot,
};
use nndesk_ui::{AssistAuthMode as UiAssistAuthMode, IncomingControllerSession};
use tokio_util::sync::CancellationToken;

use crate::runtime::WindowCommand;
use state::ConnectionState;

/// 连接在线态变更结果：显式区分变更前状态与是否翻转，避免把 `changed` 误当作 `was_online`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ConnectionTransition {
    pub prev_online: bool,
    pub changed: bool,
}

/// 客户端装配参数；生产与测试构造器最终都进入同一个 `assemble` 入口。
pub(super) struct ServiceHostClientInit {
    pub(super) pipe_name: String,
    pub(super) runtime_handle: tokio::runtime::Handle,
    pub(super) initial_snapshot: HostServiceSnapshot,
    pub(super) transport_connected: bool,
    pub(super) connection_failed: bool,
    pub(super) pending_adopt: Option<HostServiceAdoptPayload>,
    pub(super) initial_config: HostServiceConfigPatch,
    pub(super) config_revisioned: bool,
    pub(super) allow_legacy_fallback: bool,
    pub(super) expected_endpoint_id: EndpointIdentity,
    pub(super) assume_ready: bool,
    pub(super) window_cmd_tx: Sender<WindowCommand>,
}

/// 桌面端连接系统服务被控端的控制面客户端与 0ms 内存快照缓存。
pub struct ServiceHostClient {
    pub(super) pipe_name: String,
    pub(super) runtime_handle: tokio::runtime::Handle,
    pub(super) snapshot: Arc<Mutex<HostServiceSnapshot>>,
    /// 单调递增快照代次：防止较旧的后台轮询响应覆盖已完成热切换/重测返回的新快照。
    pub(super) snapshot_epoch: Arc<AtomicU64>,
    /// 连接、身份、配置修订和 Ready 状态统一在同一把锁内维护，避免跨锁读到撕裂状态。
    connected_online: Arc<Mutex<ConnectionState>>,
    pub(super) pending_adopt: Arc<Mutex<Option<HostServiceAdoptPayload>>>,
    pub(super) disconnecting_ids: Arc<Mutex<HashSet<SessionId>>>,
    /// 串行化身份移交、配置收敛与强制重测；普通 Host 配置请求本身不持有硬编探测锁。
    pub(super) mutation_lock: Arc<tokio::sync::Mutex<()>>,
    pub(super) expected_endpoint_id: EndpointIdentity,
    pub(super) allow_legacy_fallback: bool,
    pub(super) window_cmd_tx: Sender<WindowCommand>,
    pub(super) poll_cancel: CancellationToken,
}

impl ServiceHostClient {
    /// 供隔离单元测试构造绑定自定义管道与初始快照的委派客户端（不触碰真实系统管道）。
    /// 该兼容构造器使用旧版确认语义；需要验证修订协议时使用 `from_test_snapshot_with_convergence`。
    pub fn from_test_snapshot(
        pipe_name: String,
        runtime_handle: tokio::runtime::Handle,
        initial_snapshot: HostServiceSnapshot,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        let expected_endpoint_id = initial_snapshot.endpoint_id.clone();
        let assume_ready = initial_snapshot.identity_adopted;
        Self::assemble(ServiceHostClientInit {
            pipe_name,
            runtime_handle,
            initial_snapshot,
            transport_connected: true,
            connection_failed: false,
            pending_adopt: None,
            initial_config: HostServiceConfigPatch::default(),
            config_revisioned: false,
            allow_legacy_fallback: true,
            expected_endpoint_id,
            assume_ready,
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
        let expected_endpoint_id = initial_snapshot.endpoint_id.clone();
        let mut initial_config = pending_adopt.config.clone();
        if let Some(enabled) = desired_hardware_codec_enabled {
            initial_config.hardware_codec_enabled = Some(enabled);
        }
        Self::assemble(ServiceHostClientInit {
            pipe_name,
            runtime_handle,
            initial_snapshot,
            transport_connected: true,
            connection_failed: false,
            pending_adopt: Some(pending_adopt),
            initial_config,
            config_revisioned: false,
            allow_legacy_fallback: true,
            expected_endpoint_id,
            assume_ready: false,
            window_cmd_tx,
        })
    }

    /// 构造显式收敛测试客户端：可独立指定目标 Endpoint、完整期望配置和待移交身份。
    /// 新协议测试不允许旧版应答降级，因此能真实验证“未确认修订不得 Ready”。
    pub fn from_test_snapshot_with_convergence(
        pipe_name: String,
        runtime_handle: tokio::runtime::Handle,
        initial_snapshot: HostServiceSnapshot,
        expected_endpoint_id: EndpointIdentity,
        initial_config: HostServiceConfigPatch,
        pending_adopt: Option<HostServiceAdoptPayload>,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        Self::assemble(ServiceHostClientInit {
            pipe_name,
            runtime_handle,
            initial_snapshot,
            transport_connected: true,
            connection_failed: false,
            pending_adopt,
            initial_config,
            config_revisioned: true,
            allow_legacy_fallback: false,
            expected_endpoint_id,
            assume_ready: false,
            window_cmd_tx,
        })
    }

    /// 构造允许旧版降级的显式收敛测试客户端（与生产 `connect_and_adopt` 的降级开关一致），
    /// 用于验证旧版带修订服务在 Vault `Unchanged` 场景下回退无修订补丁重试而不抹除密钥。
    pub fn from_test_snapshot_with_legacy_fallback_convergence(
        pipe_name: String,
        runtime_handle: tokio::runtime::Handle,
        initial_snapshot: HostServiceSnapshot,
        expected_endpoint_id: EndpointIdentity,
        initial_config: HostServiceConfigPatch,
        pending_adopt: Option<HostServiceAdoptPayload>,
        window_cmd_tx: Sender<WindowCommand>,
    ) -> Arc<Self> {
        Self::assemble(ServiceHostClientInit {
            pipe_name,
            runtime_handle,
            initial_snapshot,
            transport_connected: true,
            connection_failed: false,
            pending_adopt,
            initial_config,
            config_revisioned: true,
            allow_legacy_fallback: true,
            expected_endpoint_id,
            assume_ready: false,
            window_cmd_tx,
        })
    }

    /// 统一装配控制面客户端字段，确保测试与生产构造路径连接态/代次/对账状态完全一致。
    fn assemble(init: ServiceHostClientInit) -> Arc<Self> {
        let initial_identity_verified = init.transport_connected
            && !init.connection_failed
            && init.pending_adopt.is_none()
            && init.initial_snapshot.identity_adopted
            && init.initial_snapshot.endpoint_id == init.expected_endpoint_id;
        let connection = ConnectionState::new(
            init.transport_connected,
            init.connection_failed,
            init.initial_config,
            init.config_revisioned,
            init.assume_ready && init.initial_snapshot.identity_adopted,
            initial_identity_verified,
        );
        Arc::new(Self {
            pipe_name: init.pipe_name,
            runtime_handle: init.runtime_handle,
            snapshot: Arc::new(Mutex::new(init.initial_snapshot)),
            snapshot_epoch: Arc::new(AtomicU64::new(0)),
            connected_online: Arc::new(Mutex::new(connection)),
            pending_adopt: Arc::new(Mutex::new(init.pending_adopt)),
            disconnecting_ids: Arc::new(Mutex::new(HashSet::new())),
            mutation_lock: Arc::new(tokio::sync::Mutex::new(())),
            expected_endpoint_id: init.expected_endpoint_id,
            allow_legacy_fallback: init.allow_legacy_fallback,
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

    /// 返回连接、身份、配置修订及 Ready 状态的一致性快照。
    pub fn convergence_snapshot(&self) -> ConfigConvergenceSnapshot {
        self.connected_online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot()
    }

    /// 当前是否已完成目标身份与完整配置收敛；连通中、重启中和配置同步中均返回 `false`。
    pub fn is_online(&self) -> bool {
        self.convergence_snapshot().state == ConvergenceState::Ready
    }

    /// 当前传输层是否已连通（不代表已经 Ready），供旧服务能力展示与诊断使用。
    pub fn is_transport_connected(&self) -> bool {
        self.convergence_snapshot().state != ConvergenceState::Disconnected
    }

    /// 最近一次连接尝试失败后是否仍处于异常断开态。
    pub fn connection_failed(&self) -> bool {
        self.connected_online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .connection_failed
    }

    /// 当前连接代次（每次离线→连通递增），供过期响应隔离。
    pub fn connection_generation(&self) -> u64 {
        self.connected_online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .connection_gen
    }

    /// 在统一锁序（`snapshot -> connected_online`）内捕获当前 `(snapshot_epoch, connection_gen)` 戳记，
    /// 供异步 IPC 往返后核验是否跨越了快照写入、`endpoint_rejected` 或断线重连事件。
    pub(self) fn capture_snapshot_stamp(&self) -> state::SnapshotStamp {
        let _snapshot_guard = lock_unpoison(&self.snapshot);
        let connection = lock_unpoison(&self.connected_online);
        state::SnapshotStamp {
            epoch: self.snapshot_epoch.load(SNAPSHOT_ORDERING),
            generation: connection.connection_gen,
        }
    }

    /// 返回本次收敛必须匹配的目标 Endpoint，绝不把任意已采用身份的服务当成本机。
    pub fn expected_endpoint_id(&self) -> EndpointIdentity {
        self.expected_endpoint_id.clone()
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

    /// 桌面端退出时仅停止本地轮询任务，绝不干扰后台持续运行的系统服务。
    pub fn shutdown(&self) {
        self.poll_cancel.cancel();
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

/// 将线缆会话 DTO 转换为 UI 只读会话模型。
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

/// 锁 poison 时保留最后一致状态，避免后台轮询因一次 panic 永久失效。
pub(super) fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// 保留 `Ordering` 在子模块中的统一导入，避免各模块对快照代次使用不一致的内存序。
pub(super) const SNAPSHOT_ORDERING: Ordering = Ordering::SeqCst;
