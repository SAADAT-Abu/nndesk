//! 周期刷新公网映射诊断；临时观测套接字只用于发现真实网络变化，绝不改写实际传输套接字的映射。
//!
//! @author kongweiguang

use std::{
    future::Future,
    net::SocketAddr,
    time::{Duration, Instant},
};

use iroh::Endpoint;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::stun::{StunTopologyProbe, probe_stun_holding_socket_with_custom};

/// 已注入公网候选的来源与有效期；只清理本模块跟踪的候选，不改写原生 QAD 候选。
#[derive(Clone, Debug)]
struct PublishedCandidate {
    addr: SocketAddr,
    expires_at: Instant,
}

pub(crate) struct ExternalAddrMaintainer {
    cached: watch::Receiver<StunTopologyProbe>,
    generation: watch::Receiver<u64>,
    /// 保留发送端，确保禁用探测时代次 watch 不会立即断开导致监听空转。
    _generation_tx: watch::Sender<u64>,
    pub(crate) cancel: CancellationToken,
}

impl ExternalAddrMaintainer {
    /// 每代端点独占缓存、网络代次与取消令牌，使热切换后旧样本无法污染新端点。
    pub(crate) fn new(
        endpoint: &Endpoint,
        initial: StunTopologyProbe,
        extras: &[SocketAddr],
        enabled: bool,
    ) -> Self {
        let (sender, cached) = watch::channel(initial);
        let (generation_tx, generation) = watch::channel(0u64);
        let cancel = CancellationToken::new();
        if enabled {
            let extras = extras.to_vec();
            tokio::spawn(run_external_addr_maintainer_tracked(
                endpoint.clone(),
                sender,
                generation_tx.clone(),
                Duration::from_secs(60),
                cancel.clone(),
                move || {
                    let extras = extras.clone();
                    async move {
                        probe_stun_holding_socket_with_custom(&extras)
                            .await
                            .map(|(_, probe)| probe)
                            .unwrap_or_default()
                    }
                },
            ));
        }
        Self {
            cached,
            generation,
            _generation_tx: generation_tx,
            cancel,
        }
    }

    /// 读取同一轮完整快照，防止混用不同轮次的拓扑和端口。
    pub(crate) fn snapshot(&self) -> StunTopologyProbe {
        self.cached.borrow().clone()
    }

    /// 供会话级 P2P 演员监听真实公网变化并立即重置维护退避。
    pub(crate) fn generation(&self) -> watch::Receiver<u64> {
        self.generation.clone()
    }
}

impl Drop for ExternalAddrMaintainer {
    /// 宿主释放或替换端点时唤醒定时器及尚未结束的网络探测。
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// 兼容公开入口：不暴露代次通道，只做诊断缓存与陈旧候选失效保护。
pub async fn run_external_addr_maintainer<F: Future<Output = StunTopologyProbe>>(
    endpoint: Endpoint,
    cache: watch::Sender<StunTopologyProbe>,
    period: Duration,
    cancel: CancellationToken,
    probe: impl FnMut() -> F,
) {
    let (generation_tx, _generation_rx) = watch::channel(0u64);
    run_external_addr_maintainer_tracked(endpoint, cache, generation_tx, period, cancel, probe)
        .await;
}

/// 周期任务主体：临时套接字观测只更新诊断缓存与网络代次；
/// 真实公网 IP 变化时仅移除已失效的手动候选并触发 P2P 维护，绝不凭空合成或覆盖传输映射。
pub async fn run_external_addr_maintainer_tracked<F: Future<Output = StunTopologyProbe>>(
    endpoint: Endpoint,
    cache: watch::Sender<StunTopologyProbe>,
    generation: watch::Sender<u64>,
    period: Duration,
    cancel: CancellationToken,
    mut probe: impl FnMut() -> F,
) {
    let bound = endpoint
        .bound_sockets()
        .into_iter()
        .find(SocketAddr::is_ipv4);
    let initial = cache.borrow().clone();
    let ttl = period.saturating_mul(10).max(Duration::from_secs(1));
    let mut published: Vec<PublishedCandidate> = Vec::new();
    // 只有启动探测确实来自当前绑定端口时，外部候选才具备同套接字来源；其余临时推导不注入。
    if bound.is_some_and(|addr| initial.local_port == addr.port()) {
        for addr in initial.initial_candidate_addrs() {
            endpoint.add_external_addr(addr).await;
            published.push(PublishedCandidate {
                addr,
                expires_at: Instant::now() + ttl,
            });
        }
    }
    let mut observed_ip = initial.external_addr.map(|addr| addr.ip());
    loop {
        let sample = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            sample = async { tokio::time::sleep(period).await; probe().await } => sample,
        };
        let now = Instant::now();
        let sample_ip = sample.external_addr.map(|addr| addr.ip());
        let mut changed = false;
        if let Some(ip) = sample_ip {
            if observed_ip.is_some_and(|previous| previous != ip) {
                changed = true;
            }
            observed_ip = Some(ip);
        }
        let mut stale: Vec<SocketAddr> = published
            .iter()
            .filter(|candidate| {
                now >= candidate.expires_at || sample_ip.is_some_and(|ip| candidate.addr.ip() != ip)
            })
            .map(|candidate| candidate.addr)
            .collect();
        stale.sort_unstable();
        stale.dedup();
        if !stale.is_empty() {
            for addr in &stale {
                endpoint.remove_external_addr(addr).await;
            }
            published.retain(|candidate| !stale.contains(&candidate.addr));
            changed = true;
        }
        if changed {
            let next_generation = generation.borrow().wrapping_add(1);
            let _ = generation.send(next_generation);
        }
        cache.send_replace(sample);
    }
}
