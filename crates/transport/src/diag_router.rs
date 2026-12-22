//! Transparent link diagnostics response router (`DiagProbeRouter`), host-side `DiagProbeResponse`
//! construction helper and five-state path mode mapping.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::{LinkPathMode, PeerNetEnvSnapshot, TransportPathKind};
use nndesk_protocol::{ControlMessage, MAX_DIAG_PROBE_PAYLOAD_BYTES, xorshift64_payload};
use tokio::sync::oneshot;

const HOST_ECHO_SEED_SALT: u64 = 0xD1A6_5EED_CAFE_BABE;

/// Summary of a single `DiagProbeResponse` (lightweight metadata with the large download bytes
/// stripped).
#[derive(Clone, Debug)]
pub struct DiagProbeReply {
    pub probe_id: u64,
    pub client_send_us: u64,
    pub host_env: PeerNetEnvSnapshot,
    pub downlink_bytes: usize,
}

type ProbeReplySender = oneshot::Sender<(Instant, DiagProbeReply)>;
type ProbeWaiterMap = HashMap<u64, ProbeReplySender>;

/// `DiagProbeResponse` router shared by active session control pumps: wakes the waiting diagnostics
/// task by `probe_id`.
#[derive(Clone, Default)]
pub struct DiagProbeRouter {
    next_id: Arc<AtomicU64>,
    waiters: Arc<StdMutex<ProbeWaiterMap>>,
}

impl DiagProbeRouter {
    /// Creates an empty diagnostics response router.
    pub fn new() -> Self {
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
            waiters: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    /// Allocates a unique monotonically increasing `probe_id` and registers a single-use response
    /// channel.
    pub fn register(&self) -> (u64, oneshot::Receiver<(Instant, DiagProbeReply)>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, tx);
        (id, rx)
    }

    /// Reclaims the pending wait slot of the given `probe_id` on cancellation or timeout.
    pub fn cancel(&self, probe_id: u64) {
        self.waiters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&probe_id);
    }

    /// Called by the viewer's Plane 0 receive pump: if the message is a `DiagProbeResponse`,
    /// delivers it to the matching waiter and returns `true`.
    pub fn deliver_control_message(&self, message: &ControlMessage) -> bool {
        let ControlMessage::DiagProbeResponse {
            probe_id,
            client_send_us,
            host_env,
            downlink_payload,
        } = message
        else {
            return false;
        };
        let arrived_at = Instant::now();
        let tx = self
            .waiters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(probe_id);
        if let Some(sender) = tx {
            let _ = sender.send((
                arrived_at,
                DiagProbeReply {
                    probe_id: *probe_id,
                    client_send_us: *client_send_us,
                    host_env: host_env.clone(),
                    downlink_bytes: downlink_payload.len(),
                },
            ));
        }
        true
    }
}

/// Pure function building the one-shot response when the host receives
/// `ControlMessage::DiagProbeRequest`:
/// truncates `echo_bytes <= 512 KiB` automatically and fills the download speed test payload with
/// deterministic incompressible `xorshift64`.
pub fn build_diag_probe_response(
    probe_id: u64,
    client_send_us: u64,
    echo_bytes: u32,
    host_env: PeerNetEnvSnapshot,
) -> ControlMessage {
    let clamped = (echo_bytes as usize).min(MAX_DIAG_PROBE_PAYLOAD_BYTES);
    let seed = probe_id ^ client_send_us ^ HOST_ECHO_SEED_SALT;
    let downlink_payload = if clamped == 0 {
        Vec::new()
    } else {
        xorshift64_payload(seed, clamped)
    };
    ControlMessage::DiagProbeResponse {
        probe_id,
        client_send_us,
        host_env,
        downlink_payload,
    }
}

/// Maps the transport layer `PeerConnectionStats` exactly to the diagnostics domain model's
/// five-state `LinkPathMode` (distinguishing public IPv4 and public IPv6 direct).
pub fn classify_link_path_mode(stats: &PeerConnectionStats) -> LinkPathMode {
    match stats.path_kind {
        TransportPathKind::DirectLan => LinkPathMode::Lan,
        TransportPathKind::Relay => LinkPathMode::Relay,
        TransportPathKind::Connecting => LinkPathMode::Unknown,
        TransportPathKind::DirectWan => {
            let is_native_v6 = stats
                .remote_addr
                .as_deref()
                .and_then(|raw| raw.trim().parse::<IpAddr>().ok())
                .is_some_and(|ip| matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none()));
            if is_native_v6 {
                LinkPathMode::DirectIpv6
            } else {
                LinkPathMode::DirectIpv4
            }
        }
    }
}
