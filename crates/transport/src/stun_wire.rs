//! RFC 5389 STUN wire codec and pure deterministic NAT topology classification from four
//! distinct-source server observations.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
};

use crate::{
    net_env::is_unusable_direct_ip,
    stats::{IpAddressScope, classify_ip_address_scope},
};

const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_HEADER_LEN: usize = 20;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const ATTR_LEGACY_XOR_MAPPED_ADDRESS: u16 = 0x8020;

use nndesk_domain::{FilteringBehavior, MappingBehavior, NatProfile, PortAllocation};

/// Local UDP NAT topology classification derived from comparing four distinct-source STUN servers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StunNatTopology {
    /// Endpoint-independent cone NAT confirmed by multiple distinct sources (or public passthrough
    /// / 1:1 port preservation), supporting cross-network UDP P2P hole punching.
    Cone,
    /// Address/port-dependent symmetric NAT, which assigns a different external port for every
    /// destination IP, blocking regular two-sided hole punching.
    Symmetric,
    /// The local socket binds normally but every distinct-source STUN UDP probe gets no response
    /// (outbound UDP blocked by a corporate firewall or campus network).
    UdpBlocked,
    /// Not yet probed, only a single reflexive observation, or insufficient evidence; it must never
    /// be labelled a definite cone from a single packet.
    #[default]
    Unknown,
}

impl StunNatTopology {
    /// Returns a stable lowercase classification code consistent with diagnostic reports, logs and
    /// the protocol side.
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Cone => "cone",
            Self::Symmetric => "symmetric",
            Self::UdpBlocked => "udp_blocked",
            Self::Unknown => "unknown",
        }
    }

    /// Converts to the domain layer's unified `NatTopologyKind` value object (filled directly into
    /// `PeerNetEnvSnapshot` and `LinkDiagReport`).
    pub const fn into_domain(self) -> nndesk_domain::NatTopologyKind {
        match self {
            Self::Cone => nndesk_domain::NatTopologyKind::Cone,
            Self::Symmetric => nndesk_domain::NatTopologyKind::Symmetric,
            Self::UdpBlocked => nndesk_domain::NatTopologyKind::UdpBlocked,
            Self::Unknown => nndesk_domain::NatTopologyKind::Unknown,
        }
    }
}

impl From<StunNatTopology> for nndesk_domain::NatTopologyKind {
    fn from(value: StunNatTopology) -> Self {
        value.into_domain()
    }
}

/// Public mapping observation sample returned by a single distinct-source STUN server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunServerObservation {
    /// IP of the STUN server the probe was actually sent to (used for distinct-source dedup, so two
    /// packets from the same source cannot fake cone confirmation).
    pub server_ip: IpAddr,
    /// The local exit `IP:Port` observed by this server.
    pub mapped_addr: SocketAddr,
}

/// Full report of the four-server distinct-source STUN probe (serving NAT topology diagnostics,
/// `iroh` candidate injection and `webrtc-host` `srflx` candidate generation).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StunTopologyProbe {
    pub local_port: u16,
    pub topology: StunNatTopology,
    pub external_addr: Option<SocketAddr>,
    pub confirmed_cone: bool,
    pub port_preserved: bool,
    pub port_stride: Option<i32>,
    pub observations: Vec<StunServerObservation>,
    /// Mapping behaviour is kept separate from the topology summary, so a single observation or two
    /// ports on the same IP are not miscounted as EIM.
    pub mapping: MappingBehavior,
    /// A basic STUN Binding carries no filtering behaviour evidence, so it stays Unknown until RFC
    /// 5780 is supported in the future.
    pub filtering: FilteringBehavior,
    /// Port allocation model (preserving/predictable step/random).
    pub allocation: PortAllocation,
    pub public_ipv4_count: u8,
    pub confidence: u8,
}

impl StunTopologyProbe {
    /// Extracts candidates safe to inject statically into the `iroh` QNT hole punching list;
    /// symmetric NAT and UDP blocked strictly return `None`.
    /// A single observation only provides a reflexive candidate, explicitly marked
    /// `confirmed_cone = false`.
    pub fn to_cone_probe_result(&self) -> Option<StunNatProbeResult> {
        if self.topology == StunNatTopology::Symmetric
            || self.topology == StunNatTopology::UdpBlocked
        {
            return None;
        }
        let addr = self.external_addr?;
        Some(StunNatProbeResult {
            local_port: self.local_port,
            external_addr: addr,
            confirmed_cone: self.confirmed_cone,
        })
    }

    /// Prediction candidates are produced only for proven stable mappings or predictable steps;
    /// unknown single observations produce no port prediction.
    pub fn predicted_external_addrs(&self) -> Vec<SocketAddr> {
        let Some(last) = self.external_addr else {
            return Vec::new();
        };
        if self.mapping == MappingBehavior::EndpointIndependent {
            return vec![last];
        }
        let PortAllocation::Sequential { stride, .. } = self.allocation else {
            return Vec::new();
        };
        if stride == 0 || stride.unsigned_abs() > 2048 {
            return Vec::new();
        }
        (0..=2)
            .filter_map(|step| {
                let port = u16::try_from(i32::from(last.port()) + step * stride).ok()?;
                (port != 0).then(|| SocketAddr::new(last.ip(), port))
            })
            .collect()
    }

    /// Measured reflexive mapping candidate of this socket (kept even for a single observation, but
    /// never posing as a port prediction).
    pub fn reflexive_candidate_addrs(&self) -> Vec<SocketAddr> {
        self.external_addr.into_iter().collect()
    }

    /// Shared by endpoint initialization and candidate injection: keeps the measured reflexive
    /// mapping and appends the verified prediction window.
    pub fn initial_candidate_addrs(&self) -> Vec<SocketAddr> {
        let mut addrs = self.reflexive_candidate_addrs();
        for addr in self.predicted_external_addrs() {
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
        if self.public_ipv4_count > 1 {
            for obs in &self.observations {
                if !addrs.contains(&obs.mapped_addr) {
                    addrs.push(obs.mapped_addr);
                }
            }
        }
        addrs.truncate(8);
        addrs
    }

    /// Projects STUN observation facts into a domain NAT profile, keeping Unknown when evidence is
    /// insufficient.
    pub fn to_nat_profile(&self) -> NatProfile {
        let mut observed = Vec::new();
        if self.mapping == MappingBehavior::EndpointIndependent {
            if let Some(confirmed) = self.external_addr {
                observed.push(confirmed);
            }
            for obs in &self.observations {
                if !observed.contains(&obs.mapped_addr) {
                    observed.push(obs.mapped_addr);
                }
            }
        } else {
            for obs in &self.observations {
                if !observed.contains(&obs.mapped_addr) {
                    observed.push(obs.mapped_addr);
                }
            }
            if observed.is_empty()
                && let Some(addr) = self.external_addr
            {
                observed.push(addr);
            }
        }
        let mut profile = NatProfile {
            generation: 0,
            mapping: self.mapping,
            filtering: self.filtering,
            allocation: self.allocation,
            observed_public_addrs: observed,
            ipv4_udp_reachable: self.external_addr.is_some(),
            ipv6_udp_reachable: false,
            gateway_mapping_available: false,
            hairpin_supported: None,
            confidence: self.confidence,
        };
        profile.sanitize();
        profile
    }
}

/// Injectable public mapping result confirmed by concurrent domestic STUN probes (kept 100%
/// compatible with existing callers).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StunNatProbeResult {
    /// Local IPv4 UDP port the probe was bound to.
    pub local_port: u16,
    /// Real public IPv4 `IP:Port` on the domestic direct exit side.
    pub external_addr: SocketAddr,
    /// Whether endpoint-independent cone NAT was cross-confirmed by at least two independent
    /// distinct-source STUN nodes.
    pub confirmed_cone: bool,
}

/// Builds a standard 20-byte RFC 5389 STUN Binding Request packet.
pub fn build_stun_binding_request(transaction_id: [u8; 12]) -> [u8; STUN_HEADER_LEN] {
    let mut packet = [0u8; STUN_HEADER_LEN];
    packet[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    packet[2..4].copy_from_slice(&0u16.to_be_bytes());
    packet[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    packet[8..20].copy_from_slice(&transaction_id);
    packet
}

/// Parses an RFC 5389 STUN Binding Response, strictly validating the transaction ID and Magic
/// Cookie,
/// preferring `XOR-MAPPED-ADDRESS` (including the `0x8020` draft attribute some domestic nodes use)
/// and falling back to `MAPPED-ADDRESS`.
pub fn parse_stun_binding_response(packet: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if packet.len() < STUN_HEADER_LEN {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    if msg_type != STUN_BINDING_SUCCESS {
        return None;
    }
    let msg_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if cookie != STUN_MAGIC_COOKIE || &packet[8..20] != expected_tx_id {
        return None;
    }
    let body_end = STUN_HEADER_LEN.saturating_add(msg_len).min(packet.len());
    let mut offset = STUN_HEADER_LEN;
    let mut fallback_mapped: Option<SocketAddr> = None;

    while offset + 4 <= body_end {
        let attr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]));
        let value_start = offset + 4;
        let value_end = value_start.saturating_add(attr_len);
        if value_end > body_end {
            break;
        }
        let value = &packet[value_start..value_end];
        if (attr_type == ATTR_XOR_MAPPED_ADDRESS || attr_type == ATTR_LEGACY_XOR_MAPPED_ADDRESS)
            && let Some(addr) = decode_mapped_attr(value, expected_tx_id, true)
        {
            return Some(addr);
        }
        if attr_type == ATTR_MAPPED_ADDRESS && fallback_mapped.is_none() {
            fallback_mapped = decode_mapped_attr(value, expected_tx_id, false);
        }
        let padded_len = (attr_len + 3) & !3;
        offset = value_start.saturating_add(padded_len);
    }

    fallback_mapped
}

/// Extracts cone candidates safe for UDP hole punching from a list of public observations without
/// server source labels (keeping the plain address list compatibility entry).
pub fn select_cone_external_addr(
    local_port: u16,
    observations: &[SocketAddr],
) -> Option<(SocketAddr, bool)> {
    let public_v4: Vec<SocketAddr> = observations
        .iter()
        .copied()
        .filter(|addr| is_valid_public_ipv4_mapping(*addr))
        .collect();
    if public_v4.is_empty() {
        return None;
    }

    let mut ports_per_ip: HashMap<IpAddr, HashSet<u16>> = HashMap::new();
    let mut counts: HashMap<SocketAddr, usize> = HashMap::new();
    for addr in &public_v4 {
        ports_per_ip
            .entry(addr.ip())
            .or_default()
            .insert(addr.port());
        *counts.entry(*addr).or_insert(0) += 1;
    }
    if let Some((&addr, _)) = counts.iter().find(|(sa, count)| {
        **count >= 2
            && ports_per_ip
                .get(&sa.ip())
                .is_some_and(|ports| ports.len() == 1)
    }) {
        return Some((addr, true));
    }

    if public_v4.len() == 1 && public_v4[0].port() == local_port {
        return Some((public_v4[0], false));
    }
    None
}

/// Purely deterministic `Cone` / `Symmetric` / `Unknown` classification from a set of
/// distinct-source STUN observations.
///
/// Note: the plain observation slice entry, with no valid public reply (empty observations, or all
/// replies being `198.18.0.0/15` Fake-IP / private addresses),
/// strictly returns `StunNatTopology::Unknown`, never falsely reporting `UdpBlocked` without proven
/// basic public connectivity;
/// to decide `UdpBlocked` together with the real number of public sends and public TCP
/// reachability, call `classify_stun_topology_with_reachability`.
pub fn classify_stun_topology(
    local_port: u16,
    observations: &[StunServerObservation],
) -> StunTopologyProbe {
    if local_port == 0 {
        return StunTopologyProbe::default();
    }

    let mut deduped = Vec::with_capacity(observations.len());
    for obs in observations {
        if !is_valid_public_ipv4_mapping(obs.mapped_addr) {
            continue;
        }
        // Keeps observations of different ports on the same destination IP to recognize APDM,
        // removing only exact duplicates.
        if !deduped.contains(obs) {
            deduped.push(*obs);
        }
    }

    // When the same server echoes the same mapping on several ports it degrades into a single
    // observation: exactly the shape that must stay Unknown.
    classify_distinct_stun_observations(local_port, deduped)
}

/// Extracts an adaptive main step from the observation sequence (supporting positive and negative
/// steps, small jitter and neighbour deviation).
///
/// Trade-off: with only two observations and a difference <= 8 a low-confidence step is given;
/// three observations require both steps to match exactly;
/// only four or more use the median to tolerate allocator noise, so accidental port differences are
/// not taken as strong prediction evidence.
fn detect_adaptive_stride(ports: &[u16]) -> Option<(i32, u8, u16)> {
    if ports.len() < 2 {
        return None;
    }
    let deltas: Vec<i32> = ports
        .windows(2)
        .map(|pair| i32::from(pair[1]) - i32::from(pair[0]))
        .collect();
    match deltas.len() {
        1 => {
            let delta = deltas[0];
            (1..=8).contains(&delta.abs()).then_some((delta, 55, 0))
        }
        2 => {
            let first = deltas[0];
            let second = deltas[1];
            if first != 0 && first == second && (1..=2048).contains(&first.abs()) {
                Some((first, 72, 0))
            } else if (first > 0) == (second > 0) && (first - second).abs() <= 2 {
                let average = (f64::from(first) + f64::from(second)) / 2.0;
                let stride = average.round_ties_even() as i32;
                let magnitude = stride.abs();
                // +/-1/+/-2 jitter on large steps can be recognized conservatively with three
                // observations; small steps still require an exact match.
                if (8..=2048).contains(&magnitude) {
                    let deviation = first
                        .abs_diff(stride)
                        .max(second.abs_diff(stride))
                        .min(u16::MAX as u32) as u16;
                    Some((stride, 60, deviation))
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => {
            // With four or more, a least squares slope absorbs +/-1/+/-2 allocation jitter, and a
            // residual cap rejects random jumps.
            let n = ports.len() as f64;
            let mean_index = (n - 1.0) / 2.0;
            let mean_port = ports.iter().map(|port| f64::from(*port)).sum::<f64>() / n;
            let mut covariance = 0.0;
            let mut variance = 0.0;
            for (index, port) in ports.iter().enumerate() {
                let centered = index as f64 - mean_index;
                covariance += centered * (f64::from(*port) - mean_port);
                variance += centered * centered;
            }
            if variance <= 0.0 {
                return None;
            }
            let slope = covariance / variance;
            let stride = slope.round_ties_even() as i32;
            let magnitude = stride.unsigned_abs();
            if magnitude == 0 || magnitude > 2048 {
                return None;
            }
            let intercept = mean_port - f64::from(stride) * mean_index;
            let deviation = ports
                .iter()
                .enumerate()
                .map(|(index, port)| {
                    (f64::from(*port) - (intercept + f64::from(stride) * index as f64)).abs()
                })
                .fold(0.0_f64, f64::max)
                .ceil();
            let tolerance = (magnitude / 8).clamp(2, 8);
            if !deviation.is_finite() || deviation > f64::from(tolerance) {
                return None;
            }
            let confidence = if deviation == 0.0 { 85 } else { 65 };
            Some((stride, confidence, deviation as u16))
        }
    }
}

/// Takes samples in send order with verified sources, distinguishing distinct-source EIM consensus,
/// two ports on the same IP and symmetric steps.
pub(crate) fn classify_distinct_stun_observations(
    local_port: u16,
    deduped: Vec<StunServerObservation>,
) -> StunTopologyProbe {
    if deduped.is_empty() {
        return StunTopologyProbe {
            local_port,
            ..Default::default()
        };
    }

    let mut servers_by_addr: HashMap<SocketAddr, HashSet<IpAddr>> = HashMap::new();
    let mut ports_by_ext_ip: HashMap<IpAddr, HashSet<u16>> = HashMap::new();
    for obs in &deduped {
        servers_by_addr
            .entry(obs.mapped_addr)
            .or_default()
            .insert(obs.server_ip);
        ports_by_ext_ip
            .entry(obs.mapped_addr.ip())
            .or_default()
            .insert(obs.mapped_addr.port());
    }
    let public_ipv4_count = ports_by_ext_ip.len().min(4) as u8;

    // Only two or more different destination IPs returning the same mapping can confirm EIM; two
    // ports on the same IP never fake consensus.
    let best_confirmed = servers_by_addr
        .iter()
        .filter(|(_, servers)| servers.len() >= 2)
        .max_by_key(|(addr, servers)| {
            (
                servers.len(),
                deduped
                    .iter()
                    .filter(|obs| obs.mapped_addr == **addr)
                    .count(),
            )
        })
        .map(|(addr, _)| *addr);
    if let Some(confirmed_addr) = best_confirmed {
        let port_preserved = confirmed_addr.port() == local_port;
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::Cone,
            external_addr: Some(confirmed_addr),
            confirmed_cone: true,
            port_stride: None,
            port_preserved,
            observations: deduped,
            mapping: MappingBehavior::EndpointIndependent,
            filtering: FilteringBehavior::Unknown,
            allocation: if port_preserved {
                PortAllocation::Preserved
            } else {
                PortAllocation::Unknown
            },
            public_ipv4_count,
            confidence: 90,
        };
    }

    let same_external_ip = ports_by_ext_ip.len() == 1;
    // Key threshold: a symmetric verdict must have evidence of "mapping divergence".
    //
    // Design: when a single self-hosted dual-port STUN echoes **exactly the same** external IP:port
    // on its two UDP ports,
    // it can neither be upgraded to EIM (no distinct-source consensus) nor be judged
    // APDM/Randomized (no divergence observed at all),
    // otherwise a stable NAT would be mislabelled symmetric and `RelayMaintenance` chosen (audit
    // P1-01).
    if servers_by_addr.len() == 1 && same_external_ip {
        let single = *servers_by_addr.keys().next().expect("已判定非空");
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::Unknown,
            external_addr: Some(single),
            port_stride: None,
            confirmed_cone: false,
            port_preserved: single.port() == local_port,
            observations: deduped,
            mapping: MappingBehavior::Unknown,
            filtering: FilteringBehavior::Unknown,
            allocation: PortAllocation::Unknown,
            public_ipv4_count,
            confidence: 25,
        };
    }

    if deduped.len() >= 2 && same_external_ip {
        let ports: Vec<u16> = deduped.iter().map(|obs| obs.mapped_addr.port()).collect();
        debug_assert!(
            ports.iter().collect::<HashSet<_>>().len() >= 2,
            "单映射证据必须在上面直接返回"
        );
        let stride = detect_adaptive_stride(&ports);
        let allocation = match stride {
            Some((stride, confidence, deviation)) => PortAllocation::Sequential {
                stride,
                confidence,
                deviation,
            },
            None => PortAllocation::Randomized,
        };
        // Different ports for different destinations show APDM; two ports on the same IP likewise
        // cannot be upgraded to EIM.
        let mapping = MappingBehavior::AddressPortDependent;
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::Symmetric,
            external_addr: deduped.last().map(|obs| obs.mapped_addr),
            port_stride: stride.map(|(delta, _, _)| delta),
            confirmed_cone: false,
            port_preserved: false,
            observations: deduped,
            mapping,
            filtering: FilteringBehavior::Unknown,
            allocation,
            public_ipv4_count,
            confidence: if stride.is_some() { 75 } else { 60 },
        };
    }

    if deduped.len() >= 2 {
        // Multiple public exits with no majority consensus: source-dependent or split egress, so
        // observations are kept but strong prediction refused.
        return StunTopologyProbe {
            local_port,
            topology: StunNatTopology::Symmetric,
            external_addr: deduped.last().map(|obs| obs.mapped_addr),
            port_stride: None,
            confirmed_cone: false,
            port_preserved: false,
            observations: deduped,
            mapping: MappingBehavior::Unknown,
            filtering: FilteringBehavior::Unknown,
            allocation: PortAllocation::Randomized,
            public_ipv4_count,
            confidence: 35,
        };
    }

    // A single observation only provides the actual socket's reflexive candidate, and mapping
    // behaviour strictly stays Unknown.
    let single = deduped[0].mapped_addr;
    StunTopologyProbe {
        local_port,
        topology: StunNatTopology::Unknown,
        external_addr: Some(single),
        port_stride: None,
        confirmed_cone: false,
        port_preserved: single.port() == local_port,
        observations: deduped,
        mapping: MappingBehavior::Unknown,
        filtering: FilteringBehavior::Unknown,
        allocation: PortAllocation::Unknown,
        public_ipv4_count,
        confidence: 20,
    }
}

/// Combines "the number of STUN probes already sent to real public IPs" with "basic public TCP
/// connectivity" to tell `Unknown` from `UdpBlocked` precisely:
/// - offline, no public route, DNS failure, all targets/replies being Fake-IP, or public TCP also
///   unreachable -> `Unknown` (never a false red dot);
/// - public TCP reachability confirmed, UDP packets really sent to real public STUN nodes and 100%
///   timed out with zero responses -> `UdpBlocked`.
pub fn classify_stun_topology_with_reachability(
    local_port: u16,
    observations: &[StunServerObservation],
    real_public_targets_sent: usize,
    wan_tcp_reachable: bool,
) -> StunTopologyProbe {
    if local_port == 0 {
        return StunTopologyProbe::default();
    }
    if !observations.is_empty() {
        return classify_stun_topology(local_port, observations);
    }
    let topology = if real_public_targets_sent > 0 && wan_tcp_reachable {
        StunNatTopology::UdpBlocked
    } else {
        StunNatTopology::Unknown
    };
    StunTopologyProbe {
        local_port,
        topology,
        ..Default::default()
    }
}

/// Validates that the address STUN returned is a really usable public unicast IPv4 (blocking
/// private, CGNAT, reserved and Fake-IP automatically).
pub(crate) fn is_valid_public_ipv4_mapping(addr: SocketAddr) -> bool {
    addr.is_ipv4()
        && addr.port() > 0
        && matches!(
            classify_ip_address_scope(addr.ip()),
            IpAddressScope::GlobalUnicast
        )
        && !is_unusable_direct_ip(addr.ip())
}

/// Decodes an RFC 5389 IPv4/IPv6 `MAPPED-ADDRESS` or `XOR-MAPPED-ADDRESS` attribute value.
fn decode_mapped_attr(value: &[u8], tx_id: &[u8; 12], xored: bool) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let family = value[1];
    let raw_port = u16::from_be_bytes([value[2], value[3]]);
    let port = if xored {
        raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16)
    } else {
        raw_port
    };
    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    match family {
        0x01 => {
            let ip = if xored {
                Ipv4Addr::new(
                    value[4] ^ cookie_bytes[0],
                    value[5] ^ cookie_bytes[1],
                    value[6] ^ cookie_bytes[2],
                    value[7] ^ cookie_bytes[3],
                )
            } else {
                Ipv4Addr::new(value[4], value[5], value[6], value[7])
            };
            Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
        }
        0x02 if value.len() >= 20 => {
            let mut raw = [0u8; 16];
            if xored {
                for i in 0..4 {
                    raw[i] = value[4 + i] ^ cookie_bytes[i];
                }
                for i in 0..12 {
                    raw[4 + i] = value[8 + i] ^ tx_id[i];
                }
            } else {
                raw.copy_from_slice(&value[4..20]);
            }
            Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(raw),
                port,
                0,
                0,
            )))
        }
        _ => None,
    }
}
