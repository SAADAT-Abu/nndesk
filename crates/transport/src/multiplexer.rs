//! 四平面 QUIC 复用器（`IrohPeerTransport`）：
//! - Plane 0（优先级 100）：最高优可靠控制 Bi-Stream（4 字节长度前缀 + `postcard`，未知扩展变体安全跳过）；
//! - Plane 1（QUIC Datagrams）：高频鼠标移动 / Opus 音频 / RTT 探测，不阻塞控制流；
//! - Plane 2（优先级 50/30）：按 `display_id` 独立分槽的 GoP 保序 Uni-Stream + 零积压队列 + 按屏 IDR 自愈；
//! - Plane 3（优先级 -10）：低优独立批量 Bi-Streams（文件传输 / 端口映射 / 远端终端）。
//!
//! `PeerTransport` trait 实现与关闭流程拆分在 `multiplexer_peer.rs`。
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

/// 基于单条 Iroh `Connection` 的四平面 QUIC 复用传输适配器。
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
    /// 强制中转连接的路径监视守卫；非强制中转连接严格为 `None`。
    pub(crate) force_relay_guard: Option<crate::force_relay::RelayOnlyGuard>,
}

impl IrohPeerTransport {
    /// 主动端（`connect`）初始化四平面复用器：立即建立高优先级 Plane 0 控制流并写入首字节路由标签。
    pub async fn from_initiator(
        conn: Connection,
        video_config: VideoQueueConfig,
        deadline: ShutdownDeadline,
    ) -> Result<Self, AppError> {
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err(AppError::Timeout(
                "初始化 Plane 0 控制流前已超过截止时间".to_owned(),
            ));
        }
        let (mut send, recv) = tokio::time::timeout(remaining, conn.open_bi())
            .await
            .map_err(|_| AppError::Timeout("打开 Plane 0 控制流超时".to_owned()))?
            .map_err(|err| AppError::Transport(format!("打开 Plane 0 控制流失败：{err}")))?;
        let _ = send.set_priority(CONTROL_STREAM_PRIORITY);
        tokio::time::timeout(
            deadline.remaining().max(Duration::from_millis(50)),
            send.write_all(&[STREAM_TAG_CONTROL]),
        )
        .await
        .map_err(|_| AppError::Timeout("写入 Plane 0 控制流标识超时".to_owned()))?
        .map_err(|err| AppError::Transport(format!("写入 Plane 0 控制流标识失败：{err}")))?;

        let control = ControlPlane::ready(send, recv);
        Self::spawn_with_control(conn, control, video_config)
    }

    /// 被动端（`accept`）初始化四平面复用器：后台分派器自动识别首条控制流与后续批量子流。
    pub fn from_acceptor(
        conn: Connection,
        video_config: VideoQueueConfig,
    ) -> Result<Self, AppError> {
        let control = ControlPlane::pending();
        Self::spawn_with_control(conn, control, video_config)
    }

    /// 组装四平面状态并拉起后台 Bi-Stream 路由、按屏分槽视频发送枢纽与视频接收协作任务。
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

    /// 非阻塞有序入队一条 Plane 0 控制消息，交由本连接唯一顺序写协程原子写出：
    /// 供接收泵异步回复 `Pong`、`SystemControlAck` 与 UIPI 边沿通知，消除跨平面死锁、乱序与无界任务堆积。
    pub fn try_enqueue_control(&self, message: ControlMessage) -> bool {
        if self.shutdown.is_cancelled() || self.conn.close_reason().is_some() {
            return false;
        }
        self.mux.writer.enqueue(message)
    }

    /// 附加强制中转路径守卫；只有强制中转拨号完成的连接才会携带。
    pub(crate) fn attach_force_relay_guard(&mut self, guard: crate::force_relay::RelayOnlyGuard) {
        self.force_relay_guard = Some(guard);
    }

    /// 返回强制中转路径真实状态；非强制中转连接为 `None`。
    pub fn force_relay_path_state(&self) -> Option<crate::force_relay::RelayOnlyState> {
        self.force_relay_guard.as_ref().map(|guard| guard.state())
    }

    /// 绑定旧版无参发送端 GoP 断链自愈回调（任一屏幕断链即触发）。
    ///
    /// 兼容约束：若同时注册了 `set_on_display_idr_needed`，按屏回调优先，本回调不再被调用；
    /// 若绑定瞬间已有屏幕处于等待 IDR 状态，将立即触发一次回调消除建链竞态。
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

    /// 绑定按屏幕精确索要 IDR 的发送端自愈回调：仅为 GoP 断链的那块屏幕（`display_id`）请求关键帧，
    /// 副屏断链绝不再连带强制主屏重出 IDR。绑定瞬间已在等待 IDR 的屏幕会逐个立即补发一次。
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

    /// 绑定接收端入站视频流 `StreamReset` / 半截断开即时回调，供主控端 0ms 下发 `RequestIdr`；
    /// 受影响屏幕通过 `recv_video_event` 的 `StreamReset { display_id }` 精确上报。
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

    /// 预注册主控端刚发起订阅的屏幕 `display_id`，使该屏首包丢失并被 `RESET_STREAM` 时仍能精确归因自愈。
    pub fn register_expected_video_display(&self, display_id: u16) {
        self.incoming_video.register_display(display_id);
    }

    /// 退订屏幕（`UnsubscribeDisplay`）后回收该 `display_id` 的发送槽位与接收槽位（幂等），
    /// 防止已退订副屏的等待 IDR 状态持续催促或残留帧占用缓冲配额。
    pub fn release_display(&self, display_id: u16) {
        let _ = self.video_hub.release_display(display_id);
        self.incoming_video.release_display(display_id);
    }

    /// 返回当前活跃的 Plane 2 发送屏幕槽位（升序）。
    pub fn active_video_send_displays(&self) -> Vec<u16> {
        self.video_hub.active_displays()
    }

    /// 获取指定屏幕 `display_id` 的跨层无锁编码背压采样令牌（默认按本连接该屏幕槽位状态刷新；
    /// 若通过 `set_video_backpressure_hub` 绑定了跨会话共享中心，则自动反映全部活跃订阅者的聚合状态）。
    pub fn video_send_backpressure_token(&self, display_id: u16) -> VideoSendBackpressureToken {
        self.video_hub.backpressure_token(display_id)
    }

    /// 返回当前关联的多订阅者屏幕背压聚合中心句柄。
    pub fn video_backpressure_hub(&self) -> Arc<VideoDisplayBackpressureHub> {
        self.video_hub.backpressure_hub()
    }

    /// 将本连接全部屏幕发送槽位绑定至跨会话共享的 `VideoDisplayBackpressureHub`，
    /// 实现“仅当同一 `display_id` 的全部活跃订阅会话均积压 > 25ms 时才触发上游编码背压”。
    pub fn set_video_backpressure_hub(&self, hub: Arc<VideoDisplayBackpressureHub>) {
        self.video_hub.set_backpressure_hub(hub);
    }

    /// 同步更新本连接视频目标码率（kbps）：立即作用于现有及后续新建屏幕发送槽位的大体积 4K IDR 动态预算缩放。
    pub fn set_video_target_bitrate_kbps(&self, bitrate_kbps: u32) {
        self.video_hub.set_target_bitrate_kbps(bitrate_kbps);
    }

    /// 将编码端本轮权威多屏分配原样交给发送枢纽，保证两侧启停同一批显示器。
    ///
    /// 设计约束：调用方必须使用 `StreamBudget` 本次重配返回的同一个快照，不能在传输层
    /// 再按到达顺序推算主屏；新建槽位也会继承该快照直至下一次权威重配。
    pub fn apply_video_display_budget(
        &self,
        assignment: &nndesk_domain::stream::DisplayBudgetAssignment,
    ) {
        self.video_hub.apply_display_budget(assignment);
    }

    /// 返回当前已同步的视频目标码率（kbps，未显式设置时为 `0`，由发送协程按实时 QUIC `cwnd/srtt` 自动驱动）。
    pub fn video_target_bitrate_kbps(&self) -> u32 {
        self.video_hub.target_bitrate_kbps()
    }

    /// 查询指定活跃屏幕发送槽位针对给定待发帧计算出的实时传输预算（槽位尚未创建时返回 `None`）。
    pub fn display_video_frame_budget(
        &self,
        display_id: u16,
        frame: &QueuedVideoFrame,
    ) -> Option<Duration> {
        self.video_hub.display_frame_budget(display_id, frame)
    }

    /// 返回指定屏幕发送槽位的独立指标（槽位不存在时为 `None`）。
    pub fn display_video_queue_metrics(&self, display_id: u16) -> Option<VideoQueueMetrics> {
        self.video_hub.display_metrics(display_id)
    }

    /// 接收下一条强类型 Plane 2 视频事件（区分正常 `Frame` 与流中断 `StreamReset`）。
    pub async fn recv_video_event(&self) -> Result<Option<VideoRecvEvent>, AppError> {
        Ok(self.incoming_video.pop_event().await)
    }

    /// 非阻塞读取并清除最早挂起的入站流 `StreamReset` 信号。
    pub fn take_received_stream_reset(&self) -> Option<Option<u16>> {
        self.incoming_video.take_stream_reset()
    }

    /// 发送一帧显式标记为 1~2fps 静态桌面保活脉冲的重复 P 帧（不解除 ABR `IdleHold` 空闲冻结态）。
    pub async fn send_keepalive_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.enqueue_video_frame(header, payload, true)
    }

    /// 原子采样供 `AbrController::observe_with_activity` 使用的完整网络与视频队列活动指标。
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

    /// 返回最近采样窗口的 RTT 一阶差分平滑抖动（毫秒，RFC 3550 风格 1/16 指数平滑）。
    pub fn rtt_jitter_ms(&self) -> f32 {
        self.stats_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_jitter_ms()
    }

    /// 返回 Plane 2 全部屏幕（含已退役槽位）聚合后的连接级调度与拥塞丢帧指标，供 ABR 与测试观测。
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

    /// 返回底层 Iroh `Connection` 的只读引用，供上层按需观测原始路径事件或诊断信息。
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// 零拷贝同步入队一帧所有权视频载荷至其 `display_id` 专属的 Plane 2 零积压发送队列。
    ///
    /// 设计原因与约束：
    /// - 每块屏幕拥有独立队列与发送协程，副屏关键帧/超时淘汰绝不波及主屏待发 P 帧；
    /// - 仅需微秒级内存锁与 `Notify` 唤醒，无任何网络异步等待，可在编码桥接阻塞线程中直接调用。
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
                    "视频帧头声明长度 {} 与实际载荷长度 {} 不一致",
                    header.payload_len,
                    payload.len()
                ),
            }));
        }
        if self.shutdown.is_cancelled() || self.conn.close_reason().is_some() {
            return Err(AppError::Transport(
                "连接已关闭，无法继续发送视频帧".to_owned(),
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

    /// 内部共享入队实现（同时服务常规视频帧与静态保活脉冲帧）。
    pub(crate) fn enqueue_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
        is_keepalive: bool,
    ) -> Result<(), AppError> {
        self.try_enqueue_video_frame_owned(*header, Bytes::copy_from_slice(payload), is_keepalive)
    }
}
