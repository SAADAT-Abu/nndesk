//! Deterministic loopback NAT simulator: replaces only outbound routing, with all receives still
//! going through real UDP sockets.
//! Supports EIM/Cone filtering, ADM/APDM random and predictable step allocation, and public alias
//! cross-IP scenarios.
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

/// Simulator NAT type; port sequences and filtering rules are modelled separately.
#[derive(Clone, Copy, Debug)]
pub enum NatKind {
    /// Endpoint-independent mapping with unrestricted filtering (Full Cone).
    Full,
    /// Endpoint-independent mapping, allowing only source IPs already communicated with.
    AddressRestricted,
    /// Endpoint-independent mapping, allowing only source IPs and ports already communicated with.
    PortRestricted,
    /// Address-dependent mapping (ADM), allocating mappings per destination IP.
    Adm,
    /// Address and port dependent mapping (APDM), with random port allocation.
    ApdmRandom,
    /// Address and port dependent mapping (APDM), with predictable step and bounded jitter
    /// allocation.
    ApdmStride { base: u16, stride: i32, jitter: u16 },
    /// Announces a public alias different from the real exit, forcing both sides to use
    /// authenticated peer-reflexive.
    Alias,
}

impl NatKind {
    /// Whether the symmetric mapping distinguishes by destination address/port.
    fn mapping_key(self, dest: SocketAddr) -> Option<SocketAddr> {
        match self {
            Self::Adm => Some(SocketAddr::new(dest.ip(), 0)),
            Self::ApdmRandom | Self::ApdmStride { .. } => Some(dest),
            _ => None,
        }
    }

    /// Whether inbound sources are restricted exactly by port.
    fn strict_filter(self) -> bool {
        matches!(
            self,
            Self::PortRestricted | Self::Adm | Self::ApdmRandom | Self::ApdmStride { .. }
        )
    }

    /// Whether inbound is restricted only by source IP.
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

/// Single-side NAT gateway: client sockets bind 127.0.0.1, and exit sockets bind a dedicated 127/8
/// public IP.
pub struct Gateway {
    kind: NatKind,
    public_ip: Ipv4Addr,
    advertised_ip: Ipv4Addr,
    state: Mutex<State>,
    sent: AtomicU64,
    delivered: AtomicU64,
}

/// Generates a 127/8 subnet exclusive to the current test, so fixed ports of parallel tests do not
/// interfere.
fn next_public_pair() -> (Ipv4Addr, Ipv4Addr) {
    let pair = NEXT_SUBNET.fetch_add(1, Ordering::Relaxed);
    let subnet = 40 + (pair % 180) as u8;
    let third = 20 + (pair / 180) as u8;
    (
        Ipv4Addr::new(127, third, subnet, 1),
        Ipv4Addr::new(127, third, subnet, 2),
    )
}

/// Bounded jitter mode, staying within the step's monotonic range so adjacent mapping ports are
/// never equal.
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
    // Takes only non-negative offsets to keep the step monotonic, while covering observation jitter
    // residuals of 0..=2.
    let pattern = [0_i32, 1, 0, 2, 0, 1];
    pattern[index % pattern.len()].clamp(0, limit)
}

/// Derives a deterministic pseudo-random unprivileged port from the seed, allocation number and
/// retry count.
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

/// Computes the candidate port of a given allocation number; step mode ignores the retry offset to
/// keep the prediction relationship.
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
    /// Builds one side's gateway and binds the announced slot 0 port; the client binds 127.0.0.1
    /// itself afterwards.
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

    /// Returns the announced address: the alias type uses a different public IP, driving the
    /// cross-IP peer-reflexive path.
    pub fn advertised(&self) -> SocketAddr {
        let port = self.state.lock().unwrap().slots[0].port;
        SocketAddr::new(IpAddr::V4(self.advertised_ip), port)
    }

    /// Returns the actual exit public IPv4, used to build observation profiles.
    pub fn public_ip(&self) -> Ipv4Addr {
        self.public_ip
    }

    /// Returns the predicted port of a given allocation number (without taking the mapping early),
    /// for building predictable NAT observation profiles.
    pub fn planned_port(&self, index: usize) -> u16 {
        let seed = self.state.lock().unwrap().seed;
        candidate_port(self.kind, seed, index, 0)
    }

    /// Takes up several mapping slots in advance, simulating port allocation numbers already used
    /// by earlier STUN transactions.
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

    /// Binds a new exit socket; on a port conflict random mode retries, while step mode reports the
    /// error directly.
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

    /// Creates or reuses the NAT mapping between an internal client and a target, recording the
    /// outbound filtering opening.
    fn open_mapping(&self, source: SocketAddr, dest: SocketAddr) -> io::Result<Arc<UdpSocket>> {
        let mut state = self.state.lock().unwrap();
        let key = (source, self.kind.mapping_key(dest));
        let index = if let Some(index) = state.mapping.get(&key) {
            *index
        } else {
            let index = if self.kind.mapping_key(dest).is_none() && state.slots[0].owner.is_none() {
                0
            } else {
                // The sequence number only advances after a successful bind: otherwise one port
                // conflict would permanently shift later allocation numbers out of line with the
                // slot length,
                // making the step simulator fail the whole hole punching round directly (a
                // root-cause fix rather than loosening the assertion).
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

    /// Checks that the destination port really belongs to this side's NAT mapping, then applies the
    /// filtering policy separately, returning the target internal endpoint and inbound exit socket.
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

    /// Synchronous send hook: called by the engine to complete this side's outbound mapping and
    /// deliver to the other side's internal socket.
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

    /// One-way forwarding loop after the QUIC handshake: reads inbound traffic at this side's exit
    /// and forwards it to the other side's internal endpoint.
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

    /// Public send count, used to check the regression statistics budget rather than only observing
    /// successful results.
    pub fn sent_count(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Count of deliveries that successfully reached the other side's internal socket.
    pub fn delivered_count(&self) -> u64 {
        self.delivered.load(Ordering::Relaxed)
    }
}
