//! 单会话升级状态机。持续自适应维护重试，网络变化/手动请求可提前唤醒；撤销许可阻止过时切换。
//! @author kongweiguang

use crate::{
    multiplexer::IrohPeerTransport,
    multiplexer_sidecar::SidecarMux,
    p2p_upgrade_round::{RoundContext, nonce, receive, signal},
    quic_adapter::QuicConn,
    stats::{ConnectionStatsTracker, inspect_active_path_kind},
};
use futures_core::Stream as _;
use iroh::{
    TransportAddr, Watcher as _,
    endpoint::{PathEvent, PathEventStream},
};
use nndesk_application::{
    AppError,
    ports::transport::{PeerConnectionStats, PeerTransport},
};
use nndesk_domain::{P2pUpgradePhase, TransportPathKind};
use nndesk_protocol::{FEAT_OOB_P2P_UPGRADE, P2pUpgradeMessage as Signal};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};

/// 单轮升级总预算：信令、打洞、握手、切换与回退清理全部计入同一截止时间，
/// 保证「10s→30s→90s→300s」维护序列在控制流背压下仍有明确上界（审计 P1-07）。
const ROUND_BUDGET: Duration = Duration::from_secs(30);
/// 控制写端（切换/回退/中止信令）单次等待预算：超时即视为控制流不可用。
const CONTROL_WRITE_BUDGET: Duration = Duration::from_secs(5);
/// 网络变化最小重试冷却：VPN / 虚拟网卡 / 易变 IPv6 抖动不得反复重置维护进度（审计 P1-08）。
const NETWORK_CHANGE_MIN_COOLDOWN: Duration = Duration::from_secs(15);
/// Idle / Cooldown 等待期巡查原生直连接管的最短节拍，确保直连生效后及时清零历史退避预算。
const NATIVE_DIRECT_WAIT_RECONCILE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
pub struct OobUpgradeTimingConfig {
    /// 仅隔离环回端点可模拟中继触发条件，生产路径始终查询 Iroh。
    pub exercise_loopback_relay: bool,
    pub initial_delay: Duration,
    pub backoff: [Duration; 3],
    /// 连续失败超过三级退避后进入的长时间稳态维护间隔。
    pub maintenance_interval: Duration,
    pub direct_heartbeat_interval: Duration,
    pub direct_blackhole_timeout: Duration,
}
impl Default for OobUpgradeTimingConfig {
    /// 能力协商完成后快速首试，失败按 10s→30s→90s→300s 持续维护，永不永久停摆。
    fn default() -> Self {
        Self {
            exercise_loopback_relay: false,
            initial_delay: Duration::from_millis(1200),
            backoff: [10, 30, 90].map(Duration::from_secs),
            maintenance_interval: Duration::from_secs(300),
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
}

#[derive(Clone, Copy)]
struct UpgradePolicy {
    local_force_relay: bool,
    remote_bits: u64,
    revocation: u64,
}

impl UpgradePolicy {
    /// 双端能力与本机强制中继策略共同决定是否仍有升级资格。
    fn enabled(self) -> bool {
        !self.local_force_relay && self.remote_bits & FEAT_OOB_P2P_UPGRADE != 0
    }
}

/// 升级许可：携带策略代次，撤销后任何已排队切换栅栏与路由发布都立即失效。
#[derive(Clone)]
pub(crate) struct CutoverPermit {
    policy: tokio::sync::watch::Receiver<UpgradePolicy>,
    revocation: u64,
}

impl CutoverPermit {
    /// 在持锁发布临界区调用：策略被撤销或强制中继打开后立即返回 `None`。
    pub(crate) fn if_current<T>(&self, publish: impl FnOnce() -> T) -> Option<T> {
        let policy = self.policy.borrow();
        if !policy.enabled() || policy.revocation != self.revocation {
            return None;
        }
        Some(publish())
    }
}

struct State {
    stage: Mutex<Stage>,
    diagnostic: Mutex<String>,
}
enum Start {
    Manual,
    Offer(Signal),
}

/// 升级轮次正常收敛的两种结果：交付本端直连，或探测期间原生路径已直连接管。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RoundCompletion {
    Upgraded,
    NativeDirect,
}

/// 活跃路径三态分类：明确区分已选中直连、已选中中继与尚未选路的 `Connecting`。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ActivePathClass {
    Relay,
    Direct,
    Connecting,
}

/// 等待期路径观察结果：区分无变化、原生直连接管与直连回落中继，避免中继状态误报直连接管。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WaitingPathOutcome {
    Unchanged,
    NativeDirect,
    ReturnedToRelay,
}

impl WaitingPathOutcome {
    /// 返回该结果对应的准确诊断文案；无变化时不更新诊断，返回中继时绝不使用原生直连接管文案。
    fn diagnostic(self) -> Option<&'static str> {
        match self {
            Self::Unchanged => None,
            Self::NativeDirect => Some("原生直连接管；等待回退自动维护"),
            Self::ReturnedToRelay => Some("直连已回退中继；等待自动维护"),
        }
    }
}

/// 等待期路径观察器：记录最后一次稳定观察到的 Relay / Direct，
/// `Connecting` 瞬态不覆盖历史证据，确保 Direct 快速回落到 Relay 时仍能发现期间发生过原生直连接管。
#[derive(Clone, Copy, Debug, Default)]
struct WaitingPathTracker {
    last_observed: Option<ActivePathClass>,
}

impl WaitingPathTracker {
    /// 观察一次等待期路径并返回三态结果：当前 Direct 为原生接管，此前 Direct 且现在 Relay 为回落中继。
    fn observe(&mut self, active: ActivePathClass) -> WaitingPathOutcome {
        let previous = self.last_observed;
        if matches!(active, ActivePathClass::Relay | ActivePathClass::Direct) {
            self.last_observed = Some(active);
        }
        match (previous, active) {
            (_, ActivePathClass::Direct) => WaitingPathOutcome::NativeDirect,
            (Some(ActivePathClass::Direct), ActivePathClass::Relay) => {
                WaitingPathOutcome::ReturnedToRelay
            }
            _ => WaitingPathOutcome::Unchanged,
        }
    }

    /// 进入探测轮次或新的等待窗口时清空旧证据，避免跨轮次误收敛。
    fn reset(&mut self) {
        self.last_observed = None;
    }
}

/// 轮次结算后的统一调度结果：驱动失败预算、诊断文案、撤销信令与退避节奏。
struct RoundSettlement {
    reason: &'static str,
    started_direct: bool,
    send_abort: bool,
    reset_trigger: bool,
}
pub(crate) struct P2pUpgradeController {
    state: Arc<State>,
    start: mpsc::Sender<(Start, u64)>,
    signals: mpsc::Sender<Signal>,
    initiator: bool,
    force: bool,
    policy: tokio::sync::watch::Sender<UpgradePolicy>,
    mux: Arc<SidecarMux>,
    exercise_relay: bool,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// 将活跃路径类型与隔离演练开关归约为三态，禁止把 `Connecting` 误判为原生直连。
fn classify_active_path_kind(
    path_kind: TransportPathKind,
    exercise_relay: bool,
) -> ActivePathClass {
    if exercise_relay {
        return ActivePathClass::Relay;
    }
    match path_kind {
        TransportPathKind::Relay => ActivePathClass::Relay,
        TransportPathKind::DirectLan | TransportPathKind::DirectWan => ActivePathClass::Direct,
        TransportPathKind::Connecting => ActivePathClass::Connecting,
    }
}

/// 读取当前已选活跃路径并分类：仅将 `is_selected()` 的直连视为原生直连接管，
/// 未选中候选路径本身归约为 `Connecting`。
fn classify_active_path(session: &SidecarMux, exercise_relay: bool) -> ActivePathClass {
    classify_active_path_kind(inspect_active_path_kind(&session.primary), exercise_relay)
}

/// 判断当前是否仍处于可执行 OOB 升级的中继态。
fn is_relayed_now(session: &SidecarMux, exercise_relay: bool) -> bool {
    classify_active_path(session, exercise_relay) == ActivePathClass::Relay
}

/// 统一评估 `activate()` 两处切换栅栏检查点：
/// 已选直连返回 `NativeDirect` 成功收敛，已选中继继续，`Connecting` 视为本轮取消而非直连接管。
fn evaluate_activation_checkpoint(
    active: ActivePathClass,
) -> Result<Option<RoundCompletion>, AppError> {
    match active {
        ActivePathClass::Relay => Ok(None),
        ActivePathClass::Direct => Ok(Some(RoundCompletion::NativeDirect)),
        ActivePathClass::Connecting => Err(AppError::Cancelled("原生路径连接中".into())),
    }
}

/// 对端点当前通告地址做确定性签名：只有真实集合变化才算一次网络变化。
fn address_signature(addr: &iroh::EndpointAddr) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut items: Vec<String> = addr.addrs.iter().map(ToString::to_string).collect();
    items.sort_unstable();
    items.dedup();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    items.hash(&mut hasher);
    hasher.finish()
}

/// 网络变化是否已过最小冷却：冷却期内只合并通知，不改写维护节拍。
fn network_change_allowed(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|previous| {
        now.saturating_duration_since(previous) >= NETWORK_CHANGE_MIN_COOLDOWN
    })
}

/// 等待期重试状态的可变视图：把失败计数、触发文案与下一轮时刻打包，
/// 避免收敛函数参数膨胀，同时保持 actor 局部变量的所有权不变。
struct WaitingRetryBudget<'a> {
    failures: &'a mut usize,
    trigger: &'a mut &'static str,
    next: &'a mut Instant,
}

/// 等待期原生直连接管收敛：清零旧失败预算与退避节拍，将下一轮恢复为自动首试，
/// 避免未来回退 Relay 时继承历史惩罚；`initial_delay` 至少保留 1ms 防止 `next` 立即过期空转。
fn converge_waiting_retry_budget(
    budget: WaitingRetryBudget<'_>,
    now: Instant,
    initial_delay: Duration,
) {
    *budget.failures = 0;
    *budget.trigger = "自动首试";
    *budget.next = now + initial_delay.max(Duration::from_millis(1));
}

/// 在 Idle / Cooldown 等待期统一观察路径并执行收敛：
/// 只有等待阶段才消费路径证据；Active round 由 `RoundCompletion::NativeDirect` 结算负责。
fn reconcile_waiting_path(
    stage: Stage,
    tracker: &mut WaitingPathTracker,
    active: ActivePathClass,
    budget: WaitingRetryBudget<'_>,
    now: Instant,
    initial_delay: Duration,
) -> WaitingPathOutcome {
    if !matches!(stage, Stage::Idle | Stage::Cooldown) {
        return WaitingPathOutcome::Unchanged;
    }
    let outcome = tracker.observe(active);
    if matches!(
        outcome,
        WaitingPathOutcome::NativeDirect | WaitingPathOutcome::ReturnedToRelay
    ) {
        converge_waiting_retry_budget(budget, now, initial_delay);
    }
    outcome
}

/// 将等待期路径结果写入诊断文案：仅 NativeDirect / ReturnedToRelay 更新，且各自使用准确措辞。
fn update_waiting_path_diagnostic(diagnostic: &Mutex<String>, outcome: WaitingPathOutcome) {
    if let Some(message) = outcome.diagnostic() {
        *diagnostic.lock().unwrap() = message.to_owned();
    }
}

/// 将路径事件映射为等待期可观察的活跃路径分类；Selected 事件优先使用事件携带地址,
/// 避免事件已经回落到 Relay 后再用当前快照丢失刚才发生的 Direct 选路。
fn classify_path_event(
    event: &PathEvent,
    session: &SidecarMux,
    exercise_relay: bool,
) -> ActivePathClass {
    match event {
        PathEvent::Selected { remote_addr, .. } => {
            let kind = match remote_addr {
                TransportAddr::Ip(addr) => crate::stats::classify_ip_path_kind(addr.ip()),
                TransportAddr::Relay(_) => TransportPathKind::Relay,
                _ => TransportPathKind::Connecting,
            };
            classify_active_path_kind(kind, exercise_relay)
        }
        _ => classify_active_path(session, exercise_relay),
    }
}

/// 拉取下一条路径事件供 `select!` 竞争；流结束返回 `None`，调用方须关闭该分支避免立即就绪空转。
async fn next_path_event(stream: &mut std::pin::Pin<Box<PathEventStream>>) -> Option<PathEvent> {
    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}

/// 创建等待期巡检节拍：必须持久持有并设置 `MissedTickBehavior::Delay`，
/// 防止其他高优先级分支 `continue` 时反复重建 timer 导致巡检饥饿。
fn waiting_path_reconcile_interval() -> tokio::time::Interval {
    let mut interval = tokio::time::interval(NATIVE_DIRECT_WAIT_RECONCILE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// 原生直连接管：提升撤销代次，令已排队或被占用的切换许可立即失效，
/// 防止过时 `WriteOp::Cutover` 在回退前安装直连写端（审计 P1-09）。
fn revoke_pending_cutover(policy: &tokio::sync::watch::Sender<UpgradePolicy>) {
    policy.send_modify(|policy| {
        policy.revocation = policy.revocation.wrapping_add(1);
    });
}

/// 统一结算升级轮次结果。
///
/// 设计原因：原生直连接管意味着目标已收敛，不得按错误累加 `failures` 或发送 `Abort`，
/// 否则后续从直连回退到 Relay 时会陷入 30s/90s/300s 长退避；策略撤销导致的失败不计入预算。
fn settle_round_result(
    result: Result<RoundCompletion, AppError>,
    failures: &mut usize,
    policy_enabled: bool,
) -> RoundSettlement {
    match result {
        Ok(RoundCompletion::NativeDirect) => {
            *failures = 0;
            RoundSettlement {
                reason: "原生直连接管",
                started_direct: true,
                send_abort: false,
                reset_trigger: true,
            }
        }
        Ok(RoundCompletion::Upgraded) => {
            *failures = 0;
            RoundSettlement {
                reason: "直连回退",
                started_direct: true,
                send_abort: false,
                reset_trigger: true,
            }
        }
        Err(err) => {
            if policy_enabled {
                *failures = failures.saturating_add(1);
            }
            RoundSettlement {
                reason: upgrade_failure_reason(&err),
                started_direct: false,
                send_abort: true,
                reset_trigger: false,
            }
        }
    }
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
        let (policy, mut policy_rx) = tokio::sync::watch::channel(UpgradePolicy {
            local_force_relay: force,
            remote_bits: 0,
            revocation: 0,
        });
        let state = Arc::new(State {
            stage: Mutex::new(Stage::Idle),
            diagnostic: Mutex::new(String::new()),
        });
        let actor = state.clone();
        let session = mux.clone();
        let exercise_relay = timing.exercise_loopback_relay;
        // 演员任务内部需要引用同一 watch 发送端提升撤销代次，因此克隆而非移入。
        let policy_in_task = policy.clone();
        let task = tokio::spawn(async move {
            let mut owned_sidecar = None;
            let run = async {
                let mut failures = 0usize;
                let mut rounds = 0u64;
                let mut trigger: &'static str = "首次自动";
                let mut next = Instant::now() + timing.initial_delay;
                let mut previous_policy = *policy_rx.borrow();
                let mut recent: VecDeque<u64> = VecDeque::new();
                let mut addresses = ctx.endpoint.read().unwrap().endpoint.watch_addr();
                // 先消费初始快照，避免未初始化 watcher 的 updated/changed 立即就绪导致空转。
                let mut seen_address_signature = address_signature(&addresses.get());
                let mut last_network_change: Option<Instant> = None;
                let mut network_generation = ctx.endpoint.read().unwrap().stun.generation();
                let _ = network_generation.borrow_and_update();
                let mut watching = true;
                let mut watching_generation = true;
                let mut waiting_paths = WaitingPathTracker::default();
                let mut wait_reconcile = waiting_path_reconcile_interval();
                let mut path_events = Box::pin(session.primary.path_events());
                let mut watching_paths = true;
                loop {
                    let current_policy = *policy_rx.borrow_and_update();
                    if current_policy.enabled()
                        && (!previous_policy.enabled()
                            || current_policy.revocation != previous_policy.revocation)
                    {
                        // 能力刚协商完成或策略恢复：不等待完整首轮延迟，快速发起一次。
                        let fast = timing.initial_delay.min(Duration::from_millis(400));
                        next = next.min(Instant::now() + fast);
                        if current_policy.revocation != previous_policy.revocation {
                            failures = 0;
                            trigger = "策略恢复";
                        }
                    }
                    previous_policy = current_policy;

                    let (offer, reserved_revocation, requested_trigger) = tokio::select! {
                        changed = addresses.updated(), if watching && initiator && !force => {
                            watching = changed.is_ok();
                            let signature = address_signature(&addresses.get());
                            let effective = signature != seen_address_signature;
                            if effective {
                                seen_address_signature = signature;
                            }
                            // 全部条件共用同一冷却：等效重复通知与抖动会被自然合并，
                            // 不会反复把维护进度拉回早期档位（审计 P1-08）。
                            if watching
                                && effective
                                && rounds > 0
                                && network_change_allowed(last_network_change, Instant::now())
                            {
                                last_network_change = Some(Instant::now());
                                next = Instant::now();
                                trigger = "网络地址变化";
                            }
                            continue;
                        }
                        changed = network_generation.changed(), if initiator && watching_generation => {
                            watching_generation = changed.is_ok();
                            if watching_generation
                                && rounds > 0
                                && network_change_allowed(last_network_change, Instant::now())
                            {
                                last_network_change = Some(Instant::now());
                                next = Instant::now();
                                trigger = "网络观测变化";
                            }
                            continue;
                        }
                        changed = policy_rx.changed() => {
                            if changed.is_err() { break; }
                            continue;
                        }
                        request = starts.recv() => match request {
                            Some((Start::Manual, revocation)) => {
                                // 人工重试立即清零指数退避，下一次失败重新从快速档开始。
                                failures = 0;
                                (None, Some(revocation), Some("手动重试"))
                            }
                            Some((Start::Offer(msg), revocation)) => (Some(msg), Some(revocation), Some("对端发起")),
                            None => break,
                        },
                        _ = wait_reconcile.tick(), if policy_rx.borrow().enabled() => {
                            let stage = *actor.stage.lock().unwrap();
                            let active = classify_active_path(&session, exercise_relay);
                            let now = Instant::now();
                            let outcome = reconcile_waiting_path(
                                stage,
                                &mut waiting_paths,
                                active,
                                WaitingRetryBudget {
                                    failures: &mut failures,
                                    trigger: &mut trigger,
                                    next: &mut next,
                                },
                                now,
                                timing.initial_delay,
                            );
                            update_waiting_path_diagnostic(&actor.diagnostic, outcome);
                            continue;
                        }
                        event = next_path_event(&mut path_events), if watching_paths && policy_rx.borrow().enabled() => {
                            let Some(event) = event else {
                                watching_paths = false;
                                continue;
                            };
                            let stage = *actor.stage.lock().unwrap();
                            let active = classify_path_event(&event, &session, exercise_relay);
                            let now = Instant::now();
                            let outcome = reconcile_waiting_path(
                                stage,
                                &mut waiting_paths,
                                active,
                                WaitingRetryBudget {
                                    failures: &mut failures,
                                    trigger: &mut trigger,
                                    next: &mut next,
                                },
                                now,
                                timing.initial_delay,
                            );
                            update_waiting_path_diagnostic(&actor.diagnostic, outcome);
                            continue;
                        }
                        _ = tokio::time::sleep_until(next), if initiator && policy_rx.borrow().enabled() => {
                            let now = Instant::now();
                            let mut stage = actor.stage.lock().unwrap();
                            let active = classify_active_path(&session, exercise_relay);
                            let outcome = reconcile_waiting_path(
                                *stage,
                                &mut waiting_paths,
                                active,
                                WaitingRetryBudget {
                                    failures: &mut failures,
                                    trigger: &mut trigger,
                                    next: &mut next,
                                },
                                now,
                                timing.initial_delay,
                            );
                            if !matches!(outcome, WaitingPathOutcome::Unchanged) {
                                drop(stage);
                                update_waiting_path_diagnostic(&actor.diagnostic, outcome);
                                continue;
                            }
                            if !policy_rx.borrow().enabled()
                                || !matches!(*stage, Stage::Idle | Stage::Cooldown)
                                || active != ActivePathClass::Relay
                            {
                                drop(stage);
                                next = now + Duration::from_millis(250);
                                continue;
                            }
                            *stage = Stage::Probing;
                            waiting_paths.reset();
                            (None, None, Some(if failures == 0 { "自动首试" } else { "维护重试" }))
                        }
                    };

                    let id = offer
                        .as_ref()
                        .map(nonce)
                        .unwrap_or_else(|| uuid::Uuid::new_v4().as_u128() as u64);
                    let policy_snapshot = *policy_rx.borrow_and_update();
                    if !policy_snapshot.enabled()
                        || reserved_revocation
                            .is_some_and(|generation| generation != policy_snapshot.revocation)
                        || !is_relayed_now(&session, exercise_relay)
                        || recent.contains(&id)
                    {
                        *actor.stage.lock().unwrap() = Stage::Cooldown;
                        let stage = *actor.stage.lock().unwrap();
                        let active = classify_active_path(&session, exercise_relay);
                        let now = Instant::now();
                        let outcome = reconcile_waiting_path(
                            stage,
                            &mut waiting_paths,
                            active,
                            WaitingRetryBudget {
                                failures: &mut failures,
                                trigger: &mut trigger,
                                next: &mut next,
                            },
                            now,
                            timing.initial_delay,
                        );
                        if matches!(outcome, WaitingPathOutcome::Unchanged) {
                            next = now + Duration::from_millis(250);
                        }
                        update_waiting_path_diagnostic(&actor.diagnostic, outcome);
                        continue;
                    }
                    if let Some(reason) = requested_trigger {
                        trigger = reason;
                    }
                    if recent.len() == 32 {
                        recent.pop_front();
                    }
                    recent.push_back(id);
                    rounds += 1;
                    *actor.diagnostic.lock().unwrap() = format!("第{rounds}轮 {trigger} 探测中");
                    let permit = CutoverPermit {
                        policy: policy_rx.clone(),
                        revocation: policy_snapshot.revocation,
                    };
                    let round = async {
                        // 只给探测/握手/切换前阶段设总预算：成功接管后的 `serve` 必须持续整个直连会话，
                        // 绝不能被维护周期截断（审计 P1-07）。
                        let sidecar = tokio::time::timeout(
                            ROUND_BUDGET,
                            ctx.establish(
                                &session,
                                &mut rx,
                                crate::p2p_upgrade_round::EstablishParams {
                                    id,
                                    failures,
                                    remote_features: policy_snapshot.remote_bits,
                                    offer,
                                },
                                || {
                                    *actor.stage.lock().unwrap() = Stage::Handshaking;
                                },
                            ),
                        )
                        .await
                        .map_err(|_| AppError::Timeout("升级探测与握手超出总预算".into()))??;
                        owned_sidecar = Some(sidecar.0.clone());
                        activate(
                            &session, &actor, &mut rx, id, initiator, sidecar, &timing, permit,
                        )
                        .await
                    };
                    let result = tokio::select! {
                        biased;
                        _ = wait_for_revocation(&mut policy_rx, policy_snapshot.revocation) => {
                            Err(AppError::Cancelled("升级许可已撤销".into()))
                        }
                        _ = native_direct(&session, exercise_relay) => {
                            Ok(RoundCompletion::NativeDirect)
                        }
                        result = round => result,
                    };
                    if matches!(&result, Ok(RoundCompletion::NativeDirect)) {
                        // 无论由 watcher 还是 activate 检查点发现原生直连，都统一撤销已排队切换许可（审计 P1-09）。
                        revoke_pending_cutover(&policy_in_task);
                    }
                    restore_primary(&session, owned_sidecar.as_deref());
                    *actor.stage.lock().unwrap() = Stage::Cooldown;
                    match tokio::time::timeout(
                        CONTROL_WRITE_BUDGET,
                        session
                            .writer
                            .submit(crate::control_writer::WriteOp::Failback(id)),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            tracing::warn!(%err, "无法恢复主控制流");
                            break;
                        }
                        Err(_) => {
                            tracing::warn!(
                                "恢复主控制流超出预算，控制写端已背压，停止自动升级等待会话重建"
                            );
                            break;
                        }
                    }
                    let policy_enabled = policy_rx.borrow().enabled();
                    let settlement = settle_round_result(result, &mut failures, policy_enabled);
                    if settlement.send_abort {
                        let _ = tokio::time::timeout(
                            CONTROL_WRITE_BUDGET,
                            signal(
                                &session,
                                Signal::Abort {
                                    session_nonce: id,
                                    reason: "升级轮次结束".into(),
                                },
                            ),
                        )
                        .await;
                    }
                    if settlement.reset_trigger {
                        trigger = "自动首试";
                    }
                    let (reason, started_direct) = (settlement.reason, settlement.started_direct);
                    if let Some(sidecar) = owned_sidecar.as_ref() {
                        sidecar.close(b"failback").await;
                    }
                    owned_sidecar = None;
                    let delay = if started_direct {
                        timing.backoff[0].min(Duration::from_secs(3))
                    } else if failures == 0 {
                        timing.initial_delay.min(Duration::from_secs(1))
                    } else {
                        timing
                            .backoff
                            .get(failures.saturating_sub(1))
                            .copied()
                            .unwrap_or(timing.maintenance_interval)
                    };
                    let retry = if policy_rx.borrow().enabled() {
                        if !initiator {
                            "等待对端发起".to_owned()
                        } else if delay >= Duration::from_secs(1) {
                            format!("{}秒后继续维护复查，地址变化可提前", delay.as_secs())
                        } else {
                            format!("{}毫秒后继续重试", delay.as_millis())
                        }
                    } else {
                        "策略已撤销自动升级".to_owned()
                    };
                    let summary = format!("第{rounds}轮 {reason}；{retry}");
                    tracing::info!(%summary, "直连路径状态");
                    *actor.diagnostic.lock().unwrap() = format!("{reason}；{retry}");
                    next = Instant::now() + delay;
                }
            };
            tokio::select! {
                _ = run => (),
                _ = session.cancel.cancelled() => (),
                _ = session.primary.closed() => (),
            }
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

    /// 对端能力缺失时优先报告不可用，避免旧端点展示无效入口；持续维护期间保持冷却而非永久耗尽。
    pub(crate) fn phase(&self) -> P2pUpgradePhase {
        if !self.policy.borrow().enabled() {
            return P2pUpgradePhase::Unavailable;
        }
        match *self.state.stage.lock().unwrap() {
            Stage::Idle => P2pUpgradePhase::Idle,
            Stage::Probing | Stage::Handshaking => P2pUpgradePhase::Probing,
            Stage::ActiveDirect => P2pUpgradePhase::UpgradedDirect,
            Stage::Cooldown => P2pUpgradePhase::Cooldown,
        }
    }
    /// 能力、连接存活与阶段在预留轮次时共同检查。
    fn reserve(&self, start: Start) -> bool {
        let mut stage = self.state.stage.lock().unwrap();
        let policy = *self.policy.borrow();
        if self.force
            || !policy.enabled()
            || self.mux.cancel.is_cancelled()
            || self.mux.primary.close_reason().is_some()
            || (matches!(start, Start::Manual) && !is_relayed_now(&self.mux, self.exercise_relay))
            || !matches!(*stage, Stage::Idle | Stage::Cooldown)
        {
            return false;
        }
        if self.start.try_send((start, policy.revocation)).is_err() {
            return false;
        }
        *stage = Stage::Probing;
        true
    }
    /// 只有主动端允许人工触发。
    pub(crate) fn trigger(&self) -> bool {
        self.initiator && self.reserve(Start::Manual)
    }
    /// 初始强制中继是拨号约束，远端消息不能覆盖；运行时附加约束由 watch 唤醒并提升撤销代次。
    pub(crate) fn force_relay(&self, enabled: bool) {
        self.update_policy(|policy| policy.local_force_relay = self.force || enabled);
    }
    /// 仅在本端能力帧实际通告后记录对端能力位，避免单边启用。
    pub(crate) fn remote_capabilities(&self, bits: u64) {
        self.update_policy(|policy| policy.remote_bits = bits);
    }
    /// 即使撤销后立即恢复，代次也确保运行中的旧轮次被取消。
    fn update_policy(&self, update: impl FnOnce(&mut UpgradePolicy)) {
        self.policy.send_if_modified(|policy| {
            let previous = *policy;
            update(policy);
            if previous.enabled() && !policy.enabled() {
                policy.revocation = policy.revocation.wrapping_add(1);
            }
            previous.local_force_relay != policy.local_force_relay
                || previous.remote_bits != policy.remote_bits
        });
    }
}

/// 将失败原因压缩为可展示的脱敏短语，避免在遥测中泄露地址或冗长底层文本。
fn upgrade_failure_reason(err: &AppError) -> &'static str {
    match err {
        AppError::Cancelled(reason) if reason.contains("强制中继") || reason.contains("撤销") => {
            "策略撤销"
        }
        AppError::Cancelled(reason) if reason.contains("原生直连") => "原生直连接管",
        AppError::Cancelled(_) => "本轮取消",
        AppError::Timeout(_) => "探测或握手超时",
        AppError::InvalidState(_) => "候选或信令无效",
        AppError::Transport(_) => "传输验证失败",
        _ => "升级未完成",
    }
}

/// 忽略无害的重复或附加能力变化，只在资格真正撤销时结束当前轮次。
async fn wait_for_revocation(
    policy: &mut tokio::sync::watch::Receiver<UpgradePolicy>,
    revocation: u64,
) {
    loop {
        let current = *policy.borrow_and_update();
        if !current.enabled() || current.revocation != revocation {
            return;
        }
        if policy.changed().await.is_err() {
            return;
        }
    }
}

/// 原生路径连续稳定两次后才取消侧车升级，避免短暂选路波动打断探测。
async fn native_direct(session: &SidecarMux, exercise: bool) {
    if exercise {
        std::future::pending::<()>().await;
    }
    let mut direct = false;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let current = matches!(
            inspect_active_path_kind(&session.primary),
            TransportPathKind::DirectLan | TransportPathKind::DirectWan
        );
        if current && direct {
            return;
        }
        direct = current;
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

/// 两侧均消费同代次的主流栅栏并核验许可后才交付直连业务，保留本轮套接字用于回退。
#[allow(clippy::too_many_arguments)]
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
    permit: CutoverPermit,
) -> Result<RoundCompletion, AppError> {
    let (sidecar, stream, recv) = sidecar;
    permit
        .if_current(|| ())
        .ok_or_else(|| AppError::Cancelled("升级许可已撤销".into()))?;
    if let Some(completion) = evaluate_activation_checkpoint(classify_active_path(
        session,
        timing.exercise_loopback_relay,
    ))? {
        return Ok(completion);
    }
    let connection = sidecar.connection().clone();
    let epoch = if initiator {
        (session.route.snapshot().0 + 1) as u32
    } else {
        marker(rx, id).await?
    };
    // 切换栅栏写入同样必须有界：控制流背压时不得无限期占住本轮。
    tokio::time::timeout(
        CONTROL_WRITE_BUDGET,
        session
            .writer
            .submit(crate::control_writer::WriteOp::Cutover {
                nonce: id,
                epoch,
                stream,
                connection: connection.clone(),
                permit: permit.clone(),
            }),
    )
    .await
    .map_err(|_| AppError::Timeout("切换栅栏写入超出预算".into()))??;
    if initiator && marker(rx, id).await? != epoch {
        return Err(AppError::InvalidState("切换代次不匹配".into()));
    }
    if let Some(completion) = evaluate_activation_checkpoint(classify_active_path(
        session,
        timing.exercise_loopback_relay,
    ))? {
        return Ok(completion);
    }
    permit
        .if_current(|| session.switch(QuicConn::Noq(connection)))
        .ok_or_else(|| AppError::Cancelled("升级许可已撤销".into()))?;
    *state.stage.lock().unwrap() = Stage::ActiveDirect;
    session.serve(&sidecar, id, recv, timing).await;
    Ok(RoundCompletion::Upgraded)
}

/// 同一主控制流上的消息类型和轮号必须同时匹配。
async fn marker(rx: &mut mpsc::Receiver<Signal>, id: u64) -> Result<u32, AppError> {
    match receive(rx, id).await? {
        Signal::DirectSwitchReady { switch_epoch, .. } => Ok(switch_epoch),
        _ => Err(AppError::InvalidState("缺少主流切换栅栏".into())),
    }
}

impl IrohPeerTransport {
    /// 端点已绑定本地策略，此处仅记录对端实际通告的能力位。
    pub fn configure_p2p_upgrade(&self, bits: u64) {
        if let Some(actor) = &self.upgrade {
            actor.remote_capabilities(bits);
        }
    }
    /// 业务接收泵只投递信令，网络等待完全由单飞 actor 持有。
    pub fn handle_p2p_upgrade_signal(&self, msg: Signal) {
        if let Some(actor) = &self.upgrade
            && actor.policy.borrow().enabled()
        {
            if matches!(msg, Signal::Offer { .. } | Signal::TraversalV2Offer { .. }) {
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
    /// 采样路由、阶段来自当前会话，供 HUD 与 ABR 共用；中继冷却期附带最近一次脱敏原因。
    pub(crate) fn sample_active(
        &self,
        tracker: &mut ConnectionStatsTracker,
    ) -> PeerConnectionStats {
        let (epoch, conn) = self.mux.route.snapshot();
        let mut stats = tracker.sample_route(&conn, epoch);
        stats.p2p_upgrade_phase = self.p2p_upgrade_phase();
        // 强制中转的界面状态必须来自底层真实选路，绝不能只按拨号开关声称“已中转”。
        if let Some(state) = self.force_relay_path_state() {
            let note = match state {
                crate::force_relay::RelayOnlyState::BackupIpPath => {
                    Some("强制中转降级：底层已出现备用直连路径")
                }
                crate::force_relay::RelayOnlyState::Violated => {
                    Some("强制中转失效：已检测到直连业务并断开连接")
                }
                crate::force_relay::RelayOnlyState::RelayOnly
                | crate::force_relay::RelayOnlyState::Finished => None,
            };
            if let Some(note) = note {
                stats.p2p_diagnostics = if stats.p2p_diagnostics.is_empty() {
                    note.to_owned()
                } else {
                    format!("{note} · {}", stats.p2p_diagnostics)
                };
            }
        }
        if let Some(actor) = &self.upgrade
            && stats.path_kind == TransportPathKind::Relay
            && stats.p2p_upgrade_phase != P2pUpgradePhase::UpgradedDirect
        {
            let diagnostic = actor.state.diagnostic.lock().unwrap().clone();
            if !diagnostic.is_empty() {
                stats.p2p_diagnostics = format!("{} · {diagnostic}", stats.p2p_diagnostics);
            }
        }
        stats
    }
}

#[cfg(test)]
#[path = "../tests/unit/p2p_upgrade_actor.rs"]
mod tests;
