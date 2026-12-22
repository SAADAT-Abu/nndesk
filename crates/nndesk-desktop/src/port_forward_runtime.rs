//! Plane 3 真实 TCP 端口映射运行时（支持按 `device_id`/`session_id` 严格隔离、零阻塞启停与断线重连热替换底层传输不断本地监听端口）：
//! - 主控端使用非阻塞 `std::net::TcpListener` 同步完成端口冲突检测与绑定（GPUI 主线程零 `block_on`），
//!   每条入站本地 TCP 连接动态读取 `transport_slot: Arc<RwLock<Arc<dyn PeerTransport>>>` 最新连接句柄打开 Plane 3 流；
//! - 会话闪断重连或轻量 Plane 0+3 通道刷新后，原地原子热替换 `transport_slot`，本地监听端口零中断。
//!
//! @author kongweiguang

#[path = "port_forward_bridge.rs"]
mod bridge;

use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_application::{AppError, ports::transport::PeerTransport};
use nndesk_domain::{DeviceId, PortMappingRule, PortProtocol, SessionId};
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

pub use bridge::handle_host_port_forward_stream;
use bridge::{ViewerTcpTunnelSpec, run_viewer_tcp_tunnel};

/// 当缓存的 `PeerTransport` 因闪断失效时，按需自动建立新传输句柄的异步刷新器类型。
pub type TransportRefreshFn = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Arc<dyn PeerTransport>, AppError>> + Send>>
        + Send
        + Sync,
>;

/// 启动单条端口映射监听时的归属与热恢复上下文。
#[derive(Clone, Default)]
pub struct ForwardOwnerContext {
    pub device_id: Option<DeviceId>,
    pub session_id: Option<SessionId>,
    pub refresher: Option<TransportRefreshFn>,
}

/// 主控端正在监听的单条 TCP 端口映射转发器句柄。
struct ActiveForwardListener {
    device_id: Option<DeviceId>,
    session_id: Option<SessionId>,
    local_addr: SocketAddr,
    target_host: String,
    target_port: u16,
    transport_slot: Arc<RwLock<Arc<dyn PeerTransport>>>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

/// 主控端 Plane 3 TCP 端口映射运行时管理器：同步无锁阻塞查询、按设备隔离归属与连接句柄热替换。
pub struct PortForwardRuntime {
    listeners: Mutex<HashMap<Uuid, ActiveForwardListener>>,
    rule_owners: Mutex<HashMap<Uuid, DeviceId>>,
    next_stream_id: Arc<AtomicU64>,
}

impl Default for PortForwardRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl PortForwardRuntime {
    /// 创建空的端口映射运行时管理器。
    pub fn new() -> Self {
        Self {
            listeners: Mutex::new(HashMap::new()),
            rule_owners: Mutex::new(HashMap::new()),
            next_stream_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// 登记单条端口映射规则所属的 `DeviceId`，用于按设备严格隔离规则列表与防止跨设备串台启用。
    pub fn bind_rule_owner(&self, rule_id: Uuid, device_id: DeviceId) {
        self.rule_owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(rule_id, device_id);
    }

    /// 查询指定规则绑定的所属 `DeviceId`。
    pub fn rule_owner(&self, rule_id: Uuid) -> Option<DeviceId> {
        self.rule_owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&rule_id)
            .copied()
    }

    /// 移除指定规则的设备归属记录。
    pub fn remove_rule_owner(&self, rule_id: Uuid) {
        self.rule_owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&rule_id);
    }

    /// 在指定 Tokio 运行时上零阻塞绑定本地 TCP 端口并启动转发监听（可在 GPUI 主线程直接调用，绝不 `block_on`）。
    pub fn start_tcp_forward_with_owner(
        &self,
        runtime_handle: &tokio::runtime::Handle,
        rule: PortMappingRule,
        transport: Arc<dyn PeerTransport>,
        owner: ForwardOwnerContext,
    ) -> Result<SocketAddr, AppError> {
        rule.validate()?;
        if rule.protocol != PortProtocol::Tcp {
            return Err(AppError::InvalidState(
                "The port forwarding runtime currently only supports two-way TCP tunnels"
                    .to_owned(),
            ));
        }
        if let Some(dev_id) = owner.device_id {
            self.bind_rule_owner(rule.id, dev_id);
        }

        // 若同一 rule_id 已在相同本地端口与远端目标上监听，直接原地热替换传输句柄，避免关闭重绑触发 Windows EADDRINUSE。
        if rule.bind_port != 0 {
            let mut guard = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = guard.get_mut(&rule.id)
                && existing.local_addr.port() == rule.bind_port
                && existing.local_addr.ip().to_string() == rule.bind_host
                && existing.target_host == rule.target_host
                && existing.target_port == rule.target_port
                && !existing.task.is_finished()
            {
                if owner.device_id.is_some() {
                    existing.device_id = owner.device_id;
                }
                if owner.session_id.is_some() {
                    existing.session_id = owner.session_id;
                }
                *existing
                    .transport_slot
                    .write()
                    .unwrap_or_else(|p| p.into_inner()) = transport;
                return Ok(existing.local_addr);
            }
        }

        self.stop_tcp_forward_sync(rule.id);

        let bind_target = format!("{}:{}", rule.bind_host, rule.bind_port);
        let std_listener = std::net::TcpListener::bind(&bind_target).map_err(|err| {
            AppError::Transport(format!(
                "Local port {} is in use or cannot be bound ({bind_target}): {err}",
                rule.bind_port
            ))
        })?;
        std_listener.set_nonblocking(true).map_err(|err| {
            AppError::Transport(format!(
                "Failed to set the local listener to non-blocking mode: {err}"
            ))
        })?;
        let local_addr = std_listener.local_addr().map_err(|err| {
            AppError::Transport(format!("Failed to read the local listening address: {err}"))
        })?;

        let listener = {
            let _guard = runtime_handle.enter();
            TcpListener::from_std(std_listener).map_err(|err| {
                AppError::Transport(format!("Failed to register the async TCP listener: {err}"))
            })?
        };

        let transport_slot = Arc::new(RwLock::new(transport));
        let slot_for_loop = Arc::clone(&transport_slot);
        let refresher = owner.refresher;
        let cancel = CancellationToken::new();
        let cancel_loop = cancel.clone();
        let stream_counter = Arc::clone(&self.next_stream_id);
        let rule_id = rule.id;
        let remote_host = rule.target_host.clone();
        let remote_port = rule.target_port;

        let task = runtime_handle.spawn(async move {
            info!(
                %rule_id,
                %local_addr,
                %remote_host,
                remote_port,
                "Plane 3 local TCP port forwarding listener started"
            );
            loop {
                let (tcp_stream, peer_addr) = tokio::select! {
                    _ = cancel_loop.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok(pair) => pair,
                        Err(err) => {
                            warn!(%rule_id, "Local TCP port forwarding accept failed: {err}");
                            tokio::select! {
                                _ = cancel_loop.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
                            }
                        }
                    }
                };
                let stream_id = stream_counter.fetch_add(1, Ordering::Relaxed);
                let spec = ViewerTcpTunnelSpec {
                    transport_slot: Arc::clone(&slot_for_loop),
                    refresher: refresher.clone(),
                    stream_id,
                    rule_id,
                    target_host: remote_host.clone(),
                    target_port: remote_port,
                    cancel: cancel_loop.child_token(),
                };
                tokio::spawn(async move {
                    if let Err(err) = run_viewer_tcp_tunnel(tcp_stream, spec).await {
                        debug!(%peer_addr, stream_id, "TCP port forwarding sub-tunnel ended: {err}");
                    }
                });
            }
        });

        let target_host_saved = rule.target_host.clone();
        let target_port_saved = rule.target_port;
        let mut guard = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(old) = guard.insert(
            rule_id,
            ActiveForwardListener {
                device_id: owner.device_id,
                session_id: owner.session_id,
                local_addr,
                target_host: target_host_saved,
                target_port: target_port_saved,
                transport_slot,
                cancel,
                task,
            },
        ) {
            old.cancel.cancel();
            old.task.abort();
        }
        Ok(local_addr)
    }

    /// 兼容异步调用入口：在当前 Tokio 运行时启动本地 TCP 监听（若监听参数变更则先异步等待旧套接字彻底释放）。
    pub async fn start_tcp_forward(
        &self,
        rule: PortMappingRule,
        transport: Arc<dyn PeerTransport>,
    ) -> Result<SocketAddr, AppError> {
        let needs_stop = {
            let guard = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
            guard.get(&rule.id).is_some_and(|existing| {
                rule.bind_port == 0
                    || existing.local_addr.port() != rule.bind_port
                    || existing.local_addr.ip().to_string() != rule.bind_host
                    || existing.target_host != rule.target_host
                    || existing.target_port != rule.target_port
                    || existing.task.is_finished()
            })
        };
        if needs_stop {
            self.stop_tcp_forward(rule.id).await;
        }
        self.start_tcp_forward_with_owner(
            &tokio::runtime::Handle::current(),
            rule,
            transport,
            ForwardOwnerContext::default(),
        )
    }

    /// 当主控会话建链或闪断重连成功后，原地原子热替换归属该 `session_id` 或 `device_id` 的全部监听器底层传输句柄，
    /// 本地监听端口（`TcpListener`）保持不断连、不重绑。
    pub fn rebind_transport_for_session(
        &self,
        session_id: SessionId,
        device_id: Option<DeviceId>,
        fresh_transport: Arc<dyn PeerTransport>,
    ) -> usize {
        let mut rebound = 0usize;
        let mut guard = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
        for listener in guard.values_mut() {
            let matches_session = listener.session_id == Some(session_id);
            let matches_device = device_id.is_some() && listener.device_id == device_id;
            if matches_session || matches_device {
                listener.session_id = Some(session_id);
                *listener
                    .transport_slot
                    .write()
                    .unwrap_or_else(|p| p.into_inner()) = Arc::clone(&fresh_transport);
                rebound += 1;
            }
        }
        rebound
    }

    /// 同步读取当前全部活跃监听数量（零阻塞）。
    pub fn active_count_sync(&self) -> usize {
        self.listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    /// 同步统计归属指定会话或设备的活跃端口映射数量（供会话窗顶栏 `🔗 N` 角标零阻塞读取）。
    pub fn active_count_for_session(
        &self,
        session_id: SessionId,
        device_id: Option<DeviceId>,
    ) -> usize {
        self.listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|item| {
                item.session_id == Some(session_id)
                    || (device_id.is_some() && item.device_id == device_id)
            })
            .count()
    }

    /// 异步兼容入口：返回当前正在监听的本地端口映射数量。
    pub async fn active_count(&self) -> usize {
        self.active_count_sync()
    }

    /// 同步读取指定规则绑定的本地监听地址。
    pub fn local_addr_sync(&self, rule_id: Uuid) -> Option<SocketAddr> {
        self.listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&rule_id)
            .map(|item| item.local_addr)
    }

    /// 异步兼容入口：返回指定规则绑定的本地监听地址。
    pub async fn local_addr(&self, rule_id: Uuid) -> Option<SocketAddr> {
        self.local_addr_sync(rule_id)
    }

    /// 同步获取全部活跃端口映射规则及其实时本地监听地址快照（GPUI 主线程安全，零 `block_on`）。
    pub fn snapshot_bound_addrs_sync(&self) -> HashMap<Uuid, SocketAddr> {
        self.listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(id, item)| (*id, item.local_addr))
            .collect()
    }

    /// 异步兼容入口：返回当前全部活跃端口映射规则及本地监听地址快照。
    pub async fn snapshot_bound_addrs(&self) -> HashMap<Uuid, SocketAddr> {
        self.snapshot_bound_addrs_sync()
    }

    /// 同步停止指定规则的本地 TCP 监听器并立即释放端口（零阻塞）。
    pub fn stop_tcp_forward_sync(&self, rule_id: Uuid) -> bool {
        let removed = self
            .listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&rule_id);
        let Some(item) = removed else {
            return false;
        };
        item.cancel.cancel();
        item.task.abort();
        true
    }

    /// 停止并有界等待指定规则对应的本地 TCP 监听器回收。
    pub async fn stop_tcp_forward(&self, rule_id: Uuid) -> bool {
        let removed = self
            .listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&rule_id);
        let Some(item) = removed else {
            return false;
        };
        item.cancel.cancel();
        item.task.abort();
        let _ = tokio::time::timeout(Duration::from_millis(500), item.task).await;
        true
    }

    /// 停止全部本地 TCP 端口映射监听器并回收后台任务。
    pub async fn shutdown_all(&self) {
        let active: Vec<ActiveForwardListener> = {
            let mut guard = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
            guard.drain().map(|(_, item)| item).collect()
        };
        for item in active {
            item.cancel.cancel();
            item.task.abort();
            let _ = tokio::time::timeout(Duration::from_millis(500), item.task).await;
        }
    }
}
