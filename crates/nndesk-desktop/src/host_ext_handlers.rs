//! 桌面内嵌被控端扩展指令执行器（`MobileViewportFitRequest`、`ListAppsCatalogV2` 与 `WebRtcSignal` 数据面升级桥）。
//!
//! 根因设计约束（#86 P0-3 / P0-4 / P1-1 / P0-6）：
//! - **`nndesk-bulk` 端到端异步背压**：`WebRtcSubstreamBulkAdapter::send_frame` 直接 `.await`
//!   `bridge.send_bulk_frame(...)`（`ChannelBufferedAmountLow` 水位挂起唤醒），严禁 `try_send` 丢块断流；
//! - **子流隔离与零泄漏**：每条活跃子流使用独立非阻塞 `UnboundedSender`（受 SCTP 1 MiB 窗口天然限流），消除单条慢磁盘子流
//!   阻塞 `in_rx` 控制包的缺陷；仅合法首帧可建流，已关闭子流记入有界 Tombstone 忽略残余块，退出循环强制 `substreams.clear()` 唤醒 EOF；
//! - **控制面与 ABR P2P 优先**：`send_control_prefer_p2p`、`try_enqueue_or_p2p` 与 `sample_abr_inputs` 全量优先走活跃 WebRTC P2P。
//!
//! @author kongweiguang

#[path = "host_ext_ops.rs"]
mod ext_ops;

use ext_ops::is_valid_bulk_opening_frame;
pub(crate) use ext_ops::{
    spawn_icons, spawn_list_apps_catalog_v2_op, spawn_list_standalone_apps_op,
    spawn_mobile_viewport_fit_op,
};

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use nndesk_application::{
    AppError, BulkChannelKind, ControlMessage,
    ports::transport::{BulkStream, PeerTransport},
    tools::VirtualClipboardShelf,
};
use nndesk_infrastructure::HostFileAccessGuard;
use nndesk_media::HostMediaRunner;
use nndesk_protocol::{BulkFrame, DatagramPacket, WebRtcSignalKind};
use nndesk_transport::{
    AbrLinkActivity, AbrSample, DisplayIdrNeededCallback, IrohPeerTransport, WebRtcHostBridge,
    WebRtcHostBridgeConfig, WebRtcInboundEvent,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    host_bulk::{BulkStreamTaskCtx, handle_bulk_stream},
    host_pumps::subordinate::SubordinateDisplayMap,
    host_service::HostRuntimeDeps,
};

const MAX_CLOSED_SUBSTREAM_TOMBSTONES: usize = 256;

struct BoundedStreamTombstones {
    order: VecDeque<u32>,
}

impl BoundedStreamTombstones {
    fn new() -> Self {
        Self {
            order: VecDeque::with_capacity(MAX_CLOSED_SUBSTREAM_TOMBSTONES),
        }
    }

    fn contains(&self, stream_id: u32) -> bool {
        self.order.contains(&stream_id)
    }

    fn insert(&mut self, stream_id: u32) {
        if self.contains(stream_id) {
            return;
        }
        if self.order.len() >= MAX_CLOSED_SUBSTREAM_TOMBSTONES {
            self.order.pop_front();
        }
        self.order.push_back(stream_id);
    }
}

type SubstreamCloseHook = Arc<dyn Fn(u32) + Send + Sync>;

/// 将 WebRTC `nndesk-bulk` 单个子流适配为标准 `BulkStream` Trait（不自持有 `Sender` 引用环）。
struct WebRtcSubstreamBulkAdapter {
    bridge: WebRtcHostBridge,
    kind: BulkChannelKind,
    stream_id: u32,
    rx: AsyncMutex<mpsc::UnboundedReceiver<BulkFrame>>,
    on_close: SubstreamCloseHook,
}

#[async_trait::async_trait]
impl BulkStream for WebRtcSubstreamBulkAdapter {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        if self
            .bridge
            .send_bulk_frame(self.kind, self.stream_id, frame)
            .await?
        {
            Ok(())
        } else {
            Err(AppError::Transport(
                "The WebRTC nndesk-bulk channel is not ready or has fallen back".to_owned(),
            ))
        }
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self.rx.lock().await.recv().await)
    }

    async fn close(&self) -> Result<(), AppError> {
        (self.on_close)(self.stream_id);
        Ok(())
    }
}

/// 单会话持有的可选 WebRTC P2P 数据面升级槽：未收到浏览器 `Offer` 时零开销休眠。
#[derive(Clone)]
pub(crate) struct WebRtcSessionSlot {
    bridge: Arc<Mutex<Option<WebRtcHostBridge>>>,
    pending_signals: Arc<Mutex<Vec<(WebRtcSignalKind, String)>>>,
    ctrl_inject_tx: mpsc::Sender<ControlMessage>,
    dgram_inject_tx: mpsc::Sender<DatagramPacket>,
}

impl WebRtcSessionSlot {
    /// 创建单会话 WebRTC 升级槽及注入给 Plane 0 / Plane 1 接收循环的通道接收端。
    pub(crate) fn new() -> (
        Self,
        mpsc::Receiver<ControlMessage>,
        mpsc::Receiver<DatagramPacket>,
    ) {
        let (ctrl_tx, ctrl_rx) = mpsc::channel(128);
        let (dgram_tx, dgram_rx) = mpsc::channel(256);
        (
            Self {
                bridge: Arc::new(Mutex::new(None)),
                pending_signals: Arc::new(Mutex::new(Vec::new())),
                ctrl_inject_tx: ctrl_tx,
                dgram_inject_tx: dgram_tx,
            },
            ctrl_rx,
            dgram_rx,
        )
    }

    /// 返回共享桥句柄槽引用，供 `SubordinateDisplayMap` 在视频帧出队热路径上零分配探测 P2P 通道。
    pub(crate) fn bridge_arc(&self) -> Arc<Mutex<Option<WebRtcHostBridge>>> {
        Arc::clone(&self.bridge)
    }

    /// 读取当前活跃 `WebRtcHostBridge` 克隆句柄。
    pub(crate) fn current_bridge(&self) -> Option<WebRtcHostBridge> {
        self.bridge
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 非阻塞尝试经已升级的 WebRTC `nndesk-ctrl` 无损发送队列投递控制帧（`WebRtcSignal` 除外）。
    pub(crate) fn try_send_control_p2p(&self, msg: &ControlMessage) -> bool {
        if matches!(msg, ControlMessage::WebRtcSignal { .. }) {
            return false;
        }
        self.current_bridge()
            .is_some_and(|bridge| bridge.try_send_control(msg).unwrap_or(false))
    }

    /// 非阻塞入队控制帧：WebRTC P2P 就绪时优先入队 `nndesk-ctrl`，否则入队 QUIC Plane 0 FIFO 写队列。
    pub(crate) fn try_enqueue_or_p2p(&self, peer: &IrohPeerTransport, msg: ControlMessage) -> bool {
        if self.try_send_control_p2p(&msg) {
            return true;
        }
        peer.try_enqueue_control(msg)
    }

    /// 异步背压发送控制帧：优先经已升级的 WebRTC `nndesk-ctrl` 发送，未升级或已回退时走 QUIC Plane 0。
    pub(crate) async fn send_control_prefer_p2p(
        &self,
        peer: &IrohPeerTransport,
        msg: &ControlMessage,
    ) -> Result<(), AppError> {
        if !matches!(msg, ControlMessage::WebRtcSignal { .. })
            && let Some(bridge) = self.current_bridge()
            && bridge.send_control(msg).await.unwrap_or(false)
        {
            return Ok(());
        }
        peer.send_control(msg).await
    }

    /// 优先经已升级的 WebRTC `nndesk-media` 发送音频或 `TelemetryPong` Datagram，否则走 QUIC Plane 1。
    pub(crate) async fn send_datagram_prefer_p2p(
        &self,
        peer: &IrohPeerTransport,
        pkt: &DatagramPacket,
    ) -> Result<(), AppError> {
        if let Some(bridge) = self.current_bridge()
            && bridge.try_send_datagram(pkt).await.unwrap_or(false)
        {
            return Ok(());
        }
        peer.send_datagram(pkt).await
    }

    /// 采样 ABR 实时输入：当 WebRTC P2P 处于活跃态时采用 `bridge.stats_with_jitter()` 的真实 P2P RTT 与吞吐。
    pub(crate) fn sample_abr_inputs(
        &self,
        peer: &IrohPeerTransport,
        is_keepalive: bool,
    ) -> (AbrSample, AbrLinkActivity) {
        let (mut sample, mut activity) = peer.sample_abr_inputs(is_keepalive);
        if let Some(bridge) = self.current_bridge()
            && let Some((p2p_stats, _jitter_ms)) = bridge.stats_with_jitter()
        {
            activity.rtt_ms_f32 = (p2p_stats.rtt_ms > 0).then_some(p2p_stats.rtt_ms as f32);
            sample.stats = p2p_stats;
        }
        (sample, activity)
    }

    /// 关闭活跃 WebRTC 桥并释放全部本地 ICE UDP 套接字。
    pub(crate) fn shutdown(&self) {
        self.pending_signals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        if let Some(bridge) = self.bridge.lock().unwrap_or_else(|p| p.into_inner()).take() {
            bridge.shutdown();
        }
    }

    /// 处理经 Plane 0 收到的 `ControlMessage::WebRtcSignal`（`Offer` / `IceCandidate` / `FallbackRelay`）。
    /// 当 `accept_offer` 正执行异步 STUN 探测期间，先暂存早到的 Trickle `IceCandidate`/`FallbackRelay` 并在建桥完成后立即回放，杜绝丢候选。
    pub(crate) fn handle_signal(
        &self,
        kind: WebRtcSignalKind,
        payload: String,
        args: WebRtcOfferDeps,
    ) {
        match kind {
            WebRtcSignalKind::Offer => {
                let slot = self.clone();
                tokio::spawn(async move {
                    slot.accept_browser_offer(payload, args).await;
                });
            }
            WebRtcSignalKind::IceCandidate | WebRtcSignalKind::FallbackRelay => {
                if let Some(bridge) = self.current_bridge() {
                    bridge.handle_signal(kind, &payload);
                } else {
                    let mut pending = self
                        .pending_signals
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if pending.len() < 64 {
                        pending.push((kind, payload));
                    }
                }
            }
            _ => {}
        }
    }

    async fn accept_browser_offer(&self, offer_sdp: String, deps: WebRtcOfferDeps) {
        self.shutdown();
        let (sig_tx, mut sig_rx) = mpsc::channel::<ControlMessage>(64);
        let (in_tx, mut in_rx) = mpsc::channel::<WebRtcInboundEvent>(256);

        let peer_sig = Arc::clone(&deps.peer);
        let cancel_sig = deps.cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_sig.cancelled() => break,
                    maybe = sig_rx.recv() => match maybe {
                        Some(sig) => {
                            if peer_sig.send_control(&sig).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        });

        let primary_idr = Arc::clone(&deps.primary_runner);
        let sub_idr = deps.subordinate_runners.clone();
        let on_idr: DisplayIdrNeededCallback = Arc::new(move |display_id| {
            let hit_sub = sub_idr.request_idr_for(display_id);
            if !hit_sub
                && let Some(runner) = primary_idr
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                runner.request_idr();
            }
        });

        let (bridge, _) = match WebRtcHostBridge::accept_offer(
            &offer_sdp,
            sig_tx,
            in_tx,
            Arc::clone(&on_idr),
            WebRtcHostBridgeConfig::default(),
        )
        .await
        {
            Ok(res) => res,
            Err(err) => {
                warn!(
                    "The desktop host failed to accept the WebRTC SDP Offer; falling back to iroh-relay automatically: {err}"
                );
                let _ = deps
                    .peer
                    .send_control(&ControlMessage::WebRtcSignal {
                        kind: WebRtcSignalKind::FallbackRelay,
                        payload: err.to_string(),
                        mid: None,
                        mline_index: None,
                    })
                    .await;
                return;
            }
        };

        if deps.cancel.is_cancelled() {
            bridge.shutdown();
            return;
        }
        let queued: Vec<(WebRtcSignalKind, String)> = {
            let mut bridge_guard = self.bridge.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(prev) = bridge_guard.replace(bridge.clone()) {
                prev.shutdown();
            }
            std::mem::take(
                &mut *self
                    .pending_signals
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
            )
        };
        for (sig_kind, sig_payload) in queued {
            bridge.handle_signal(sig_kind, &sig_payload);
        }
        let ctrl_tx = self.ctrl_inject_tx.clone();
        let dgram_tx = self.dgram_inject_tx.clone();
        let substreams: Arc<Mutex<HashMap<u32, mpsc::UnboundedSender<BulkFrame>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let tombstones = Arc::new(Mutex::new(BoundedStreamTombstones::new()));
        let cancel_in = deps.cancel;
        let primary_fallback = deps.primary_runner;
        let sub_fallback = deps.subordinate_runners;
        let host_deps = deps.host_deps;
        let drop_resolver = deps.drop_target_resolver;
        let file_guard = deps.file_guard;
        let local_clip_shelf = deps.local_clip_shelf;
        let granted_mode = deps.granted_mode;

        tokio::spawn(async move {
            loop {
                let ev = tokio::select! {
                    _ = cancel_in.cancelled() => break,
                    maybe = in_rx.recv() => match maybe {
                        Some(ev) => ev,
                        None => break,
                    }
                };
                match ev {
                    WebRtcInboundEvent::Control(msg) => {
                        let _ = ctrl_tx.send(msg).await;
                    }
                    WebRtcInboundEvent::Datagram(pkt) => {
                        let _ = dgram_tx.try_send(pkt);
                    }
                    WebRtcInboundEvent::Bulk {
                        kind,
                        stream_id,
                        frame,
                    } => {
                        if tombstones
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .contains(stream_id)
                        {
                            continue;
                        }
                        let existing_tx = substreams
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get(&stream_id)
                            .cloned();
                        if let Some(tx) = existing_tx {
                            if tx.send(frame).is_err() {
                                substreams
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .remove(&stream_id);
                                tombstones
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .insert(stream_id);
                            }
                            continue;
                        }
                        if !is_valid_bulk_opening_frame(kind, &frame) {
                            tombstones
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .insert(stream_id);
                            continue;
                        }
                        let (tx, rx) = mpsc::unbounded_channel();
                        let _ = tx.send(frame);
                        substreams
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(stream_id, tx);
                        let subs_for_close = Arc::clone(&substreams);
                        let tombs_for_close = Arc::clone(&tombstones);
                        let close_hook: SubstreamCloseHook = Arc::new(move |sid| {
                            subs_for_close
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .remove(&sid);
                            tombs_for_close
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .insert(sid);
                        });
                        let cleanup_hook = Arc::clone(&close_hook);
                        let adapter = Box::new(WebRtcSubstreamBulkAdapter {
                            bridge: bridge.clone(),
                            kind,
                            stream_id,
                            rx: AsyncMutex::new(rx),
                            on_close: close_hook,
                        });
                        let bulk_ctx = BulkStreamTaskCtx {
                            file_transfer: Arc::clone(&host_deps.file_transfer),
                            download_dir: (host_deps.download_dir_resolver)(),
                            drop_target_resolver: drop_resolver.clone(),
                            allow_file_transfer: host_deps
                                .allow_file_transfer
                                .load(std::sync::atomic::Ordering::Relaxed),
                            file_guard: Some(Arc::clone(&file_guard)),
                            local_clip_shelf: Some(Arc::clone(&local_clip_shelf)),
                            terminal_port: host_deps.terminal_port.clone(),
                            granted_mode,
                            cancel: cancel_in.child_token(),
                        };
                        tokio::spawn(async move {
                            handle_bulk_stream(kind, adapter, bulk_ctx).await;
                            (cleanup_hook)(stream_id);
                        });
                    }
                    WebRtcInboundEvent::FallbackToRelay { reason } => {
                        debug!("WebRTC P2P hot fallback to iroh-relay QUIC four planes: {reason}");
                        if let Some(runner) = primary_fallback
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                        {
                            runner.request_idr();
                        }
                        sub_fallback.request_idr_all();
                    }
                    WebRtcInboundEvent::Video(_) => {}
                }
            }
            // P1-1 根因修复：ICE 断线或会话取消跳出循环时清空全部子流发送端，立即向所有在途 `recv_frame` 投递 `None`（EOF）。
            substreams.lock().unwrap_or_else(|p| p.into_inner()).clear();
        });
    }
}

/// 接受浏览器 WebRTC `Offer` 时所需的被控端会话依赖包。
pub(crate) struct WebRtcOfferDeps {
    pub peer: Arc<IrohPeerTransport>,
    pub host_deps: HostRuntimeDeps,
    pub drop_target_resolver: Option<crate::host_bulk::DropTargetDirResolver>,
    pub file_guard: Arc<HostFileAccessGuard>,
    pub local_clip_shelf: Arc<VirtualClipboardShelf>,
    pub primary_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub subordinate_runners: SubordinateDisplayMap,
    pub granted_mode: nndesk_domain::AccessMode,
    pub cancel: CancellationToken,
}
