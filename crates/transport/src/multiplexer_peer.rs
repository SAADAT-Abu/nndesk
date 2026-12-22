//! `IrohPeerTransport`'s `PeerTransport` port implementation, tolerant reading of unknown Plane 0
//! extension control frames and bounded close flow.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use bytes::Bytes;
use iroh::endpoint::VarInt;
use nndesk_application::{
    AppError,
    executor::ShutdownDeadline,
    ports::transport::{
        BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerPathIdentity, PeerTransport,
    },
};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::{BulkChannelKind, ControlMessage, DatagramPacket, VideoFrameHeader};
use tokio::task::JoinHandle;

use crate::{
    bulk_stream::IrohBulkStream,
    control_plane::{BULK_STREAM_PRIORITY, await_or_abort_tasks, truncate_utf8_bytes},
    multiplexer::IrohPeerTransport,
};

const CONTROL_CLOSE_FLUSH_BUDGET: Duration = Duration::from_millis(250);
const MAX_CLOSE_REASON_BYTES: usize = 512;

impl Drop for IrohPeerTransport {
    /// Fallback release of background task handles and cancellation of tokens, so tasks do not leak
    /// when upper layers drop the connection object directly.
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.control.mark_closed_if_pending();
        self.incoming_video.close();
        self.video_hub.abort_all();
        if let Ok(mut guard) = self.tasks.try_lock() {
            for handle in guard.drain(..) {
                handle.abort();
            }
        }
    }
}

#[async_trait::async_trait]
impl PeerTransport for IrohPeerTransport {
    /// The main connection's purpose is unaffected by media link switches.
    fn connection_purpose(&self) -> nndesk_application::ports::transport::ConnectionPurpose {
        crate::quic_adapter::negotiated_purpose(&self.conn).expect("validated NNDesk ALPN")
    }

    /// Manual forced relay revokes in-flight probes and makes the published direct path fall back.
    fn set_p2p_force_relay(&self, enabled: bool) {
        if let Some(actor) = &self.upgrade {
            actor.force_relay(enabled);
        }
    }
    /// Dispatches dynamic port calls to the same concrete session controller.
    fn configure_p2p_upgrade(&self, bits: u64) {
        IrohPeerTransport::configure_p2p_upgrade(self, bits);
    }
    /// Probes are driven only through this session's signalling queue.
    fn handle_p2p_upgrade_signal(&self, msg: nndesk_protocol::P2pUpgradeMessage) {
        IrohPeerTransport::handle_p2p_upgrade_signal(self, msg);
    }
    /// The UI only reads this connection actor's state, and hides the upgrade entry while
    /// capabilities are not yet negotiated.
    fn p2p_upgrade_phase(&self) -> nndesk_domain::P2pUpgradePhase {
        self.upgrade
            .as_ref()
            .map_or(nndesk_domain::P2pUpgradePhase::Unavailable, |actor| {
                actor.phase()
            })
    }

    /// Requests pass a synchronous single-flight latch, so repeated user clicks do not create
    /// multiple rounds of sockets.
    fn trigger_p2p_upgrade(&self) -> bool {
        self.upgrade.as_ref().is_some_and(|actor| actor.trigger())
    }
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.remote_id.clone()
    }

    /// Uses the same current route sample as ABR.
    fn stats(&self) -> PeerConnectionStats {
        let mut tracker = self
            .stats_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.sample_active(&mut tracker)
    }

    /// 只读取当前路由快照，不获取统计器锁或推进统计采样状态。
    fn active_path_identity(&self) -> PeerPathIdentity {
        let (epoch, conn) = self.mux.route.snapshot();
        crate::stats::inspect_active_path_identity(&conn, epoch)
    }

    /// 所有业务发送入口与切换标记共用一把顺序锁。
    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        self.mux.writer.write(message.clone()).await
    }

    /// Reads the next known control message: unknown variants appended by newer peers are logged
    /// with `warn!` and skipped,
    /// never breaking the whole session over forward extensions; oversized frames, malformed known
    /// variants and stream EOF keep the original error/end semantics.
    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        let mut rx = self.control_rx.lock().await;
        let next = tokio::select! {biased; next=rx.recv()=>next.unwrap_or(Ok(None)),_=self.shutdown.cancelled()=>Ok(None)};
        if !matches!(next, Ok(Some(_))) {
            rx.close();
        }
        next
    }

    /// The packet is written as a whole; if the direct path is closed, the failed submit can safely
    /// be retried on the main path.
    async fn send_datagram(&self, packet: &DatagramPacket) -> Result<(), AppError> {
        let (_, conn) = self.mux.route.snapshot();
        let encoded = packet.to_bytes()?;
        if let Some(max_size) = conn.max_datagram_size()
            && encoded.len() > max_size
        {
            return Err(AppError::Transport(format!(
                "Datagram length {} exceeds the current connection Path MTU limit {}",
                encoded.len(),
                max_size
            )));
        }
        let bytes = Bytes::from(encoded);
        conn.send_datagram(bytes.clone())
            .or_else(|err| {
                if matches!(conn, crate::quic_adapter::QuicConn::Noq(_))
                    && conn.close_reason().is_some()
                {
                    self.conn.send_datagram(bytes)
                } else {
                    Err(err)
                }
            })
            .map_err(|err| {
                AppError::Transport(format!("Failed to send the Plane 1 datagram: {err}"))
            })
    }

    /// A single consumer can receive datagrams from both endpoints at the same time.
    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        let mut rx = self.datagram_rx.lock().await;
        let next = tokio::select! {biased; next=rx.recv()=>next.unwrap_or(Ok(None)),_=self.shutdown.cancelled()=>Ok(None)};
        if matches!(next, Ok(None)) {
            rx.close();
        }
        next
    }

    async fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.enqueue_video_frame(header, payload, false)
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(self.incoming_video.pop().await)
    }

    /// Streams are routed at open time, and a cutover does not migrate already open duplex streams.
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        let (mut send, recv) = self.mux.route.snapshot().1.open_bi().await.map_err(|err| {
            AppError::Transport(format!("Failed to open the Plane 3 bulk substream: {err}"))
        })?;
        let _ = send.set_priority(BULK_STREAM_PRIORITY);
        send.write_all(&[kind as u8]).await.map_err(|err| {
            AppError::Transport(format!(
                "Failed to write the Plane 3 subchannel identifier: {err}"
            ))
        })?;
        Ok(Box::new(IrohBulkStream::new(send, recv)))
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        let mut rx = self.bulk_rx.lock().await;
        tokio::select! {biased; item=rx.recv()=>Ok(item),_=self.conn.closed()=>Ok(None),_=self.shutdown.cancelled()=>Ok(None)}
    }

    /// Waits within the same deadline for the upgrade actor to release the direct socket and the
    /// four-plane tasks.
    async fn close(&self, reason: &str, deadline: Instant) -> Result<(), AppError> {
        let budget = ShutdownDeadline::at(deadline);
        let flush_deadline =
            ShutdownDeadline::from_timeout(CONTROL_CLOSE_FLUSH_BUDGET).earlier(budget);
        if !flush_deadline.is_expired()
            && let Ok(mut send_guard) =
                tokio::time::timeout(flush_deadline.remaining(), self.control.send.lock()).await
            && let Some(send) = send_guard.as_mut()
        {
            let _ = send.finish();
            let stopped_budget = flush_deadline.remaining();
            if !stopped_budget.is_zero() {
                let _ = tokio::time::timeout(stopped_budget, send.stopped()).await;
            }
        }

        self.shutdown.cancel();
        self.control.mark_closed_if_pending();
        self.incoming_video.close();

        let reason_bytes = truncate_utf8_bytes(reason, MAX_CLOSE_REASON_BYTES);
        self.conn.close(VarInt::from_u32(0), reason_bytes);

        let upgrade_result = if let Some(actor) = &self.upgrade {
            actor.join(budget).await
        } else {
            Ok(())
        };

        let mut handles: Vec<JoinHandle<()>> = {
            let mut guard = self.tasks.lock().await;
            std::mem::take(&mut *guard)
        };
        handles.extend(self.video_hub.drain_tasks());
        if await_or_abort_tasks(handles, budget).await {
            return Err(AppError::Timeout(
                "Closing the four-plane multiplexing background task timed out".to_owned(),
            ));
        }
        upgrade_result
    }
}
