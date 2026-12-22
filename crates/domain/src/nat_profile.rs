//! Evidence-driven NAT mapping/filtering/port allocation model: only describes observed facts and
//! pure prediction rules, zero I/O.
//!
//! @author kongweiguang

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde::{Deserialize, Serialize};

/// Mapping behaviour (RFC 4787 semantics), independent of inbound filtering behaviour.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum MappingBehavior {
    /// Not enough observations, or contradictory multi-egress evidence; an aggressive strategy
    /// cannot be chosen from this.
    #[default]
    Unknown,
    /// Endpoint-independent mapping (EIM): the same socket gets the same external address for any
    /// destination.
    EndpointIndependent,
    /// Address-dependent mapping (ADM): allocated per destination IP only; different ports on the
    /// same IP reuse the mapping.
    AddressDependent,
    /// Address- and port-dependent mapping (APDM): a change of destination IP or port creates a new
    /// mapping.
    AddressPortDependent,
}

impl MappingBehavior {
    /// Returns a stable lowercase category code for logs and diagnostics.
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::EndpointIndependent => "eim",
            Self::AddressDependent => "adm",
            Self::AddressPortDependent => "apdm",
        }
    }
}

/// Inbound filtering behaviour; stays `Unknown` when basic STUN Binding cannot observe the
/// filtering rules.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum FilteringBehavior {
    #[default]
    Unknown,
    EndpointIndependent,
    AddressDependent,
    AddressPortDependent,
}

/// Port allocation model for symmetric NAT.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PortAllocation {
    #[default]
    Unknown,
    /// Internal and external ports match, so the local port can be reused directly as a candidate.
    Preserved,
    /// Predictable stride allocation; `deviation` records the maximum offset of the observed
    /// sequence from the main stride, used to choose neighbour tolerance.
    Sequential {
        stride: i32,
        confidence: u8,
        deviation: u16,
    },
    /// Multi-destination observations show port jumps that no single linear stride explains.
    Randomized,
}

impl PortAllocation {
    /// Derives the next predicted ports from the last observed port and the main stride, ordered
    /// "stride first, neighbour tolerance second" and deduplicated.
    ///
    /// Design constraint: predictions must fall within the legal unicast port range `[1024, 65535]`
    /// and stay within the budget,
    /// so prediction growth for a single remote IP cannot crowd out the whole round's probe budget.
    pub fn predicted_ports(
        &self,
        last_observed_port: u16,
        steps: usize,
        neighbor_tolerance: u16,
        budget: usize,
    ) -> Vec<u16> {
        let Self::Sequential { stride, .. } = *self else {
            return Vec::new();
        };
        if stride == 0 || last_observed_port == 0 || budget == 0 || steps == 0 {
            return Vec::new();
        }
        let tolerance = neighbor_tolerance.min(2);
        let mut ports = Vec::with_capacity(budget.min(steps * 5));
        let base = i64::from(last_observed_port);
        for step in 1..=steps {
            let center = base + step as i64 * i64::from(stride);
            if !(1024..=65535).contains(&center) {
                // Once a one-way stride leaves the range, continuing only moves further away;
                // negative strides likewise stop immediately.
                break;
            }
            let mut offsets = Vec::with_capacity(1 + tolerance as usize * 2);
            offsets.push(0_i64);
            for delta in 1..=i64::from(tolerance) {
                offsets.push(-delta);
                offsets.push(delta);
            }
            for offset in offsets {
                let candidate = center + offset;
                if (1024..=65535).contains(&candidate) {
                    let port = candidate as u16;
                    if !ports.contains(&port) {
                        ports.push(port);
                        if ports.len() >= budget {
                            return ports;
                        }
                    }
                }
            }
        }
        ports
    }
}

/// Single-ended NAT observation profile: candidates, allocation and filtering are recorded
/// separately, so the same IP with two ports is not mistaken for EIM.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct NatProfile {
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub mapping: MappingBehavior,
    #[serde(default)]
    pub filtering: FilteringBehavior,
    #[serde(default)]
    pub allocation: PortAllocation,
    /// Public mapped endpoints observed from the actual hole-punching socket (truncated by
    /// observation strength to at most 4).
    #[serde(default)]
    pub observed_public_addrs: Vec<SocketAddr>,
    #[serde(default)]
    pub ipv4_udp_reachable: bool,
    #[serde(default)]
    pub ipv6_udp_reachable: bool,
    #[serde(default)]
    pub gateway_mapping_available: bool,
    #[serde(default)]
    pub hairpin_supported: Option<bool>,
    #[serde(default)]
    pub confidence: u8,
}

/// Maximum observed public addresses, bounding the protocol frame size and later strategy loops.
pub const MAX_OBSERVED_PUBLIC_ADDRS: usize = 4;

impl NatProfile {
    /// Normalizes protocol input: drops illegal ports/all-zero addresses and, after deduplication,
    /// **keeps the most recent** `MAX_OBSERVED_PUBLIC_ADDRS`.
    ///
    /// Design: port stride prediction is based on the last observation; truncating to keep the
    /// earliest four
    /// would leave `next_port` several allocations behind under multi-site probing, so the whole
    /// prediction window misses (audit P1-02).
    pub fn sanitize(&mut self) {
        let mut clean: std::collections::VecDeque<SocketAddr> =
            std::collections::VecDeque::with_capacity(MAX_OBSERVED_PUBLIC_ADDRS);
        for addr in self.observed_public_addrs.drain(..) {
            if addr.port() == 0
                || addr.ip().is_unspecified()
                || addr.ip().is_multicast()
                || addr.ip() == IpAddr::V4(Ipv4Addr::BROADCAST)
            {
                continue;
            }
            if clean.contains(&addr) {
                continue;
            }
            if clean.len() == MAX_OBSERVED_PUBLIC_ADDRS {
                clean.pop_front();
            }
            clean.push_back(addr);
        }
        self.observed_public_addrs = clean.into();
        if self.observed_public_addrs.is_empty() {
            self.ipv4_udp_reachable = false;
        }
    }

    /// Returns whether the endpoint provides a stable mapping: only EIM confirmed by multiple
    /// sources can be used directly as a stable sender.
    pub fn is_stable(&self) -> bool {
        self.mapping == MappingBehavior::EndpointIndependent
    }

    /// Returns whether the endpoint uses destination-dependent mapping (symmetric NAT class),
    /// needing a stable end or predictive cooperation.
    pub fn is_difficult(&self) -> bool {
        matches!(
            self.mapping,
            MappingBehavior::AddressDependent | MappingBehavior::AddressPortDependent
        )
    }

    /// Returns whether port allocation has deterministic stride evidence usable for prediction.
    pub fn has_predictable_allocation(&self) -> bool {
        matches!(
            self.allocation,
            PortAllocation::Sequential {
                confidence,
                stride,
                ..
            } if confidence >= 40 && stride != 0
        )
    }

    /// Extracts the unique public IPv4 list usable for port expansion (never includes LAN/IPv6
    /// candidates).
    pub fn public_ipv4_ips(&self) -> Vec<Ipv4Addr> {
        let mut ips = Vec::with_capacity(MAX_OBSERVED_PUBLIC_ADDRS);
        for addr in &self.observed_public_addrs {
            if let IpAddr::V4(v4) = addr.ip()
                && !ips.contains(&v4)
            {
                ips.push(v4);
                if ips.len() == MAX_OBSERVED_PUBLIC_ADDRS {
                    break;
                }
            }
        }
        ips
    }

    /// Derives the predicted port window from the last observed mapping; callers only expand toward
    /// public IPv4 targets.
    pub fn predicted_ports(
        &self,
        steps: usize,
        neighbor_tolerance: u16,
        budget: usize,
    ) -> Vec<u16> {
        self.allocation.predicted_ports(
            self.latest_ipv4_port().unwrap_or(0),
            steps,
            neighbor_tolerance,
            budget,
        )
    }

    /// Returns the most recently observed public IPv4 port (the sole basis for stride prediction).
    pub fn latest_ipv4_port(&self) -> Option<u16> {
        self.observed_public_addrs
            .iter()
            .rev()
            .find(|addr| addr.is_ipv4())
            .map(SocketAddr::port)
    }
}
