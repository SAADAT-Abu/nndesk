//! 组合根共享传输适配与平台辅助：允许被控端编排器与实时媒体泵共享同一条 `IrohPeerTransport`，
//! 并提供显示器拓扑转换、当前操作系统识别与随机 6 位 PIN 熵源。
//!
//! @author kongweiguang

use std::{net::SocketAddr, process::Command, sync::Arc, time::Instant};

pub use crate::device_hygiene::extract_local_physical_unicast_ips;
use nndesk_application::{
    AppError, BulkChannelKind, ControlMessage, DisplayDescriptor,
    ports::{
        media::DisplayInfo,
        transport::{
            BulkStream, IncomingVideoFrame, PeerAddress, PeerConnectionStats, PeerPathIdentity,
            PeerTransport, TransportEndpoint,
        },
    },
};
use nndesk_domain::{DeviceOs, EndpointIdentity};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};
use nndesk_transport::{EndpointConfig, IrohPeerTransport, IrohTransportEndpoint};

/// 将 `Arc<IrohPeerTransport>` 适配为 `PeerTransport`，使 `HostSessionOrchestrator` 与
/// 组合根的音视频/控制/数据报/批量流泵并发共用同一条 QUIC 连接，不漂移任何冻结契约。
#[derive(Clone)]
pub struct SharedPeerTransport {
    inner: Arc<IrohPeerTransport>,
}

impl SharedPeerTransport {
    /// 包装一条已建立的 `Arc<IrohPeerTransport>`。
    pub fn new(inner: Arc<IrohPeerTransport>) -> Self {
        Self { inner }
    }

    /// 返回内部具象 `Arc<IrohPeerTransport>` 引用，供组合根挂载断链 IDR 回调与采样 ABR 指标。
    pub fn inner(&self) -> &Arc<IrohPeerTransport> {
        &self.inner
    }
}

#[async_trait::async_trait]
impl PeerTransport for SharedPeerTransport {
    /// 共享包装不得把应用连接误判为桌面。
    fn connection_purpose(&self) -> nndesk_application::ports::transport::ConnectionPurpose {
        self.inner.connection_purpose()
    }

    /// 策略热更新作用于底层会话，不需要重建包装器。
    fn set_p2p_force_relay(&self, enabled: bool) {
        self.inner.set_p2p_force_relay(enabled);
    }
    /// 保持能力绑定于实际连接，包装器没有独立轮次。
    fn configure_p2p_upgrade(&self, bits: u64) {
        self.inner.configure_p2p_upgrade(bits);
    }
    /// 与媒体泵共用同一份握手状态。
    fn handle_p2p_upgrade_signal(&self, msg: nndesk_protocol::P2pUpgradeMessage) {
        self.inner.handle_p2p_upgrade_signal(msg);
    }
    /// 与底层传输共享同一个升级状态，避免 HUD 读到包装器默认值。
    fn p2p_upgrade_phase(&self) -> nndesk_application::P2pUpgradePhase {
        self.inner.p2p_upgrade_phase()
    }

    /// 由底层传输裁定重试是否受理，多个包装句柄不会各自启动探测。
    fn trigger_p2p_upgrade(&self) -> bool {
        self.inner.trigger_p2p_upgrade()
    }

    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.inner.remote_endpoint_id()
    }

    fn stats(&self) -> PeerConnectionStats {
        self.inner.stats()
    }

    /// 透传底层只读路径身份，避免遥测查询推进统计采样窗口。
    fn active_path_identity(&self) -> PeerPathIdentity {
        self.inner.active_path_identity()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        self.inner.send_control(message).await
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        self.inner.recv_control().await
    }

    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        self.inner.send_datagram(packet).await
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        self.inner.recv_datagram().await
    }

    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.inner.send_video_frame(header, payload).await
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        self.inner.recv_video_frame().await
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        self.inner.open_bulk_stream(kind).await
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        self.inner.accept_bulk_stream().await
    }

    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError> {
        self.inner.close(reason, deadline).await
    }
}

/// 返回当前运行宿主对应的领域 `DeviceOs`。
pub fn current_device_os() -> DeviceOs {
    #[cfg(target_os = "windows")]
    {
        DeviceOs::Windows
    }
    #[cfg(target_os = "macos")]
    {
        DeviceOs::MacOs
    }
    #[cfg(target_os = "linux")]
    {
        DeviceOs::Linux
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        DeviceOs::Unknown
    }
}

/// 读取密码学安全 8 字节随机熵，供 `HostSessionOrchestrator::rotate_temporary_pin` 生成 6 位 PIN。
pub fn generate_pin_entropy() -> Result<[u8; 8], AppError> {
    let mut entropy = [0u8; 8];
    getrandom::fill(&mut entropy).map_err(|err| {
        AppError::Internal(format!(
            "Failed to read the system random entropy source: {err}"
        ))
    })?;
    Ok(entropy)
}

/// 将采集侧 `DisplayInfo` 转换为协议层 `DisplayDescriptor` 列表；若无物理显示器则返回 1080p 兜底描述。
pub fn display_infos_to_descriptors(infos: &[DisplayInfo]) -> Vec<DisplayDescriptor> {
    if infos.is_empty() {
        return vec![DisplayInfo::default().to_descriptor()];
    }
    infos.iter().map(DisplayInfo::to_descriptor).collect()
}

/// 返回进程级单调锚定的微秒时间戳（以 `Instant` 锚定初始 `UNIX_EPOCH` 墙钟，彻底消除 NTP 校时回拨与跳变），
/// 供 `Ping/Pong` 往返测距、跨机时钟同步与交互看门狗计时使用。
pub fn now_unix_us() -> u64 {
    crate::viewer_clock_sync::monotonic_unix_us()
}

/// 判断采集或远端断线错误是否属于 Windows 安全桌面（UAC/锁屏/非交互会话 `0x80070005`）权限拒绝。
pub fn is_access_denied_or_uac_reason(reason: &str) -> bool {
    nndesk_application::is_windows_access_denied_reason(reason)
}

/// 将被控端媒体管线启动错误转换为面向用户的可读中文说明，统一委托应用层单一真值分类器。
pub fn format_media_start_failure(err: &AppError) -> String {
    nndesk_application::format_host_media_start_failure(err)
}

/// 跨平台探测本机真实操作系统计算机名（依次读取环境变量、`/etc/hostname` 与系统 `hostname` 命令，裁剪 `.local` 后缀并截断至 64 字符上限）。
pub fn detect_os_hostname() -> Option<String> {
    for key in ["COMPUTERNAME", "HOSTNAME", "HOST"] {
        if let Ok(val) = std::env::var(key)
            && let Some(clean) = sanitize_hostname(&val)
        {
            return Some(clean);
        }
    }
    #[cfg(unix)]
    if let Ok(raw) = std::fs::read_to_string("/etc/hostname")
        && let Some(clean) = sanitize_hostname(&raw)
    {
        return Some(clean);
    }
    if let Ok(output) = Command::new("hostname").output()
        && output.status.success()
        && let Some(clean) = sanitize_hostname(&String::from_utf8_lossy(&output.stdout))
    {
        return Some(clean);
    }
    None
}

use tracing::warn;

/// 当配置中的设备名称为空白、默认未自定义占位值（`"NNDesk-Host"` / `"nnDesk"`）或截断短码时，自动替换为本机真实计算机名。
pub fn resolve_effective_device_name(configured: &str) -> String {
    let trimmed = configured.trim();
    if !nndesk_application::is_placeholder_device_name(trimmed) {
        return trimmed.chars().take(64).collect();
    }
    detect_os_hostname().unwrap_or_else(|| "NNDesk-Host".to_owned())
}

fn sanitize_hostname(raw: &str) -> Option<String> {
    let first_line = raw.lines().next().unwrap_or(raw).trim();
    let stripped = first_line
        .strip_suffix(".local")
        .unwrap_or(first_line)
        .trim();
    if stripped.is_empty() {
        return None;
    }
    Some(stripped.chars().take(64).collect())
}

/// 将实时 mDNS 局域网地址、设备簿私网缓存与云端地址提示智能合并并排序：
/// 1. 实时 mDNS 发现的局域网地址排最前；
/// 2. 其余来源（票据、设备簿缓存、云端心跳）中的局域网私网/环回地址统一稳定置顶在公网地址之前
///    （即使路由器屏蔽 mDNS 组播，仍可优先直连 LAN）；
/// 3. 保留公网直连候选与补全缺失的 `relay_url` 置于末尾兜底，跨网时无缝打洞或中转。
pub fn enrich_peer_address_with_hints(
    address: &mut PeerAddress,
    cloud_hint: Option<&PeerAddress>,
    mdns_lan_addrs: &[String],
) {
    let mut lan_bucket: Vec<String> = Vec::new();
    let mut wan_bucket: Vec<String> = Vec::new();
    let push_unique = |bucket: &mut Vec<String>, other: &[String], raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && !bucket.iter().any(|existing| existing == trimmed)
            && !other.iter().any(|existing| existing == trimmed)
        {
            bucket.push(trimmed.to_owned());
        }
    };

    // 1. 实时 mDNS 发现的局域网直连地址永远具有最高优先级
    for addr in mdns_lan_addrs {
        push_unique(&mut lan_bucket, &wan_bucket, addr);
    }
    // 2. 其余候选按私网 LAN vs 公网 WAN 分桶保序去重，避免公网 IP 排在局域网 IP 之前
    let secondary_iter = address
        .direct_addrs
        .iter()
        .chain(cloud_hint.into_iter().flat_map(|h| h.direct_addrs.iter()));
    for addr in secondary_iter {
        let is_lan = nndesk_transport::has_lan_direct_addr(std::slice::from_ref(addr));
        if is_lan {
            push_unique(&mut lan_bucket, &wan_bucket, addr);
        } else {
            push_unique(&mut wan_bucket, &lan_bucket, addr);
        }
    }
    if let Some(hint) = cloud_hint {
        let missing_relay = address
            .relay_url
            .as_deref()
            .is_none_or(|raw| raw.trim().is_empty());
        if missing_relay {
            address.relay_url = hint.relay_url.clone();
        }
    }
    lan_bucket.extend(wan_bucket);
    address.direct_addrs = lan_bucket;
}

/// 为本机自回环连接重写候选直连地址：提取全部监听端口并将 `127.0.0.1:<port>`（及 `[::1]:<port>`）前置，同时清空公网中继 URL，确保在生产模式（`0.0.0.0:<port>` 仅上报网卡内网 IP）下毫秒级走本机环回连通。
pub fn build_self_loopback_target(
    mut target: PeerAddress,
    local_addr: Option<PeerAddress>,
) -> PeerAddress {
    let mut ipv4_loopbacks = Vec::new();
    let mut ipv6_loopbacks = Vec::new();
    let mut originals = Vec::new();

    for raw in local_addr
        .iter()
        .flat_map(|addr| addr.direct_addrs.iter())
        .chain(target.direct_addrs.iter())
    {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(sock) = trimmed.parse::<SocketAddr>() {
            let port = sock.port();
            if port > 0 {
                match sock {
                    SocketAddr::V4(_) => {
                        let lo = format!("127.0.0.1:{port}");
                        if !ipv4_loopbacks.contains(&lo) {
                            ipv4_loopbacks.push(lo);
                        }
                    }
                    SocketAddr::V6(_) => {
                        let lo6 = format!("[::1]:{port}");
                        if !ipv6_loopbacks.contains(&lo6) {
                            ipv6_loopbacks.push(lo6);
                        }
                    }
                }
            }
        }
        let owned = trimmed.to_owned();
        if !originals.contains(&owned) {
            originals.push(owned);
        }
    }

    let mut merged = ipv4_loopbacks;
    for addr in ipv6_loopbacks.into_iter().chain(originals) {
        if !merged.contains(&addr) {
            merged.push(addr);
        }
    }
    target.direct_addrs = merged;
    target.relay_url = None;
    target
}

/// 本机自身票据回环连接包装器：持有独立临时客户端 `IrohTransportEndpoint`（绑定 `0.0.0.0:0`、不接收入站、零公网探测），避免同节点自连报错或 `127.0.0.1:0 -> 局域网网卡 IP` 路由失败，并在关闭时一并回收。
pub struct SelfLoopbackPeerTransport {
    inner: SharedPeerTransport,
    client_endpoint: Arc<IrohTransportEndpoint>,
}

impl SelfLoopbackPeerTransport {
    /// 建立指向本机监听端点的临时客户端 QUIC 连接，返回客户端传输包装器与底层 `Arc<IrohPeerTransport>`。
    pub async fn connect_to_local(
        server_endpoint: &IrohTransportEndpoint,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<(Self, Arc<IrohPeerTransport>), AppError> {
        let local_addr = server_endpoint.local_peer_address().ok();
        let loopback_target = build_self_loopback_target(target, local_addr);

        let mut client_cfg = EndpointConfig::loopback();
        client_cfg.accept_incoming = false;
        client_cfg.bind_loopback_only = false;
        let client_endpoint = Arc::new(IrohTransportEndpoint::bind(client_cfg).await?);

        let peer = match client_endpoint
            .connect_peer(loopback_target, deadline)
            .await
        {
            Ok(peer) => Arc::new(peer),
            Err(err) => {
                warn!(error = %err, "Failed to connect the local loopback session");
                let _ = client_endpoint.shutdown(deadline).await;
                return Err(AppError::Transport(
                    "Failed to connect the local loopback session. Please make sure the local remote control service is listening and retry".to_owned(),
                ));
            }
        };
        let transport = Self {
            inner: SharedPeerTransport::new(Arc::clone(&peer)),
            client_endpoint,
        };
        Ok((transport, peer))
    }
}

#[async_trait::async_trait]
impl PeerTransport for SelfLoopbackPeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.inner.remote_endpoint_id()
    }

    fn stats(&self) -> PeerConnectionStats {
        self.inner.stats()
    }

    /// 透传底层只读路径身份，避免遥测查询推进统计采样窗口。
    fn active_path_identity(&self) -> PeerPathIdentity {
        self.inner.active_path_identity()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        self.inner.send_control(message).await
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        self.inner.recv_control().await
    }

    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        self.inner.send_datagram(packet).await
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        self.inner.recv_datagram().await
    }

    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.inner.send_video_frame(header, payload).await
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        self.inner.recv_video_frame().await
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        self.inner.open_bulk_stream(kind).await
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        self.inner.accept_bulk_stream().await
    }

    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError> {
        let res = self.inner.close(reason, deadline).await;
        let _ = self.client_endpoint.shutdown(deadline).await;
        res
    }
}
