//! Hot-switched shared routing and direct inbound pumps; existing bulk streams always keep the
//! connection they were opened on. @author kongweiguang

use crate::{
    control_ingress::ControlIngress,
    control_plane::{ControlPlane, run_bi_stream_router},
    oob_quic_sidecar::DirectQuicSidecar,
    quic_adapter::QuicConn,
    video_display_hub::{IdrCallbackSlots, VideoSendHub},
    video_queue::VideoFrameBacklog,
    video_receiver::{IncomingVideoQueue, run_video_receiver},
    video_sender::IdrNeededCallback,
};
use iroh::endpoint::Connection;
use nndesk_application::AppError;
use nndesk_protocol::{BulkChannelKind, DatagramPacket};
use std::sync::{Arc, Mutex, RwLock, atomic::AtomicU64};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const HEARTBEAT: &[u8] = b"\xffNNDesk/sidecar/live";

/// Computes the inactivity threshold of the sidecar direct path: short thresholds stay as-is for
/// fast fallback, long thresholds are relaxed by RTT but capped at 4 seconds.
pub(crate) fn direct_inactivity_timeout(
    blackhole_timeout: std::time::Duration,
    rtt: std::time::Duration,
) -> std::time::Duration {
    use std::time::Duration;
    if blackhole_timeout >= Duration::from_millis(500) {
        blackhole_timeout
            .max(rtt.saturating_mul(4))
            .min(Duration::from_secs(4))
    } else {
        blackhole_timeout
    }
}

/// Renews by the socket's real receive time only when the QUIC inbound counter grows; no renewal
/// when the count is unchanged, and monitoring ends when the lease is revoked.
pub(crate) fn renew_direct_last_seen(
    last_seen: tokio::time::Instant,
    last_count: u64,
    count: u64,
    received_at: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    if count == last_count {
        return Some(last_seen);
    }
    received_at.map(|received_at| last_seen.max(received_at))
}

/// Reaching or exceeding the inactivity threshold means failure, covering the boundary exactly at
/// the threshold instant.
pub(crate) fn direct_inactivity_reached(
    last_seen: tokio::time::Instant,
    timeout: std::time::Duration,
    now: tokio::time::Instant,
) -> bool {
    now >= last_seen + timeout
}

/// Monitors silent loss with the inbound QUIC counter; the inactivity deadline is independent of
/// the send tick, so it never waits another heartbeat after the timeout.
async fn watch_direct(
    sidecar: &DirectQuicSidecar,
    heartbeat_interval: std::time::Duration,
    blackhole_timeout: std::time::Duration,
) {
    use std::time::Duration;
    let conn = sidecar.connection();
    let mut tick = tokio::time::interval(heartbeat_interval.max(Duration::from_millis(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_count = conn.stats().udp_rx.datagrams;
    let mut last_seen = tokio::time::Instant::now();
    loop {
        let timeout = direct_inactivity_timeout(blackhole_timeout, sidecar.rtt());
        let deadline = last_seen + timeout;
        let heartbeat_due = tokio::time::timeout_at(deadline, tick.tick()).await.is_ok();
        // Checks the connection's inbound counter first, then renews by the socket receive time, so
        // polling intervals and scheduling delays do not add up.
        let count = conn.stats().udp_rx.datagrams;
        if count != last_count {
            let Some(renewed) =
                renew_direct_last_seen(last_seen, last_count, count, sidecar.last_receive())
            else {
                return;
            };
            last_count = count;
            last_seen = renewed;
        }
        if direct_inactivity_reached(last_seen, timeout, tokio::time::Instant::now()) {
            return;
        }
        if heartbeat_due
            && conn
                .send_datagram(bytes::Bytes::from_static(HEARTBEAT))
                .is_err()
        {
            return;
        }
    }
}

/// Unified result of racing against the route generation wait: distinguishes operations interrupted
/// by a generation switch from normally completed ones.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RouteEpochOutcome<T> {
    Completed(T),
    RouteChanged,
}

#[derive(Clone)]
pub(crate) struct MediaRoute {
    state: Arc<RwLock<(u64, QuicConn)>>,
    epoch_tx: Arc<tokio::sync::watch::Sender<u64>>,
}

impl MediaRoute {
    /// The first binding uses generation zero, and every later path change increases it
    /// monotonically.
    pub(crate) fn new(conn: Connection) -> Self {
        let (epoch_tx, _) = tokio::sync::watch::channel(0);
        Self {
            state: Arc::new(RwLock::new((0, QuicConn::Iroh(conn)))),
            epoch_tx: Arc::new(epoch_tx),
        }
    }
    /// The snapshot releases the lock before any network wait.
    pub(crate) fn snapshot(&self) -> (u64, QuicConn) {
        self.state.read().unwrap().clone()
    }
    /// Reads only the current route generation, so display slots can tag a frame's epoch when
    /// enqueueing without cloning the connection.
    pub(crate) fn epoch(&self) -> u64 {
        self.state.read().unwrap().0
    }
    /// Publishes the new route and generation and broadcasts the watch signal within the same write
    /// lock, so `snapshot` and generation waiters observe a consistent order,
    /// avoiding the race where a new generation is observed first and then the old one is waited
    /// on, spinning for nothing.
    pub(crate) fn publish(&self, conn: QuicConn) -> u64 {
        let mut state = self.state.write().unwrap();
        let epoch = state.0 + 1;
        *state = (epoch, conn);
        self.epoch_tx.send_replace(epoch);
        epoch
    }
    /// Waits for the route generation to change relative to `known_epoch`; returns immediately if
    /// it has already changed at call time,
    /// so blocked video stream opens, budget waits and writes can all race against the interrupt
    /// with `select!`.
    pub(crate) async fn wait_epoch_change(&self, known_epoch: u64) {
        let mut rx = self.epoch_tx.subscribe();
        if *rx.borrow_and_update() != known_epoch {
            return;
        }
        loop {
            if rx.changed().await.is_err() {
                return;
            }
            if *rx.borrow_and_update() != known_epoch {
                return;
            }
        }
    }
}

/// Drops the blocked operation immediately when the route generation changes and returns
/// `RouteChanged`.
/// Design: QUIC congestion on the old link can leave `open_uni`, the send budget wait or guarded
/// writes hanging for long,
/// and relying only on internal polling or timeouts would delay the path switch; racing against the
/// watch generation signal uniformly resumes the send loop the instant the epoch changes.
pub(crate) async fn run_until_route_epoch<T, F>(
    route: &MediaRoute,
    known_epoch: u64,
    fut: F,
) -> RouteEpochOutcome<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(fut);
    tokio::select! {
        biased;
        _ = route.wait_epoch_change(known_epoch) => RouteEpochOutcome::RouteChanged,
        output = &mut fut => RouteEpochOutcome::Completed(output),
    }
}

pub(crate) type DatagramItem = Result<Option<DatagramPacket>, AppError>;
pub(crate) struct SidecarMux {
    pub primary: Connection,
    pub writer: crate::control_writer::ControlWriter,
    pub ingress: Arc<ControlIngress>,
    pub route: MediaRoute,
    pub received_epoch: Arc<AtomicU64>,
    pub video: Arc<VideoSendHub>,
    pub callbacks: IdrCallbackSlots,
    pub queue: Arc<IncomingVideoQueue>,
    pub metrics: Arc<Mutex<VideoFrameBacklog>>,
    pub reset: IdrNeededCallback,
    pub bulk: mpsc::Sender<(
        BulkChannelKind,
        Box<dyn nndesk_application::ports::transport::BulkStream>,
    )>,
    pub datagrams: mpsc::Sender<DatagramItem>,
    pub cancel: CancellationToken,
}

impl SidecarMux {
    /// Publishes the new route generation, isolates every active display queue synchronously, then
    /// wakes the send tasks.
    /// Trade-off: the immediate IDR callback is handled entirely by the send loop's
    /// `SenderIdrDemandState::begin_cycle`,
    /// because the route watch brings blocked open_uni/budget/write back to the top of the loop
    /// within microseconds;
    /// `callbacks.fire` is no longer repeated here, avoiding double IDR requests together with the
    /// send loop's epoch reset.
    pub(crate) fn switch(&self, conn: QuicConn) -> u64 {
        // The callback slot is held by VideoSendHub's send task and fired in begin_cycle;
        // SidecarMux keeps the field for compatibility with the composition root's construction,
        // but switch no longer fires directly.
        let _ = &self.callbacks;
        let epoch = self.route.publish(conn);
        self.video.reset_backlogs_for_epoch(epoch);
        self.video.wake_all();
        epoch
    }

    /// The direct read pump and inactivity monitor share the same sidecar lease, and closing the
    /// direct path does not close the main stream queue.
    pub(crate) async fn serve(
        &self,
        sidecar: &DirectQuicSidecar,
        nonce: u64,
        recv: noq::RecvStream,
        timing: &crate::p2p_upgrade_actor::OobUpgradeTimingConfig,
    ) {
        let conn = sidecar.connection();
        let direct = QuicConn::Noq(conn.clone());
        let cancel = self.cancel.child_token();
        tokio::select! {
            _ = self.cancel.cancelled()=>(),
            _ = conn.closed()=>(),
            _ = watch_direct(sidecar, timing.direct_heartbeat_interval, timing.direct_blackhole_timeout)=>(),
            _ = self.primary.closed()=>(),
            _ = self.ingress.direct(nonce,recv,&self.writer.receipts)=>(),
            _ = run_bi_stream_router(direct.clone(),ControlPlane::pending(),self.bulk.clone(),cancel.clone())=>(),
            _ = run_video_receiver(direct.clone(),self.received_epoch.clone(),self.queue.clone(),self.metrics.clone(),self.reset.clone(),cancel.clone())=>(),
            _ = pump_datagrams(direct.clone(), self.datagrams.clone(),cancel.clone())=>(),
        }
        cancel.cancel();
    }
}

/// A single path exiting only ends its own receive pump; the main path is still responsible for the
/// session's terminal state.
pub(crate) async fn pump_datagrams(
    conn: QuicConn,
    tx: mpsc::Sender<DatagramItem>,
    cancel: CancellationToken,
) {
    let future = async {
        loop {
            let packet = match conn.read_datagram().await {
                Ok(raw) if matches!(conn, QuicConn::Noq(_)) && raw.as_ref() == HEARTBEAT => {
                    continue;
                }
                Ok(raw) => DatagramPacket::decode(&raw)
                    .map(Some)
                    .map_err(AppError::from),
                Err(err) => {
                    if matches!(conn, QuicConn::Iroh(_)) {
                        let result = match err {
                            noq::ConnectionError::ApplicationClosed(_)
                            | noq::ConnectionError::LocallyClosed => Ok(None),
                            other => Err(AppError::Transport(other.to_string())),
                        };
                        let _ = tx.send(result).await;
                    }
                    break;
                }
            };
            if tx.send(packet).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {_=future=>(),_=cancel.cancelled()=>()}
}

#[cfg(test)]
#[path = "../tests/unit/direct_sidecar_liveness.rs"]
mod tests;
