//! Per-session upgrade state machine. Continuously retries adaptive maintenance; network
//! changes/manual requests can wake it early, and a revocation permit blocks stale cutovers.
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

/// Total budget for one upgrade round: signalling, hole punching, handshake, cutover and fallback
/// cleanup all count toward the same deadline,
/// so the "10s->30s->90s->300s" maintenance sequence still has a clear upper bound under control
/// stream backpressure (audit P1-07).
const ROUND_BUDGET: Duration = Duration::from_secs(30);
/// Per-wait budget of the control writer (cutover/fallback/abort signalling): a timeout means the
/// control stream is unavailable.
const CONTROL_WRITE_BUDGET: Duration = Duration::from_secs(5);
/// Minimum retry cooldown after a network change: VPN / virtual adapter / volatile IPv6 jitter must
/// not keep resetting maintenance progress (audit P1-08).
const NETWORK_CHANGE_MIN_COOLDOWN: Duration = Duration::from_secs(15);
/// Minimum tick for checking native direct takeover during Idle / Cooldown waits, so the historical
/// backoff budget is cleared promptly once direct takes effect.
const NATIVE_DIRECT_WAIT_RECONCILE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
pub struct OobUpgradeTimingConfig {
    /// Only isolated loopback endpoints may simulate the relay trigger condition; the production
    /// path always queries Iroh.
    pub exercise_loopback_relay: bool,
    pub initial_delay: Duration,
    pub backoff: [Duration; 3],
    /// Long steady-state maintenance interval entered after consecutive failures exceed three
    /// backoff levels.
    pub maintenance_interval: Duration,
    pub direct_heartbeat_interval: Duration,
    pub direct_blackhole_timeout: Duration,
}
impl Default for OobUpgradeTimingConfig {
    /// Tries quickly right after capability negotiation, and on failure keeps maintaining at
    /// 10s->30s->90s->300s, never stopping permanently.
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
    /// Both sides' capabilities and the local forced relay policy together decide whether upgrades
    /// are still eligible.
    fn enabled(self) -> bool {
        !self.local_force_relay && self.remote_bits & FEAT_OOB_P2P_UPGRADE != 0
    }
}

/// Upgrade permit: carries the policy generation, and once revoked every queued cutover fence and
/// route publication becomes invalid immediately.
#[derive(Clone)]
pub(crate) struct CutoverPermit {
    policy: tokio::sync::watch::Receiver<UpgradePolicy>,
    revocation: u64,
}

impl CutoverPermit {
    /// Called inside the publication critical section while holding the lock: returns `None`
    /// immediately once the policy is revoked or forced relay is turned on.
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

/// The two normal outcomes of an upgrade round: this side's direct path is delivered, or the native
/// path took over directly during probing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RoundCompletion {
    Upgraded,
    NativeDirect,
}

/// Three-state classification of the active path: clearly distinguishes a selected direct path, a
/// selected relay and the not-yet-selected `Connecting`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ActivePathClass {
    Relay,
    Direct,
    Connecting,
}

/// Path observation result during waits: distinguishes no change, native direct takeover and direct
/// falling back to relay, so a relay state is never reported as a direct takeover.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WaitingPathOutcome {
    Unchanged,
    NativeDirect,
    ReturnedToRelay,
}

impl WaitingPathOutcome {
    /// Returns the exact diagnostic text for this result; no change does not update diagnostics,
    /// and a return to relay never uses the native direct takeover text.
    fn diagnostic(self) -> Option<&'static str> {
        match self {
            Self::Unchanged => None,
            Self::NativeDirect => {
                Some("Native direct took over; waiting for the fallback automatic maintenance")
            }
            Self::ReturnedToRelay => {
                Some("Direct fell back to relay; waiting for automatic maintenance")
            }
        }
    }
}

/// Path observer during waits: records the last stably observed Relay / Direct;
/// the `Connecting` transient does not overwrite historical evidence, so when Direct quickly falls
/// back to Relay a native direct takeover in between is still noticed.
#[derive(Clone, Copy, Debug, Default)]
struct WaitingPathTracker {
    last_observed: Option<ActivePathClass>,
}

impl WaitingPathTracker {
    /// Observes the path once during a wait and returns the three-state result: Direct now means
    /// native takeover, Direct before and Relay now means fell back to relay.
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

    /// Clears old evidence when entering a probe round or a new wait window, avoiding false
    /// convergence across rounds.
    fn reset(&mut self) {
        self.last_observed = None;
    }
}

/// Unified scheduling result after a round is settled: drives the failure budget, diagnostic text,
/// revocation signalling and backoff pace.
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

/// Reduces the active path type and the isolation drill switch to three states, never treating
/// `Connecting` as native direct.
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

/// Reads and classifies the currently selected active path: only a direct path with `is_selected()`
/// counts as a native direct takeover,
/// and unselected candidate paths themselves reduce to `Connecting`.
fn classify_active_path(session: &SidecarMux, exercise_relay: bool) -> ActivePathClass {
    classify_active_path_kind(inspect_active_path_kind(&session.primary), exercise_relay)
}

/// Returns whether the connection is still in a relay state where the OOB upgrade can run.
fn is_relayed_now(session: &SidecarMux, exercise_relay: bool) -> bool {
    classify_active_path(session, exercise_relay) == ActivePathClass::Relay
}

/// Evaluates both cutover fence checkpoints of `activate()` uniformly:
/// a selected direct path returns `NativeDirect` as successful convergence, a selected relay
/// continues, and `Connecting` counts as this round being cancelled rather than a direct takeover.
fn evaluate_activation_checkpoint(
    active: ActivePathClass,
) -> Result<Option<RoundCompletion>, AppError> {
    match active {
        ActivePathClass::Relay => Ok(None),
        ActivePathClass::Direct => Ok(Some(RoundCompletion::NativeDirect)),
        ActivePathClass::Connecting => {
            Err(AppError::Cancelled("Connecting on the native path".into()))
        }
    }
}

/// Deterministically signs the endpoint's currently announced addresses: only a real change of the
/// set counts as a network change.
fn address_signature(addr: &iroh::EndpointAddr) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut items: Vec<String> = addr.addrs.iter().map(ToString::to_string).collect();
    items.sort_unstable();
    items.dedup();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    items.hash(&mut hasher);
    hasher.finish()
}

/// Whether a network change has passed the minimum cooldown: during the cooldown notifications are
/// only merged without rewriting the maintenance pace.
fn network_change_allowed(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|previous| {
        now.saturating_duration_since(previous) >= NETWORK_CHANGE_MIN_COOLDOWN
    })
}

/// Mutable view of the retry state during waits: bundles the failure count, trigger text and next
/// round time,
/// keeping the convergence function's parameter list small while the actor's local variables keep
/// their ownership.
struct WaitingRetryBudget<'a> {
    failures: &'a mut usize,
    trigger: &'a mut &'static str,
    next: &'a mut Instant,
}

/// Native direct takeover convergence during waits: clears the old failure budget and backoff pace
/// and restores the next round to the automatic first try,
/// so a later fallback to Relay does not inherit historical penalties; `initial_delay` keeps at
/// least 1ms so `next` does not expire immediately and spin.
fn converge_waiting_retry_budget(
    budget: WaitingRetryBudget<'_>,
    now: Instant,
    initial_delay: Duration,
) {
    *budget.failures = 0;
    *budget.trigger = "Automatic first try";
    *budget.next = now + initial_delay.max(Duration::from_millis(1));
}

/// Observes the path and runs convergence uniformly during Idle / Cooldown waits:
/// only the wait stage consumes path evidence; an active round is settled by
/// `RoundCompletion::NativeDirect`.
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

/// Writes the wait-stage path result into the diagnostic text: only NativeDirect / ReturnedToRelay
/// update it, each with its exact wording.
fn update_waiting_path_diagnostic(diagnostic: &Mutex<String>, outcome: WaitingPathOutcome) {
    if let Some(message) = outcome.diagnostic() {
        *diagnostic.lock().unwrap() = message.to_owned();
    }
}

/// Maps path events to the active path classification observable during waits; Selected events
/// prefer the address carried by the event,
/// so after the event has already fallen back to Relay, the current snapshot does not lose the
/// Direct selection that just happened.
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

/// Pulls the next path event to race in `select!`; returns `None` when the stream ends, and the
/// caller must close that branch to avoid an immediately ready spin.
async fn next_path_event(stream: &mut std::pin::Pin<Box<PathEventStream>>) -> Option<PathEvent> {
    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}

/// Creates the wait-stage patrol tick: it must be held persistently with
/// `MissedTickBehavior::Delay`,
/// so other high-priority branches doing `continue` do not keep rebuilding the timer and starve the
/// patrol.
fn waiting_path_reconcile_interval() -> tokio::time::Interval {
    let mut interval = tokio::time::interval(NATIVE_DIRECT_WAIT_RECONCILE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// Native direct takeover: raises the revocation generation so queued or occupied cutover permits
/// become invalid immediately,
/// preventing a stale `WriteOp::Cutover` from installing the direct writer before the fallback
/// (audit P1-09).
fn revoke_pending_cutover(policy: &tokio::sync::watch::Sender<UpgradePolicy>) {
    policy.send_modify(|policy| {
        policy.revocation = policy.revocation.wrapping_add(1);
    });
}

/// Settles the upgrade round result uniformly.
///
/// Design: a native direct takeover means the target has converged, so `failures` must not be
/// incremented as an error and `Abort` must not be sent,
/// otherwise a later fallback from direct to Relay would fall into the 30s/90s/300s long backoff;
/// failures caused by policy revocation do not count toward the budget.
fn settle_round_result(
    result: Result<RoundCompletion, AppError>,
    failures: &mut usize,
    policy_enabled: bool,
) -> RoundSettlement {
    match result {
        Ok(RoundCompletion::NativeDirect) => {
            *failures = 0;
            RoundSettlement {
                reason: "Native direct took over",
                started_direct: true,
                send_abort: false,
                reset_trigger: true,
            }
        }
        Ok(RoundCompletion::Upgraded) => {
            *failures = 0;
            RoundSettlement {
                reason: "Direct fallback",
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
    /// Captures the identity and policy when the endpoint creates the session, and the actor's
    /// lifetime is bound by the main connection's close token.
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
        // The actor task needs to reference the same watch sender to raise the revocation
        // generation, so it is cloned rather than moved.
        let policy_in_task = policy.clone();
        let task = tokio::spawn(async move {
            let mut owned_sidecar = None;
            let run = async {
                let mut failures = 0usize;
                let mut rounds = 0u64;
                let mut trigger: &'static str = "First automatic";
                let mut next = Instant::now() + timing.initial_delay;
                let mut previous_policy = *policy_rx.borrow();
                let mut recent: VecDeque<u64> = VecDeque::new();
                let mut addresses = ctx.endpoint.read().unwrap().endpoint.watch_addr();
                // Consumes the initial snapshot first, so an uninitialized watcher's
                // updated/changed being immediately ready does not cause a spin.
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
                        // Capabilities just negotiated or the policy restored: start one round
                        // quickly without waiting for the full first-round delay.
                        let fast = timing.initial_delay.min(Duration::from_millis(400));
                        next = next.min(Instant::now() + fast);
                        if current_policy.revocation != previous_policy.revocation {
                            failures = 0;
                            trigger = "Policy restored";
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
                            // All conditions share the same cooldown: equivalent repeated
                            // notifications and jitter are merged naturally,
                            // without repeatedly pulling maintenance progress back to the early
                            // tiers (audit P1-08).
                            if watching
                                && effective
                                && rounds > 0
                                && network_change_allowed(last_network_change, Instant::now())
                            {
                                last_network_change = Some(Instant::now());
                                next = Instant::now();
                                trigger = "Network address changed";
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
                                trigger = "Network observation changed";
                            }
                            continue;
                        }
                        changed = policy_rx.changed() => {
                            if changed.is_err() { break; }
                            continue;
                        }
                        request = starts.recv() => match request {
                            Some((Start::Manual, revocation)) => {
                                // A manual retry clears the exponential backoff immediately, so the
                                // next failure starts again from the fast tier.
                                failures = 0;
                                (None, Some(revocation), Some("Manual retry"))
                            }
                            Some((Start::Offer(msg), revocation)) => (Some(msg), Some(revocation), Some("Peer initiated")),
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
                            (None, None, Some(if failures == 0 { "Automatic first try" } else { "Maintenance retry" }))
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
                    *actor.diagnostic.lock().unwrap() =
                        format!("Round {rounds}: {trigger} probing");
                    let permit = CutoverPermit {
                        policy: policy_rx.clone(),
                        revocation: policy_snapshot.revocation,
                    };
                    let round = async {
                        // A total budget is only set for the stages before
                        // probing/handshake/cutover: `serve` after a successful takeover must last
                        // the whole direct session,
                        // and must never be cut short by the maintenance period (audit P1-07).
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
                        .map_err(|_| {
                            AppError::Timeout(
                                "Upgrade probing and handshake exceeded the total budget".into(),
                            )
                        })??;
                        owned_sidecar = Some(sidecar.0.clone());
                        activate(
                            &session, &actor, &mut rx, id, initiator, sidecar, &timing, permit,
                        )
                        .await
                    };
                    let result = tokio::select! {
                        biased;
                        _ = wait_for_revocation(&mut policy_rx, policy_snapshot.revocation) => {
                            Err(AppError::Cancelled("The upgrade permit was revoked".into()))
                        }
                        _ = native_direct(&session, exercise_relay) => {
                            Ok(RoundCompletion::NativeDirect)
                        }
                        result = round => result,
                    };
                    if matches!(&result, Ok(RoundCompletion::NativeDirect)) {
                        // Whether native direct is found by the watcher or an activate checkpoint,
                        // queued cutover permits are revoked uniformly (audit P1-09).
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
                                    reason: "Upgrade round finished".into(),
                                },
                            ),
                        )
                        .await;
                    }
                    if settlement.reset_trigger {
                        trigger = "Automatic first try";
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
                            "Waiting for the peer to initiate".to_owned()
                        } else if delay >= Duration::from_secs(1) {
                            format!(
                                "Maintenance recheck continues in {} seconds; address changes can bring it forward",
                                delay.as_secs()
                            )
                        } else {
                            format!("Retrying again in {} milliseconds", delay.as_millis())
                        }
                    } else {
                        "The policy revoked the automatic upgrade".to_owned()
                    };
                    let summary = format!("Round {rounds}: {reason}; {retry}");
                    tracing::info!(%summary, "直连路径状态");
                    *actor.diagnostic.lock().unwrap() = format!("{reason}; {retry}");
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
    /// Multiple close requests share the same join; when the budget runs out it still waits for the
    /// abort destructor so the port is guaranteed released.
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
                Err(AppError::Timeout(
                    "Timed out waiting for the direct upgrade task to close".into(),
                ))
            }
        };
        *slot = None;
        result
    }

    /// When peer capabilities are missing, unavailability is reported first so old endpoints do not
    /// show a useless entry; during continuous maintenance it stays in cooldown rather than being
    /// permanently exhausted.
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
    /// Capabilities, connection liveness and stage are checked together when reserving a round.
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
    /// Only the active side may trigger manually.
    pub(crate) fn trigger(&self) -> bool {
        self.initiator && self.reserve(Start::Manual)
    }
    /// The initial forced relay is a dial constraint that remote messages cannot override; runtime
    /// added constraints wake via watch and raise the revocation generation.
    pub(crate) fn force_relay(&self, enabled: bool) {
        self.update_policy(|policy| policy.local_force_relay = self.force || enabled);
    }
    /// Peer capability bits are only recorded after this side's capability frame was actually
    /// announced, avoiding one-sided enabling.
    pub(crate) fn remote_capabilities(&self, bits: u64) {
        self.update_policy(|policy| policy.remote_bits = bits);
    }
    /// Even if restored immediately after revocation, the generation ensures the running old round
    /// is cancelled.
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

/// Compresses failure reasons into a displayable redacted phrase, so telemetry never leaks
/// addresses or long low-level text.
fn upgrade_failure_reason(err: &AppError) -> &'static str {
    match err {
        AppError::Cancelled(reason)
            if reason.contains("强制中继")
                || reason.contains("撤销")
                || reason.to_ascii_lowercase().contains("forced relay")
                || reason.to_ascii_lowercase().contains("revoked") =>
        {
            "Policy revoked"
        }
        AppError::Cancelled(reason)
            if reason.contains("原生直连")
                || reason.to_ascii_lowercase().contains("native direct") =>
        {
            "Native direct took over"
        }
        AppError::Cancelled(_) => "This round cancelled",
        AppError::Timeout(_) => "Probing or handshake timed out",
        AppError::InvalidState(_) => "Invalid candidates or signaling",
        AppError::Transport(_) => "Transport verification failed",
        _ => "Upgrade not finished",
    }
}

/// Ignores harmless repeated or additional capability changes, ending the current round only when
/// eligibility is really revoked.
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

/// The sidecar upgrade is only cancelled after the native path is stable twice in a row, so brief
/// path selection fluctuations do not interrupt probing.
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

/// Stops direct I/O and restores the main route first, so draining does not block the business
/// fallback.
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

/// Direct business traffic is delivered only after both sides consume the same generation's main
/// stream fence and verify the permit, keeping this round's sockets for fallback.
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
        .ok_or_else(|| AppError::Cancelled("The upgrade permit was revoked".into()))?;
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
    // Cutover fence writes must also be bounded: under control stream backpressure they must not
    // hold this round indefinitely.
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
    .map_err(|_| AppError::Timeout("Writing the switch fence exceeded the budget".into()))??;
    if initiator && marker(rx, id).await? != epoch {
        return Err(AppError::InvalidState("Switch generation mismatch".into()));
    }
    if let Some(completion) = evaluate_activation_checkpoint(classify_active_path(
        session,
        timing.exercise_loopback_relay,
    ))? {
        return Ok(completion);
    }
    permit
        .if_current(|| session.switch(QuicConn::Noq(connection)))
        .ok_or_else(|| AppError::Cancelled("The upgrade permit was revoked".into()))?;
    *state.stage.lock().unwrap() = Stage::ActiveDirect;
    session.serve(&sidecar, id, recv, timing).await;
    Ok(RoundCompletion::Upgraded)
}

/// The message type and round number on the same main control stream must both match.
async fn marker(rx: &mut mpsc::Receiver<Signal>, id: u64) -> Result<u32, AppError> {
    match receive(rx, id).await? {
        Signal::DirectSwitchReady { switch_epoch, .. } => Ok(switch_epoch),
        _ => Err(AppError::InvalidState(
            "Missing the main stream switch fence".into(),
        )),
    }
}

impl IrohPeerTransport {
    /// The endpoint has already bound the local policy; this only records the capability bits the
    /// peer actually announced.
    pub fn configure_p2p_upgrade(&self, bits: u64) {
        if let Some(actor) = &self.upgrade {
            actor.remote_capabilities(bits);
        }
    }
    /// The business receive pump only delivers signalling, and network waits are held entirely by
    /// the single-flight actor.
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
    /// Only closes the direct path, shared by link reset and runtime verification.
    pub fn close_direct_path(&self) -> bool {
        if let (_, QuicConn::Noq(conn)) = self.mux.route.snapshot() {
            conn.close(0u32.into(), b"reset direct path");
            true
        } else {
            false
        }
    }
    /// The sampled route and stage come from the current session, shared by the HUD and ABR; during
    /// relay cooldown the latest redacted reason is attached.
    pub(crate) fn sample_active(
        &self,
        tracker: &mut ConnectionStatsTracker,
    ) -> PeerConnectionStats {
        let (epoch, conn) = self.mux.route.snapshot();
        let mut stats = tracker.sample_route(&conn, epoch);
        stats.p2p_upgrade_phase = self.p2p_upgrade_phase();
        // The UI state of forced relay must come from the real underlying path selection, never
        // claiming "relayed" based only on the dial switch.
        if let Some(state) = self.force_relay_path_state() {
            let note = match state {
                crate::force_relay::RelayOnlyState::BackupIpPath => {
                    Some("Forced relay downgraded: a standby direct path appeared underneath")
                }
                crate::force_relay::RelayOnlyState::Violated => Some(
                    "Forced relay broken: direct traffic was detected and the connection was closed",
                ),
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
