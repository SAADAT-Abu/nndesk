//! 桌面被控端可选（`feature = "webrtc-host"`）纯 Rust Sans-IO `str0m` WebRTC P2P 升级桥。
//!
//! 方案 B 架构与自愈保障：
//! 1. 零安装浏览器主控端先经同源 `iroh-relay` WebSocket 完成 Ed25519 + 密码/PIN 标准 Plane 0 握手，
//!    随后在已鉴权通道内下发 `ControlMessage::WebRtcSignal { kind: Offer, .. }`；
//! 2. 桌面被控端调用 `WebRtcHostBridge::accept_offer` 绑定物理网卡 IPv4、原生公网 IPv6 与同端口 STUN `srflx`，
//!    立即回传 `Answer`；
//! 3. **1.8 秒初始憋帧（`WEBRTC_INITIAL_VIDEO_HOLD`）**：收到 `Offer` 后的前 `1.8s` 内若 P2P 仍在连通中，
//!    `should_hold_relay_video()` 返回 `true` 暂缓向中继灌入巨型首帧 IDR，一旦 `nndesk-media` 就绪即 0 中继流量直出；
//! 4. 软超时后恢复中继视频，继续 ICE 并在三条通道就绪后携带新 IDR 热升级。
//! 5. **有序可靠 `ChannelBufferedAmountLow` 端到端异步背压 + 视频 PR-SCTP 15KiB 分片自愈**：
//!    `nndesk-ctrl` / `nndesk-bulk` 通过 `send_control` / `send_bulk_frame` 提供真正 `.await` 流控背压（零静默丢块），
//!    `nndesk-media` 走 `ordered = false, maxRetransmits = 0`，丢片即按 `display_id` 锁死 P 帧直至新 IDR 自愈。
//!
//! @author kongweiguang

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::transport::{IncomingVideoFrame, PeerConnectionStats},
};
use nndesk_protocol::{
    BulkChannelKind, BulkFrame, ControlMessage, DatagramPacket, FrameFlags,
    VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, WebRtcSignalKind, encode_control_frame,
    encode_webrtc_bulk_mux,
};
use str0m::change::SdpOffer;
use tokio::sync::{mpsc, oneshot};

use crate::{
    video_display_hub::DisplayIdrNeededCallback,
    webrtc_host_ice::{bind_host_ice_sockets, new_str0m_rtc},
    webrtc_host_loop::{LoopSharedState, MediaBridgeCmd, ReliableBridgeCmd, run_webrtc_host_loop},
    webrtc_media_gate::{DisplayPframeLockTable, SharedIceStats},
};

pub use crate::{
    webrtc_host_ice::{
        WEBRTC_SCTP_MAX_BUFFERED_BYTES, add_standard_offer_channels, media_pr_sctp_channel_config,
        ordered_reliable_channel_config,
    },
    webrtc_media_gate::{VideoChunkFeedOutcome, WebRtcVideoRxGate},
    webrtc_reliable_queue::{
        WEBRTC_RELIABLE_HIGH_WATER_BYTES, WEBRTC_RELIABLE_LOW_WATER_BYTES,
        WEBRTC_RELIABLE_QUEUE_MAX_BYTES,
    },
};

/// 收到浏览器 WebRTC `Offer` 后的初始视频憋帧窗口（1.8 秒）。
pub const WEBRTC_INITIAL_VIDEO_HOLD: Duration = Duration::from_millis(1_800);
/// 软回退只恢复中继视频，后台协商仍受独立硬截止时间约束。
pub const WEBRTC_SOFT_FALLBACK_TIMEOUT: Duration = Duration::from_millis(2_500);
/// `nndesk-media` 部分可靠通道开始主动丢弃增量 P 帧的 SCTP 缓冲水位（1 MiB，允许 2K/4K 完整 IDR 通过）。
pub const WEBRTC_MEDIA_BACKPRESSURE_BYTES: usize = 1024 * 1024;
/// 后台 ICE 协商硬清理上限（15 秒）。
pub const WEBRTC_HARD_NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(15);
const RELIABLE_COMMAND_CHANNEL_CAPACITY: usize = 512;

/// `WebRtcHostBridge` 启动参数。
#[derive(Clone, Debug)]
pub struct WebRtcHostBridgeConfig {
    /// 是否在主物理 IPv4 候选套接字上执行快速同端口 STUN `srflx` 探测（离线环回单测可设为 `false`）。
    pub enable_stun: bool,
    pub initial_hold_duration: Duration,
    pub soft_fallback_timeout: Duration,
    pub hard_negotiation_timeout: Duration,
    pub command_queue_capacity: usize,
}

impl Default for WebRtcHostBridgeConfig {
    fn default() -> Self {
        Self {
            enable_stun: true,
            initial_hold_duration: WEBRTC_INITIAL_VIDEO_HOLD,
            soft_fallback_timeout: WEBRTC_SOFT_FALLBACK_TIMEOUT,
            hard_negotiation_timeout: WEBRTC_HARD_NEGOTIATION_TIMEOUT,
            command_queue_capacity: 128,
        }
    }
}

/// 从 WebRTC DataChannels 解码上送给被控端业务层的入站强类型事件。
#[derive(Debug)]
pub enum WebRtcInboundEvent {
    /// `nndesk-ctrl` 收到一条已知 Plane 0 控制消息（`Ping`/`Pong` 已在底层自动快路处理）。
    Control(ControlMessage),
    /// `nndesk-media` 收到一条 Plane 1 音频或输入 Datagram。
    Datagram(DatagramPacket),
    /// `nndesk-media` 重组并校验通过的一帧完整视频包。
    Video(IncomingVideoFrame),
    /// `nndesk-bulk` 收到一条带子流 ID 的 Plane 3 批量帧（文件传输/目录/终端/端口转发）。
    Bulk {
        kind: BulkChannelKind,
        stream_id: u32,
        frame: BulkFrame,
    },
    /// P2P 达到 2.5s 软超时或运行期 ICE 断开，通知上层无缝切回 `iroh-relay` QUIC 四平面。
    FallbackToRelay { reason: String },
}

/// 桌面被控端持有的 WebRTC P2P 数据面桥接句柄（轻量 `Clone`，线程安全）。
#[derive(Clone)]
pub struct WebRtcHostBridge {
    reliable_cmd_tx: mpsc::Sender<ReliableBridgeCmd>,
    teardown: tokio::sync::watch::Sender<Option<String>>,
    media_cmd_tx: mpsc::Sender<MediaBridgeCmd>,
    started_at: Instant,
    initial_hold_duration: Duration,
    srflx_candidate: Option<SocketAddr>,
    hard_terminated: Arc<AtomicBool>,
    ctrl_ready: Arc<AtomicBool>,
    media_ready: Arc<AtomicBool>,
    bulk_ready: Arc<AtomicBool>,
    soft_delayed: Arc<AtomicBool>,
    rtt_ms: Arc<AtomicU32>,
    audio_datagram_drops: Arc<AtomicU64>,
    next_even_bulk_stream_id: Arc<AtomicU32>,
    pframe_locks: Arc<StdMutex<DisplayPframeLockTable>>,
    ice_stats: Arc<StdMutex<SharedIceStats>>,
    on_idr_needed: DisplayIdrNeededCallback,
}

impl WebRtcHostBridge {
    /// 接受浏览器主控端通过已鉴权 Plane 0 发来的 SDP `Offer`：
    /// 绑定物理网卡 IPv4 + 公网 IPv6 + 同端口 STUN `srflx`，立即向 `signal_out_tx` 投递 `WebRtcSignalKind::Answer`
    /// 并拉起后台 `str0m` Sans-IO 事件循环。
    pub async fn accept_offer(
        offer_sdp: &str,
        signal_out_tx: mpsc::Sender<ControlMessage>,
        inbound_tx: mpsc::Sender<WebRtcInboundEvent>,
        on_display_idr_needed: DisplayIdrNeededCallback,
        config: WebRtcHostBridgeConfig,
    ) -> Result<(Self, String), AppError> {
        let offer = SdpOffer::from_sdp_string(offer_sdp).map_err(|err| {
            AppError::Transport(format!("解析浏览器 WebRTC SDP Offer 失败：{err}"))
        })?;

        let started_at = Instant::now();
        let mut rtc = new_str0m_rtc(started_at);
        let (sockets, srflx_candidate) =
            bind_host_ice_sockets(&mut rtc, config.enable_stun).await?;
        let answer = rtc.sdp_api().accept_offer(offer).map_err(|err| {
            AppError::Transport(format!("str0m 生成 WebRTC SDP Answer 失败：{err}"))
        })?;
        let answer_sdp = answer.to_sdp_string();

        let _ = signal_out_tx
            .send(ControlMessage::WebRtcSignal {
                kind: WebRtcSignalKind::Answer,
                payload: answer_sdp.clone(),
                mid: None,
                mline_index: None,
            })
            .await;

        let (reliable_cmd_tx, reliable_cmd_rx) = mpsc::channel(RELIABLE_COMMAND_CHANNEL_CAPACITY);
        let (teardown, teardown_rx) = tokio::sync::watch::channel(None);
        let (media_cmd_tx, media_cmd_rx) = mpsc::channel(config.command_queue_capacity.max(32));
        let hard_terminated = Arc::new(AtomicBool::new(false));
        let ctrl_ready = Arc::new(AtomicBool::new(false));
        let media_ready = Arc::new(AtomicBool::new(false));
        let bulk_ready = Arc::new(AtomicBool::new(false));
        let soft_delayed = Arc::new(AtomicBool::new(false));
        let rtt_ms = Arc::new(AtomicU32::new(0));
        let audio_datagram_drops = Arc::new(AtomicU64::new(0));
        let pframe_locks = Arc::new(StdMutex::new(DisplayPframeLockTable::default()));
        let ice_stats = Arc::new(StdMutex::new(SharedIceStats::default()));

        let loop_shared = LoopSharedState {
            teardown: teardown_rx,
            hard_terminated: Arc::clone(&hard_terminated),
            ctrl_ready: Arc::clone(&ctrl_ready),
            media_ready: Arc::clone(&media_ready),
            bulk_ready: Arc::clone(&bulk_ready),
            soft_delayed: Arc::clone(&soft_delayed),
            rtt_ms: Arc::clone(&rtt_ms),
            audio_datagram_drops: Arc::clone(&audio_datagram_drops),
            pframe_locks: Arc::clone(&pframe_locks),
            ice_stats: Arc::clone(&ice_stats),
            on_idr_needed: Arc::clone(&on_display_idr_needed),
            soft_fallback_timeout: config.soft_fallback_timeout,
            hard_timeout: config.hard_negotiation_timeout,
        };
        tokio::spawn(run_webrtc_host_loop(
            rtc,
            sockets,
            (reliable_cmd_rx, media_cmd_rx),
            signal_out_tx,
            inbound_tx,
            loop_shared,
        ));

        Ok((
            Self {
                teardown,
                reliable_cmd_tx,
                media_cmd_tx,
                started_at,
                initial_hold_duration: config.initial_hold_duration,
                srflx_candidate,
                hard_terminated,
                ctrl_ready,
                media_ready,
                bulk_ready,
                soft_delayed,
                rtt_ms,
                audio_datagram_drops,
                next_even_bulk_stream_id: Arc::new(AtomicU32::new(2)),
                pframe_locks,
                ice_stats,
                on_idr_needed: on_display_idr_needed,
            },
            answer_sdp,
        ))
    }

    /// 硬回退以独立的持久通知唤醒事件循环，可靠业务队列过载也能撤销会话。
    pub fn handle_signal(&self, kind: WebRtcSignalKind, payload: &str) {
        match kind {
            WebRtcSignalKind::IceCandidate => {
                let _ = self
                    .reliable_cmd_tx
                    .try_send(ReliableBridgeCmd::RemoteIceCandidate(payload.to_owned()));
            }
            WebRtcSignalKind::FallbackRelay if payload == "soft_timeout" => {
                let _ = self
                    .reliable_cmd_tx
                    .try_send(ReliableBridgeCmd::SoftFallback);
            }
            WebRtcSignalKind::FallbackRelay => {
                self.teardown.send_replace(Some(payload.to_owned()));
            }
            _ => {}
        }
    }

    /// 判断当前时刻被控端是否应处于 `1.8s` 初始憋帧窗口（暂缓向 `iroh-relay` 写入首帧视频，等待 P2P 就绪）。
    pub fn should_hold_relay_video_at(&self, now: Instant) -> bool {
        self.is_alive()
            && !self.is_media_ready()
            && !self.is_soft_fallback_active()
            && now.saturating_duration_since(self.started_at) < self.initial_hold_duration
    }

    /// 以当前单调时钟判定是否处于 `1.8s` 初始憋帧期。
    pub fn should_hold_relay_video(&self) -> bool {
        self.should_hold_relay_video_at(Instant::now())
    }

    /// 软超时仅在所有通道就绪前有效，终止状态由独立标志承载。
    pub fn is_soft_fallback_active(&self) -> bool {
        self.soft_delayed.load(Ordering::Acquire)
    }

    /// 返回底层 `str0m` 会话循环是否仍在运行。
    pub fn is_alive(&self) -> bool {
        !self.hard_terminated.load(Ordering::Acquire)
    }

    /// 返回 `nndesk-ctrl` DataChannel 是否已就绪可收发控制帧。
    pub fn is_control_ready(&self) -> bool {
        self.is_alive()
            && self.ctrl_ready.load(Ordering::Acquire)
            && !self.is_soft_fallback_active()
    }

    /// 返回 `nndesk-media`（PR-SCTP `ordered=false, maxRetransmits=0`）是否已就绪可直发音视频。
    pub fn is_media_ready(&self) -> bool {
        self.is_alive()
            && self.media_ready.load(Ordering::Acquire)
            && !self.is_soft_fallback_active()
    }

    /// 返回 `nndesk-bulk` DataChannel 是否已就绪可承载 64KiB 流式文件与终端批量帧。
    pub fn is_bulk_ready(&self) -> bool {
        self.is_alive()
            && self.bulk_ready.load(Ordering::Acquire)
            && !self.is_soft_fallback_active()
    }

    /// 只有浏览器契约要求的三条通道均可用，双方才能同时结束升级。
    pub fn is_p2p_upgraded(&self) -> bool {
        self.is_control_ready() && self.is_media_ready() && self.is_bulk_ready()
    }

    /// 返回启动阶段同端口原位探测到的 STUN `srflx` 公网候选（若启用且探测命中）。
    pub fn gathered_srflx_candidate(&self) -> Option<SocketAddr> {
        self.srflx_candidate
    }

    /// 返回指定屏幕当前是否因分片丢弃/队列背压处于“锁死 P 帧等待 IDR”状态。
    pub fn is_display_pframe_locked(&self, display_id: u16) -> bool {
        self.pframe_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_locked(display_id)
    }

    /// 返回最近采样到的真实 ICE / DataChannel `Ping`/`Pong` 往返延迟（毫秒）。
    pub fn rtt_ms(&self) -> u32 {
        self.rtt_ms.load(Ordering::Relaxed)
    }

    /// 返回当前 WebRTC P2P 链路实时更新的完整连接统计与平滑抖动 `(PeerConnectionStats, jitter_ms)`。
    pub fn stats_with_jitter(&self) -> Option<(PeerConnectionStats, f32)> {
        if !self.is_control_ready() && !self.is_media_ready() {
            return None;
        }
        let mut guard = self
            .ice_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.refresh_bitrates(Instant::now());
        Some((guard.stats.clone(), guard.jitter_ms))
    }

    /// 分配被控端发起的 `nndesk-bulk` 偶数子流 ID（`2, 4, 6...`，与浏览器端奇数子流 ID 严格无碰撞）。
    pub fn allocate_host_bulk_stream_id(&self) -> u32 {
        self.next_even_bulk_stream_id
            .fetch_add(2, Ordering::Relaxed)
    }

    /// 经 `nndesk-ctrl` 异步发送控制消息并等待 `ChannelBufferedAmountLow` 端到端背压放行（零丢块）；
    /// 通道尚未就绪或已回退时返回 `Ok(false)` 供调用方无缝回退 QUIC Plane 0。
    pub async fn send_control(&self, message: &ControlMessage) -> Result<bool, AppError> {
        if !self.is_control_ready() {
            return Ok(false);
        }
        let framed = encode_control_frame(message)?;
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .reliable_cmd_tx
            .send(ReliableBridgeCmd::SendControl {
                framed,
                ack: Some(ack_tx),
            })
            .await
            .is_err()
        {
            return Ok(false);
        }
        match ack_rx.await {
            Ok(Ok(())) => Ok(true),
            Ok(Err(err)) => Err(err),
            Err(_) => Ok(false),
        }
    }

    /// 非阻塞入队 `nndesk-ctrl` 控制消息（内部进入无损 `ReliableChannelTxQueue` 分片续写，绝不半截丢片）。
    pub fn try_send_control(&self, message: &ControlMessage) -> Result<bool, AppError> {
        if !self.is_control_ready() {
            return Ok(false);
        }
        let framed = encode_control_frame(message)?;
        Ok(self
            .reliable_cmd_tx
            .try_send(ReliableBridgeCmd::SendControl { framed, ack: None })
            .is_ok())
    }

    /// 经 `nndesk-bulk` 异步发送多路复用批量帧并等待 `ChannelBufferedAmountLow` 端到端背压放行：
    /// 即使连续发送数十 MiB/GiB 大文件也严格保序无损且内存恒定有界；通道未就绪时返回 `Ok(false)`。
    pub async fn send_bulk_frame(
        &self,
        kind: BulkChannelKind,
        stream_id: u32,
        frame: &BulkFrame,
    ) -> Result<bool, AppError> {
        if !self.is_bulk_ready() {
            return Ok(false);
        }
        let mux_bytes = encode_webrtc_bulk_mux(kind, stream_id, frame)?;
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .reliable_cmd_tx
            .send(ReliableBridgeCmd::SendBulk {
                mux_bytes,
                ack: Some(ack_tx),
            })
            .await
            .is_err()
        {
            return Ok(false);
        }
        match ack_rx.await {
            Ok(Ok(())) => Ok(true),
            Ok(Err(err)) => Err(err),
            Err(_) => Ok(false),
        }
    }

    /// 非阻塞入队 `nndesk-bulk` 批量帧（保留同步调用兼容，内部进入无损 `ReliableChannelTxQueue` 分片续写）。
    pub fn try_send_bulk_frame(
        &self,
        kind: BulkChannelKind,
        stream_id: u32,
        frame: &BulkFrame,
    ) -> Result<bool, AppError> {
        if !self.is_bulk_ready() {
            return Ok(false);
        }
        let mux_bytes = encode_webrtc_bulk_mux(kind, stream_id, frame)?;
        Ok(self
            .reliable_cmd_tx
            .try_send(ReliableBridgeCmd::SendBulk {
                mux_bytes,
                ack: None,
            })
            .is_ok())
    }

    /// 尝试经 `nndesk-media` 发送音频或输入 Datagram，并等待 SCTP writer 的逐包结果。
    /// 队列满/未就绪立即返回 `Ok(false)`；已入队但 writer 背压或写失败也返回 `false`，
    /// 调用方因此可诚实回退 QUIC，而不是把“进入 mpsc”误报为“已进入 SCTP”。
    pub async fn try_send_datagram(&self, packet: &DatagramPacket) -> Result<bool, AppError> {
        if !self.is_media_ready() {
            return Ok(false);
        }
        let encoded = packet.to_bytes()?;
        let is_audio = matches!(
            packet,
            DatagramPacket::OpusAudio { .. } | DatagramPacket::MicAudio { .. }
        );
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .media_cmd_tx
            .try_send(MediaBridgeCmd::SendAudioDatagram {
                raw: encoded,
                is_audio,
                ack: Some(ack_tx),
            })
            .is_err()
        {
            if is_audio {
                self.audio_datagram_drops.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(false);
        }
        match ack_rx.await {
            Ok(accepted) => Ok(accepted),
            Err(_) => {
                // event loop 在尚未处理该命令时退出；writer 已处理时会通过 ack 返回明确结果。
                if is_audio {
                    self.audio_datagram_drops.fetch_add(1, Ordering::Relaxed);
                }
                Ok(false)
            }
        }
    }

    /// 返回因 `nndesk-media` 命令队列满载/关闭而被拒绝的音频 Datagram 累计次数。
    pub fn audio_datagram_drops(&self) -> u64 {
        self.audio_datagram_drops.load(Ordering::Relaxed)
    }

    /// 尝试通过 `nndesk-media`（`ordered=false, maxRetransmits=0`）发送视频帧：
    /// 锁死态屏幕增量 P 帧在入口零拷贝丢弃并按节流催促新 IDR，完整写出新 IDR 后自动解锁。
    pub fn try_send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<bool, AppError> {
        if !self.is_media_ready() {
            let mut locks = self.pframe_locks.lock().unwrap_or_else(|p| p.into_inner());
            if !self.is_media_ready() {
                locks.record_relay_display(header.display_id);
                return Ok(false);
            }
        }
        header.validate()?;
        let display_id = header.display_id;
        let is_keyframe = (header.flags & FrameFlags::KEY_FRAME) != 0;
        let now = Instant::now();

        if !is_keyframe {
            let mut guard = self
                .pframe_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.is_locked(display_id) {
                let remind = guard.should_remind_locked_idr(display_id, now);
                drop(guard);
                if remind {
                    (self.on_idr_needed)(display_id);
                }
                return Ok(true);
            }
        }

        let header_bytes = header.to_bytes()?;
        let mut wire = Vec::with_capacity(VIDEO_FRAME_HEADER_SIZE + payload.len());
        wire.extend_from_slice(&header_bytes);
        wire.extend_from_slice(payload);

        if self
            .media_cmd_tx
            .try_send(MediaBridgeCmd::SendVideo {
                display_id,
                is_keyframe,
                wire,
            })
            .is_err()
        {
            let fire = self
                .pframe_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .lock_and_should_request_idr(display_id, now);
            if fire {
                (self.on_idr_needed)(display_id);
            }
        }
        Ok(true)
    }

    /// 主动关闭 WebRTC P2P 桥并释放全部本地 ICE UDP 套接字与挂起背压任务。
    pub fn shutdown(&self) {
        self.hard_terminated.store(true, Ordering::Release);
        self.ctrl_ready.store(false, Ordering::Release);
        self.media_ready.store(false, Ordering::Release);
        self.bulk_ready.store(false, Ordering::Release);
        let _ = self.reliable_cmd_tx.try_send(ReliableBridgeCmd::Shutdown);
    }
}
