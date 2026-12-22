//! Four-plane QUIC multiplexer (`IrohPeerTransport`):
//! - Plane 0 (priority 100): highest-priority reliable control Bi-Stream (4-byte length prefix +
//!   `postcard`, unknown extension variants skipped safely);
//! - Plane 1 (QUIC datagrams): high-frequency mouse moves / Opus audio / RTT probes, never blocking
//!   the control stream;
//! - Plane 2 (priority 50/30): GoP-ordered Uni-Streams in separate slots per `display_id` +
//!   zero-backlog queue + per-display IDR self-healing;
//! - Plane 3 (priority -10): low-priority separate bulk Bi-Streams (file transfer / port mapping /
//!   remote terminal).
//!
//! The `PeerTransport` trait implementation and close flow are split out into
//! `multiplexer_peer.rs`.
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::endpoint::Connection;
use nndesk_application::{
    AppError, executor::ShutdownDeadline, ports::transport::VideoSendBackpressureToken,
};
use nndesk_domain::EndpointIdentity;
use nndesk_protocol::{BulkChannelKind, ControlMessage, ProtocolError, VideoFrameHeader};
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    abr::{AbrLinkActivity, AbrSample},
    control_plane::{
        AbrMetricsCursor, CONTROL_STREAM_PRIORITY, ControlPlane, STREAM_TAG_CONTROL,
        build_throttled_recv_reset_hook, run_bi_stream_router,
    },
    stats::ConnectionStatsTracker,
    video_display_hub::{
        DisplayIdrNeededCallback, IdrCallbackSlots, VideoDisplayBackpressureHub, VideoSendHub,
    },
    video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig, VideoQueueMetrics},
    video_receiver::{IncomingVideoQueue, VideoRecvEvent, run_video_receiver},
    video_sender::IdrNeededCallback,
};

const BULK_ACCEPT_QUEUE_CAPACITY: usize = 32;

/// Four-plane multiplexed QUIC transport adapter on top of a single Iroh `Connection`.
pub struct IrohPeerTransport {
    pub(crate) mux: Arc<crate::multiplexer_sidecar::SidecarMux>,
    pub(crate) upgrade: Option<crate::p2p_upgrade_actor::P2pUpgradeController>,
    pub(crate) control_rx: Mutex<mpsc::Receiver<crate::control_ingress::ControlItem>>,
    pub(crate) datagram_rx: Mutex<mpsc::Receiver<crate::multiplexer_sidecar::DatagramItem>>,
    pub(crate) conn: Connection,
    pub(crate) remote_id: EndpointIdentity,
    pub(crate) control: Arc<ControlPlane>,
    pub(crate) video_hub: Arc<VideoSendHub>,
    pub(crate) idr_callbacks: IdrCallbackSlots,
    pub(crate) rx_metrics: Arc<StdMutex<VideoFrameBacklog>>,
    pub(crate) incoming_video: Arc<IncomingVideoQueue>,
    pub(crate) receiver_reset_cb: Arc<std::sync::RwLock<Option<IdrNeededCallback>>>,
    pub(crate) bulk_rx: Mutex<
        mpsc::Receiver<(
            BulkChannelKind,
            Box<dyn nndesk_application::ports::transport::BulkStream>,
        )>,
    >,
    pub(crate) stats_tracker: StdMutex<ConnectionStatsTracker>,
    pub(crate) abr_cursor: StdMutex<AbrMetricsCursor>,
    pub(crate) shutdown: CancellationToken,
    pub(crate) tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Path watch guard of a forced relay connection; strictly `None` for connections without
    /// forced relay.
    pub(crate) force_relay_guard: Option<crate::force_relay::RelayOnlyGuard>,
}

impl IrohPeerTransport {
    /// Initializes the four-plane multiplexer on the active side (`connect`): establishes the
    /// high-priority Plane 0 control stream immediately and writes the first-byte route tag.
    pub async fn from_initiator(
        conn: Connection,
        video_config: VideoQueueConfig,
        deadline: ShutdownDeadline,
    ) -> Result<Self, AppError> {
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(AppError::Timeout(
                "The deadline passed before initializing the Plane 0 control stream".to_owned(),
            ));
        }
        let (mut send, recv) = tokio::time::timeout(remaining, conn.open_bi())
            .await
            .map_err(|_| {
                AppError::Timeout("Opening the Plane 0 control stream timed out".to_owned())
            })?
            .map_err(|err| {
                AppError::Transport(format!("Failed to open the Plane 0 control stream: {err}"))
            })?;
        let _ = send.set_priority(CONTROL_STREAM_PRIORITY);
        tokio::time::timeout(
            deadline.remaining().max(Duration::from_millis(50)),
            send.write_all(&[STREAM_TAG_CONTROL]),
        )
        .await
        .map_err(|_| {
            AppError::Timeout("Writing the Plane 0 control stream identifier timed out".to_owned())
        })?
        .map_err(|err| {
            AppError::Transport(format!(
                "Failed to write the Plane 0 control stream identifier: {err}"
            ))
        })?;

        let control = ControlPlane::ready(send, recv);
        Self::spawn_with_control(conn, control, video_config)
    }

    /// Initializes the four-plane multiplexer on the passive side (`accept`): the background
    /// dispatcher identifies the first control stream and later bulk substreams automatically.
    pub fn from_acceptor(
        conn: Connection,
        video_config: VideoQueueConfig,
    ) -> Result<Self, AppError> {
        let control = ControlPlane::pending();
        Self::spawn_with_control(conn, control, video_config)
    }

    /// Assembles the four-plane state and starts the background Bi-Stream routing, the per-display
    /// slotted video send hub and the video receive task.
    fn spawn_with_control(
        conn: Connection,
        control: Arc<ControlPlane>,
        video_config: VideoQueueConfig,
    ) -> Result<Self, AppError> {
        let remote_id = EndpointIdentity::parse(conn.remote_id().to_string())?;
        let rx_metrics = Arc::new(StdMutex::new(VideoFrameBacklog::new(video_config)));
        let incoming_video = IncomingVideoQueue::new();
        let idr_callbacks = IdrCallbackSlots::default();
        let receiver_reset_cb: Arc<std::sync::RwLock<Option<IdrNeededCallback>>> =
            Arc::new(std::sync::RwLock::new(None));
        let (bulk_tx, bulk_rx) = mpsc::channel(BULK_ACCEPT_QUEUE_CAPACITY);
        let shutdown = CancellationToken::new();

        let route = crate::multiplexer_sidecar::MediaRoute::new(conn.clone());
        let video_hub = Arc::new(VideoSendHub::new(
            route.clone(),
            video_config,
            shutdown.clone(),
            idr_callbacks.clone(),
        ));
        let (writer, control_write_task) =
            crate::control_writer::ControlWriter::start(control.clone(), shutdown.clone());
        let bi_task = tokio::spawn(run_bi_stream_router(
            crate::quic_adapter::QuicConn::Iroh(conn.clone()),
            Arc::clone(&control),
            bulk_tx.clone(),
            shutdown.clone(),
        ));
        let recv_hook = build_throttled_recv_reset_hook(Arc::clone(&receiver_reset_cb));
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let primary = crate::quic_adapter::QuicConn::Iroh(conn.clone());
        let video_recv_task = tokio::spawn(run_video_receiver(
            primary.clone(),
            epoch.clone(),
            Arc::clone(&incoming_video),
            Arc::clone(&rx_metrics),
            recv_hook.clone(),
            shutdown.clone(),
        ));

        let stats_tracker = StdMutex::new(ConnectionStatsTracker::new(&conn));
        let (datagrams, datagram_rx) = mpsc::channel(256);
        let dg_task = tokio::spawn(crate::multiplexer_sidecar::pump_datagrams(
            primary,
            datagrams.clone(),
            shutdown.clone(),
        ));
        let (ingress, control_rx) = crate::control_ingress::ControlIngress::new();
        let reader = ingress.clone();
        let read_control = control.clone();
        let read_cancel = shutdown.clone();
        let read_task = tokio::spawn(async move {
            tokio::select! {_=reader.primary(read_control)=>(),_=read_cancel.cancelled()=>()}
        });
        let mux = Arc::new(crate::multiplexer_sidecar::SidecarMux {
            primary: conn.clone(),
            writer,
            ingress,
            route,
            received_epoch: epoch,
            video: video_hub.clone(),
            callbacks: idr_callbacks.clone(),
            queue: incoming_video.clone(),
            metrics: rx_metrics.clone(),
            reset: recv_hook,
            bulk: bulk_tx,
            datagrams,
            cancel: shutdown.clone(),
        });
        Ok(Self {
            mux,
            upgrade: None,
            control_rx: Mutex::new(control_rx),
            datagram_rx: Mutex::new(datagram_rx),
            conn,
            remote_id,
            control,
            video_hub,
            idr_callbacks,
            rx_metrics,
            incoming_video,
            receiver_reset_cb,
            bulk_rx: Mutex::new(bulk_rx),
            stats_tracker,
            abr_cursor: StdMutex::new(AbrMetricsCursor::default()),
            shutdown,
            tasks: Mutex::new(vec![
                control_write_task,
                bi_task,
                video_recv_task,
                dg_task,
                read_task,
            ]),
            force_relay_guard: None,
        })
    }

    /// Enqueues a Plane 0 control message non-blockingly and in order, for this connection's single
    /// sequential write task to write atomically:
    /// used by the receive pump to reply asynchronously with `Pong`, `SystemControlAck` and UIPI
    /// edge notifications, eliminating cross-plane deadlock, reordering and unbounded task pile-up.
    pub fn try_enqueue_control(&self, message: ControlMessage) -> bool {
        if self.shutdown.is_cancelled() || self.conn.close_reason().is_some() {
            return false;
        }
        self.mux.writer.enqueue(message)
    }

    /// Attaches the forced relay path guard; only connections whose forced relay dial completed
    /// carry one.
    pub(crate) fn attach_force_relay_guard(&mut self, guard: crate::force_relay::RelayOnlyGuard) {
        self.force_relay_guard = Some(guard);
    }

    /// Returns the real forced relay path state; `None` for connections without forced relay.
    pub fn force_relay_path_state(&self) -> Option<crate::force_relay::RelayOnlyState> {
        self.force_relay_guard.as_ref().map(|guard| guard.state())
    }

    /// Binds the legacy parameterless sender GoP break self-healing callback (triggered when any
    /// display breaks).
    ///
    /// Compatibility constraint: if `set_on_display_idr_needed` is also registered, the per-display
    /// callback takes priority and this one is no longer called;
    /// if a display is already waiting for an IDR at bind time, the callback fires once immediately
    /// to remove the setup race.
    pub fn set_on_idr_needed(&self, callback: IdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        *self
            .idr_callbacks
            .legacy
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
        if !self.video_hub.skipping_displays().is_empty() {
            immediate();
            self.video_hub.wake_all();
        }
    }

    /// Binds the sender self-healing callback that requests IDR precisely per display: a keyframe
    /// is requested only for the display (`display_id`) whose GoP broke,
    /// and a secondary display break never forces the primary to emit an IDR as well. Displays
    /// already waiting for an IDR at bind time are each resent once immediately.
    pub fn set_on_display_idr_needed(&self, callback: DisplayIdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        *self
            .idr_callbacks
            .per_display
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
        let skipping = self.video_hub.skipping_displays();
        for display_id in &skipping {
            immediate(*display_id);
        }
        if !skipping.is_empty() {
            self.video_hub.wake_all();
        }
    }

    /// Binds the immediate callback for receiver-side inbound video stream `StreamReset` /
    /// half-closed truncation, so the viewer can send `RequestIdr` within 0ms;
    /// the affected display is reported precisely via `StreamReset { display_id }` from
    /// `recv_video_event`.
    pub fn set_on_recv_stream_reset(&self, callback: IdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        *self
            .receiver_reset_cb
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
        if self.incoming_video.is_awaiting_idr_after_reset() {
            immediate();
        }
    }

    /// Pre-registers the `display_id` of a display the viewer just subscribed to, so if its first
    /// packet is lost and `RESET_STREAM`ed, self-healing can still be attributed precisely.
    pub fn register_expected_video_display(&self, display_id: u16) {
        self.incoming_video.register_display(display_id);
    }

    /// After unsubscribing a display (`UnsubscribeDisplay`), reclaims that `display_id`'s send and
    /// receive slots (idempotent),
    /// so an unsubscribed secondary display's waiting-for-IDR state does not keep nagging and
    /// leftover frames do not occupy buffer quota.
    pub fn release_display(&self, display_id: u16) {
        let _ = self.video_hub.release_display(display_id);
        self.incoming_video.release_display(display_id);
    }

    /// Returns the currently active Plane 2 send display slots (ascending).
    pub fn active_video_send_displays(&self) -> Vec<u16> {
        self.video_hub.active_displays()
    }

    /// Gets the cross-layer lock-free encode backpressure sampling token for a given display
    /// `display_id` (refreshed by default from this connection's slot state for that display;
    /// if a cross-session shared hub is bound via `set_video_backpressure_hub`, it automatically
    /// reflects the aggregated state of every active subscriber).
    pub fn video_send_backpressure_token(&self, display_id: u16) -> VideoSendBackpressureToken {
        self.video_hub.backpressure_token(display_id)
    }

    /// Returns the currently associated multi-subscriber display backpressure aggregation hub
    /// handle.
    pub fn video_backpressure_hub(&self) -> Arc<VideoDisplayBackpressureHub> {
        self.video_hub.backpressure_hub()
    }

    /// Binds every display send slot of this connection to the cross-session shared
    /// `VideoDisplayBackpressureHub`,
    /// so "upstream encode backpressure triggers only when every active subscribed session of the
    /// same `display_id` is backlogged > 25ms".
    pub fn set_video_backpressure_hub(&self, hub: Arc<VideoDisplayBackpressureHub>) {
        self.video_hub.set_backpressure_hub(hub);
    }

    /// Synchronously updates this connection's target video bitrate (kbps): applies immediately to
    /// the dynamic budget scaling of large 4K IDRs in existing and future display send slots.
    pub fn set_video_target_bitrate_kbps(&self, bitrate_kbps: u32) {
        self.video_hub.set_target_bitrate_kbps(bitrate_kbps);
    }

    /// Hands the encoder's authoritative multi-display allocation for this round to the send hub
    /// as-is, so both sides start and stop the same set of displays.
    ///
    /// Design constraint: callers must use the same snapshot returned by this `StreamBudget`
    /// reconfiguration, and the transport layer must not
    /// infer the primary display from arrival order; newly created slots also inherit that snapshot
    /// until the next authoritative reconfiguration.
    pub fn apply_video_display_budget(
        &self,
        assignment: &nndesk_domain::stream::DisplayBudgetAssignment,
    ) {
        self.video_hub.apply_display_budget(assignment);
    }

    /// Returns the currently synced target video bitrate (kbps; `0` when not set explicitly, in
    /// which case the send task drives it automatically from live QUIC `cwnd/srtt`).
    pub fn video_target_bitrate_kbps(&self) -> u32 {
        self.video_hub.target_bitrate_kbps()
    }

    /// Queries the live transport budget computed by a given active display send slot for a given
    /// pending frame (`None` when the slot does not exist yet).
    pub fn display_video_frame_budget(
        &self,
        display_id: u16,
        frame: &QueuedVideoFrame,
    ) -> Option<Duration> {
        self.video_hub.display_frame_budget(display_id, frame)
    }

    /// Returns the separate metrics of a given display send slot (`None` when the slot does not
    /// exist).
    pub fn display_video_queue_metrics(&self, display_id: u16) -> Option<VideoQueueMetrics> {
        self.video_hub.display_metrics(display_id)
    }

    /// Receives the next strongly typed Plane 2 video event (distinguishing a normal `Frame` from a
    /// stream interruption `StreamReset`).
    pub async fn recv_video_event(&self) -> Result<Option<VideoRecvEvent>, AppError> {
        Ok(self.incoming_video.pop_event().await)
    }

    /// Non-blockingly reads and clears the earliest pending inbound stream `StreamReset` signal.
    pub fn take_received_stream_reset(&self) -> Option<Option<u16>> {
        self.incoming_video.take_stream_reset()
    }

    /// Sends a repeated P-frame explicitly marked as a 1~2fps static desktop keepalive pulse
    /// (without lifting the ABR `IdleHold` idle freeze).
    pub async fn send_keepalive_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.enqueue_video_frame(header, payload, true)
    }

    /// Atomically samples the full network and video queue activity metrics used by
    /// `AbrController::observe_with_activity`.
    pub fn sample_abr_inputs(&self, host_in_keepalive_mode: bool) -> (AbrSample, AbrLinkActivity) {
        let (stats, rtt_ms_f32, delta_sent_packets, win_min, base_min, quic_path_id) = {
            let mut tracker = self
                .stats_tracker
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let stats = self.sample_active(&mut tracker);
            (
                stats,
                tracker.last_rtt_ms_f32(),
                tracker.last_delta_sent_packets(),
                tracker.window_min_rtt_ms(),
                tracker.baseline_min_rtt_ms(),
                tracker.active_path_id(),
            )
        };
        let qm = self.video_queue_metrics();
        let (delta_regular, delta_keepalive, delta_resets) = self
            .abr_cursor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .advance(&qm);
        let (effective_regular, effective_keepalive) = if host_in_keepalive_mode {
            (0, delta_regular.saturating_add(delta_keepalive))
        } else {
            (delta_regular, delta_keepalive)
        };
        let sample = AbrSample {
            stats,
            dropped_video_frames: qm.total_send_drops(),
            sampled_at: Instant::now(),
        };
        let activity = AbrLinkActivity {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_min_rtt_ms: win_min,
            baseline_min_rtt_ms: base_min,
            windows_source_rtt_ms: Some(rtt_ms_f32),
            quic_path_id,
            window_sent_packets: Some(delta_sent_packets),
            regular_video_frames_sent: effective_regular,
            keepalive_frames_sent: effective_keepalive,
            delta_stream_resets: delta_resets,
        };
        (sample, activity)
    }

    /// Returns the first-difference smoothed RTT jitter of the latest sample window (milliseconds,
    /// RFC 3550-style 1/16 exponential smoothing).
    pub fn rtt_jitter_ms(&self) -> f32 {
        self.stats_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_jitter_ms()
    }

    /// Returns the connection-level scheduling and congestion drop metrics aggregated over every
    /// Plane 2 display (including retired slots), for ABR and test observation.
    pub fn video_queue_metrics(&self) -> VideoQueueMetrics {
        let mut total = self.video_hub.aggregate_metrics();
        let rx = self
            .rx_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .metrics();
        total.accumulate(&rx);
        total
    }

    /// Returns a read-only reference to the underlying Iroh `Connection`, for upper layers to
    /// observe raw path events or diagnostics as needed.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Zero-copy synchronous enqueue of one owned video payload into the Plane 2 zero-backlog send
    /// queue dedicated to its `display_id`.
    ///
    /// Design and constraints:
    /// - each display has its own queue and send task, so secondary display keyframes/timeout
    ///   evictions never affect the primary's pending P-frames;
    /// - only a microsecond in-memory lock and a `Notify` wakeup are needed, with no async network
    ///   wait, so it can be called directly from the encoder bridge's blocking thread.
    pub fn try_enqueue_video_frame_owned(
        &self,
        header: VideoFrameHeader,
        payload: impl Into<Bytes>,
        is_keepalive: bool,
    ) -> Result<(), AppError> {
        let payload = payload.into();
        header.validate()?;
        if header.payload_len as usize != payload.len() {
            return Err(AppError::Protocol(ProtocolError::InvalidPayload {
                reason: format!(
                    "The video frame header declares length {} but the actual payload length is {}",
                    header.payload_len,
                    payload.len()
                ),
            }));
        }
        if self.shutdown.is_cancelled() || self.conn.close_reason().is_some() {
            return Err(AppError::Transport(
                "The connection is closed, so video frames cannot be sent".to_owned(),
            ));
        }

        let frame = QueuedVideoFrame {
            header,
            payload,
            enqueued_at: Instant::now(),
        };
        let evicted = self.video_hub.enqueue(frame, is_keepalive);
        if !evicted.is_empty() {
            debug!(
                display_id = header.display_id,
                dropped_count = evicted.len(),
                dropped_seqs = ?evicted,
                "Plane 2 屏幕专属零积压队列淘汰旧帧"
            );
        }
        Ok(())
    }

    /// Shared internal enqueue implementation (serving both regular video frames and static
    /// keepalive pulse frames).
    pub(crate) fn enqueue_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
        is_keepalive: bool,
    ) -> Result<(), AppError> {
        self.try_enqueue_video_frame_owned(*header, Bytes::copy_from_slice(payload), is_keepalive)
    }
}
