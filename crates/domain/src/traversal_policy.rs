//! NAT 对策略与预算规划：在双方交换最新观测后纯确定性推导角色与对称/生日参数。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::nat_profile::{NatProfile, PortAllocation};

/// 单侧在一轮协同打洞中的角色。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PunchRole {
    /// 稳定端：保持一个持久 IPv4 套接字，向困难端观测公网 IP 做有界端口猜测/预测。
    #[default]
    Stable,
    /// 困难端：多套接字池全部瞄准同一稳定对端端点，保留命中的套接字交接 QUIC。
    Difficult,
}

impl PunchRole {
    /// 返回互斥的相反角色，用于稳定/困难配对。
    pub const fn opposite(self) -> Self {
        match self {
            Self::Stable => Self::Difficult,
            Self::Difficult => Self::Stable,
        }
    }
}

/// 双方观测配对后选择的打洞算法。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum TraversalStrategy {
    /// 直接候选快速竞速（LAN / 公网 IPv6 / 普通锥形或单映射直探），绝不扩张端口。
    #[default]
    DirectCandidates,
    /// 一侧可预测对称端口：稳定侧向预测窗口发送，困难侧少量套接字创建映射。
    PredictableStride,
    /// 双侧均可预测对称端口：双方按预测窗口同步探测。
    DualPredictable,
    /// 稳定端 vs 随机对称端：困难端多套接字建立映射，稳定端有界互素步长猜端口。
    AsymmetricBirthday,
    /// 双随机对称等极难配对：只做有界直探并维持中继低频复查。
    RelayMaintenance,
}

/// 对称端口的每轮预算档位，随失败轮次递增但始终受到硬上限约束。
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

/// 随连续失败轮次升级预算；保守起始 64 套接字 / 192 猜测 / 60pps / 4s，最高 96 / 320 / 80pps / 5s。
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

/// 双方观测配对后的明确打洞计划；通过已认证控制流发送并由对端独立校验。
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
    /// 校验对端下发的计划不突破资源与速率上限，防止恶意对端放大本机探测预算。
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_packets_per_sec == 0 || self.max_packets_per_sec > 80 {
            return Err("打洞速率预算超出范围");
        }
        if self.duration_ms == 0 || self.duration_ms > MAX_ROUND_MS {
            return Err("打洞时长预算超出范围");
        }
        if self.difficult_socket_count == 0 || self.difficult_socket_count > MAX_DIFFICULT_SOCKETS {
            return Err("困难端套接字池数量超出范围");
        }
        if self.stable_guess_count > MAX_GUESSES {
            return Err("稳定端端口猜测数量超出范围");
        }
        if self.max_predicted_targets > 64 {
            return Err("预测目标数量超出范围");
        }
        match self.strategy {
            TraversalStrategy::DirectCandidates | TraversalStrategy::RelayMaintenance => {
                if self.initiator_role != PunchRole::Stable
                    || self.responder_role != PunchRole::Stable
                    || self.stable_guess_count != 0
                {
                    return Err("直探策略不允许端口猜测或困难端角色");
                }
            }
            TraversalStrategy::AsymmetricBirthday => {
                if self.initiator_role == self.responder_role {
                    return Err("非对称生日策略必须区分稳定端与困难端");
                }
                if self.stable_guess_count == 0
                    || self.difficult_socket_count < MIN_DIFFICULT_SOCKETS
                {
                    return Err("非对称生日策略预算不足");
                }
            }
            TraversalStrategy::PredictableStride => {
                if self.initiator_role == self.responder_role || self.difficult_socket_count == 0 {
                    return Err("可预测对称策略必须区分稳定端与困难端");
                }
            }
            TraversalStrategy::DualPredictable => {
                if self.initiator_role != PunchRole::Stable
                    || self.responder_role != PunchRole::Stable
                    || self.max_predicted_targets == 0
                {
                    return Err("双侧可预测策略需要稳定端预测预算");
                }
            }
        }
        Ok(())
    }

    /// 按本端是否为发起方返回本地角色。
    pub const fn role_for(&self, initiator: bool) -> PunchRole {
        if initiator {
            self.initiator_role
        } else {
            self.responder_role
        }
    }

    /// 供遥测和诊断使用的稳定策略标识。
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

/// 根据双方最新观测选择和角色一致的打洞计划。
///
/// 设计原因：角色必须在双方都提交当前套接字观测后确定；发起/应答顺序只用于固定角色映射，
/// 同一对 `(initiator, responder)` 观测在双方得到完全相同的计划，便于对端独立校验。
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

    // 双方都不是已确认 EIM。先处理可预测对称组合，再对双随机对称保持低频直探。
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
        // 单侧可预测时仍让其作为困难端让另一侧预测窗口，但预算保持保守。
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
        // 双方都没有已证实的稳定端或可预测步长；只做有界直探，等待后台维护复查或网络变化。
        return relay_maintenance_plan();
    }
    direct_plan(1200)
}

/// 双方都缺少可预测/稳定证据时的保守计划：零端口扩张、零猜测，仅保留直连候选探测。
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

/// 构造普通快速直探计划。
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

/// 从 NatProfile 推导本次要探测的预测端口列表；只取 `Sequential` 且带置信阈值的模型。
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
