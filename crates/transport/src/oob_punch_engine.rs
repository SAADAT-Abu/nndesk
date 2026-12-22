//! One probe round owns every socket in a single future; reads, writes, rate limiting and handover
//! share its lifetime.
//! Roles are fixed after both sides exchange observations: the stable side guesses/predicts ports
//! with a single bounded socket, while the hard side concentrates many sockets on the stable
//! endpoint.
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::poll_fn,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    task::Poll,
    time::Duration,
};

use crate::{IpAddressScope, classify_ip_address_scope};
use nndesk_application::AppError;
use nndesk_domain::{PunchRole, TraversalStrategy};
use nndesk_protocol::{MAX_P2P_UPGRADE_CANDIDATES, PunchMode};
use tokio::{
    io::ReadBuf,
    net::UdpSocket,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;

use crate::{
    oob_punch_wire::{
        BIRTHDAY_TARGETS, PACKET_LEN, PunchKind, STRIDE_WINDOW, build_birthday_target_ports,
        build_stride_targets, decode_punch_packet, derive_punch_key, encode_punch_packet,
    },
    udp_socket::{
        bind_resilient_udp_socket, is_transient_udp_recv_error, restore_unicast_ttl,
        try_get_unicast_ttl, try_set_low_ttl,
    },
};

const MAX_SOCKETS: usize = 128;
const MAX_RATE: u32 = 150;
const GRACE: Duration = Duration::from_millis(50);
/// Nomination reply grace period: the failing side must span at least one full nomination
/// retransmission period before leaving,
/// otherwise when a nomination Pong is lost the two sides report inconsistent results (audit
/// P1-06).
const NOMINATION_GRACE_MIN: Duration = Duration::from_millis(120);
const NOMINATION_GRACE_MAX: Duration = Duration::from_millis(400);
/// Probe tick multiple covered by the nomination grace: with 1/4 of probes yielding to standby
/// scanning, it covers about 1.5 rounds of nomination retransmission.
const NOMINATION_GRACE_TICKS: u32 = 6;
/// A single candidate that gets no confirmable evidence within the window is demoted and standby
/// scanning continues, so a one-way candidate cannot monopolize the round.
const TENTATIVE_DEADLINE: Duration = Duration::from_millis(320);
/// Cap on peer-reflexive candidates that are authenticated but whose peer source is not among the
/// announced candidates.
const MAX_PEER_REFLEXIVE: usize = 4;
const CHALLENGE_INTERVAL: Duration = Duration::from_millis(120);
// Set only after the coordinator picks a measured path, fixing both sides picking different winners
// when several port pairs hit at once.
const NOMINATED: u16 = 1 << 15;
// Under the same public address our own probes may come back, so the initiating direction is used
// to tell NAT loopback from a valid peer.
const FOLLOWER: u16 = 1 << 14;
const REPLY_QUEUE_CAP: usize = 48;
type Path = (usize, SocketAddr);

pub struct OobPunchConfig {
    pub session_nonce: u64,
    pub local_id: String,
    pub remote_id: String,
    pub local_cert_sha256: [u8; 32],
    pub remote_cert_sha256: [u8; 32],
    pub mode: PunchMode,
    pub remote_candidates: Vec<SocketAddr>,
    pub remote_port_stride: Option<i32>,
    pub timeout: Duration,
    pub birthday_socket_count: usize,
    pub max_packets_per_sec: u32,
    pub enable_low_ttl_prewarm: bool,
    /// Explicit plan fixed by the planner after both sides exchange observations; `None` on the
    /// legacy protocol compatibility path.
    pub plan: Option<nndesk_domain::TraversalPlan>,
    /// This side's role in this round's plan, which the session layer must fill in per the plan.
    pub role: Option<PunchRole>,
    /// Predicted port window derived from the remote NAT profile (at most 64, expanded only for
    /// public IPv4).
    pub remote_predicted_ports: Vec<u16>,
    /// Remote measured public IPv4 observed IP (an entry point tests/simulators can override,
    /// normally filled from the NAT profile).
    pub remote_public_ipv4: Vec<Ipv4Addr>,
    /// Lets tests verify port prediction/birthday scheduling on loopback aliases; off in production
    /// and by default.
    pub allow_loopback: bool,
}

impl Default for OobPunchConfig {
    /// Unconditional low-TTL warm-up is disabled by default, keeping rates and budgets within
    /// production-safe ranges.
    fn default() -> Self {
        Self {
            session_nonce: 0,
            local_id: String::new(),
            remote_id: String::new(),
            local_cert_sha256: [0; 32],
            remote_cert_sha256: [0; 32],
            mode: PunchMode::ConeDirect,
            remote_candidates: Vec::new(),
            remote_port_stride: None,
            timeout: Duration::from_secs(3),
            birthday_socket_count: MAX_SOCKETS,
            max_packets_per_sec: 80,
            enable_low_ttl_prewarm: false,
            plan: None,
            role: None,
            remote_predicted_ports: Vec::new(),
            remote_public_ipv4: Vec::new(),
            allow_loopback: false,
        }
    }
}

pub struct OobPunchSuccess {
    pub socket: std::net::UdpSocket,
    pub local_addr: SocketAddr,
    pub remote_addr: SocketAddr,
    pub rtt: Duration,
    pub mode: PunchMode,
}

/// Birthday mode uses separate ports to keep several NAT mappings, other modes reuse a single port;
/// when the pool is limited it degrades gracefully to the available count.
pub async fn bind_punch_sockets(
    mode: PunchMode,
    birthday_count: usize,
    bind_v6: bool,
) -> Result<Vec<UdpSocket>, AppError> {
    let count = if mode == PunchMode::BirthdaySpray {
        birthday_count.clamp(1, MAX_SOCKETS)
    } else {
        1
    };
    let addr = if bind_v6 {
        SocketAddr::from(([0u16; 8], 0))
    } else {
        SocketAddr::from(([0u8; 4], 0))
    };
    let mut sockets = Vec::with_capacity(count);
    for _ in 0..count {
        match bind_resilient_udp_socket(addr).await {
            Ok(socket) => sockets.push(socket),
            Err(err) if !sockets.is_empty() => {
                tracing::warn!(
                    desired = count,
                    bound = sockets.len(),
                    %err,
                    "NAT 套接字池受系统限制已降级，继续使用已绑定套接字"
                );
                break;
            }
            Err(err) => return Err(transport(err)),
        }
    }
    Ok(sockets)
}

/// Keeps the system error text for control flow diagnostics.
fn transport(error: io::Error) -> AppError {
    AppError::Transport(error.to_string())
}

/// Direct candidate priority: LAN/loopback first, then public IPv6 and ordinary public IPv4
/// reflexive, CGNAT last.
fn direct_target_priority(ip: IpAddr) -> u8 {
    match classify_ip_address_scope(ip) {
        IpAddressScope::Loopback => 0,
        IpAddressScope::PrivateLan | IpAddressScope::LinkLocal => 1,
        IpAddressScope::GlobalUnicast if ip.is_ipv6() => 2,
        IpAddressScope::GlobalUnicast => 3,
        IpAddressScope::CarrierGradeNat => 4,
        IpAddressScope::TunnelFake => 5,
    }
}

/// Returns whether a candidate may be a port expansion target; only public IPv4 is allowed (tests
/// may explicitly allow loopback aliases).
fn is_expansion_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_link_local()
                && (matches!(
                    classify_ip_address_scope(IpAddr::V4(v4)),
                    IpAddressScope::GlobalUnicast
                ) || (allow_loopback && v4.is_loopback()))
        }
        IpAddr::V6(_) => false,
    }
}

/// Ordered probe path plan: a deterministic sequence generated once at bind time, so pure tests can
/// walk the same plan directly to count budgets.
#[derive(Clone, Debug, Default)]
pub struct PunchSchedule {
    sequence: Vec<(usize, SocketAddr)>,
    cursor: usize,
    /// Socket responsible for per-sequence prediction when both sides are predictable: the mapping
    /// sequence number must strictly equal the predicted one.
    prediction_socket: Option<usize>,
    /// Standby socket: direct candidates, challenges and unexpected replies go out through it,
    /// avoiding consuming an extra mapping sequence number.
    aux_socket: Option<usize>,
    /// Target set of prediction steps, used to tell "in-sequence" from "out-of-sequence" sends.
    prediction_targets: HashSet<SocketAddr>,
}

impl PunchSchedule {
    /// Generates the ordered plan from the config and socket address families; callers and tests
    /// share the same scheduling source of truth.
    pub fn new(config: &OobPunchConfig, socket_is_ipv6: &[bool]) -> Self {
        let strategy = effective_strategy(config);
        let role = effective_role(config);
        let first_v4 = socket_is_ipv6.iter().position(|v6| !*v6);
        let first_v6 = socket_is_ipv6.iter().position(|v6| *v6);
        let direct_pairs = build_direct_pairs(config, socket_is_ipv6, first_v4, first_v6);
        let mut sequence = Vec::new();
        let expansion_ips = expansion_ips(config);
        let v4_socket = first_v4.or(first_v6);
        let mut prediction_targets = HashSet::new();

        match strategy {
            TraversalStrategy::DirectCandidates | TraversalStrategy::RelayMaintenance => {
                sequence.extend(direct_pairs);
            }
            TraversalStrategy::PredictableStride => {
                if role == PunchRole::Difficult {
                    let pool: Vec<usize> = socket_is_ipv6
                        .iter()
                        .enumerate()
                        .filter_map(|(index, v6)| (!*v6).then_some(index))
                        .collect();
                    append_pool_sequence(
                        &mut sequence,
                        &direct_pairs,
                        &pool,
                        &stable_peer_targets(config, &expansion_ips),
                    );
                } else if let Some(socket) = v4_socket {
                    let predicted = divisible_targets(config, &expansion_ips);
                    append_single_socket_sequence(&mut sequence, &direct_pairs, socket, &predicted);
                } else {
                    sequence.extend(direct_pairs);
                }
            }
            TraversalStrategy::DualPredictable => {
                let aux = socket_is_ipv6
                    .iter()
                    .enumerate()
                    .filter_map(|(index, v6)| (!*v6).then_some(index))
                    .nth(1)
                    .or(first_v6);
                if let Some(socket) = v4_socket {
                    // Root-cause fix for two-way predictability (audit P0-04): prediction targets
                    // **own** the primary socket in plan order,
                    // one new mapping per step; all direct candidates are sent via the standby
                    // socket instead, otherwise every extra destination address
                    // advances the local NAT's sequential allocation number, misaligning every
                    // later predicted port with the peer's prediction.
                    let predicted = divisible_targets(config, &expansion_ips);
                    if predicted.is_empty() {
                        // With no predictable target there is no sequence protection, avoiding
                        // redirecting every send to the standby socket.
                        sequence.extend(direct_pairs);
                        return Self {
                            sequence,
                            cursor: 0,
                            prediction_socket: None,
                            aux_socket: None,
                            prediction_targets,
                        };
                    }
                    for addr in &predicted {
                        prediction_targets.insert(*addr);
                    }
                    sequence.extend(predicted.iter().map(|addr| (socket, *addr)));
                    if let Some(aux) = aux {
                        sequence.extend(direct_pairs.iter().map(|(_, addr)| (aux, *addr)));
                    }
                    return Self {
                        sequence,
                        cursor: 0,
                        prediction_socket: Some(socket),
                        aux_socket: aux,
                        prediction_targets,
                    };
                }
                sequence.extend(direct_pairs);
            }
            TraversalStrategy::AsymmetricBirthday => {
                if role == PunchRole::Difficult {
                    let pool: Vec<usize> = socket_is_ipv6
                        .iter()
                        .enumerate()
                        .filter_map(|(index, v6)| (!*v6).then_some(index))
                        .collect();
                    let targets = stable_peer_targets(config, &expansion_ips);
                    append_pool_sequence(&mut sequence, &direct_pairs, &pool, &targets);
                } else if let Some(socket) = v4_socket {
                    let guesses = birthday_targets(config, &expansion_ips);
                    append_single_socket_sequence(&mut sequence, &direct_pairs, socket, &guesses);
                } else {
                    sequence.extend(direct_pairs);
                }
            }
        }
        Self {
            sequence,
            cursor: 0,
            prediction_socket: None,
            aux_socket: None,
            prediction_targets,
        }
    }

    /// Exposes the full ordered plan so statistical regressions can verify mapping creation and the
    /// distinct port budget directly.
    pub fn sequence(&self) -> &[(usize, SocketAddr)] {
        &self.sequence
    }

    /// Whether this socket is responsible for per-sequence prediction (sensitive to mapping
    /// sequence numbers).
    pub fn is_prediction_socket(&self, socket: usize) -> bool {
        self.prediction_socket == Some(socket)
    }

    /// Whether this target is one of the planned prediction steps.
    pub fn is_prediction_target(&self, target: SocketAddr) -> bool {
        self.prediction_targets.contains(&target)
    }

    /// Standby socket; `None` when there is none.
    pub fn aux_socket(&self) -> Option<usize> {
        self.aux_socket
    }

    /// Total steps of the prediction window: each step in the window must consume exactly one new
    /// mapping.
    pub fn prediction_window(&self) -> usize {
        self.prediction_targets.len()
    }

    /// Redirects a send to a socket that does not pollute the predicted sequence numbers.
    ///
    /// Constraint: while the prediction window is not finished, any send to a non-prediction target
    /// makes the local NAT consume an extra sequential allocation,
    /// misaligning all later predicted ports (audit P0-04), so within the window it returns `None`
    /// directly and the caller skips this send.
    pub fn route_off_prediction(
        &self,
        socket: usize,
        target: SocketAddr,
        window_open: bool,
    ) -> Option<usize> {
        if !self.is_prediction_socket(socket) || self.is_prediction_target(target) {
            return Some(socket);
        }
        if window_open {
            return None;
        }
        Some(
            self.aux_socket
                .filter(|aux| *aux != socket)
                .unwrap_or(socket),
        )
    }
}

/// Leave grace after nomination: must span one peer nomination retransmission period, so the side
/// that lost packets can still receive the nomination once more.
pub fn nomination_grace(interval: Duration) -> Duration {
    interval
        .saturating_mul(NOMINATION_GRACE_TICKS)
        .clamp(NOMINATION_GRACE_MIN, NOMINATION_GRACE_MAX)
}

impl Iterator for PunchSchedule {
    type Item = (usize, SocketAddr);

    /// Takes the next item in order; the sequence is cycled, but the stable side's first pass is
    /// guaranteed to cover every distinct guessed port.
    fn next(&mut self) -> Option<Self::Item> {
        if self.sequence.is_empty() {
            return None;
        }
        let item = self.sequence[self.cursor % self.sequence.len()];
        self.cursor = self.cursor.wrapping_add(1);
        Some(item)
    }
}

fn effective_strategy(config: &OobPunchConfig) -> TraversalStrategy {
    if let Some(plan) = &config.plan {
        return plan.strategy;
    }
    match config.mode {
        PunchMode::ConeDirect => TraversalStrategy::DirectCandidates,
        PunchMode::LinearStride => TraversalStrategy::PredictableStride,
        PunchMode::BirthdaySpray => TraversalStrategy::AsymmetricBirthday,
    }
}

fn effective_role(config: &OobPunchConfig) -> PunchRole {
    config.role.unwrap_or(PunchRole::Stable)
}

/// Extracts the remote expandable public IPv4; the explicit field first, then only public
/// unicast/test-allowed loopback aliases, never LAN or IPv6.
fn expansion_ips(config: &OobPunchConfig) -> Vec<Ipv4Addr> {
    let mut ips = Vec::new();
    for ip in &config.remote_public_ipv4 {
        if is_expansion_ip(IpAddr::V4(*ip), config.allow_loopback)
            && !ips.contains(ip)
            && ips.len() < nndesk_domain::MAX_OBSERVED_PUBLIC_ADDRS
        {
            ips.push(*ip);
        }
    }
    if !ips.is_empty() {
        return ips;
    }
    let mut sorted = config.remote_candidates.clone();
    sorted.sort_by_key(|addr| direct_target_priority(addr.ip()));
    for addr in sorted {
        if let IpAddr::V4(v4) = addr.ip()
            && is_expansion_ip(addr.ip(), config.allow_loopback)
            && !ips.contains(&v4)
            && ips.len() < nndesk_domain::MAX_OBSERVED_PUBLIC_ADDRS
        {
            ips.push(v4);
        }
    }
    ips
}

/// Dedupes and sorts direct candidates and matches them to persistent sockets by address family;
/// IPv6/LAN never get port prediction attached.
fn build_direct_pairs(
    config: &OobPunchConfig,
    _socket_is_ipv6: &[bool],
    first_v4: Option<usize>,
    first_v6: Option<usize>,
) -> Vec<(usize, SocketAddr)> {
    let mut targets = config.remote_candidates.clone();
    targets.sort_by_key(|addr| (direct_target_priority(addr.ip()), addr.port()));
    targets.dedup();
    let mut pairs = Vec::with_capacity(targets.len());
    for addr in targets {
        let socket = if addr.is_ipv6() { first_v6 } else { first_v4 };
        if let Some(socket) = socket {
            pairs.push((socket, addr));
        }
    }
    pairs
}

/// The stable side sends the prediction window to the remote public IPv4; with no predicted ports
/// it falls back to the legacy `remote_port_stride` candidate base.
fn divisible_targets(config: &OobPunchConfig, expansion_ips: &[Ipv4Addr]) -> Vec<SocketAddr> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    if !config.remote_predicted_ports.is_empty() {
        for ip in expansion_ips {
            for &port in &config.remote_predicted_ports {
                if port == 0 {
                    continue;
                }
                let addr = SocketAddr::new(IpAddr::V4(*ip), port);
                if seen.insert(addr) && targets.len() < 64 {
                    targets.push(addr);
                }
            }
        }
    }
    if targets.is_empty()
        && let Some(stride) = config.remote_port_stride.filter(|s| *s != 0)
    {
        for base in &config.remote_candidates {
            if !is_expansion_ip(base.ip(), config.allow_loopback) {
                continue;
            }
            for addr in build_stride_targets(*base, stride, STRIDE_WINDOW) {
                if seen.insert(addr) && targets.len() < 64 {
                    targets.push(addr);
                }
            }
        }
    }
    targets
}

/// The stable side guesses ports with a bounded coprime step; the total comes from the plan
/// (192/256/320) or the legacy default of 256, split evenly across IPs by budget.
fn birthday_targets(config: &OobPunchConfig, expansion_ips: &[Ipv4Addr]) -> Vec<SocketAddr> {
    let total = config
        .plan
        .as_ref()
        .map(|plan| usize::from(plan.stable_guess_count))
        .filter(|count| *count > 0)
        .unwrap_or(BIRTHDAY_TARGETS);
    if expansion_ips.is_empty() {
        return Vec::new();
    }
    let per_ip = (total / expansion_ips.len()).max(1);
    let mut targets = Vec::with_capacity(total);
    let mut seen = HashSet::new();
    for ip in expansion_ips {
        let ports = build_birthday_target_ports(config.session_nonce, per_ip);
        for port in ports {
            let addr = SocketAddr::new(IpAddr::V4(*ip), port);
            if seen.insert(addr) {
                targets.push(addr);
                if targets.len() >= total {
                    return targets;
                }
            }
        }
    }
    targets
}

/// Exact endpoints of the stable peer the hard side aims at: observed candidate addresses of the
/// remote public IPv4, truncated by budget.
fn stable_peer_targets(config: &OobPunchConfig, expansion_ips: &[Ipv4Addr]) -> Vec<SocketAddr> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    let matches_public = |addr: &SocketAddr| {
        expansion_ips.is_empty()
            || matches!(addr.ip(), IpAddr::V4(v4) if expansion_ips.contains(&v4))
    };
    let mut candidates = config.remote_candidates.clone();
    candidates.sort_by_key(|addr| (direct_target_priority(addr.ip()), addr.port()));
    for addr in &candidates {
        if addr.is_ipv4() && matches_public(addr) && seen.insert(*addr) {
            targets.push(*addr);
            if targets.len() >= 4 {
                return targets;
            }
        }
    }
    if targets.is_empty() {
        for addr in candidates {
            if addr.is_ipv4() && seen.insert(addr) {
                targets.push(addr);
                if targets.len() >= 4 {
                    break;
                }
            }
        }
    }
    targets
}

/// Single persistent socket: quickly covers direct candidates first, then distinct
/// guesses/predictions, interleaving the two to keep LAN/IPv6 self-healing chances.
fn append_single_socket_sequence(
    sequence: &mut Vec<(usize, SocketAddr)>,
    direct_pairs: &[(usize, SocketAddr)],
    socket: usize,
    expansion_targets: &[SocketAddr],
) {
    for &pair in direct_pairs {
        sequence.push(pair);
    }
    if expansion_targets.is_empty() {
        return;
    }
    for (index, addr) in expansion_targets.iter().enumerate() {
        sequence.push((socket, *addr));
        if (index + 1) % 16 == 0 && !direct_pairs.is_empty() {
            sequence.push(direct_pairs[(index / 16) % direct_pairs.len()]);
        }
    }
}

/// Hard side: each pool socket takes turns aiming at the same set of stable endpoints, keeping
/// low-frequency direct candidate probes.
fn append_pool_sequence(
    sequence: &mut Vec<(usize, SocketAddr)>,
    direct_pairs: &[(usize, SocketAddr)],
    pool: &[usize],
    stable_targets: &[SocketAddr],
) {
    for &pair in direct_pairs {
        sequence.push(pair);
    }
    if pool.is_empty() || stable_targets.is_empty() {
        return;
    }
    let mut emitted = 0usize;
    for round in 0..4 {
        for &socket in pool {
            for &target in stable_targets {
                if let Some(&pair) = direct_pairs.get(emitted % direct_pairs.len().max(1))
                    && emitted % 32 == 31
                    && !direct_pairs.is_empty()
                {
                    sequence.push(pair);
                }
                sequence.push((socket, target));
                emitted += 1;
            }
        }
        if round == 3 {
            break;
        }
    }
    // The first pool socket is added once more at the loop boundary, so even a short budget round
    // lets every socket create at least one mapping.
    if let (Some(&socket), Some(&target)) = (pool.first(), stable_targets.first())
        && !sequence.contains(&(socket, target))
    {
        sequence.push((socket, target));
    }
}

/// Any port on the peer identity candidates or the observed public IP counts as an announced
/// reachable endpoint; cross-IP aliases go through authenticated peer-reflexive.
fn is_known_remote(source: SocketAddr, config: &OobPunchConfig) -> bool {
    config.remote_candidates.contains(&source)
}

struct PathEvidence {
    saw_ping: bool,
    replied: bool,
    samples: u8,
    rtt: Duration,
    routable: bool,
    peer_reflexive: bool,
    peer_nominated: bool,
    nomination_replied: bool,
    /// Number of nomination Pongs answered, for diagnosing retransmission convergence under packet
    /// loss.
    nomination_replies: u8,
    created: Instant,
    last_challenge: Option<Instant>,
    challenge_validated: bool,
}

impl Default for PathEvidence {
    fn default() -> Self {
        Self {
            saw_ping: false,
            replied: false,
            samples: 0,
            rtt: Duration::ZERO,
            routable: false,
            peer_reflexive: false,
            peer_nominated: false,
            nomination_replied: false,
            nomination_replies: 0,
            created: Instant::now(),
            last_challenge: None,
            challenge_validated: false,
        }
    }
}

struct Pending {
    sent: Instant,
    target: SocketAddr,
}

struct Attempt {
    leader: bool,
    focus: Option<(Path, Instant)>,
    winner: Option<(Path, Instant)>,
    paths: HashMap<Path, PathEvidence>,
    pending: HashMap<(usize, u16), Pending>,
    replies: VecDeque<(Path, u16)>,
    peer_reflexive_count: usize,
    probe_counter: u64,
}

impl Attempt {
    /// Builds peer probes that only accept the current round's direction marker; the leader is
    /// responsible for nomination.
    fn new(leader: bool) -> Self {
        Self {
            leader,
            focus: None,
            winner: None,
            paths: HashMap::new(),
            pending: HashMap::new(),
            replies: VecDeque::new(),
            peer_reflexive_count: 0,
            probe_counter: 0,
        }
    }

    /// Inserts path evidence; the cap is applied strictly to peer-reflexive candidates, evicting
    /// the oldest unverified candidate when the pool is full.
    fn insert_path(&mut self, path: Path, routable: bool, peer_reflexive: bool, now: Instant) {
        if self.paths.contains_key(&path) {
            return;
        }
        if peer_reflexive {
            if self.peer_reflexive_count >= MAX_PEER_REFLEXIVE {
                let eviction = self
                    .paths
                    .iter()
                    .filter(|(_, ev)| ev.peer_reflexive && !ev.routable)
                    .min_by_key(|(_, ev)| ev.created)
                    .map(|(p, _)| *p);
                let Some(evict) = eviction else {
                    return;
                };
                if self.paths.remove(&evict).is_some() {
                    self.peer_reflexive_count = self.peer_reflexive_count.saturating_sub(1);
                }
            }
            self.peer_reflexive_count += 1;
        }
        self.paths.insert(
            path,
            PathEvidence {
                routable,
                peer_reflexive,
                created: now,
                ..Default::default()
            },
        );
    }

    /// Shortest deduplicated queue holding only valid responses; when full it drops duplicates
    /// rather than blocking later reverse probes.
    fn queue_reply(&mut self, path: Path, seq: u16) {
        if self.replies.len() < REPLY_QUEUE_CAP && !self.replies.contains(&(path, seq)) {
            self.replies.push_back((path, seq));
        }
    }

    /// Clears tentative focus evidence on expiry; the scanning budget keeps probing other
    /// candidates.
    fn expire_focus(&mut self, now: Instant) {
        if let Some((_, deadline)) = self.focus
            && now >= deadline
        {
            self.focus = None;
        }
    }

    /// Picks the next Ping path: challenges come before rotation, and focus takes 3/4 of probes but
    /// must yield one in every 4 to standby scanning.
    /// The fourth item says whether the path comes from the plan sequence (used to advance the
    /// prediction window count).
    fn next_probe_path(
        &mut self,
        schedule: &mut PunchSchedule,
        retired: &[bool],
        now: Instant,
    ) -> Option<(usize, SocketAddr, bool, bool)> {
        self.probe_counter = self.probe_counter.wrapping_add(1);
        let challenge = self
            .paths
            .iter()
            .filter(|(_, ev)| {
                ev.peer_reflexive
                    && !ev.routable
                    && ev.last_challenge.is_none_or(|sent| {
                        now.saturating_duration_since(sent) >= CHALLENGE_INTERVAL
                    })
            })
            .min_by_key(|(_, ev)| ev.created)
            .map(|(path, _)| *path);
        if let Some(path) = challenge
            && self.probe_counter.is_multiple_of(2)
            && !retired.get(path.0).copied().unwrap_or(false)
        {
            if let Some(ev) = self.paths.get_mut(&path) {
                ev.last_challenge = Some(now);
            }
            return Some((path.0, path.1, false, false));
        }
        let focus_active = self
            .focus
            .filter(|(_, deadline)| now < *deadline)
            .map(|(path, _)| path);
        if let Some(path) = focus_active
            && self.probe_counter % 4 != 3
            && !retired.get(path.0).copied().unwrap_or(false)
        {
            return Some((path.0, path.1, true, false));
        }
        // Skips schedule items of retired sockets, trying at most one full pass of the sequence.
        let len = schedule.sequence().len();
        for _ in 0..len {
            let (socket, addr) = schedule.next()?;
            if retired.get(socket).copied().unwrap_or(false) {
                continue;
            }
            let is_focus = focus_active.is_some_and(|focus| focus == (socket, addr));
            return Some((socket, addr, is_focus, true));
        }
        None
    }
}

/// Borrowed sockets register the same waker, so cancellation releases every read without background
/// tasks or Arc reclamation.
async fn receive(
    sockets: &[UdpSocket],
    cursor: usize,
    bytes: &mut [u8],
) -> io::Result<(Path, usize)> {
    poll_fn(|cx| {
        for offset in 0..sockets.len() {
            let index = (cursor + offset) % sockets.len();
            let mut buffer = ReadBuf::new(bytes);
            match sockets[index].poll_recv_from(cx, &mut buffer) {
                Poll::Ready(result) => {
                    return Poll::Ready(result.map(|addr| ((index, addr), buffer.filled().len())));
                }
                Poll::Pending => (),
            }
        }
        Poll::Pending
    })
    .await
}

/// Unified entry: direct network socket send.
pub async fn execute_oob_punch(
    local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
) -> Result<OobPunchSuccess, AppError> {
    type DirectHook = fn(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>;
    execute_oob_punch_internal::<DirectHook>(local_sockets, config, cancel, None).await
}

/// Entry that accepts a deterministic send hook: the hook arguments are (socket index, local source
/// address, packet, target address).
/// The production path uses the socket directly, and the NAT simulator uses this to forward to the
/// gateway state machine without changing the engine's scheduling or receive path.
pub async fn execute_oob_punch_with_sender<F>(
    local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
    send_hook: F,
) -> Result<OobPunchSuccess, AppError>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    execute_oob_punch_internal(local_sockets, config, cancel, Some(send_hook)).await
}

async fn execute_oob_punch_internal<F>(
    mut local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
    send_hook: Option<F>,
) -> Result<OobPunchSuccess, AppError>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    if local_sockets.is_empty()
        || local_sockets.len() > MAX_SOCKETS
        || config.remote_candidates.is_empty()
        || config.remote_candidates.len() > MAX_P2P_UPGRADE_CANDIDATES
        || config.local_id.is_empty()
        || config.remote_id.is_empty()
        || config.local_id == config.remote_id
        || config.local_cert_sha256 == [0; 32]
        || config.remote_cert_sha256 == [0; 32]
        || config.max_packets_per_sec == 0
        || config.remote_candidates.iter().any(|addr| {
            addr.port() == 0
                || addr.ip().is_unspecified()
                || addr.ip().is_multicast()
                || addr.ip() == IpAddr::V4(Ipv4Addr::BROADCAST)
        })
    {
        return Err(AppError::InvalidState(
            "Invalid hole punching identity, candidates or budget".into(),
        ));
    }
    if let Some(plan) = &config.plan
        && let Err(reason) = plan.validate()
    {
        return Err(AppError::InvalidState(format!(
            "Invalid hole punching plan: {reason}"
        )));
    }
    let (path, rtt) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled("Out-of-band hole punching".into())),
        result = tokio::time::timeout(
            config.timeout,
            drive(&local_sockets, &config, send_hook),
        ) => result.map_err(|_| AppError::Timeout("Out-of-band hole punching".into()))??,
    };
    let socket = local_sockets
        .swap_remove(path.0)
        .into_std()
        .map_err(transport)?;
    drop(local_sockets);
    Ok(OobPunchSuccess {
        local_addr: socket.local_addr().map_err(transport)?,
        remote_addr: path.1,
        mode: config.mode,
        rtt,
        socket,
    })
}

/// Advances the global tick by actual send time; replies, challenges, reverse probes and warm-up
/// all share the same budget.
async fn drive<F>(
    sockets: &[UdpSocket],
    config: &OobPunchConfig,
    mut send_hook: Option<F>,
) -> Result<(Path, Duration), AppError>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    let key = derive_punch_key(
        config.session_nonce,
        &config.local_id,
        &config.remote_id,
        &config.local_cert_sha256,
        &config.remote_cert_sha256,
    );
    let socket_is_ipv6: Vec<bool> = sockets
        .iter()
        .map(|socket| socket.local_addr().map(|addr| addr.is_ipv6()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(transport)?;
    let socket_addrs: Vec<SocketAddr> = sockets
        .iter()
        .map(|socket| socket.local_addr().map_err(transport))
        .collect::<Result<_, _>>()?;
    let mut schedule = PunchSchedule::new(config, &socket_is_ipv6);
    if schedule.sequence().is_empty() {
        return Err(AppError::InvalidState(
            "The candidate and bound address families do not match".into(),
        ));
    }
    let plan_rate = config
        .plan
        .as_ref()
        .map(|plan| u32::from(plan.max_packets_per_sec));
    let rate = config
        .max_packets_per_sec
        .min(plan_rate.unwrap_or(MAX_RATE))
        .clamp(1, MAX_RATE);
    let interval = Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(rate)));
    let nomination_window = nomination_grace(interval);
    let window_len = schedule.prediction_window();
    let mut window_sent = 0usize;
    let mut attempt = Attempt::new(config.local_id < config.remote_id);
    let mut retired = vec![false; sockets.len()];
    let mut warmed = vec![false; sockets.len()];
    let mut next = Instant::now();
    let mut receive_cursor = 0;
    let mut seq = 0u16;
    let mut just_replied = false;
    let mut buffer = [0; PACKET_LEN + 1];

    loop {
        let now = Instant::now();
        if let Some((path, until)) = attempt.winner
            && now >= until
        {
            let rtt = attempt
                .paths
                .get(&path)
                .map(|evidence| evidence.rtt)
                .unwrap_or_default();
            return Ok((path, rtt));
        }
        attempt.expire_focus(now);

        tokio::select! {
            biased;
            _ = sleep_until(next) => {
                let now = Instant::now();
                let reply = if !just_replied {
                    attempt.replies.pop_front()
                } else {
                    None
                };
                if let Some((path, number)) = reply {
                    // An "out-of-sequence" reply within the prediction window would consume an
                    // extra mapping, so it must be deferred until after the window.
                    let Some(reply_socket) = schedule.route_off_prediction(
                        path.0,
                        path.1,
                        window_sent < window_len,
                    ) else {
                        next = Instant::now() + interval;
                        continue;
                    };
                    let packet = encode_punch_packet(PunchKind::Pong, number, config.session_nonce, &key);
                    let result = send_with(sockets, &mut send_hook, &socket_addrs, reply_socket, &packet, path.1).await;
                    just_replied = true;
                    match result {
                        Ok(_) => {
                            let leader = attempt.leader;
                            let mut nominated_answer = false;
                            let mut routable_now = false;
                            if let Some(ev) = attempt.paths.get_mut(&path) {
                                ev.replied = true;
                                if number & NOMINATED != 0 {
                                    ev.nomination_replied = true;
                                    ev.nomination_replies = ev.nomination_replies.saturating_add(1);
                                    nominated_answer = true;
                                    routable_now = ev.routable;
                                }
                            }
                            if nominated_answer && !leader && routable_now {
                                // The failing side no longer "leaves after sending one unconfirmed
                                // Pong": as long as the peer keeps retransmitting the nomination,
                                // it keeps replying and pushes back its leave time, so both sides
                                // converge consistently under all kinds of packet loss (audit
                                // P1-06).
                                let until = now + nomination_window;
                                attempt.winner = Some(match attempt.winner {
                                    Some((existing, deadline)) if existing == path => {
                                        (path, deadline.max(until))
                                    }
                                    other => other.unwrap_or((path, until)),
                                });
                            }
                        }
                        Err(err) if transient_send_error(&err) => (),
                        Err(err) => return Err(transport(err)),
                    }
                    next = Instant::now() + interval;
                    continue;
                }
                if attempt.winner.is_some() {
                    // After nomination every new probe stops, and only leftover responses are
                    // handled during the grace period.
                    next = Instant::now() + interval;
                    continue;
                }
                let Some((socket_index, target, focus_probe, from_schedule)) =
                    attempt.next_probe_path(&mut schedule, &retired, now)
                else {
                    next = now + interval;
                    continue;
                };
                // Sequence protection: the prediction socket may only send to planned prediction
                // steps, and everything else goes through the standby socket;
                // all other sends within the prediction window are deferred, otherwise mapping
                // sequence numbers would be misaligned with the peer's prediction as a whole.
                let Some(socket_index) = schedule.route_off_prediction(
                    socket_index,
                    target,
                    window_sent < window_len,
                ) else {
                    next = now + interval;
                    continue;
                };
                if from_schedule && window_sent < window_len {
                    window_sent += 1;
                }
                seq = seq.wrapping_add(1) & !(NOMINATED | FOLLOWER);
                let direction = if attempt.leader { 0 } else { FOLLOWER };
                let nomination = if attempt.leader && focus_probe { NOMINATED } else { 0 };
                let packet = encode_punch_packet(
                    PunchKind::Ping,
                    seq | direction | nomination,
                    config.session_nonce,
                    &key,
                );
                let socket = &sockets[socket_index];
                let mut prewarm_original = None;
                if config.enable_low_ttl_prewarm
                    && !warmed[socket_index]
                    && let Some(original) = try_get_unicast_ttl(socket)
                {
                    warmed[socket_index] = true;
                    if try_set_low_ttl(socket, 3) {
                        prewarm_original = Some(original);
                    }
                }
                let result = send_with(
                    sockets,
                    &mut send_hook,
                    &socket_addrs,
                    socket_index,
                    &packet,
                    target,
                )
                .await;
                if let Some(original) = prewarm_original
                    && !restore_unicast_ttl(socket, original)
                {
                    tracing::warn!(
                        socket = socket_index,
                        "低 TTL 预热后恢复原始跳数失败，弃用该套接字"
                    );
                    retired[socket_index] = true;
                }
                just_replied = false;
                let sent_at = Instant::now();
                next = sent_at + interval;
                match result {
                    Ok(_) => {
                        attempt.pending.retain(|_, pending| {
                            sent_at.saturating_duration_since(pending.sent) <= Duration::from_secs(3)
                        });
                        attempt.pending.insert(
                            (socket_index, seq | direction | nomination),
                            Pending {
                                sent: sent_at,
                                target,
                            },
                        );
                    }
                    Err(err) if transient_send_error(&err) => (),
                    Err(err) => return Err(transport(err)),
                }
            }
            result = receive(sockets, receive_cursor, &mut buffer) => {
                let (path, size) = match result {
                    Ok(value) => value,
                    Err(err) if is_transient_udp_recv_error(&err) || err.raw_os_error() == Some(10040) => continue,
                    Err(err) => return Err(transport(err)),
                };
                receive_cursor = (path.0 + 1) % sockets.len();
                // Key ordering: the MAC/round is verified first, then the source is taken as a
                // peer-reflexive candidate; it is never dropped first by an IP allowlist.
                let Some(packet) = decode_punch_packet(&buffer[..size], config.session_nonce, &key) else {
                    continue;
                };
                let now = Instant::now();
                match packet.kind {
                    PunchKind::Ping => {
                        if (packet.seq & FOLLOWER != 0) != attempt.leader {
                            continue;
                        }
                        if !attempt.paths.contains_key(&path) {
                            let known = is_known_remote(path.1, config);
                            attempt.insert_path(path, known, !known, now);
                        }
                        if let Some(ev) = attempt.paths.get_mut(&path) {
                            ev.saw_ping = true;
                            if packet.seq & NOMINATED != 0 {
                                ev.peer_nominated = true;
                                if !attempt.leader {
                                    attempt.focus = Some((path, now + TENTATIVE_DEADLINE));
                                }
                            }
                        }
                        attempt.queue_reply(path, packet.seq);
                    }
                    PunchKind::Pong => {
                        let Some(pending) = attempt.pending.remove(&(path.0, packet.seq)) else {
                            continue;
                        };
                        let known = is_known_remote(path.1, config);
                        if !attempt.paths.contains_key(&path) {
                            attempt.insert_path(path, false, !known, now);
                        }
                        if !attempt.paths.contains_key(&path) {
                            // When the cap is full and nothing can be evicted it is still treated
                            // as a one-off RTT response, without creating a nominatable candidate.
                            continue;
                        }
                        let rtt = now.saturating_duration_since(pending.sent);
                        let nominated_pong = packet.seq & NOMINATED != 0;
                        // Only replies to directly sent candidates or to challenges sent to that
                        // new source prove returnability; a cross-IP Pong by itself does not bypass
                        // the challenge.
                        let validated = known || pending.target == path.1;
                        if !validated {
                            continue;
                        }
                        let mut follower_winner = false;
                        if let Some(ev) = attempt.paths.get_mut(&path) {
                            ev.routable = true;
                            ev.challenge_validated = true;
                            ev.samples = ev.samples.saturating_add(1);
                            ev.rtt = rtt;
                            if !attempt.leader
                                && ev.peer_nominated
                                && ev.nomination_replied
                                && attempt.winner.is_none()
                            {
                                follower_winner = true;
                            }                        }
                        if attempt.leader {
                            if nominated_pong && attempt.winner.is_none() {
                                attempt.winner = Some((path, now + GRACE));
                            } else if !nominated_pong && attempt.winner.is_none() {
                                let should_focus = match attempt.focus {
                                    None => true,
                                    Some((focus, deadline)) => focus != path && now >= deadline,
                                };
                                if should_focus {
                                    attempt.focus = Some((path, now + TENTATIVE_DEADLINE));
                                }
                            }
                        } else if follower_winner && attempt.winner.is_none() {
                            attempt.winner = Some((path, now + nomination_window));
                        }
                        let _ = pending.target;
                    }
                }
            }
        }
    }
}

fn transient_send_error(err: &io::Error) -> bool {
    is_transient_udp_recv_error(err)
        || matches!(
            err.kind(),
            io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable
        )
}

/// Unifies direct sends and test hook sends; with a hook present, accounting still uses the real
/// socket source address.
async fn send_with<F>(
    sockets: &[UdpSocket],
    send_hook: &mut Option<F>,
    socket_addrs: &[SocketAddr],
    socket_index: usize,
    bytes: &[u8],
    target: SocketAddr,
) -> io::Result<usize>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    if let Some(hook) = send_hook.as_mut() {
        hook(socket_index, socket_addrs[socket_index], bytes, target)
    } else {
        sockets[socket_index].send_to(bytes, target).await
    }
}
