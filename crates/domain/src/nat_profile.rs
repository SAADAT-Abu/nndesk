//! 证据驱动的 NAT 映射/过滤/端口分配模型：只描述观测事实与纯预测规则，零 I/O。
//!
//! @author kongweiguang

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde::{Deserialize, Serialize};

/// 映射行为（RFC 4787 语义），与入站过滤行为相互独立。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum MappingBehavior {
    /// 观测不足或存在相互矛盾的多出口证据，不能据此选择激进策略。
    #[default]
    Unknown,
    /// 端点无关映射（EIM）：同一套接字访问任意目标得到相同外部地址。
    EndpointIndependent,
    /// 地址相关映射（ADM）：仅按目的 IP 分配，同 IP 不同端口复用映射。
    AddressDependent,
    /// 地址与端口相关映射（APDM）：目的 IP 或端口变化都会产生新映射。
    AddressPortDependent,
}

impl MappingBehavior {
    /// 返回面向日志与诊断的稳定小写分类码。
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::EndpointIndependent => "eim",
            Self::AddressDependent => "adm",
            Self::AddressPortDependent => "apdm",
        }
    }
}

/// 入站过滤行为；基础 STUN Binding 无法观测过滤规则时保持 `Unknown`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum FilteringBehavior {
    #[default]
    Unknown,
    EndpointIndependent,
    AddressDependent,
    AddressPortDependent,
}

/// 对称 NAT 的端口分配模型。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PortAllocation {
    #[default]
    Unknown,
    /// 内外端口一致，可直接复用本机端口作为候选。
    Preserved,
    /// 可预测步长分配；`deviation` 记录观测序列相对主步长的最大偏移，用于决定邻居容差。
    Sequential {
        stride: i32,
        confidence: u8,
        deviation: u16,
    },
    /// 多目标观测显示端口跳变不可用统一线性步长解释。
    Randomized,
}

impl PortAllocation {
    /// 基于末尾观测端口与主步长推导后续预测端口，按“步进优先、邻居容差其次”排序并去重。
    ///
    /// 设计约束：预测必须落在合法单播端口范围 `[1024, 65535]` 内，且总数不超过预算，
    /// 防止单个远端 IP 的预测扩张挤占整轮探测预算。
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
                // 单向步长越界后继续推进只会离合法域更远；负向步长同样立即停止。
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

/// 单端 NAT 观测档案：候选、分配与过滤行为分离记录，避免把同 IP 双端口误认为 EIM。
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
    /// 从实际打洞套接字观测到的公网映射端点（按观测强度截断为最多 4 个）。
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

/// 最大对外观测公网地址数，限制协议帧大小与后续策略循环。
pub const MAX_OBSERVED_PUBLIC_ADDRS: usize = 4;

impl NatProfile {
    /// 规范化协议输入：剔除非法端口/全零地址，去重后**保留最近** `MAX_OBSERVED_PUBLIC_ADDRS` 个。
    ///
    /// 设计原因：端口步长预测以最后一条观测为基准，若截断保留最早四条，
    /// 多站点探测下 `next_port` 会落后于实际分配好几个序号，预测窗口全数落空（审计 P1-02）。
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

    /// 判断端点是否提供稳定映射：只有经多异源确认的 EIM 才可直接作为稳定发射端。
    pub fn is_stable(&self) -> bool {
        self.mapping == MappingBehavior::EndpointIndependent
    }

    /// 判断端点是否属于目的相关映射（对称 NAT 类），需要稳定端或预测协同。
    pub fn is_difficult(&self) -> bool {
        matches!(
            self.mapping,
            MappingBehavior::AddressDependent | MappingBehavior::AddressPortDependent
        )
    }

    /// 判断端口分配是否存在可用于预测的确定性步长证据。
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

    /// 提取可用于端口扩张的唯一公网 IPv4 列表（永远不包含 LAN/IPv6 候选）。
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

    /// 基于末尾观测映射推导预测端口窗口；调用方只对公共 IPv4 目标开展扩张。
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

    /// 返回最近一次观测到的公网 IPv4 端口（步长预测的唯一基准）。
    pub fn latest_ipv4_port(&self) -> Option<u16> {
        self.observed_public_addrs
            .iter()
            .rev()
            .find(|addr| addr.is_ipv4())
            .map(SocketAddr::port)
    }
}
