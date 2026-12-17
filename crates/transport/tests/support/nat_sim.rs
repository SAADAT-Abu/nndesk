//! 确定性环回 NAT 模拟器：只替换出站路由，全部收包仍走真实 UDP 套接字。
//! 支持 EIM/Cone 过滤、ADM/APDM 随机与可预测步长分配，以及公网别名跨 IP 场景。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::net::UdpSocket;

const PORT_MIN: u32 = 1024;
const PORT_RANGE: u32 = 64_512;

static NEXT_SUBNET: AtomicU64 = AtomicU64::new(40);

/// 模拟器 NAT 类型；端口序列与过滤规则分离建模。
#[derive(Clone, Copy, Debug)]
pub enum NatKind {
    /// 端点无关映射与无限制过滤（Full Cone）。
    Full,
    /// 端点无关映射，仅允许已通信过的源 IP。
    AddressRestricted,
    /// 端点无关映射，仅允许已通信过的源 IP 与端口。
    PortRestricted,
    /// 地址相关映射（ADM），按目的 IP 分配映射。
    Adm,
    /// 地址端口相关映射（APDM），随机端口分配。
    ApdmRandom,
    /// 地址端口相关映射（APDM），可预测步长与有界抖动分配。
    ApdmStride { base: u16, stride: i32, jitter: u16 },
    /// 对外通告与真实出口不同的公网别名，迫使双方使用认证 peer-reflexive。
    Alias,
}

impl NatKind {
    /// 对称映射是否按目的地址/端口区分。
    fn mapping_key(self, dest: SocketAddr) -> Option<SocketAddr> {
        match self {
            Self::Adm => Some(SocketAddr::new(dest.ip(), 0)),
            Self::ApdmRandom | Self::ApdmStride { .. } => Some(dest),
            _ => None,
        }
    }

    /// 是否按端口精确限制入站来源。
    fn strict_filter(self) -> bool {
        matches!(
            self,
            Self::PortRestricted | Self::Adm | Self::ApdmRandom | Self::ApdmStride { .. }
        )
    }

    /// 是否只按源 IP 限制入站。
    fn address_filter(self) -> bool {
        matches!(self, Self::AddressRestricted)
    }
}

struct Slot {
    socket: Option<Arc<UdpSocket>>,
    port: u16,
    owner: Option<SocketAddr>,
    opened: HashSet<SocketAddr>,
    opened_ips: HashSet<IpAddr>,
}

struct State {
    slots: Vec<Slot>,
    mapping: HashMap<(SocketAddr, Option<SocketAddr>), usize>,
    next_slot: usize,
    seed: u64,
}

/// 单侧 NAT 网关：客户端套接字绑定 127.0.0.1，出口套接字绑定专属 127/8 公网 IP。
pub struct Gateway {
    kind: NatKind,
    public_ip: Ipv4Addr,
    advertised_ip: Ipv4Addr,
    state: Mutex<State>,
    sent: AtomicU64,
    delivered: AtomicU64,
}

/// 生成当前测试独占的 127/8 子网，避免并行测试的固定端口互相干扰。
fn next_public_pair() -> (Ipv4Addr, Ipv4Addr) {
    let pair = NEXT_SUBNET.fetch_add(1, Ordering::Relaxed);
    let subnet = 40 + (pair % 180) as u8;
    let third = 20 + (pair / 180) as u8;
    (
        Ipv4Addr::new(127, third, subnet, 1),
        Ipv4Addr::new(127, third, subnet, 2),
    )
}

/// 有界抖动模式，保持在步长单调区间内，避免相邻映射端口相等。
fn stride_jitter(index: usize, stride: i32, amplitude: u16) -> i32 {
    let max_offset = if stride > 0 {
        (stride / 2).max(0)
    } else if stride < 0 {
        (stride / 2).min(0)
    } else {
        0
    };
    let limit = i32::from(amplitude).min(max_offset.abs());
    if limit == 0 {
        return 0;
    }
    // 仅取非负偏移保持步长单调，同时覆盖 0..=2 的观测抖动残差。
    let pattern = [0_i32, 1, 0, 2, 0, 1];
    pattern[index % pattern.len()].clamp(0, limit)
}

/// 由种子、分配序号与重试次数导出确定性伪随机非特权端口。
fn random_port(seed: u64, index: usize, attempt: u32) -> u16 {
    let mut number = seed
        ^ (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ u64::from(attempt).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    number ^= number >> 30;
    number = number.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    number ^= number >> 27;
    number = number.wrapping_mul(0x94d0_49bb_1331_11eb);
    number ^= number >> 31;
    (PORT_MIN + (number % u64::from(PORT_RANGE)) as u32) as u16
}

/// 计算指定分配序号的候选端口；步长模式忽略重试偏移以保持预测关系。
fn candidate_port(kind: NatKind, seed: u64, index: usize, attempt: u32) -> u16 {
    match kind {
        NatKind::ApdmStride {
            base,
            stride,
            jitter,
        } => {
            let nominal =
                i32::from(base) + stride * index as i32 + stride_jitter(index, stride, jitter);
            nominal.clamp(PORT_MIN as i32, 65_535) as u16
        }
        _ => random_port(seed, index, attempt),
    }
}

impl Gateway {
    /// 构造一侧网关并绑定对外通告的 slot 0 端口；客户端后续自行绑定 127.0.0.1。
    pub async fn new(kind: NatKind, seed: u64) -> Self {
        let (left, right) = next_public_pair();
        let public_ip = if seed & 1 == 0 { left } else { right };
        let advertised_ip = if matches!(kind, NatKind::Alias) {
            Ipv4Addr::new(
                public_ip.octets()[0],
                public_ip.octets()[1],
                public_ip.octets()[2],
                public_ip.octets()[3].wrapping_add(80),
            )
        } else {
            public_ip
        };
        let mut socket = None;
        for attempt in 0..64 {
            let port = candidate_port(kind, seed, 0, attempt);
            if let Ok(bound) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(public_ip), port)).await {
                socket = Some((port, bound));
                break;
            }
        }
        let (port, socket) = socket.expect("模拟器出口端口应可绑定");
        let state = State {
            slots: vec![Slot {
                socket: Some(Arc::new(socket)),
                port,
                owner: None,
                opened: HashSet::new(),
                opened_ips: HashSet::new(),
            }],
            mapping: HashMap::new(),
            next_slot: 1,
            seed,
        };
        Self {
            kind,
            public_ip,
            advertised_ip,
            state: Mutex::new(state),
            sent: AtomicU64::new(0),
            delivered: AtomicU64::new(0),
        }
    }

    /// 返回对外通告地址：alias 类型使用不同公网 IP，驱动跨 IP peer-reflexive 路径。
    pub fn advertised(&self) -> SocketAddr {
        let port = self.state.lock().unwrap().slots[0].port;
        SocketAddr::new(IpAddr::V4(self.advertised_ip), port)
    }

    /// 返回实际出口公网 IPv4，用于构造观测档案。
    pub fn public_ip(&self) -> Ipv4Addr {
        self.public_ip
    }

    /// 返回指定分配序号的预测端口（不提前占用映射），供构造可预测 NAT 观测档案。
    pub fn planned_port(&self, index: usize) -> u16 {
        let seed = self.state.lock().unwrap().seed;
        candidate_port(self.kind, seed, index, 0)
    }

    /// 预先占用若干映射槽，模拟先前 STUN 事务已消耗的端口分配序号。
    pub fn reserve_observations(&self, count: usize) {
        let mut state = self.state.lock().unwrap();
        while state.slots.len() < count {
            let index = state.slots.len();
            let attempts = if matches!(self.kind, NatKind::ApdmStride { .. }) {
                1
            } else {
                32
            };
            let mut bound = false;
            for attempt in 0..attempts {
                let port = candidate_port(self.kind, state.seed, index, attempt);
                if port == 0 || state.slots.iter().any(|slot| slot.port == port) {
                    continue;
                }
                let Ok(std_socket) =
                    std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(self.public_ip), port))
                else {
                    continue;
                };
                if std_socket.set_nonblocking(true).is_err() {
                    continue;
                }
                let Ok(socket) = UdpSocket::from_std(std_socket) else {
                    continue;
                };
                state.slots.push(Slot {
                    socket: Some(Arc::new(socket)),
                    port,
                    owner: None,
                    opened: HashSet::new(),
                    opened_ips: HashSet::new(),
                });
                bound = true;
                break;
            }
            if !bound {
                break;
            }
        }
        state.next_slot = state.next_slot.max(state.slots.len());
    }

    /// 绑定新的出口套接字；端口冲突时随机模式重试、步长模式直接报告错误。
    fn bind_slot(&self, state: &mut State, index: usize) -> io::Result<usize> {
        let attempts = if matches!(self.kind, NatKind::ApdmStride { .. }) {
            1
        } else {
            32
        };
        for attempt in 0..attempts {
            let port = candidate_port(self.kind, state.seed, index, attempt);
            if port == 0 || state.slots.iter().any(|slot| slot.port == port) {
                continue;
            }
            let Ok(std_socket) =
                std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(self.public_ip), port))
            else {
                continue;
            };
            if std_socket.set_nonblocking(true).is_err() {
                continue;
            }
            let Ok(socket) = UdpSocket::from_std(std_socket) else {
                continue;
            };
            let new_index = state.slots.len();
            if index != new_index {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "模拟端口分配顺序错误",
                ));
            }
            state.slots.push(Slot {
                socket: Some(Arc::new(socket)),
                port,
                owner: None,
                opened: HashSet::new(),
                opened_ips: HashSet::new(),
            });
            return Ok(index);
        }
        Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!(
                "无可用模拟端口 index={index} next={} len={} ip={}",
                state.next_slot,
                state.slots.len(),
                self.public_ip
            ),
        ))
    }

    /// 为内部客户端与目标建立或复用 NAT 映射，并记录出站过滤开口。
    fn open_mapping(&self, source: SocketAddr, dest: SocketAddr) -> io::Result<Arc<UdpSocket>> {
        let mut state = self.state.lock().unwrap();
        let key = (source, self.kind.mapping_key(dest));
        let index = if let Some(index) = state.mapping.get(&key) {
            *index
        } else {
            let index = if self.kind.mapping_key(dest).is_none() && state.slots[0].owner.is_none() {
                0
            } else {
                // 序号只在绑定成功后推进：否则一次端口冲突会让后续分配序号与槽位长度永久错位，
                // 使步长模拟器直接把整轮打洞判失败（根因修复，而非放宽断言）。
                let next = state.next_slot;
                let index = self.bind_slot(&mut state, next)?;
                state.next_slot = index.saturating_add(1);
                index
            };
            let slot = &mut state.slots[index];
            slot.owner = Some(source);
            state.mapping.insert(key, index);
            index
        };
        let slot = &mut state.slots[index];
        if self.kind.address_filter() || self.kind.strict_filter() {
            slot.opened_ips.insert(dest.ip());
        }
        if self.kind.strict_filter() {
            slot.opened.insert(dest);
        }
        slot.socket
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "出口未绑定"))
    }

    /// 校验目的端口确实属于本侧 NAT 映射，再独立应用过滤策略，并返回目标内部端点与入站出口套接字。
    fn recipient_slot(
        &self,
        dest: SocketAddr,
        from: SocketAddr,
    ) -> Option<(SocketAddr, Arc<UdpSocket>)> {
        if dest.ip() != IpAddr::V4(self.public_ip) && dest.ip() != IpAddr::V4(self.advertised_ip) {
            return None;
        }
        let state = self.state.lock().unwrap();
        let index = state
            .slots
            .iter()
            .position(|slot| slot.port == dest.port() && slot.owner.is_some())?;
        let slot = &state.slots[index];
        let allowed = if self.kind.strict_filter() {
            slot.opened.contains(&from)
        } else if self.kind.address_filter() {
            slot.opened_ips.contains(&from.ip())
        } else {
            true
        };
        let target = slot.owner?;
        let socket = slot.socket.clone()?;
        (allowed && target.port() != 0).then_some((target, socket))
    }

    /// 同步发送钩子：由引擎调用，完成本侧出站映射并向对侧内部套接字投递。
    pub fn send_sync(
        &self,
        peer: &Gateway,
        source: SocketAddr,
        bytes: &[u8],
        dest: SocketAddr,
    ) -> io::Result<usize> {
        self.sent.fetch_add(1, Ordering::Relaxed);
        let exit = self.open_mapping(source, dest)?;
        let exit_addr = exit.local_addr()?;
        if let Some((target, _)) = peer.recipient_slot(dest, exit_addr) {
            peer.delivered.fetch_add(1, Ordering::Relaxed);
            let mut attempts = 0;
            loop {
                match exit.try_send_to(bytes, target) {
                    Ok(size) => return Ok(size),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock && attempts < 64 => {
                        attempts += 1;
                        std::thread::yield_now();
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(bytes.len())
    }

    /// QUIC 已握手后的单向转发循环：读取本侧出口入站并转发到对侧内部端点。
    pub async fn forward_loop(
        &self,
        peer: &Gateway,
        local: SocketAddr,
        remote: SocketAddr,
    ) -> io::Result<()> {
        let egress = self.open_mapping(local, remote)?;
        let egress_addr = egress.local_addr()?;
        let (destination, ingress) = peer
            .recipient_slot(remote, egress_addr)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "对侧打洞映射不存在"))?;
        let mut buffer = vec![0_u8; 65_536];
        loop {
            let (size, source) = ingress.recv_from(&mut buffer).await?;
            if source != local {
                continue;
            }
            egress.send_to(&buffer[..size], destination).await?;
        }
    }

    /// 公开发送计数，用于回归统计预算而非只观察成功结果。
    pub fn sent_count(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// 成功进入对侧内部套接字的投递计数。
    pub fn delivered_count(&self) -> u64 {
        self.delivered.load(Ordering::Relaxed)
    }
}
