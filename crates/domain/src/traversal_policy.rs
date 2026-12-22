//! NAT traversal strategy and budget planning: deterministically derives roles and
//! symmetric/birthday parameters after both sides exchange their latest observations.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::nat_profile::{NatProfile, PortAllocation};

/// One side's role in a round of coordinated hole punching.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PunchRole {
    /// Stable side: keeps one persistent IPv4 socket and makes bounded port guesses/predictions
    /// toward the public IP observed for the hard side.
    #[default]
    Stable,
    /// Hard side: a multi-socket pool all aimed at the same stable peer endpoint, keeping the
    /// socket that hits to hand over to QUIC.
    Difficult,
}

impl PunchRole {
    /// Returns the mutually exclusive opposite role, for stable/hard pairing.
    pub const fn opposite(self) -> Self {
        match self {
            Self::Stable => Self::Difficult,
            Self::Difficult => Self::Stable,
        }
    }
}

/// Hole-punching algorithm chosen after pairing both sides' observations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum TraversalStrategy {
    /// Fast race of direct candidates (LAN / public IPv6 / ordinary cone or single-mapping direct
    /// probe); never expands ports.
    #[default]
    DirectCandidates,
    /// One side has predictable symmetric ports: the stable side sends to the prediction window
    /// while the hard side opens a few sockets to create mappings.
    PredictableStride,
    /// Both sides have predictable symmetric ports: both probe their prediction windows in sync.
    DualPredictable,
    /// Stable side vs random symmetric side: the hard side opens many sockets to create mappings
    /// while the stable side guesses ports with a bounded coprime stride.
    AsymmetricBirthday,
    /// Very hard pairings such as double random symmetric: only bounded direct probes, with
    /// low-frequency rechecks while on the relay.
    RelayMaintenance,
}

/// Per-round budget tier for symmetric ports; grows with failed rounds but is always bounded by a
/// hard cap.
#[derive(Clone, Copy, Debug)]
struct BirthdayBudget {
    stable_guesses: u16,
    difficult_sockets: u16,
    max_pps: u16,
    duration_ms: u16,
}

const MAX_DIFFICULT_SOCKETS: u16 = 96;
const MIN_DIFFICULT_SOCKETS: u16 = 16;
const MAX_GUESSES: u16 = 320;
const MAX_ROUND_MS: u16 = 5_000;

/// Raises the budget with consecutive failed rounds; starts conservatively at 64 sockets / 192
/// guesses / 60pps / 4s, up to 96 / 320 / 80pps / 5s.
fn birthday_budget(attempt: u32) -> BirthdayBudget {
    match attempt {
        0 => BirthdayBudget {
            stable_guesses: 192,
            difficult_sockets: 64,
            max_pps: 60,
            duration_ms: 4_000,
        },
        1 => BirthdayBudget {
            stable_guesses: 256,
            difficult_sockets: 64,
            max_pps: 80,
            duration_ms: 4_000,
        },
        _ => BirthdayBudget {
            stable_guesses: 320,
            difficult_sockets: 96,
            max_pps: 80,
            duration_ms: 5_000,
        },
    }
}

/// Explicit hole-punching plan after pairing both sides' observations; sent over the authenticated
/// control stream and independently validated by the peer.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct TraversalPlan {
    pub strategy: TraversalStrategy,
    pub initiator_role: PunchRole,
    pub responder_role: PunchRole,
    pub stable_guess_count: u16,
    pub difficult_socket_count: u16,
    pub max_packets_per_sec: u16,
    pub duration_ms: u16,
    pub max_predicted_targets: u16,
}

impl TraversalPlan {
    /// Validates that a plan sent by the peer stays within resource and rate limits, so a malicious
    /// peer cannot inflate the local probe budget.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_packets_per_sec == 0 || self.max_packets_per_sec > 80 {
            return Err("The hole punching rate budget is out of range");
        }
        if self.duration_ms == 0 || self.duration_ms > MAX_ROUND_MS {
            return Err("The hole punching duration budget is out of range");
        }
        if self.difficult_socket_count == 0 || self.difficult_socket_count > MAX_DIFFICULT_SOCKETS {
            return Err("The hard-side socket pool count is out of range");
        }
        if self.stable_guess_count > MAX_GUESSES {
            return Err("The stable-side port guess count is out of range");
        }
        if self.max_predicted_targets > 64 {
            return Err("The prediction target count is out of range");
        }
        match self.strategy {
            TraversalStrategy::DirectCandidates | TraversalStrategy::RelayMaintenance => {
                if self.initiator_role != PunchRole::Stable
                    || self.responder_role != PunchRole::Stable
                    || self.stable_guess_count != 0
                {
                    return Err(
                        "The direct probe strategy does not allow port guessing or a hard-side role",
                    );
                }
            }
            TraversalStrategy::AsymmetricBirthday => {
                if self.initiator_role == self.responder_role {
                    return Err(
                        "The asymmetric birthday strategy must distinguish the stable side from the hard side",
                    );
                }
                if self.stable_guess_count == 0
                    || self.difficult_socket_count < MIN_DIFFICULT_SOCKETS
                {
                    return Err("The asymmetric birthday strategy budget is insufficient");
                }
            }
            TraversalStrategy::PredictableStride => {
                if self.initiator_role == self.responder_role || self.difficult_socket_count == 0 {
                    return Err(
                        "The predictable symmetric strategy must distinguish the stable side from the hard side",
                    );
                }
            }
            TraversalStrategy::DualPredictable => {
                if self.initiator_role != PunchRole::Stable
                    || self.responder_role != PunchRole::Stable
                    || self.max_predicted_targets == 0
                {
                    return Err(
                        "The two-sided predictable strategy needs a stable-side prediction budget",
                    );
                }
            }
        }
        Ok(())
    }

    /// Returns the local role depending on whether this side is the initiator.
    pub const fn role_for(&self, initiator: bool) -> PunchRole {
        if initiator {
            self.initiator_role
        } else {
            self.responder_role
        }
    }

    /// Stable strategy identifier for telemetry and diagnostics.
    pub const fn strategy_code(&self) -> &'static str {
        match self.strategy {
            TraversalStrategy::DirectCandidates => "direct",
            TraversalStrategy::PredictableStride => "predictable",
            TraversalStrategy::DualPredictable => "dual_predictable",
            TraversalStrategy::AsymmetricBirthday => "asymmetric_birthday",
            TraversalStrategy::RelayMaintenance => "relay_maintenance",
        }
    }
}

/// Chooses a hole-punching plan consistent with roles from both sides' latest observations.
///
/// Design: roles must be decided after both sides submit their current socket observations;
/// initiator/responder order only fixes the role mapping,
/// so the same `(initiator, responder)` observations yield exactly the same plan on both sides,
/// which lets the peer validate it independently.
pub fn plan_traversal(
    initiator: &NatProfile,
    responder: &NatProfile,
    attempt: u32,
) -> TraversalPlan {
    let initiator_stable = initiator.is_stable();
    let responder_stable = responder.is_stable();

    if initiator_stable && responder_stable {
        return direct_plan(1200);
    }

    if initiator_stable || responder_stable {
        let (initiator_role, responder_role, difficult) = if initiator_stable {
            (PunchRole::Stable, PunchRole::Difficult, responder)
        } else {
            (PunchRole::Difficult, PunchRole::Stable, initiator)
        };
        if difficult.has_predictable_allocation() {
            return TraversalPlan {
                strategy: TraversalStrategy::PredictableStride,
                initiator_role,
                responder_role,
                stable_guess_count: 64,
                difficult_socket_count: 4,
                max_packets_per_sec: 60,
                duration_ms: 2500,
                max_predicted_targets: 64,
            };
        }
        let budget = birthday_budget(attempt);
        return TraversalPlan {
            strategy: TraversalStrategy::AsymmetricBirthday,
            initiator_role,
            responder_role,
            stable_guess_count: budget.stable_guesses,
            difficult_socket_count: budget.difficult_sockets,
            max_packets_per_sec: budget.max_pps,
            duration_ms: budget.duration_ms,
            max_predicted_targets: 0,
        };
    }

    // Neither side is confirmed EIM. Handle predictable symmetric combinations first, then keep
    // low-frequency direct probes for double random symmetric.
    let initiator_predictable = initiator.has_predictable_allocation();
    let responder_predictable = responder.has_predictable_allocation();
    if initiator_predictable && responder_predictable {
        return TraversalPlan {
            strategy: TraversalStrategy::DualPredictable,
            initiator_role: PunchRole::Stable,
            responder_role: PunchRole::Stable,
            stable_guess_count: 64,
            difficult_socket_count: 1,
            max_packets_per_sec: 60,
            duration_ms: 1400,
            max_predicted_targets: 64,
        };
    }
    if initiator_predictable || responder_predictable {
        // When only one side is predictable it still acts as the hard side so the other side can
        // predict its window, but the budget stays conservative.
        let initiator_role = if initiator_predictable {
            PunchRole::Difficult
        } else {
            PunchRole::Stable
        };
        return TraversalPlan {
            strategy: TraversalStrategy::PredictableStride,
            initiator_role,
            responder_role: initiator_role.opposite(),
            stable_guess_count: 64,
            difficult_socket_count: 2,
            max_packets_per_sec: 40,
            duration_ms: 2000,
            max_predicted_targets: 64,
        };
    }
    if initiator.is_difficult() || responder.is_difficult() {
        // Neither side has a proven stable end or predictable stride; only bounded direct probes,
        // waiting for background maintenance rechecks or a network change.
        return relay_maintenance_plan();
    }
    direct_plan(1200)
}

/// Conservative plan when both sides lack predictable/stable evidence: zero port expansion, zero
/// guesses, only direct candidate probes.
fn relay_maintenance_plan() -> TraversalPlan {
    TraversalPlan {
        strategy: TraversalStrategy::RelayMaintenance,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        stable_guess_count: 0,
        difficult_socket_count: 1,
        max_packets_per_sec: 40,
        duration_ms: 1200,
        max_predicted_targets: 0,
    }
}

/// Builds an ordinary fast direct-probe plan.
fn direct_plan(duration_ms: u16) -> TraversalPlan {
    TraversalPlan {
        strategy: TraversalStrategy::DirectCandidates,
        initiator_role: PunchRole::Stable,
        responder_role: PunchRole::Stable,
        stable_guess_count: 0,
        difficult_socket_count: 1,
        max_packets_per_sec: 80,
        duration_ms,
        max_predicted_targets: 0,
    }
}

/// Derives this round's predicted port list from the NatProfile; only `Sequential` models above the
/// confidence threshold are used.
pub fn predicted_ports_for_peer(
    profile: &NatProfile,
    max_targets: usize,
    neighbor_tolerance: u16,
) -> Vec<u16> {
    let preserve = matches!(profile.allocation, PortAllocation::Preserved);
    if preserve || max_targets == 0 {
        return Vec::new();
    }
    let budget = max_targets.min(64);
    profile.predicted_ports(budget, neighbor_tolerance, budget)
}
