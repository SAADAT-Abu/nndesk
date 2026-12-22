//! 传输层端口 Trait：Iroh 1.x 四平面 QUIC 复用端点、对端连接、批量子流与局域网 mDNS 发现。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use nndesk_domain::{
    DeviceOs, EndpointIdentity, P2pUpgradePhase, PeerNetEnvSnapshot, TransportPathKind,
};
use nndesk_protocol::{
    BulkChannelKind, BulkFrame, ControlMessage, DatagramPacket, VideoFrameHeader,
};
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// Iroh 中继访问策略，支持默认 N0 中继、自建私有 `iroh-relay` 或纯局域网禁用公网中继。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum RelayPolicy {
    #[default]
    DefaultN0,
    Custom(Vec<String>),
    Disabled,
}

/// 发起 P2P 建链所需的对端寻址信息。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerAddress {
    pub endpoint_id: EndpointIdentity,
    pub direct_addrs: Vec<String>,
    pub relay_url: Option<String>,
}

impl PeerAddress {
    /// 仅凭 `EndpointIdentity` 构造默认寻址信息，由 Iroh 节点自动解析直连或中继地址。
    pub fn from_endpoint(endpoint_id: EndpointIdentity) -> Self {
        Self {
            endpoint_id,
            direct_addrs: Vec::new(),
            relay_url: None,
        }
    }
}

/// 从底层 QUIC 连接实时采样的链路统计，供 ABR 自适应码率、顶栏信号详情浮层与 HUD 真实展示。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeerConnectionStats {
    pub path_kind: TransportPathKind,
    pub rtt_ms: u32,
    pub packet_loss_pct: f32,
    pub tx_bitrate_kbps: u32,
    pub rx_bitrate_kbps: u32,
    /// 当前活跃路径的对端 IP（直连时为已去映射的纯 IP，中继时为活跃中继主机名）。
    pub remote_addr: Option<String>,
    pub p2p_upgrade_phase: P2pUpgradePhase,
    /// 已选路径及实际升级切换结果的脱敏摘要，后台探测阶段由独立字段提供。
    pub p2p_diagnostics: String,
}

/// 当前活跃承载路径的轻量只读身份（路由代次、底层 `path_id` 与路径类别）。
///
/// 设计原因：调用方（如移动端遥测保活与回包校验）需要区分同 `path_kind` 下的路径迁移，
/// 同时避免高频调用 `stats()` 加锁推进丢包/码率采样窗口。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PeerPathIdentity {
    pub epoch: u64,
    pub path_id: Option<u64>,
    pub path_kind: TransportPathKind,
}

/// 默认视频发送积压背压触发阈值（25ms）：当某屏幕全部活跃订阅发送槽位的最旧待发帧滞留均超过该阈值时，
/// 置位跨层背压令牌，供上游采集/编码线程原地覆盖最新采集槽位并抑制无谓编码。
pub const DEFAULT_VIDEO_BACKPRESSURE_LAG_THRESHOLD: Duration = Duration::from_millis(25);

#[derive(Debug, Default)]
struct VideoBackpressureInner {
    backpressured: AtomicBool,
    oldest_pending_lag_us: AtomicU64,
}

/// 跨层轻量无锁视频发送背压采样令牌（由 `nndesk-transport` 生产、`nndesk-media` 消费）。
///
/// 设计原因与约束：
/// - 仅使用标准库 `Arc` + 原子布尔/微秒水位，保持 `nndesk-transport` 与 `nndesk-media` 严格零横向依赖；
/// - 144fps/240fps 采集编码热路径仅需单条 `Acquire` 原子读即可判断是否背压，零锁竞争、零系统调用。
#[derive(Clone, Debug, Default)]
pub struct VideoSendBackpressureToken {
    inner: Arc<VideoBackpressureInner>,
}

impl VideoSendBackpressureToken {
    /// 创建初始处于非背压健康态（滞留 `0µs`）的共享背压令牌。
    pub fn new() -> Self {
        Self::default()
    }

    /// 无锁读取当前目标屏幕是否处于全部订阅槽位均积压的编码背压态。
    pub fn is_backpressured(&self) -> bool {
        self.inner.backpressured.load(Ordering::Acquire)
    }

    /// 无锁读取当前聚合后的有效待发滞留微秒水位（多订阅者时取全部活跃槽位的最小滞留水位）。
    pub fn oldest_pending_lag_us(&self) -> u64 {
        self.inner.oldest_pending_lag_us.load(Ordering::Acquire)
    }

    /// 返回当前聚合后的有效待发滞留时长快照。
    pub fn oldest_pending_lag(&self) -> Duration {
        Duration::from_micros(self.oldest_pending_lag_us())
    }

    /// 以最新有效滞留时长与给定阈值原子刷新水位及布尔背压标志（严格 `oldest_lag > threshold` 触发）。
    pub fn update_lag(&self, oldest_lag: Duration, threshold: Duration) {
        let lag_us = u64::try_from(oldest_lag.as_micros()).unwrap_or(u64::MAX);
        let active = oldest_lag > threshold;
        self.inner
            .oldest_pending_lag_us
            .store(lag_us, Ordering::Release);
        self.inner.backpressured.store(active, Ordering::Release);
    }

    /// 显式置位或解除背压布尔标志（解除时同步清零滞留微秒水位，便于测试与快速排空重置）。
    pub fn set_backpressured(&self, active: bool) {
        if !active {
            self.inner.oldest_pending_lag_us.store(0, Ordering::Release);
        }
        self.inner.backpressured.store(active, Ordering::Release);
    }

    /// 清零滞留水位并解除背压态（当最后一路活跃订阅槽位退订或断开时调用）。
    pub fn clear(&self) {
        self.inner.oldest_pending_lag_us.store(0, Ordering::Release);
        self.inner.backpressured.store(false, Ordering::Release);
    }

    /// 判断两个令牌句柄是否指向同一底层共享原子状态。
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

/// 从 Plane 2 独立 Uni-Stream 接收到的完整编码视频帧。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncomingVideoFrame {
    pub header: VideoFrameHeader,
    pub payload: Vec<u8>,
}

/// Plane 3 低优先级双向批量子流（承载文件传输、端口映射或远端终端），与画面/输入严格隔离。
#[async_trait::async_trait]
pub trait BulkStream: Send + Sync {
    /// 发送一条批量流协议帧。
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError>;

    /// 读取下一条批量流协议帧；对端正常关闭返回 `Ok(None)`。
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError>;

    /// 优雅关闭该批量子流。
    async fn close(&self) -> Result<(), AppError>;
}

/// 单条 P2P 对端四平面复用连接端口。
#[async_trait::async_trait]
pub trait PeerTransport: Send + Sync {
    /// 只信任传输层协商的用途；未扩展的旧适配器仅支持桌面。
    fn connection_purpose(&self) -> ConnectionPurpose {
        ConnectionPurpose::Desktop
    }

    /// 实时策略可以在既有中继连接上开启，必须立即约束正在准备的升级轮次。
    fn set_p2p_force_relay(&self, _enabled: bool) {}
    /// 三个组合入口共用相同分派，能力帧继续交给应用层保存，专属升级信令在此消费。
    fn route_p2p_control(&self, message: &ControlMessage) -> bool {
        match message {
            ControlMessage::SetForceRelay { enabled } => self.set_p2p_force_relay(*enabled),
            ControlMessage::PeerCapabilitiesExt { feature_bits, .. } => {
                self.configure_p2p_upgrade(*feature_bits)
            }
            ControlMessage::P2pUpgradeSignal(signal) => {
                self.handle_p2p_upgrade_signal(signal.clone());
                return true;
            }
            _ => (),
        }
        false
    }
    /// 由当前连接持有端点策略，编排层仅提供鉴权后收到的能力位。
    fn configure_p2p_upgrade(&self, _bits: u64) {}
    /// 在线路实现之外保持空操作，旧传输可以继续复用会话编排。
    fn handle_p2p_upgrade_signal(&self, _msg: nndesk_protocol::P2pUpgradeMessage) {}
    /// 返回经 TLS 1.3 公钥验证的对端节点标识。
    fn remote_endpoint_id(&self) -> EndpointIdentity;

    /// 采样当前活跃传输路径（DirectLan / DirectWan / Relay）、RTT 与丢包率。
    fn stats(&self) -> PeerConnectionStats;

    /// 无统计写入副作用地读取当前活跃承载路径身份。
    ///
    /// 默认实现仅回退 `stats().path_kind` 以兼容简化测试替身；真实传输实现必须覆盖为纯只读读取。
    fn active_path_identity(&self) -> PeerPathIdentity {
        PeerPathIdentity {
            epoch: 0,
            path_id: None,
            path_kind: self.stats().path_kind,
        }
    }

    /// 默认端口未实现升级，明确报告不可用以隐藏旧适配器的升级入口。
    fn p2p_upgrade_phase(&self) -> P2pUpgradePhase {
        P2pUpgradePhase::Unavailable
    }

    /// 仅在受理手动探测时返回真；不支持、正在探测或强制中转时返回假。
    fn trigger_p2p_upgrade(&self) -> bool {
        false
    }

    /// Plane 0：发送最高优先级可靠控制消息（鉴权、按键、光标形状、配置热切、PLI）。
    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError>;

    /// Plane 0：接收下一条可靠控制消息；连接正常关闭返回 `Ok(None)`。
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError>;

    /// Plane 1：发送超低延迟不可靠 Datagram（合并鼠标移动、Opus 音频、RTT 探测）。
    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError>;

    /// Plane 1：接收下一条 Datagram；连接关闭返回 `Ok(None)`。
    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError>;

    /// Plane 2：通过每帧独立 Uni-Stream 发送视频帧；底层拥塞队列超限时应 `reset()` 弃旧保新。
    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError>;

    /// Plane 2：接收下一帧解码输入视频包；连接关闭返回 `Ok(None)`。
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError>;

    /// Plane 3：主动打开指定业务类型的低优先级双向批量流。
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError>;

    /// Plane 3：接收对端打开的低优先级双向批量流。
    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError>;

    /// 在给定绝对截止时间内优雅关闭连接并通知对端原因。
    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError>;
}

/// 本地 P2P 传输端点端口（由 `nndesk-transport` 使用 Iroh 1.x 实现）。
#[async_trait::async_trait]
pub trait TransportEndpoint: Send + Sync {
    /// 返回本机节点公钥标识。
    fn local_endpoint_id(&self) -> EndpointIdentity;

    /// 返回本机端点当前已观测到的直连地址候选列表（`IP:Port` 字符串，含局域网与 STUN/QAD 公网地址），
    /// 供遥测模块按活跃传输路径类型匹配展示真实本机 IP；测试桩默认返回空列表。
    fn local_direct_addrs(&self) -> Vec<String> {
        Vec::new()
    }

    /// 采样本机当前网络环境快照（NAT 类型、全局 IPv6、TUN 虚拟网卡与系统代理状态），测试桩默认返回空快照。
    fn local_net_env_snapshot(&self) -> PeerNetEnvSnapshot {
        PeerNetEnvSnapshot::default()
    }

    /// 热更新中继策略（默认 N0 / 自定义中继 / 禁用公网中继）。
    async fn apply_relay_policy(&self, policy: RelayPolicy) -> Result<(), AppError>;

    /// 在绝对截止时间前发起对目标节点的 QUIC P2P 建链。
    async fn connect(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError>;

    /// 未实现独立 ALPN 的端点必须失败，禁止退回桌面拨号。
    async fn connect_with_purpose(
        &self,
        target: PeerAddress,
        purpose: ConnectionPurpose,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        match purpose {
            ConnectionPurpose::Desktop => self.connect(target, deadline).await,
            ConnectionPurpose::StandaloneApp => {
                Err(AppError::Transport("端点不支持独立应用 ALPN".into()))
            }
        }
    }

    /// 等待并接受下一个入站 P2P 连接。
    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError>;

    /// 在绝对截止时间前优雅关闭本地端点并释放所有 UDP/Relay 资源。
    async fn shutdown(&self, deadline: Instant) -> Result<(), AppError>;
}

/// 用途在 TLS 协商时固定，不能由 Hello 或会话内控制消息切换。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ConnectionPurpose {
    #[default]
    Desktop,
    StandaloneApp,
}

impl ConnectionPurpose {
    /// 在阻塞式显示操作、诊断快速路径和普通路由之前共用白名单，新增桌面消息默认拒绝。
    pub fn allows_host_control(self, message: &ControlMessage) -> bool {
        if matches!(message, ControlMessage::SessionReconnectClaim { .. }) {
            return false;
        }
        match self {
            Self::Desktop => {
                message.required_feature_bit()
                    & (nndesk_protocol::FEAT_STANDALONE_APP
                        | nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH)
                    == 0
            }
            Self::StandaloneApp => matches!(
                message,
                ControlMessage::AppLaunchOrAttach { .. }
                    | ControlMessage::AppReattach { .. }
                    | ControlMessage::AppCancelLaunch { .. }
                    | ControlMessage::AppWindowInput { .. }
                    | ControlMessage::AppWindowInputEpoch { .. }
                    | ControlMessage::AppWindowCommand { .. }
                    | ControlMessage::GetAppIcons { .. }
                    | ControlMessage::PeerCapabilitiesExt { .. }
                    | ControlMessage::UpdateProfile(_)
                    | ControlMessage::RequestIdr { .. }
                    | ControlMessage::Ping { .. }
                    | ControlMessage::Pong { .. }
                    | ControlMessage::SessionClosing { .. }
                    | ControlMessage::ClipboardUpdate(_)
                    | ControlMessage::ClipboardVirtualFilesOffer { .. }
            ),
        }
    }
}

/// 通过局域网 mDNS 自动发现的同网段 NNDesk 节点。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredLanPeer {
    pub endpoint_id: EndpointIdentity,
    pub device_name: String,
    pub os: DeviceOs,
    pub addresses: Vec<String>,
    pub discovered_at: DateTime<Utc>,
}

/// 局域网零配置发现端口（mDNS 广播与扫描）。
#[async_trait::async_trait]
pub trait LanDiscovery: Send + Sync {
    /// 启动本机 mDNS 局域网广播，公布设备名称与操作系统类型。
    async fn start_advertising(&self, device_name: &str, os: DeviceOs) -> Result<(), AppError>;

    /// 停止局域网广播。
    async fn stop_advertising(&self) -> Result<(), AppError>;

    /// 返回当前可见的局域网 NNDesk 设备快照。
    async fn discovered_peers(&self) -> Result<Vec<DiscoveredLanPeer>, AppError>;
}
