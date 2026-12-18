//! 热切换共享路由与直连入站泵，原有批量流始终保留打开时的连接。@author kongweiguang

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

/// 计算旁路直连的失活阈值：短阈值保持原值快速回退，长阈值按 RTT 放宽但封顶 4 秒。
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

/// 仅在 QUIC 入站计数增长时按套接字真实收包时刻续期，计数未变不续期，租约撤销则终止监测。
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

/// 到达或超过失活阈值即判定失效，精确覆盖阈值时刻的边界。
pub(crate) fn direct_inactivity_reached(
    last_seen: tokio::time::Instant,
    timeout: std::time::Duration,
    now: tokio::time::Instant,
) -> bool {
    now >= last_seen + timeout
}

/// 以入站 QUIC 计数监测静默丢包，失活截止时刻独立于发包节拍，避免超时后再等一轮心跳。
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
        // 先核对该连接的入站计数，再按套接字收包时间续期，避免轮询间隔和调度延迟叠加。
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

/// 路由代次等待竞争的统一结果：区分被代次切换中断的操作与正常完成的操作。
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
    /// 初次绑定使用零代次，之后每次路径变更都单调递增。
    pub(crate) fn new(conn: Connection) -> Self {
        let (epoch_tx, _) = tokio::sync::watch::channel(0);
        Self {
            state: Arc::new(RwLock::new((0, QuicConn::Iroh(conn)))),
            epoch_tx: Arc::new(epoch_tx),
        }
    }
    /// 快照在任何网络等待前释放锁。
    pub(crate) fn snapshot(&self) -> (u64, QuicConn) {
        self.state.read().unwrap().clone()
    }
    /// 仅读取当前路由代次，供显示槽位入队时在不克隆连接的前提下标记帧所属 epoch。
    pub(crate) fn epoch(&self) -> u64 {
        self.state.read().unwrap().0
    }
    /// 在同一写锁内发布新路由与代次并广播 watch 信号，确保 `snapshot` 与代次等待者观察顺序一致，
    /// 避免先观察到新代次后等待旧代次而空转的竞态。
    pub(crate) fn publish(&self, conn: QuicConn) -> u64 {
        let mut state = self.state.write().unwrap();
        let epoch = state.0 + 1;
        *state = (epoch, conn);
        self.epoch_tx.send_replace(epoch);
        epoch
    }
    /// 等待路由代次相对 `known_epoch` 发生变化；若调用时已经变化则立即返回，
    /// 供阻塞中的视频打开流、预算等待和写入统一用 `select!` 竞争中断。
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

/// 在路由代次变化时立即丢弃阻塞操作并返回 `RouteChanged`。
/// 设计原因：旧链路 QUIC 拥塞会让 `open_uni`、发送预算等待或受守卫写入长时间挂起，
/// 单纯依赖内部轮询或超时会延迟路径切换；统一竞争 watch 代次信号可在 epoch 变化瞬间恢复发送循环。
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
    /// 发布新路由代次并同步隔离全部活跃显示队列，再唤醒发送协程。
    /// 设计取舍：即时 IDR 回调完全收归发送循环的 `SenderIdrDemandState::begin_cycle`，
    /// 因为 route watch 会让阻塞中的 open_uni/budget/write 微秒级回到循环顶部；
    /// 这里不再重复 `callbacks.fire`，避免与发送循环 epoch reset 双发 IDR 请求。
    pub(crate) fn switch(&self, conn: QuicConn) -> u64 {
        // 回调槽位由 VideoSendHub 的发送协程持有并在 begin_cycle 触发；
        // SidecarMux 保留该字段以兼容组合根构造，但 switch 不再直接 fire。
        let _ = &self.callbacks;
        let epoch = self.route.publish(conn);
        self.video.reset_backlogs_for_epoch(epoch);
        self.video.wake_all();
        epoch
    }

    /// 直连读泵与失活监测共用同一轮旁路租约，关闭直连不会关闭主流队列。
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

/// 单条路径退出只终结自身接收泵，主路径仍负责会话终态。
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
