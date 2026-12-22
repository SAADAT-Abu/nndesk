//! Periodically refreshes public mapping diagnostics; the temporary observation socket is only used
//! to discover real network changes and never rewrites the actual transport socket's mapping.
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

/// Source and validity of injected public candidates; only candidates tracked by this module are
/// cleaned up, never rewriting native QAD candidates.
#[derive(Clone, Debug)]
struct PublishedCandidate {
    addr: SocketAddr,
    expires_at: Instant,
}

pub(crate) struct ExternalAddrMaintainer {
    cached: watch::Receiver<StunTopologyProbe>,
    generation: watch::Receiver<u64>,
    /// Keeps the sender, so the generation watch is not disconnected immediately when probing is
    /// disabled and the listener does not spin.
    _generation_tx: watch::Sender<u64>,
    pub(crate) cancel: CancellationToken,
}

impl ExternalAddrMaintainer {
    /// Each endpoint generation owns its cache, network generation and cancel token, so old samples
    /// cannot pollute the new endpoint after a hot switch.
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

    /// Reads a complete snapshot of the same round, so topology and ports from different rounds are
    /// never mixed.
    pub(crate) fn snapshot(&self) -> StunTopologyProbe {
        self.cached.borrow().clone()
    }

    /// Lets the session-level P2P actor watch real public network changes and reset the maintenance
    /// backoff immediately.
    pub(crate) fn generation(&self) -> watch::Receiver<u64> {
        self.generation.clone()
    }
}

impl Drop for ExternalAddrMaintainer {
    /// Wakes the timer and unfinished network probes when the host releases or replaces the
    /// endpoint.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Compatible public entry: exposes no generation channel, only diagnostics caching and protection
/// against stale candidates.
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

/// Body of the periodic task: temporary socket observations only update the diagnostics cache and
/// network generation;
/// when the real public IP changes it only removes stale manual candidates and triggers P2P
/// maintenance, never inventing or overwriting the transport mapping.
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
    // Only when the startup probe really came from the currently bound port does an external
    // candidate have the same socket origin; other temporary derivations are not injected.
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
