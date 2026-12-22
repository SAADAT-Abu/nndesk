//! Optional (`feature = "webrtc-host"`) pure Rust Sans-IO `str0m` WebRTC P2P upgrade bridge for the
//! desktop host.
//!
//! Option B architecture and self-healing guarantees:
//! 1. the zero-install browser viewer first completes the standard Ed25519 + password/PIN Plane 0
//!    handshake over the same-origin `iroh-relay` WebSocket,
//!    then sends `ControlMessage::WebRtcSignal { kind: Offer, .. }` within the authenticated
//!    channel;
//! 2. the desktop host calls `WebRtcHostBridge::accept_offer` to bind physical NIC IPv4, native
//!    public IPv6 and a same-port STUN `srflx`,
//!    replying with the `Answer` immediately;
//! 3. **1.8-second initial frame hold (`WEBRTC_INITIAL_VIDEO_HOLD`)**: within the first `1.8s`
//!    after receiving the `Offer`, if P2P is still connecting,
//!    `should_hold_relay_video()` returns `true` to hold off pushing the huge first IDR into the
//!    relay, and once `nndesk-media` is ready it goes out directly with zero relay traffic;
//! 4. after the soft timeout relay video resumes, ICE continues, and once all three channels are
//!    ready it hot-upgrades with a new IDR.
//! 5. **Ordered reliable `ChannelBufferedAmountLow` end-to-end async backpressure + video PR-SCTP
//!    15KiB fragment self-healing**:
//!    `nndesk-ctrl` / `nndesk-bulk` provide real `.await` flow control backpressure through
//!    `send_control` / `send_bulk_frame` (no silent chunk drops),
//!    while `nndesk-media` uses `ordered = false, maxRetransmits = 0`, locking P-frames per
//!    `display_id` on fragment loss until a new IDR heals it.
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

/// Initial video hold window after receiving the browser's WebRTC `Offer` (1.8 seconds).
pub const WEBRTC_INITIAL_VIDEO_HOLD: Duration = Duration::from_millis(1_800);
/// The soft fallback only resumes relay video; background negotiation is still bound by a separate
/// hard deadline.
pub const WEBRTC_SOFT_FALLBACK_TIMEOUT: Duration = Duration::from_millis(2_500);
/// SCTP buffer watermark (1 MiB) at which the `nndesk-media` partially reliable channel starts
/// actively dropping delta P-frames (allowing complete 2K/4K IDRs through).
pub const WEBRTC_MEDIA_BACKPRESSURE_BYTES: usize = 1024 * 1024;
/// Hard cleanup cap of background ICE negotiation (15 seconds).
pub const WEBRTC_HARD_NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(15);
const RELIABLE_COMMAND_CHANNEL_CAPACITY: usize = 512;

/// `WebRtcHostBridge` startup parameters.
#[derive(Clone, Debug)]
pub struct WebRtcHostBridgeConfig {
    /// Whether to run a fast same-port STUN `srflx` probe on the primary physical IPv4 candidate
    /// socket (may be set to `false` for offline loopback unit tests).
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

/// Strongly typed inbound events decoded from WebRTC DataChannels and delivered to the host
/// business layer.
#[derive(Debug)]
pub enum WebRtcInboundEvent {
    /// `nndesk-ctrl` received a known Plane 0 control message (`Ping`/`Pong` are already handled on
    /// the low-level fast path).
    Control(ControlMessage),
    /// `nndesk-media` received a Plane 1 audio or input datagram.
    Datagram(DatagramPacket),
    /// A complete video packet reassembled and validated by `nndesk-media`.
    Video(IncomingVideoFrame),
    /// `nndesk-bulk` received a Plane 3 bulk frame with a substream ID (file
    /// transfer/directory/terminal/port forwarding).
    Bulk {
        kind: BulkChannelKind,
        stream_id: u32,
        frame: BulkFrame,
    },
    /// P2P hit the 2.5s soft timeout or ICE disconnected at runtime, telling upper layers to switch
    /// back seamlessly to the `iroh-relay` QUIC four planes.
    FallbackToRelay { reason: String },
}

/// WebRTC P2P data plane bridge handle held by the desktop host (lightweight `Clone`, thread-safe).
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
    /// Accepts the SDP `Offer` the browser viewer sent over the authenticated Plane 0:
    /// binds physical NIC IPv4 + public IPv6 + a same-port STUN `srflx`, posts
    /// `WebRtcSignalKind::Answer` to `signal_out_tx` immediately
    /// and starts the background `str0m` Sans-IO event loop.
    pub async fn accept_offer(
        offer_sdp: &str,
        signal_out_tx: mpsc::Sender<ControlMessage>,
        inbound_tx: mpsc::Sender<WebRtcInboundEvent>,
        on_display_idr_needed: DisplayIdrNeededCallback,
        config: WebRtcHostBridgeConfig,
    ) -> Result<(Self, String), AppError> {
        let offer = SdpOffer::from_sdp_string(offer_sdp).map_err(|err| {
            AppError::Transport(format!(
                "Failed to parse the browser WebRTC SDP Offer: {err}"
            ))
        })?;

        let started_at = Instant::now();
        let mut rtc = new_str0m_rtc(started_at);
        let (sockets, srflx_candidate) =
            bind_host_ice_sockets(&mut rtc, config.enable_stun).await?;
        let answer = rtc.sdp_api().accept_offer(offer).map_err(|err| {
            AppError::Transport(format!(
                "str0m failed to generate the WebRTC SDP Answer: {err}"
            ))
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

    /// The hard fallback wakes the event loop with a separate persistent notification, so the
    /// session can be revoked even when the reliable business queue is overloaded.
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

    /// Returns whether the host should currently be in the `1.8s` initial hold window (holding off
    /// writing the first video frame to `iroh-relay` while waiting for P2P).
    pub fn should_hold_relay_video_at(&self, now: Instant) -> bool {
        self.is_alive()
            && !self.is_media_ready()
            && !self.is_soft_fallback_active()
            && now.saturating_duration_since(self.started_at) < self.initial_hold_duration
    }

    /// Decides by the current monotonic clock whether the `1.8s` initial hold period is active.
    pub fn should_hold_relay_video(&self) -> bool {
        self.should_hold_relay_video_at(Instant::now())
    }

    /// The soft timeout only applies before every channel is ready; the terminal state is carried
    /// by a separate flag.
    pub fn is_soft_fallback_active(&self) -> bool {
        self.soft_delayed.load(Ordering::Acquire)
    }

    /// Returns whether the underlying `str0m` session loop is still running.
    pub fn is_alive(&self) -> bool {
        !self.hard_terminated.load(Ordering::Acquire)
    }

    /// Returns whether the `nndesk-ctrl` DataChannel is ready to send and receive control frames.
    pub fn is_control_ready(&self) -> bool {
        self.is_alive()
            && self.ctrl_ready.load(Ordering::Acquire)
            && !self.is_soft_fallback_active()
    }

    /// Returns whether `nndesk-media` (PR-SCTP `ordered=false, maxRetransmits=0`) is ready to send
    /// audio and video directly.
    pub fn is_media_ready(&self) -> bool {
        self.is_alive()
            && self.media_ready.load(Ordering::Acquire)
            && !self.is_soft_fallback_active()
    }

    /// Returns whether the `nndesk-bulk` DataChannel is ready to carry 64KiB streaming files and
    /// terminal bulk frames.
    pub fn is_bulk_ready(&self) -> bool {
        self.is_alive()
            && self.bulk_ready.load(Ordering::Acquire)
            && !self.is_soft_fallback_active()
    }

    /// Only when all three channels the browser contract requires are available can both sides
    /// finish the upgrade together.
    pub fn is_p2p_upgraded(&self) -> bool {
        self.is_control_ready() && self.is_media_ready() && self.is_bulk_ready()
    }

    /// Returns the STUN `srflx` public candidate probed in place on the same port at startup (if
    /// enabled and the probe hit).
    pub fn gathered_srflx_candidate(&self) -> Option<SocketAddr> {
        self.srflx_candidate
    }

    /// Returns whether a given display is currently in the "P-frames locked waiting for IDR" state
    /// due to fragment drops/queue backpressure.
    pub fn is_display_pframe_locked(&self, display_id: u16) -> bool {
        self.pframe_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_locked(display_id)
    }

    /// Returns the latest sampled real ICE / DataChannel `Ping`/`Pong` round-trip latency
    /// (milliseconds).
    pub fn rtt_ms(&self) -> u32 {
        self.rtt_ms.load(Ordering::Relaxed)
    }

    /// Returns the live full connection statistics and smoothed jitter of the current WebRTC P2P
    /// link `(PeerConnectionStats, jitter_ms)`.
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

    /// Allocates an even `nndesk-bulk` substream ID initiated by the host (`2, 4, 6...`, never
    /// colliding with the browser's odd substream IDs).
    pub fn allocate_host_bulk_stream_id(&self) -> u32 {
        self.next_even_bulk_stream_id
            .fetch_add(2, Ordering::Relaxed)
    }

    /// Sends a control message asynchronously over `nndesk-ctrl` and waits for the
    /// `ChannelBufferedAmountLow` end-to-end backpressure release (zero chunk drops);
    /// returns `Ok(false)` when the channel is not ready yet or has fallen back, so the caller can
    /// fall back seamlessly to QUIC Plane 0.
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

    /// Non-blockingly enqueues an `nndesk-ctrl` control message (internally entering the lossless
    /// `ReliableChannelTxQueue` for fragmented continued writes, never dropping half fragments).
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

    /// Sends a multiplexed bulk frame asynchronously over `nndesk-bulk` and waits for the
    /// `ChannelBufferedAmountLow` end-to-end backpressure release:
    /// even sending tens of MiB/GiB of large files back to back stays strictly ordered and lossless
    /// with constant bounded memory; returns `Ok(false)` when the channel is not ready.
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

    /// Non-blockingly enqueues an `nndesk-bulk` bulk frame (keeping synchronous call compatibility,
    /// internally entering the lossless `ReliableChannelTxQueue` for fragmented continued writes).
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

    /// Attempts to send an audio or input datagram over `nndesk-media`, waiting for the SCTP
    /// writer's per-packet result.
    /// Returns `Ok(false)` immediately when the queue is full/not ready; it also returns `false`
    /// when enqueued but the writer hits backpressure or fails to write,
    /// so the caller can honestly fall back to QUIC instead of misreporting "entered mpsc" as
    /// "entered SCTP".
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
                // The event loop exited before handling the command; once the writer has handled
                // it, an explicit result comes back through the ack.
                if is_audio {
                    self.audio_datagram_drops.fetch_add(1, Ordering::Relaxed);
                }
                Ok(false)
            }
        }
    }

    /// Returns the cumulative number of audio datagrams refused because the `nndesk-media` command
    /// queue was full/closed.
    pub fn audio_datagram_drops(&self) -> u64 {
        self.audio_datagram_drops.load(Ordering::Relaxed)
    }

    /// Attempts to send a video frame over `nndesk-media` (`ordered=false, maxRetransmits=0`):
    /// delta P-frames of a locked display are dropped zero-copy at the entry with a throttled nag
    /// for a new IDR, unlocking automatically once a new IDR is fully written.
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

    /// Actively closes the WebRTC P2P bridge and releases every local ICE UDP socket and pending
    /// backpressure task.
    pub fn shutdown(&self) {
        self.hard_terminated.store(true, Ordering::Release);
        self.ctrl_ready.store(false, Ordering::Release);
        self.media_ready.store(false, Ordering::Release);
        self.bulk_ready.store(false, Ordering::Release);
        let _ = self.reliable_cmd_tx.try_send(ReliableBridgeCmd::Shutdown);
    }
}
