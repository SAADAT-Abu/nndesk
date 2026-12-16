//! 单会话升级状态机。自动轮次受限，手动请求直接唤醒等待中的 actor。@author kongweiguang

use crate::{
    multiplexer::IrohPeerTransport,
    multiplexer_sidecar::SidecarMux,
    p2p_upgrade_round::{RoundContext, nonce, receive, signal},
    quic_adapter::QuicConn,
    stats::{ConnectionStatsTracker, inspect_connection_path},
};
use nndesk_application::{
    AppError,
    ports::transport::{PeerConnectionStats, PeerTransport},
};
use nndesk_domain::{P2pUpgradePhase, TransportPathKind};
use nndesk_protocol::{FEAT_OOB_P2P_UPGRADE, P2pUpgradeMessage as Signal};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};

#[derive(Clone, Debug)]
pub struct OobUpgradeTimingConfig {
    /// 仅隔离环回端点可模拟中继触发条件，生产路径始终查询 Iroh。
    pub exercise_loopback_relay: bool,
    pub initial_delay: Duration,
    pub backoff: [Duration; 3],
    pub direct_heartbeat_interval: Duration,
    pub direct_blackhole_timeout: Duration,
}
impl Default for OobUpgradeTimingConfig {
    /// 让出 Iroh 的首轮原生 QNT，随后最多追加三次重试。
    fn default() -> Self {
        Self {
            exercise_loopback_relay: false,
            initial_delay: Duration::from_millis(4500),
            backoff: [20, 60, 180].map(Duration::from_secs),
            direct_heartbeat_interval: Duration::from_millis(250),
            direct_blackhole_timeout: Duration::from_millis(1500),
        }
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Idle,
    Probing,
    Handshaking,
    ActiveDirect,
    Cooldown,
    Exhausted,
}
struct State {
    stage: Mutex<Stage>,
    enabled: AtomicBool,
}
enum Start {
    Manual,
    Offer(Signal),
}
pub(crate) struct P2pUpgradeController {
    state: Arc<State>,
    start: mpsc::Sender<Start>,
    signals: mpsc::Sender<Signal>,
    initiator: bool,
    force: bool,
    policy: tokio::sync::watch::Sender<bool>,
    mux: Arc<SidecarMux>,
    exercise_relay: bool,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// 只在显式隔离环回测试中替代 Iroh 的实时路径判断。
fn is_relayed_now(session: &SidecarMux, exercise_relay: bool) -> bool {
    exercise_relay
        || inspect_connection_path(&session.primary).path_kind == TransportPathKind::Relay
}

impl P2pUpgradeController {
    /// 在端点生成会话时捕获身份与策略，演员生命周期受主连接关闭令牌约束。
    pub(crate) fn start(
        mux: Arc<SidecarMux>,
        ctx: RoundContext,
        initiator: bool,
        force: bool,
        timing: OobUpgradeTimingConfig,
    ) -> Self {
        let (start, mut starts) = mpsc::channel(1);
        let (signals, mut rx) = mpsc::channel(16);
        let (policy, mut policy_rx) = tokio::sync::watch::channel(force);
        let state = Arc::new(State {
            stage: Mutex::new(Stage::Idle),
            enabled: AtomicBool::new(false),
        });
        let actor = state.clone();
        let session = mux.clone();
        let exercise_relay = timing.exercise_loopback_relay;
        let task = tokio::spawn(async move {
            let mut owned_sidecar = None;
            let run = async {
                let mut attempts = 0usize;
                let mut failures = 0usize;
                let mut next = Instant::now() + timing.initial_delay;
                loop {
                    let offer = tokio::select! {
                        request=starts.recv()=>match request {Some(Start::Manual)=>None,Some(Start::Offer(msg))=>Some(msg),None=>break},
                        _=tokio::time::sleep_until(next),if initiator && !force && attempts<4=>{
                            let mut stage=actor.stage.lock().unwrap();
                            let relay = is_relayed_now(&session, exercise_relay);
                            if *policy_rx.borrow() || !actor.enabled.load(Ordering::Acquire) || !matches!(*stage,Stage::Idle|Stage::Cooldown) || !relay {
                                next=Instant::now()+Duration::from_millis(250);continue;
                            }
                            *stage=Stage::Probing;attempts+=1;None
                        }
                    };
                    let id = offer
                        .as_ref()
                        .map(nonce)
                        .unwrap_or_else(|| uuid::Uuid::new_v4().as_u128() as u64);
                    let round = async {
                        let sidecar = ctx
                            .establish(&session, &mut rx, id, failures, offer, || {
                                *actor.stage.lock().unwrap() = Stage::Handshaking;
                            })
                            .await?;
                        owned_sidecar = Some(sidecar.0.clone());
                        activate(&session, &actor, &mut rx, id, initiator, sidecar, &timing).await
                    };
                    let result = tokio::select! { biased;
                        _ = policy_rx.wait_for(|forced|*forced) => Err(AppError::Cancelled("已切换为强制中继".into())),
                        result = round => result,
                    };
                    restore_primary(&session, owned_sidecar.as_deref());
                    *actor.stage.lock().unwrap() = if result.is_err() && attempts >= 4 {
                        Stage::Exhausted
                    } else {
                        Stage::Cooldown
                    };
                    if let Err(err) = session
                        .writer
                        .submit(crate::control_writer::WriteOp::Failback(id))
                        .await
                    {
                        tracing::warn!(%err,"无法恢复主控制流");
                        break;
                    }
                    if let Err(err) = result {
                        tracing::debug!(%err,"带外升级轮次结束");
                        failures += 1;
                        let _ = signal(
                            &session,
                            Signal::Abort {
                                session_nonce: id,
                                reason: "升级轮次结束".into(),
                            },
                        )
                        .await;
                    } else {
                        failures = 0;
                        attempts = 0;
                    }
                    if let Some(sidecar) = owned_sidecar.as_ref() {
                        sidecar.close(b"failback").await;
                    }
                    owned_sidecar = None;
                    next = Instant::now() + timing.backoff[attempts.saturating_sub(1).min(2)];
                }
            };
            tokio::select! {_=run=>(),_=session.cancel.cancelled()=>(),_=session.primary.closed()=>()}
            *actor.stage.lock().unwrap() = Stage::Idle;
            restore_primary(&session, owned_sidecar.as_deref());
            if let Some(sidecar) = owned_sidecar {
                sidecar.close(b"session closed").await;
            }
        });
        Self {
            state,
            start,
            signals,
            initiator,
            force,
            policy,
            mux,
            exercise_relay,
            task: tokio::sync::Mutex::new(Some(task)),
        }
    }
    /// 多个关闭请求共享同一次 join；预算耗尽时仍等待中止析构以保证端口已释放。
    pub(crate) async fn join(
        &self,
        deadline: nndesk_application::ShutdownDeadline,
    ) -> Result<(), AppError> {
        let mut slot = self.task.lock().await;
        let Some(task) = slot.as_mut() else {
            return Ok(());
        };
        let result = match tokio::time::timeout(deadline.remaining(), &mut *task).await {
            Ok(result) => result.map_err(|err| AppError::Transport(err.to_string())),
            Err(_) => {
                task.abort();
                let _ = task.await;
                restore_primary(&self.mux, None);
                Err(AppError::Timeout("等待直连升级任务关闭超时".into()))
            }
        };
        *slot = None;
        result
    }

    /// 对端能力缺失时优先报告不可用，避免旧端点展示无效入口。
    pub(crate) fn phase(&self) -> P2pUpgradePhase {
        if !self.state.enabled.load(Ordering::Acquire) {
            return P2pUpgradePhase::Unavailable;
        }
        match *self.state.stage.lock().unwrap() {
            Stage::Idle => P2pUpgradePhase::Idle,
            Stage::Probing | Stage::Handshaking => P2pUpgradePhase::Probing,
            Stage::ActiveDirect => P2pUpgradePhase::UpgradedDirect,
            Stage::Cooldown => P2pUpgradePhase::Cooldown,
            Stage::Exhausted => P2pUpgradePhase::Exhausted,
        }
    }
    /// 能力、连接存活与阶段在预留轮次时共同检查。
    fn reserve(&self, start: Start) -> bool {
        let mut stage = self.state.stage.lock().unwrap();
        if self.force
            || *self.policy.borrow()
            || !self.state.enabled.load(Ordering::Acquire)
            || self.mux.cancel.is_cancelled()
            || self.mux.primary.close_reason().is_some()
            || (matches!(start, Start::Manual) && !is_relayed_now(&self.mux, self.exercise_relay))
            || !matches!(*stage, Stage::Idle | Stage::Cooldown | Stage::Exhausted)
        {
            return false;
        }
        if self.start.try_send(start).is_err() {
            return false;
        }
        *stage = Stage::Probing;
        true
    }
    /// 只有主动端允许人工触发。
    pub(crate) fn trigger(&self) -> bool {
        self.initiator && self.reserve(Start::Manual)
    }
    /// 初始强制中继是拨号约束，远端消息不能覆盖；运行时附加约束由 watch 唤醒。
    pub(crate) fn force_relay(&self, enabled: bool) {
        self.policy.send_replace(self.force || enabled);
    }
}

/// 先终止直连 I/O 并恢复主路由，让排空等待不阻塞业务回退。
fn restore_primary(
    session: &SidecarMux,
    sidecar: Option<&crate::oob_quic_sidecar::DirectQuicSidecar>,
) {
    if let Some(sidecar) = sidecar {
        sidecar.connection().close(0u32.into(), b"failback");
    }
    if matches!(session.route.snapshot().1, QuicConn::Noq(_)) {
        session.switch(QuicConn::Iroh(session.primary.clone()));
    }
}

/// 两侧均消费同代次的主流栅栏后才交付直连业务，并保留本轮套接字的收包时间用于回退。
async fn activate(
    session: &SidecarMux,
    state: &State,
    rx: &mut mpsc::Receiver<Signal>,
    id: u64,
    initiator: bool,
    sidecar: (
        Arc<crate::oob_quic_sidecar::DirectQuicSidecar>,
        noq::SendStream,
        noq::RecvStream,
    ),
    timing: &OobUpgradeTimingConfig,
) -> Result<(), AppError> {
    let (sidecar, stream, recv) = sidecar;
    if !is_relayed_now(session, timing.exercise_loopback_relay) {
        return Err(AppError::Cancelled("原生直连已就绪".into()));
    }
    let connection = sidecar.connection().clone();
    let epoch = if initiator {
        (session.route.snapshot().0 + 1) as u32
    } else {
        marker(rx, id).await?
    };
    session
        .writer
        .submit(crate::control_writer::WriteOp::Cutover {
            nonce: id,
            epoch,
            stream,
            connection: connection.clone(),
        })
        .await?;
    if initiator && marker(rx, id).await? != epoch {
        return Err(AppError::InvalidState("切换代次不匹配".into()));
    }
    if !is_relayed_now(session, timing.exercise_loopback_relay) {
        return Err(AppError::Cancelled("原生直连已就绪".into()));
    }
    session.switch(QuicConn::Noq(connection));
    *state.stage.lock().unwrap() = Stage::ActiveDirect;
    session.serve(&sidecar, id, recv, timing).await;
    Ok(())
}

/// 同一主控制流上的消息类型和轮号必须同时匹配。
async fn marker(rx: &mut mpsc::Receiver<Signal>, id: u64) -> Result<u32, AppError> {
    match receive(rx, id).await? {
        Signal::DirectSwitchReady { switch_epoch, .. } => Ok(switch_epoch),
        _ => Err(AppError::InvalidState("缺少主流切换栅栏".into())),
    }
}

impl IrohPeerTransport {
    /// 端点已绑定本地策略，此处仅启用对端实际通告的能力。
    pub fn configure_p2p_upgrade(&self, bits: u64) {
        if let Some(actor) = &self.upgrade {
            actor
                .state
                .enabled
                .store(bits & FEAT_OOB_P2P_UPGRADE != 0, Ordering::Release);
        }
    }
    /// 业务接收泵只投递信令，网络等待完全由单飞 actor 持有。
    pub fn handle_p2p_upgrade_signal(&self, msg: Signal) {
        if let Some(actor) = &self.upgrade
            && actor.state.enabled.load(Ordering::Acquire)
            && !actor.force
        {
            if matches!(msg, Signal::Offer { .. }) {
                if !actor.initiator {
                    actor.reserve(Start::Offer(msg));
                }
            } else if matches!(actor.phase(), P2pUpgradePhase::Probing) {
                let _ = actor.signals.try_send(msg);
            }
        }
    }
    /// 只关闭直连，供链路复位与运行态验证共用。
    pub fn close_direct_path(&self) -> bool {
        if let (_, QuicConn::Noq(conn)) = self.mux.route.snapshot() {
            conn.close(0u32.into(), b"reset direct path");
            true
        } else {
            false
        }
    }
    /// 采样路由、阶段来自当前会话，供 HUD 与 ABR 共用。
    pub(crate) fn sample_active(
        &self,
        tracker: &mut ConnectionStatsTracker,
    ) -> PeerConnectionStats {
        let (epoch, conn) = self.mux.route.snapshot();
        let mut stats = tracker.sample_route(&conn, epoch);
        stats.p2p_upgrade_phase = self.p2p_upgrade_phase();
        stats
    }
}
