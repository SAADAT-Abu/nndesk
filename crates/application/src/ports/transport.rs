//! Transport layer port traits: Iroh 1.x four-plane multiplexed QUIC endpoint, peer connections,
//! bulk substreams and LAN mDNS discovery.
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

/// Iroh relay access policy: the default N0 relays, a self-hosted private `iroh-relay`, or LAN-only
/// with public relays disabled.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum RelayPolicy {
    #[default]
    DefaultN0,
    Custom(Vec<String>),
    Disabled,
}

/// Peer addressing information needed to start a P2P connection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerAddress {
    pub endpoint_id: EndpointIdentity,
    pub direct_addrs: Vec<String>,
    pub relay_url: Option<String>,
}

impl PeerAddress {
    /// Builds default addressing from just an `EndpointIdentity`, letting the Iroh node resolve
    /// direct or relay addresses automatically.
    pub fn from_endpoint(endpoint_id: EndpointIdentity) -> Self {
        Self {
            endpoint_id,
            direct_addrs: Vec::new(),
            relay_url: None,
        }
    }
}

/// Link statistics sampled live from the underlying QUIC connection, for ABR, the top bar signal
/// details popover and an honest HUD.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeerConnectionStats {
    pub path_kind: TransportPathKind,
    pub rtt_ms: u32,
    pub packet_loss_pct: f32,
    pub tx_bitrate_kbps: u32,
    pub rx_bitrate_kbps: u32,
    /// Peer IP of the current active path (the unmapped plain IP when direct, the active relay
    /// hostname when relayed).
    pub remote_addr: Option<String>,
    pub p2p_upgrade_phase: P2pUpgradePhase,
    /// Redacted summary of the selected path and the actual upgrade switch result; background probe
    /// stages are provided by separate fields.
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

/// Lightweight lock-free cross-layer video send backpressure sampling token (produced by
/// `nndesk-transport`, consumed by `nndesk-media`).
///
/// Design and constraints:
/// - uses only standard library `Arc` + atomic boolean/microsecond watermark, keeping
///   `nndesk-transport` and `nndesk-media` strictly free of lateral dependencies;
/// - the 144fps/240fps capture/encode hot path needs only a single `Acquire` atomic read to check
///   backpressure, with zero lock contention and zero system calls.
#[derive(Clone, Debug, Default)]
pub struct VideoSendBackpressureToken {
    inner: Arc<VideoBackpressureInner>,
}

impl VideoSendBackpressureToken {
    /// Creates a shared backpressure token starting in the healthy non-backpressured state (`0µs`
    /// lag).
    pub fn new() -> Self {
        Self::default()
    }

    /// Lock-free read of whether the target display is in the encode backpressure state with every
    /// subscription slot backlogged.
    pub fn is_backpressured(&self) -> bool {
        self.inner.backpressured.load(Ordering::Acquire)
    }

    /// Lock-free read of the current aggregated effective pending lag watermark in microseconds
    /// (with multiple subscribers, the minimum lag across all active slots).
    pub fn oldest_pending_lag_us(&self) -> u64 {
        self.inner.oldest_pending_lag_us.load(Ordering::Acquire)
    }

    /// Returns a snapshot of the current aggregated effective pending lag.
    pub fn oldest_pending_lag(&self) -> Duration {
        Duration::from_micros(self.oldest_pending_lag_us())
    }

    /// Atomically refreshes the watermark and boolean backpressure flag from the latest effective
    /// lag and the given threshold (strictly triggered by `oldest_lag > threshold`).
    pub fn update_lag(&self, oldest_lag: Duration, threshold: Duration) {
        let lag_us = u64::try_from(oldest_lag.as_micros()).unwrap_or(u64::MAX);
        let active = oldest_lag > threshold;
        self.inner
            .oldest_pending_lag_us
            .store(lag_us, Ordering::Release);
        self.inner.backpressured.store(active, Ordering::Release);
    }

    /// Explicitly sets or clears the backpressure flag (clearing also zeroes the lag watermark, for
    /// tests and fast drain resets).
    pub fn set_backpressured(&self, active: bool) {
        if !active {
            self.inner.oldest_pending_lag_us.store(0, Ordering::Release);
        }
        self.inner.backpressured.store(active, Ordering::Release);
    }

    /// Zeroes the lag watermark and clears backpressure (called when the last active subscription
    /// slot unsubscribes or disconnects).
    pub fn clear(&self) {
        self.inner.oldest_pending_lag_us.store(0, Ordering::Release);
        self.inner.backpressured.store(false, Ordering::Release);
    }

    /// Returns whether two token handles point to the same underlying shared atomic state.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

/// A complete encoded video frame received from a Plane 2 standalone uni-stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncomingVideoFrame {
    pub header: VideoFrameHeader,
    pub payload: Vec<u8>,
}

/// Plane 3 low-priority bidirectional bulk substream (carrying file transfer, port mapping or
/// remote terminal), strictly isolated from video and input.
#[async_trait::async_trait]
pub trait BulkStream: Send + Sync {
    /// Sends one bulk stream protocol frame.
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError>;

    /// Reads the next bulk stream protocol frame; returns `Ok(None)` when the peer closes normally.
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError>;

    /// Gracefully closes the bulk substream.
    async fn close(&self) -> Result<(), AppError>;
}

/// Port for a single four-plane multiplexed P2P peer connection.
#[async_trait::async_trait]
pub trait PeerTransport: Send + Sync {
    /// Only trusts the purpose negotiated by the transport layer; older adapters without the
    /// extension only support desktop.
    fn connection_purpose(&self) -> ConnectionPurpose {
        ConnectionPurpose::Desktop
    }

    /// The live policy can be enabled on an existing relay connection and must constrain the
    /// upgrade round being prepared immediately.
    fn set_p2p_force_relay(&self, _enabled: bool) {}
    /// The three combined entry points share the same dispatch; capability frames still go to the
    /// application layer to be stored, while dedicated upgrade signalling is consumed here.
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
    /// The current connection holds the endpoint policy; the orchestration layer only provides the
    /// capability bits received after authentication.
    fn configure_p2p_upgrade(&self, _bits: u64) {}
    /// A no-op outside the wire implementation, so older transports can keep reusing session
    /// orchestration.
    fn handle_p2p_upgrade_signal(&self, _msg: nndesk_protocol::P2pUpgradeMessage) {}
    /// Returns the peer node identity verified through the TLS 1.3 public key.
    fn remote_endpoint_id(&self) -> EndpointIdentity;

    /// Samples the current active transport path (DirectLan / DirectWan / Relay), RTT and packet
    /// loss.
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

    /// Returns true only when a manual probe is accepted; false when unsupported, already probing
    /// or forced through the relay.
    fn trigger_p2p_upgrade(&self) -> bool {
        false
    }

    /// Plane 0: sends a highest-priority reliable control message (authentication, keys, cursor
    /// shape, config hot switch, PLI).
    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError>;

    /// Plane 0: receives the next reliable control message; returns `Ok(None)` when the connection
    /// closes normally.
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError>;

    /// Plane 1: sends an ultra-low-latency unreliable datagram (coalesced mouse moves, Opus audio,
    /// RTT probes).
    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError>;

    /// Plane 1: receives the next datagram; returns `Ok(None)` when the connection closes.
    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError>;

    /// Plane 2: sends a video frame on its own uni-stream per frame; when the underlying congestion
    /// queue overflows it should `reset()` to drop old frames and keep new ones.
    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError>;

    /// Plane 2: receives the next video packet for decoding; returns `Ok(None)` when the connection
    /// closes.
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError>;

    /// Plane 3: opens a low-priority bidirectional bulk stream of the given business type.
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError>;

    /// Plane 3: accepts a low-priority bidirectional bulk stream opened by the peer.
    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError>;

    /// Gracefully closes the connection within the given absolute deadline, telling the peer the
    /// reason.
    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError>;
}

/// Local P2P transport endpoint port (implemented by `nndesk-transport` with Iroh 1.x).
#[async_trait::async_trait]
pub trait TransportEndpoint: Send + Sync {
    /// Returns this node's public key identity.
    fn local_endpoint_id(&self) -> EndpointIdentity;

    /// Returns the direct address candidates the local endpoint has observed so far (`IP:Port`
    /// strings, including LAN and STUN/QAD public addresses),
    /// so telemetry can show the real local IP matching the active transport path type; test stubs
    /// return an empty list by default.
    fn local_direct_addrs(&self) -> Vec<String> {
        Vec::new()
    }

    /// Samples the local network environment snapshot (NAT type, global IPv6, TUN virtual adapter
    /// and system proxy state); test stubs return an empty snapshot by default.
    fn local_net_env_snapshot(&self) -> PeerNetEnvSnapshot {
        PeerNetEnvSnapshot::default()
    }

    /// Hot-updates the relay policy (default N0 / custom relay / public relays disabled).
    async fn apply_relay_policy(&self, policy: RelayPolicy) -> Result<(), AppError>;

    /// Starts a QUIC P2P connection to the target node before the absolute deadline.
    async fn connect(
        &self,
        target: PeerAddress,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError>;

    /// Endpoints without a separate ALPN must fail and never fall back to desktop dialing.
    async fn connect_with_purpose(
        &self,
        target: PeerAddress,
        purpose: ConnectionPurpose,
        deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        match purpose {
            ConnectionPurpose::Desktop => self.connect(target, deadline).await,
            ConnectionPurpose::StandaloneApp => Err(AppError::Transport(
                "The endpoint does not support the separate app ALPN".into(),
            )),
        }
    }

    /// Waits for and accepts the next inbound P2P connection.
    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError>;

    /// Gracefully closes the local endpoint and releases all UDP/relay resources before the
    /// absolute deadline.
    async fn shutdown(&self, deadline: Instant) -> Result<(), AppError>;
}

/// The purpose is fixed during TLS negotiation and cannot be switched by Hello or in-session
/// control messages.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ConnectionPurpose {
    #[default]
    Desktop,
    StandaloneApp,
}

impl ConnectionPurpose {
    /// The allowlist is shared before blocking display operations, the diagnostics fast path and
    /// normal routing; new desktop messages are refused by default.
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

/// An NNDesk node on the same subnet discovered automatically via LAN mDNS.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredLanPeer {
    pub endpoint_id: EndpointIdentity,
    pub device_name: String,
    pub os: DeviceOs,
    pub addresses: Vec<String>,
    pub discovered_at: DateTime<Utc>,
}

/// LAN zero-config discovery port (mDNS advertising and scanning).
#[async_trait::async_trait]
pub trait LanDiscovery: Send + Sync {
    /// Starts advertising this machine over LAN mDNS, publishing the device name and OS type.
    async fn start_advertising(&self, device_name: &str, os: DeviceOs) -> Result<(), AppError>;

    /// Stops LAN advertising.
    async fn stop_advertising(&self) -> Result<(), AppError>;

    /// Returns a snapshot of the NNDesk devices currently visible on the LAN.
    async fn discovered_peers(&self) -> Result<Vec<DiscoveredLanPeer>, AppError>;
}
