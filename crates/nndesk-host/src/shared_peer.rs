//! 无头被控端共享传输适配器、主机 OS 识别、随机熵源与显示器拓扑转换工具。
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
    process::Command,
    sync::{Arc, OnceLock},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use nndesk_application::{
    AppError, BulkChannelKind, ControlMessage, DisplayDescriptor,
    ports::{
        media::DisplayInfo,
        transport::{
            BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerPathIdentity, PeerTransport,
        },
    },
};
use nndesk_domain::{DeviceOs, EndpointIdentity};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};
use nndesk_transport::IrohPeerTransport;

type BoxedPeerFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 将 `Arc<IrohPeerTransport>` 包装为 `PeerTransport`，使编排器与四平面泵安全共享同一 QUIC 连接。
#[derive(Clone)]
pub struct SharedPeerTransport {
    inner: Arc<IrohPeerTransport>,
}

impl SharedPeerTransport {
    /// 包装一条已建立的 `Arc<IrohPeerTransport>`。
    pub fn new(inner: Arc<IrohPeerTransport>) -> Self {
        Self { inner }
    }

    /// 返回内部具象 `Arc<IrohPeerTransport>` 引用，供无头宿主挂载断链 IDR 回调与采样 ABR 指标。
    pub fn inner(&self) -> &Arc<IrohPeerTransport> {
        &self.inner
    }
}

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
    /// 与底层传输共享同一个升级状态，避免宿主读取包装器默认值。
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

    /// 路由身份直接透传底层只读快照，避免调用会推进统计窗口的 `stats()`。
    fn active_path_identity(&self) -> PeerPathIdentity {
        self.inner.active_path_identity()
    }

    fn send_control<'life0, 'life1, 'async_trait>(
        &'life0 self,
        message: &'life1 ControlMessage,
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.send_control(message).await })
    }

    fn recv_control<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<'async_trait, Result<Option<ControlMessage>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.recv_control().await })
    }

    fn send_datagram<'life0, 'life1, 'async_trait>(
        &'life0 self,
        packet: &'life1 DatagramPacket,
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.send_datagram(packet).await })
    }

    fn recv_datagram<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<'async_trait, Result<Option<DatagramPacket>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.recv_datagram().await })
    }

    fn send_video_frame<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        header: &'life1 VideoFrameHeader,
        payload: &'life2 [u8],
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.send_video_frame(header, payload).await })
    }

    fn recv_video_frame<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<'async_trait, Result<Option<IncomingVideoFrame>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.recv_video_frame().await })
    }

    fn open_bulk_stream<'life0, 'async_trait>(
        &'life0 self,
        kind: BulkChannelKind,
    ) -> BoxedPeerFuture<'async_trait, Result<Box<dyn BulkStream>, AppError>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.open_bulk_stream(kind).await })
    }

    fn accept_bulk_stream<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxedPeerFuture<
        'async_trait,
        Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError>,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.accept_bulk_stream().await })
    }

    fn close<'life0, 'life1, 'async_trait>(
        &'life0 self,
        reason: &'life1 str,
        deadline: Instant,
    ) -> BoxedPeerFuture<'async_trait, Result<(), AppError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.close(reason, deadline).await })
    }
}

/// 返回当前宿主机操作系统分类。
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

/// 从操作系统密码学随机源读取 8 字节熵，用于签发 6 位临时协助 PIN。
pub fn generate_pin_entropy() -> Result<[u8; 8], AppError> {
    let mut entropy = [0u8; 8];
    getrandom::fill(&mut entropy).map_err(|err| {
        AppError::Internal(format!(
            "Failed to read the system random entropy source: {err}"
        ))
    })?;
    Ok(entropy)
}

/// 将采集侧 `DisplayInfo` 转换为协议层 `DisplayDescriptor`；无物理显示器时提供 1080p 兜底描述。
pub fn display_infos_to_descriptors(infos: &[DisplayInfo]) -> Vec<DisplayDescriptor> {
    if infos.is_empty() {
        return vec![DisplayInfo::default().to_descriptor()];
    }
    infos.iter().map(DisplayInfo::to_descriptor).collect()
}

/// 返回进程级单调锚定的微秒时间戳（首次采样以 `Instant` 锁定 `UNIX_EPOCH` 墙钟锚点，免疫运行期系统校时跳变），用于 `Ping/Pong` 往返测距。
pub fn now_unix_us() -> u64 {
    static ANCHOR: OnceLock<(Instant, u64)> = OnceLock::new();
    let &(base_instant, base_unix_us) = ANCHOR.get_or_init(|| {
        let now_inst = Instant::now();
        let unix_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|dur| dur.as_micros().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(1_700_000_000_000_000);
        (now_inst, unix_us)
    });
    let elapsed_us = base_instant.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
    base_unix_us.saturating_add(elapsed_us)
}

/// 跨平台探测本机真实操作系统计算机名（依次读取环境变量、`/etc/hostname` 与系统 `hostname` 命令，截断至 64 字符上限）。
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

/// 当配置中的设备名称为空白、默认未自定义占位值（`"NNDesk-Host"` / `"nnDesk"`）或截断短码时，自动替换为本机真实计算机名。
pub fn resolve_effective_device_name(configured: &str) -> String {
    let trimmed = configured.trim();
    if !nndesk_application::is_placeholder_device_name(trimmed) {
        return trimmed.chars().take(64).collect();
    }
    detect_os_hostname().unwrap_or_else(|| "NNDesk-Host".to_owned())
}

/// 将无头被控端媒体管线启动错误转换为面向用户的可读中文诊断，统一委托应用层单一真值分类器。
pub fn format_media_start_failure(err: &AppError) -> String {
    nndesk_application::format_host_media_start_failure(err)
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
