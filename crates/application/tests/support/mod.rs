//! 应用层集成测试共享内存模拟传输与端点对，用于零网络依赖验证四平面编排与有界关闭。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use nndesk_application::{
    AppError, BulkChannelKind, BulkFrame, ControlMessage,
    ports::transport::{
        BulkStream, IncomingVideoFrame, PeerAddress, PeerConnectionStats, PeerTransport,
        RelayPolicy, TransportEndpoint,
    },
};
use nndesk_domain::{EndpointIdentity, TransportPathKind};
use nndesk_protocol::{DatagramPacket, VideoFrameHeader};
use tokio::sync::{Mutex, mpsc};

/// 内存成对模拟 `BulkStream`，用于文件传输与端口映射双向端到端测试。
pub struct MemoryBulkStream {
    tx: mpsc::UnboundedSender<BulkFrame>,
    rx: Mutex<mpsc::UnboundedReceiver<BulkFrame>>,
    closed: AtomicBool,
}

impl MemoryBulkStream {
    /// 创建一对互相连通的内存批量流句柄。
    pub fn pair() -> (Self, Self) {
        let (a_tx, b_rx) = mpsc::unbounded_channel();
        let (b_tx, a_rx) = mpsc::unbounded_channel();
        (
            Self {
                tx: a_tx,
                rx: Mutex::new(a_rx),
                closed: AtomicBool::new(false),
            },
            Self {
                tx: b_tx,
                rx: Mutex::new(b_rx),
                closed: AtomicBool::new(false),
            },
        )
    }
}

#[async_trait::async_trait]
impl BulkStream for MemoryBulkStream {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(AppError::Transport("bulk stream already closed".to_owned()));
        }
        self.tx
            .send(frame.clone())
            .map_err(|_| AppError::Transport("bulk peer dropped".to_owned()))
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        let mut guard = self.rx.lock().await;
        Ok(guard.recv().await)
    }

    async fn close(&self) -> Result<(), AppError> {
        self.closed.store(true, Ordering::Relaxed);
        Ok(())
    }
}

/// 内存成对模拟 `PeerTransport`，完整覆盖控制流、Datagram、视频帧与批量流四平面。
pub struct MemoryPeerTransport {
    pub purpose: nndesk_application::ports::transport::ConnectionPurpose,
    pub configured_bits: Arc<std::sync::atomic::AtomicU64>,
    pub sent_control_messages: Arc<std::sync::Mutex<Vec<ControlMessage>>>,
    remote_id: EndpointIdentity,
    ctrl_tx: mpsc::UnboundedSender<ControlMessage>,
    ctrl_rx: Mutex<mpsc::UnboundedReceiver<ControlMessage>>,
    dgram_tx: mpsc::UnboundedSender<DatagramPacket>,
    dgram_rx: Mutex<mpsc::UnboundedReceiver<DatagramPacket>>,
    video_tx: mpsc::UnboundedSender<IncomingVideoFrame>,
    video_rx: Mutex<mpsc::UnboundedReceiver<IncomingVideoFrame>>,
    bulk_tx: mpsc::UnboundedSender<(BulkChannelKind, Box<dyn BulkStream>)>,
    bulk_rx: Mutex<mpsc::UnboundedReceiver<(BulkChannelKind, Box<dyn BulkStream>)>>,
    closed: AtomicBool,
}

impl MemoryPeerTransport {
    /// 构造一对分别扮演 Viewer 与 Host 的内存四平面连接。
    pub fn pair(viewer_id: EndpointIdentity, host_id: EndpointIdentity) -> (Self, Self) {
        let (c_a_tx, c_b_rx) = mpsc::unbounded_channel();
        let (c_b_tx, c_a_rx) = mpsc::unbounded_channel();
        let (d_a_tx, d_b_rx) = mpsc::unbounded_channel();
        let (d_b_tx, d_a_rx) = mpsc::unbounded_channel();
        let (v_a_tx, v_b_rx) = mpsc::unbounded_channel();
        let (v_b_tx, v_a_rx) = mpsc::unbounded_channel();
        let (b_a_tx, b_b_rx) = mpsc::unbounded_channel();
        let (b_b_tx, b_a_rx) = mpsc::unbounded_channel();

        let viewer = Self {
            purpose: Default::default(),
            configured_bits: Default::default(),
            sent_control_messages: Default::default(),
            remote_id: host_id,
            ctrl_tx: c_a_tx,
            ctrl_rx: Mutex::new(c_a_rx),
            dgram_tx: d_a_tx,
            dgram_rx: Mutex::new(d_a_rx),
            video_tx: v_a_tx,
            video_rx: Mutex::new(v_a_rx),
            bulk_tx: b_a_tx,
            bulk_rx: Mutex::new(b_a_rx),
            closed: AtomicBool::new(false),
        };
        let host = Self {
            purpose: Default::default(),
            configured_bits: Default::default(),
            sent_control_messages: Default::default(),
            remote_id: viewer_id,
            ctrl_tx: c_b_tx,
            ctrl_rx: Mutex::new(c_b_rx),
            dgram_tx: d_b_tx,
            dgram_rx: Mutex::new(d_b_rx),
            video_tx: v_b_tx,
            video_rx: Mutex::new(v_b_rx),
            bulk_tx: b_b_tx,
            bulk_rx: Mutex::new(b_b_rx),
            closed: AtomicBool::new(false),
        };
        (viewer, host)
    }
}

#[async_trait::async_trait]
impl PeerTransport for MemoryPeerTransport {
    /// 模拟 TLS 已固定的连接用途，不以客户端 Hello 推断。
    fn connection_purpose(&self) -> nndesk_application::ports::transport::ConnectionPurpose {
        self.purpose
    }

    /// 观察握手是否把能力传到当前连接，避免仅检查会话记录。
    fn configure_p2p_upgrade(&self, bits: u64) {
        self.configured_bits.store(bits, Ordering::Release);
    }
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.remote_id.clone()
    }

    /// 固定链路状态，以便用例只受显式注入的传输事件影响。
    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats {
            path_kind: TransportPathKind::DirectLan,
            rtt_ms: 2,
            packet_loss_pct: 0.0,
            tx_bitrate_kbps: 20_000,
            rx_bitrate_kbps: 20_000,
            remote_addr: None,
            p2p_upgrade_phase: Default::default(),
            p2p_diagnostics: String::new(),
        }
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(AppError::Transport("transport closed".to_owned()));
        }
        self.sent_control_messages
            .lock()
            .expect("control log mutex poisoned")
            .push(message.clone());
        self.ctrl_tx
            .send(message.clone())
            .map_err(|_| AppError::Transport("control peer closed".to_owned()))
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        let mut guard = self.ctrl_rx.lock().await;
        Ok(guard.recv().await)
    }

    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(AppError::Transport("transport closed".to_owned()));
        }
        self.dgram_tx
            .send(packet.clone())
            .map_err(|_| AppError::Transport("datagram peer closed".to_owned()))
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        let mut guard = self.dgram_rx.lock().await;
        Ok(guard.recv().await)
    }

    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(AppError::Transport("transport closed".to_owned()));
        }
        self.video_tx
            .send(IncomingVideoFrame {
                header: *header,
                payload: payload.to_vec(),
            })
            .map_err(|_| AppError::Transport("video peer closed".to_owned()))
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        let mut guard = self.video_rx.lock().await;
        Ok(guard.recv().await)
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        let (local, remote) = MemoryBulkStream::pair();
        self.bulk_tx
            .send((kind, Box::new(remote)))
            .map_err(|_| AppError::Transport("bulk accept dropped".to_owned()))?;
        Ok(Box::new(local))
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        let mut guard = self.bulk_rx.lock().await;
        Ok(guard.recv().await)
    }

    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        self.closed.store(true, Ordering::Relaxed);
        Ok(())
    }
}

/// 内存直连测试端点：将 Viewer 的 `connect()` 实时配对到 Host 的 `accept()`。
pub struct MemoryEndpoint {
    local_id: EndpointIdentity,
    pub sent_control_messages: Arc<std::sync::Mutex<Vec<ControlMessage>>>,
    incoming_tx: mpsc::UnboundedSender<Box<dyn PeerTransport>>,
    incoming_rx: Mutex<mpsc::UnboundedReceiver<Box<dyn PeerTransport>>>,
    peer_incoming_tx: mpsc::UnboundedSender<Box<dyn PeerTransport>>,
}

impl MemoryEndpoint {
    /// 创建一对互相可达的 `(viewer_endpoint, host_endpoint)`。
    pub fn pair(viewer_id: EndpointIdentity, host_id: EndpointIdentity) -> (Arc<Self>, Arc<Self>) {
        let (v_tx, v_rx) = mpsc::unbounded_channel();
        let (h_tx, h_rx) = mpsc::unbounded_channel();
        let viewer = Arc::new(Self {
            local_id: viewer_id,
            sent_control_messages: Default::default(),
            incoming_tx: v_tx.clone(),
            incoming_rx: Mutex::new(v_rx),
            peer_incoming_tx: h_tx.clone(),
        });
        let host = Arc::new(Self {
            local_id: host_id,
            sent_control_messages: Default::default(),
            incoming_tx: h_tx,
            incoming_rx: Mutex::new(h_rx),
            peer_incoming_tx: v_tx,
        });
        (viewer, host)
    }
}

#[async_trait::async_trait]
impl TransportEndpoint for MemoryEndpoint {
    fn local_endpoint_id(&self) -> EndpointIdentity {
        self.local_id.clone()
    }

    async fn apply_relay_policy(&self, _policy: RelayPolicy) -> Result<(), AppError> {
        Ok(())
    }

    async fn connect(
        &self,
        target: PeerAddress,
        _deadline: Instant,
    ) -> Result<Box<dyn PeerTransport>, AppError> {
        let (mut local, remote) =
            MemoryPeerTransport::pair(self.local_id.clone(), target.endpoint_id);
        local.sent_control_messages = Arc::clone(&self.sent_control_messages);
        self.peer_incoming_tx
            .send(Box::new(remote))
            .map_err(|_| AppError::Transport("target host endpoint offline".to_owned()))?;
        Ok(Box::new(local))
    }

    async fn accept(&self) -> Result<Box<dyn PeerTransport>, AppError> {
        let mut guard = self.incoming_rx.lock().await;
        guard
            .recv()
            .await
            .ok_or_else(|| AppError::Transport("endpoint closed".to_owned()))
    }

    async fn shutdown(&self, _deadline: Instant) -> Result<(), AppError> {
        let _ = &self.incoming_tx;
        Ok(())
    }
}
