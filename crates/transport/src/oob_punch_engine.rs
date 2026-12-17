//! 一轮探测由一个 future 独占全部 socket；读、写、限速与交接共享生命周期。
//! 角色在双方观测交换后确定：稳定端单套接字有界猜端口/预测，困难端多套接字集中访问稳定端点。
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
/// 提名应答宽限期：失败方必须至少跨过一个完整提名重传周期才能离场，
/// 否则提名 Pong 丢包时两侧会给出不一致结果（审计 P1-06）。
const NOMINATION_GRACE_MIN: Duration = Duration::from_millis(120);
const NOMINATION_GRACE_MAX: Duration = Duration::from_millis(400);
/// 提名宽限覆盖的探测节拍倍数：配合 1/4 探测让位于备选扫描的调度，约覆盖 1.5 轮提名重传。
const NOMINATION_GRACE_TICKS: u32 = 6;
/// 单候选若在窗口内收不到可确认证据即降权，继续扫描备选，防止单向候选垄断整轮。
const TENTATIVE_DEADLINE: Duration = Duration::from_millis(320);
/// 已认证但对端来源不在已通告候选内的 peer-reflexive 候选上限。
const MAX_PEER_REFLEXIVE: usize = 4;
const CHALLENGE_INTERVAL: Duration = Duration::from_millis(120);
// 协调端选定一条实测路径后才置位，解决多对端口同时命中时双端各自选胜的问题。
const NOMINATED: u16 = 1 << 15;
// 同一公网地址下可能收到自己的探测，以发起方向区分 NAT 回环与有效对端。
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
    /// 双端观测交换后由规划器确定的显式计划；旧协议兼容路径为 `None`。
    pub plan: Option<nndesk_domain::TraversalPlan>,
    /// 本端在本轮计划中的角色，必须由会话层按计划填写。
    pub role: Option<PunchRole>,
    /// 由远端 NAT 档案推导出的预测端口窗口（最多 64 个，仅对公网 IPv4 展开）。
    pub remote_predicted_ports: Vec<u16>,
    /// 远端实测公网 IPv4 观测 IP（可覆盖测试/模拟器入口，正常由 NAT 档案填充）。
    pub remote_public_ipv4: Vec<Ipv4Addr>,
    /// 允许测试在环回别名上验证端口预测/生日调度；生产与默认均关闭。
    pub allow_loopback: bool,
}

impl Default for OobPunchConfig {
    /// 默认禁用无条件低 TTL 预热，速率与预算落在生产安全范围。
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

/// 生日模式使用独立端口维持多个 NAT 映射，其他模式复用单端口；池受限时按可用数量优雅降级。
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

/// 保留系统错误文本供控制流诊断。
fn transport(error: io::Error) -> AppError {
    AppError::Transport(error.to_string())
}

/// 直接候选优先级：LAN/环回优先、其次公网 IPv6 与普通公网 IPv4 Reflexive，最后 CGNAT。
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

/// 判断候选是否可作为端口扩张目标；只允许公网 IPv4（测试显式允许环回别名）。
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

/// 有序探测路径计划：在绑定时一次性生成确定序列，纯测试可直接遍历同一计划统计预算。
#[derive(Clone, Debug, Default)]
pub struct PunchSchedule {
    sequence: Vec<(usize, SocketAddr)>,
    cursor: usize,
    /// 双侧可预测时承担逐序号预测的套接字：映射序号必须严格 = 预测序号。
    prediction_socket: Option<usize>,
    /// 备用套接字：直连候选、挑战与意外回复经它发出，避免多消耗一个映射序号。
    aux_socket: Option<usize>,
    /// 预测步骤目标集合，用于区分“序号内”与“序号外”发送。
    prediction_targets: HashSet<SocketAddr>,
}

impl PunchSchedule {
    /// 按配置与套接字地址族生成有序计划；调用方与测试共用同一调度真值源。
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
                    // 双向可预测的根因修复（审计 P0-04）：预测目标按计划顺序**独占**主套接字，
                    // 一步一条新映射；直连候选全部改由备用套接字发送，否则每条多余目的地址
                    // 都会推进本机 NAT 的顺手分配序号，使所有后续预测端口与对端预测错位。
                    let predicted = divisible_targets(config, &expansion_ips);
                    if predicted.is_empty() {
                        // 没有可预测目标时不做序号保护，避免把所有发送都重定向到备用套接字。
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

    /// 暴露完整有序计划供统计回归直接验证映射创建与互异端口预算。
    pub fn sequence(&self) -> &[(usize, SocketAddr)] {
        &self.sequence
    }

    /// 该套接字是否承担逐序号预测（映射序号敏感）。
    pub fn is_prediction_socket(&self, socket: usize) -> bool {
        self.prediction_socket == Some(socket)
    }

    /// 该目标是否属于计划内的预测步骤。
    pub fn is_prediction_target(&self, target: SocketAddr) -> bool {
        self.prediction_targets.contains(&target)
    }

    /// 备用套接字；没有备用套接字时返回 `None`。
    pub fn aux_socket(&self) -> Option<usize> {
        self.aux_socket
    }

    /// 预测窗口总步数：窗口内每步必须恰好消耗一条新映射。
    pub fn prediction_window(&self) -> usize {
        self.prediction_targets.len()
    }

    /// 把一次发送重定向到不污染预测序号的套接字。
    ///
    /// 约束：只要预测窗口未走完，任何非预测目标的发送都会让本机 NAT 多消耗一条顺手分配，
    /// 使后续预测端口整体错位（审计 P0-04），所以窗口内直接返回 `None` 让调用方跳过本次发送。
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

/// 提名后的离场宽限：必须跨过一个对端提名重传周期，让丢包的一侧仍能再收到一次提名。
pub fn nomination_grace(interval: Duration) -> Duration {
    interval
        .saturating_mul(NOMINATION_GRACE_TICKS)
        .clamp(NOMINATION_GRACE_MIN, NOMINATION_GRACE_MAX)
}

impl Iterator for PunchSchedule {
    type Item = (usize, SocketAddr);

    /// 顺序取下一项；序列循环使用但稳定端第一遍保证覆盖全部互异猜测端口。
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

/// 提取远端可扩张公网 IPv4；显式字段优先，其次仅取公网单播/测试允许的环回别名，绝不含 LAN 与 IPv6。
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

/// 直接候选去重排序并按地址族匹配持久套接字；IPv6/LAN 永不附加端口预测。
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

/// 稳定端向远端公网 IPv4 发送预测窗口；无预测端口时回退旧 `remote_port_stride` 候选基址。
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

/// 稳定端有界互素步长猜端口；总量来自计划（192/256/320）或旧协议默认 256，跨 IP 按预算均分。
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

/// 困难端瞄准的同一批稳定对端精确端点：远端公网 IPv4 的观测候选地址，按预算截断。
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

/// 单持久套接字：先快速覆盖直接候选，再覆盖互异猜测/预测，两者交错保留 LAN/IPv6 自愈机会。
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

/// 困难端：每个池套接字轮流瞄准同一批稳定端点，并保留低频直接候选探测。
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
    // 循环边界再补一次池首套接字，保证短预算轮也能让每个套接字至少创建映射。
    if let (Some(&socket), Some(&target)) = (pool.first(), stable_targets.first())
        && !sequence.contains(&(socket, target))
    {
        sequence.push((socket, target));
    }
}

/// 对端身份候选或观测公网 IP 的任意端口均视为已通告可达端点；跨 IP 别名走认证 peer-reflexive。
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
    /// 已应答的提名 Pong 数量，用于丢包场景下的重传收敛诊断。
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
    /// 构造只接受当前轮方向标记的对端探测，leader 负责提名。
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

    /// 插入路径证据；对 peer-reflexive 严格应用上限并在满池时淘汰最早未验证候选。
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

    /// 仅排队有效响应的最短去重队列，满时丢弃重复而非阻塞后续反探。
    fn queue_reply(&mut self, path: Path, seq: u16) {
        if self.replies.len() < REPLY_QUEUE_CAP && !self.replies.contains(&(path, seq)) {
            self.replies.push_back((path, seq));
        }
    }

    /// 到期清空 tentative focus 证据；继续保留扫描预算探测其他候选。
    fn expire_focus(&mut self, now: Instant) {
        if let Some((_, deadline)) = self.focus
            && now >= deadline
        {
            self.focus = None;
        }
    }

    /// 选择下一条 Ping 路径：挑战优先于轮换，focus 占 3/4 探测但每 4 次必让出一次备选扫描。
    /// 第四项表示该路径是否来自计划序列（用于推进预测窗口计数）。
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
        // 跳过已退役套接字的调度项，最多尝试整个序列一轮。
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

/// 借用 socket 注册同一个 waker，取消即解除所有读操作，无需后台任务或 Arc 回收。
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

/// 统一入口：直接网络 socket 发送。
pub async fn execute_oob_punch(
    local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
) -> Result<OobPunchSuccess, AppError> {
    type DirectHook = fn(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>;
    execute_oob_punch_internal::<DirectHook>(local_sockets, config, cancel, None).await
}

/// 可注入确定性发送钩子的入口：钩子参数为（套接字下标、本机源地址、报文、目标地址）。
/// 生产路径使用直接 socket，NAT 模拟器用它转发到网关状态机而不改变引擎调度与收包路径。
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
        return Err(AppError::InvalidState("无效的打洞身份、候选或预算".into()));
    }
    if let Some(plan) = &config.plan
        && let Err(reason) = plan.validate()
    {
        return Err(AppError::InvalidState(format!("无效打洞计划：{reason}")));
    }
    let (path, rtt) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled("带外打洞".into())),
        result = tokio::time::timeout(
            config.timeout,
            drive(&local_sockets, &config, send_hook),
        ) => result.map_err(|_| AppError::Timeout("带外打洞".into()))??,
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

/// 按实际发送时刻推进全局节拍；回复、挑战、反向探测和预热均占同一预算。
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
        return Err(AppError::InvalidState("候选与绑定地址族不匹配".into()));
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
                    // 预测窗口内的“序号外”回复会多消耗一条映射，必须推迟到窗口之后。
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
                                // 失败方不再“发完一个未确认 Pong 就离场”：只要对端继续重传提名，
                                // 就继续应答并顺延离场时刻，两侧才能在各式丢包下一致收敛（审计 P1-06）。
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
                    // 已提名后停止一切新探测，只在宽限期内处理残留响应。
                    next = Instant::now() + interval;
                    continue;
                }
                let Some((socket_index, target, focus_probe, from_schedule)) =
                    attempt.next_probe_path(&mut schedule, &retired, now)
                else {
                    next = now + interval;
                    continue;
                };
                // 序号保护：预测套接字只允许向计划内预测步骤发送，其余全部改走备用套接字；
                // 预测窗口内其余发送一律推迟，否则映射序号与对端预测会整体错位。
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
                // 关键顺序：先验证 MAC/轮次，再把来源作为 peer-reflexive 候选，绝不先按 IP 白名单丢弃。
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
                            // 上限已满且无可淘汰项时仍视作一次性 RTT 响应，不建立可提名候选。
                            continue;
                        }
                        let rtt = now.saturating_duration_since(pending.sent);
                        let nominated_pong = packet.seq & NOMINATED != 0;
                        // 只有直发候选或发往该新来源的挑战收到应答才具备可返回性；跨 IP Pong 本身不越过挑战。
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

/// 统一直接发送与测试钩子发送；钩子存在时仍按真实套接字源地址记账。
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
