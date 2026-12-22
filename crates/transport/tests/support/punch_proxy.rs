//! A loopback-only UDP forwarder that keeps the socket open to simulate a two-way black hole with
//! no ICMP or CONNECTION_CLOSE. @author kongweiguang

use nndesk_protocol::P2pUpgradeMessage;
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::net::UdpSocket;

pub struct PunchProxy {
    addr: SocketAddr,
    endpoints: Arc<Mutex<[Option<SocketAddr>; 2]>>,
    blocked: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl PunchProxy {
    /// Both endpoints share the same reachable public mapping model, with TLS and hole punching
    /// packets passed through fully.
    pub async fn start() -> Arc<Self> {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let endpoints = Arc::new(Mutex::new([None; 2]));
        let routes = endpoints.clone();
        let blocked = Arc::new(AtomicBool::new(false));
        let loss = blocked.clone();
        let task = tokio::spawn(async move {
            let mut packet = [0; 65536];
            while let Ok((size, source)) = socket.recv_from(&mut packet).await {
                let [viewer, host] = *routes.lock().unwrap();
                let target = if Some(source) == viewer {
                    host
                } else if Some(source) == host {
                    viewer
                } else {
                    None
                };
                if let Some(target) = target
                    && !loss.load(Ordering::Acquire)
                {
                    socket.send_to(&packet[..size], target).await.unwrap();
                }
            }
        });
        Arc::new(Self {
            addr,
            endpoints,
            blocked,
            task,
        })
    }

    /// Replaces only the network candidates in the signalling, keeping the original round and both
    /// sides' real certificate fingerprints.
    pub fn redirect(&self, signal: &mut P2pUpgradeMessage) {
        let (slot, addrs) = match signal {
            P2pUpgradeMessage::Offer {
                direct_candidates, ..
            }
            | P2pUpgradeMessage::TraversalV2Offer {
                direct_candidates, ..
            } => (0, direct_candidates),
            P2pUpgradeMessage::Answer {
                direct_candidates, ..
            }
            | P2pUpgradeMessage::TraversalV2Answer {
                direct_candidates, ..
            } => (1, direct_candidates),
            _ => return,
        };
        self.endpoints.lock().unwrap()[slot] = addrs
            .iter()
            .filter_map(|addr| addr.parse::<SocketAddr>().ok())
            .find(|addr| addr.ip().is_loopback());
        *addrs = vec![self.addr.to_string()];
    }

    /// Drops every later packet without sending a close notification to either side.
    pub fn blackhole(&self) {
        self.blocked.store(true, Ordering::Release);
    }

    /// Resumes forwarding to verify the link after a brief receive gap.
    pub fn resume(&self) {
        self.blocked.store(false, Ordering::Release);
    }

    /// Records the actual hole punching source port, for verifying an immediate rebind after close.
    pub fn viewer_addr(&self) -> SocketAddr {
        self.endpoints.lock().unwrap()[0].unwrap()
    }
}

impl Drop for PunchProxy {
    /// Reclaims the UDP bindings belonging only to this round as soon as the test finishes.
    fn drop(&mut self) {
        self.task.abort();
    }
}
