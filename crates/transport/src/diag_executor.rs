//! 1.5-second bounded transparent two-way link diagnostics runner: measures real microsecond RTT
//! with `xorshift64` incompressible payloads,
//! first-difference jitter, packet loss and two-way burst throughput up/down (Mbps), and assembles
//! the domain layer `LinkDiagReport`.
//!
//! @author kongweiguang

use std::{
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use nndesk_application::{AppError, ports::transport::PeerTransport};
use nndesk_domain::{
    LinkDiagReport, LinkPathMode, NatTopologyKind, PeerNetEnvSnapshot, compute_rtt_stats,
    throughput_mbps,
};
use nndesk_protocol::{ControlMessage, MAX_DIAG_PROBE_PAYLOAD_BYTES, xorshift64_payload};

pub use crate::diag_router::{
    DiagProbeReply, DiagProbeRouter, build_diag_probe_response, classify_link_path_mode,
};
use crate::{
    net_env::{detect_local_network_env, local_private_ipv4s, shares_ipv4_lan_subnet},
    stun::probe_stun_topology,
};

/// Default total time budget of transparent link diagnostics (1.5 seconds).
pub const DEFAULT_DIAG_TOTAL_BUDGET: Duration = Duration::from_millis(1_500);
/// Default number of probes for latency and jitter sampling.
pub const DEFAULT_DIAG_RTT_PROBES: usize = 6;
/// Default number of chunks for the upload burst.
pub const DEFAULT_DIAG_UPLINK_CHUNKS: usize = 3;
/// Default incompressible bytes per upload burst chunk (64 KiB x 3 = 192 KiB).
pub const DEFAULT_DIAG_UPLINK_CHUNK_BYTES: usize = 64 * 1024;
/// Default number of chunks for the download burst.
pub const DEFAULT_DIAG_DOWNLINK_CHUNKS: usize = 3;
/// Default incompressible bytes per download burst chunk (96 KiB x 3 = 288 KiB).
pub const DEFAULT_DIAG_DOWNLINK_CHUNK_BYTES: u32 = 96 * 1024;

const MIN_STAGE_GUARD: Duration = Duration::from_millis(80);

/// Parameters for running transparent two-way link diagnostics.
#[derive(Clone, Debug)]
pub struct LinkDiagExecConfig {
    pub total_budget: Duration,
    pub rtt_probe_count: usize,
    pub rtt_probe_spacing: Duration,
    pub uplink_chunks: usize,
    pub uplink_chunk_bytes: usize,
    pub downlink_chunks: usize,
    pub downlink_chunk_bytes: u32,
    pub local_env: Option<PeerNetEnvSnapshot>,
    pub probe_local_stun: bool,
    pub mdns_discovered_peer: bool,
    pub peer_direct_addrs: Vec<String>,
}

impl Default for LinkDiagExecConfig {
    fn default() -> Self {
        Self {
            total_budget: DEFAULT_DIAG_TOTAL_BUDGET,
            rtt_probe_count: DEFAULT_DIAG_RTT_PROBES,
            rtt_probe_spacing: Duration::from_millis(25),
            uplink_chunks: DEFAULT_DIAG_UPLINK_CHUNKS,
            uplink_chunk_bytes: DEFAULT_DIAG_UPLINK_CHUNK_BYTES,
            downlink_chunks: DEFAULT_DIAG_DOWNLINK_CHUNKS,
            downlink_chunk_bytes: DEFAULT_DIAG_DOWNLINK_CHUNK_BYTES,
            local_env: None,
            probe_local_stun: true,
            mdns_discovered_peer: false,
            peer_direct_addrs: Vec::new(),
        }
    }
}

/// Runs the 1.5s transparent two-way diagnostics on an active connection whose external control
/// receive pump already forwards `DiagProbeRouter::deliver_control_message`.
pub async fn run_live_session_diagnostics(
    transport: &dyn PeerTransport,
    router: &DiagProbeRouter,
    config: LinkDiagExecConfig,
) -> Result<LinkDiagReport, AppError> {
    let started_at = Instant::now();
    let deadline = started_at + config.total_budget.max(Duration::from_millis(200));

    let local_env_fut = resolve_local_env(config.local_env.clone(), config.probe_local_stun);
    let probe_fut = execute_probe_stages(transport, router, &config, deadline);
    let (local_env, stage_out) = tokio::join!(local_env_fut, probe_fut);
    let stage_out = stage_out?;

    let final_stats = transport.stats();
    let path_mode = classify_link_path_mode(&final_stats);
    let rtt_stats = if stage_out.rtt_samples_ms.is_empty() {
        let fallback_rtt = final_stats.rtt_ms;
        if fallback_rtt > 0 {
            compute_rtt_stats(&[fallback_rtt])
        } else {
            compute_rtt_stats(&[])
        }
    } else {
        compute_rtt_stats(&stage_out.rtt_samples_ms)
    };

    let probe_loss_pct = if stage_out.probes_sent > 0 && stage_out.probes_lost > 0 {
        (stage_out.probes_lost as f32 / stage_out.probes_sent as f32 * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let loss_percent = final_stats.packet_loss_pct.max(probe_loss_pct);
    let same_lan_subnet = shares_any_local_lan_subnet(&config.peer_direct_addrs);
    let same_lan_mdns_missed =
        (config.mdns_discovered_peer || same_lan_subnet) && path_mode != LinkPathMode::Lan;

    Ok(LinkDiagReport {
        path_mode,
        rtt_avg_ms: rtt_stats.avg_ms,
        rtt_min_ms: rtt_stats.min_ms,
        rtt_max_ms: rtt_stats.max_ms,
        jitter_ms: rtt_stats.jitter_ms,
        uplink_mbps: stage_out.uplink_mbps,
        downlink_mbps: stage_out.downlink_mbps,
        loss_percent,
        local_env,
        remote_env: stage_out.remote_env,
        same_lan_mdns_missed,
    })
}

/// Runs the 1.5s transparent two-way diagnostics on a standalone diagnostics connection with no
/// external control receive loop (hosting a temporary receive task internally, released
/// automatically when done).
pub async fn run_standalone_link_diagnostics(
    transport: Arc<dyn PeerTransport>,
    config: LinkDiagExecConfig,
) -> Result<LinkDiagReport, AppError> {
    let router = DiagProbeRouter::new();
    let reader_router = router.clone();
    let reader_transport = Arc::clone(&transport);
    let reader_handle = tokio::spawn(async move {
        while let Ok(Some(msg)) = reader_transport.recv_control().await {
            let _ = reader_router.deliver_control_message(&msg);
        }
    });
    let result = run_live_session_diagnostics(transport.as_ref(), &router, config).await;
    reader_handle.abort();
    result
}

struct ProbeStagesOutcome {
    rtt_samples_ms: Vec<u32>,
    probes_sent: u32,
    probes_lost: u32,
    uplink_mbps: f32,
    downlink_mbps: f32,
    remote_env: PeerNetEnvSnapshot,
}

async fn execute_probe_stages(
    transport: &dyn PeerTransport,
    router: &DiagProbeRouter,
    config: &LinkDiagExecConfig,
    deadline: Instant,
) -> Result<ProbeStagesOutcome, AppError> {
    let mut rtt_samples_ms = Vec::with_capacity(config.rtt_probe_count.max(1));
    let mut min_rtt_us: Option<u64> = None;
    let mut probes_sent = 0_u32;
    let mut probes_lost = 0_u32;
    let mut remote_env = PeerNetEnvSnapshot::default();

    let rtt_stage_cap = (config.total_budget / 3).max(Duration::from_millis(220));
    let first_wait = remaining_until(deadline).min(rtt_stage_cap);
    probes_sent += 1;
    let probe_supported = match send_and_await_probe(transport, router, 64, 64, first_wait).await? {
        Some((elapsed, reply)) => {
            let rtt_us = (elapsed.as_micros() as u64).max(1);
            min_rtt_us = Some(rtt_us);
            rtt_samples_ms.push(micros_to_ceil_ms(rtt_us));
            remote_env = reply.host_env;
            true
        }
        None => {
            probes_lost += 1;
            false
        }
    };

    if !probe_supported {
        for _ in 0..4 {
            if remaining_until(deadline) < Duration::from_millis(35) {
                break;
            }
            let rtt = transport.stats().rtt_ms;
            if rtt > 0 {
                rtt_samples_ms.push(rtt);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        return Ok(ProbeStagesOutcome {
            rtt_samples_ms,
            probes_sent: 0,
            probes_lost: 0,
            uplink_mbps: 0.0,
            downlink_mbps: 0.0,
            remote_env,
        });
    }

    let extra_rtt_probes = config.rtt_probe_count.saturating_sub(1);
    for _ in 0..extra_rtt_probes {
        let rem = remaining_until(deadline);
        if rem <= config.rtt_probe_spacing + MIN_STAGE_GUARD {
            break;
        }
        if !config.rtt_probe_spacing.is_zero() {
            tokio::time::sleep(config.rtt_probe_spacing).await;
        }
        let per_wait = remaining_until(deadline).min(Duration::from_millis(220));
        if per_wait.is_zero() {
            break;
        }
        probes_sent += 1;
        match send_and_await_probe(transport, router, 64, 64, per_wait).await? {
            Some((elapsed, _)) => {
                let rtt_us = (elapsed.as_micros() as u64).max(1);
                min_rtt_us = Some(min_rtt_us.map_or(rtt_us, |prev| prev.min(rtt_us)));
                rtt_samples_ms.push(micros_to_ceil_ms(rtt_us));
            }
            None => probes_lost += 1,
        }
    }

    let half_rtt_us = min_rtt_us.unwrap_or(0) / 2;
    let uplink_mbps =
        measure_uplink_burst(transport, router, config, deadline, half_rtt_us).await?;
    let downlink_mbps =
        measure_downlink_burst(transport, router, config, deadline, half_rtt_us).await?;

    Ok(ProbeStagesOutcome {
        rtt_samples_ms,
        probes_sent,
        probes_lost,
        uplink_mbps,
        downlink_mbps,
        remote_env,
    })
}

async fn measure_uplink_burst(
    transport: &dyn PeerTransport,
    router: &DiagProbeRouter,
    config: &LinkDiagExecConfig,
    deadline: Instant,
    half_rtt_us: u64,
) -> Result<f32, AppError> {
    let rem_before_up = remaining_until(deadline);
    if config.uplink_chunks == 0
        || config.uplink_chunk_bytes == 0
        || rem_before_up < MIN_STAGE_GUARD
    {
        return Ok(0.0);
    }
    let up_budget = (rem_before_up / 2).max(MIN_STAGE_GUARD);
    let chunk_len = config.uplink_chunk_bytes.min(MAX_DIAG_PROBE_PAYLOAD_BYTES);
    let t_up_start = Instant::now();
    let mut total_up_bytes = 0_u64;
    let mut up_waiters = Vec::with_capacity(config.uplink_chunks);

    for idx in 0..config.uplink_chunks {
        let (probe_id, rx) = router.register();
        let payload = xorshift64_payload(probe_id ^ ((idx as u64 + 1) << 32), chunk_len);
        total_up_bytes += payload.len() as u64;
        let req = ControlMessage::DiagProbeRequest {
            probe_id,
            client_send_us: now_unix_us(),
            echo_bytes: 0,
            uplink_payload: payload,
        };
        if let Err(err) = transport.send_control(&req).await {
            router.cancel(probe_id);
            for (id, _) in up_waiters {
                router.cancel(id);
            }
            return Err(err);
        }
        up_waiters.push((probe_id, rx));
    }

    let mut mbps = 0.0;
    if let Some((last_id, last_rx)) = up_waiters.pop() {
        match tokio::time::timeout(up_budget, last_rx).await {
            Ok(Ok((done_at, _))) => {
                let raw_us =
                    (done_at.saturating_duration_since(t_up_start).as_micros() as u64).max(1);
                let one_way_us = raw_us.saturating_sub(half_rtt_us).max(raw_us / 2).max(1);
                mbps = throughput_mbps(total_up_bytes, one_way_us);
            }
            _ => router.cancel(last_id),
        }
    }
    for (id, _) in up_waiters {
        router.cancel(id);
    }
    Ok(mbps)
}

async fn measure_downlink_burst(
    transport: &dyn PeerTransport,
    router: &DiagProbeRouter,
    config: &LinkDiagExecConfig,
    deadline: Instant,
    half_rtt_us: u64,
) -> Result<f32, AppError> {
    let down_budget = remaining_until(deadline);
    if config.downlink_chunks == 0
        || config.downlink_chunk_bytes == 0
        || down_budget < Duration::from_millis(40)
    {
        return Ok(0.0);
    }
    let echo_len = config
        .downlink_chunk_bytes
        .min(MAX_DIAG_PROBE_PAYLOAD_BYTES as u32);
    let t_down_start = Instant::now();
    let mut waiters = Vec::with_capacity(config.downlink_chunks);
    for _ in 0..config.downlink_chunks {
        let (probe_id, rx) = router.register();
        let req = ControlMessage::DiagProbeRequest {
            probe_id,
            client_send_us: now_unix_us(),
            echo_bytes: echo_len,
            uplink_payload: Vec::new(),
        };
        if let Err(err) = transport.send_control(&req).await {
            router.cancel(probe_id);
            for (id, _) in waiters {
                router.cancel(id);
            }
            return Err(err);
        }
        waiters.push((probe_id, rx));
    }

    let mut total_down_bytes = 0_u64;
    let mut last_arrived = t_down_start;
    let mut waiters_iter = waiters.into_iter();
    for (probe_id, rx) in &mut waiters_iter {
        let rem = remaining_until(deadline);
        if rem.is_zero() {
            router.cancel(probe_id);
            continue;
        }
        match tokio::time::timeout(rem, rx).await {
            Ok(Ok((arrived_at, reply))) => {
                total_down_bytes += reply.downlink_bytes as u64;
                if arrived_at > last_arrived {
                    last_arrived = arrived_at;
                }
            }
            _ => {
                router.cancel(probe_id);
                break;
            }
        }
    }
    // When breaking out early on timeout, cancels the remaining unconsumed waiters, so no entries
    // linger in a long-session DiagProbeRouter.
    for (leftover_id, _) in waiters_iter {
        router.cancel(leftover_id);
    }
    if total_down_bytes == 0 {
        return Ok(0.0);
    }
    let raw_us = (last_arrived
        .saturating_duration_since(t_down_start)
        .as_micros() as u64)
        .max(1);
    let one_way_us = raw_us.saturating_sub(half_rtt_us).max(raw_us / 2).max(1);
    Ok(throughput_mbps(total_down_bytes, one_way_us))
}

async fn send_and_await_probe(
    transport: &dyn PeerTransport,
    router: &DiagProbeRouter,
    uplink_bytes: usize,
    echo_bytes: u32,
    wait_budget: Duration,
) -> Result<Option<(Duration, DiagProbeReply)>, AppError> {
    if wait_budget.is_zero() {
        return Ok(None);
    }
    let (probe_id, rx) = router.register();
    let send_us = now_unix_us();
    let uplink_payload = if uplink_bytes == 0 {
        Vec::new()
    } else {
        xorshift64_payload(
            probe_id ^ send_us,
            uplink_bytes.min(MAX_DIAG_PROBE_PAYLOAD_BYTES),
        )
    };
    let req = ControlMessage::DiagProbeRequest {
        probe_id,
        client_send_us: send_us,
        echo_bytes,
        uplink_payload,
    };
    let sent_at = Instant::now();
    if let Err(err) = transport.send_control(&req).await {
        router.cancel(probe_id);
        return Err(err);
    }
    match tokio::time::timeout(wait_budget, rx).await {
        Ok(Ok((arrived_at, reply))) => {
            Ok(Some((arrived_at.saturating_duration_since(sent_at), reply)))
        }
        _ => {
            router.cancel(probe_id);
            Ok(None)
        }
    }
}

async fn resolve_local_env(
    provided: Option<PeerNetEnvSnapshot>,
    probe_stun: bool,
) -> PeerNetEnvSnapshot {
    let mut env = match provided {
        Some(p) => p,
        None => {
            let local = tokio::task::spawn_blocking(detect_local_network_env)
                .await
                .unwrap_or_default();
            PeerNetEnvSnapshot {
                nat_kind: NatTopologyKind::Unknown,
                has_global_ipv6: local.has_global_ipv6,
                tun_interface: local.tun_interface,
                proxy_detected: local.proxy_detected,
                hw_encode: false,
                capture_backend: String::new(),
                missing_permissions: Vec::new(),
            }
        }
    };
    if probe_stun && env.nat_kind == NatTopologyKind::Unknown {
        let stun = probe_stun_topology().await;
        env.nat_kind = stun.topology.into_domain();
    }
    env
}

fn shares_any_local_lan_subnet(peer_direct_addrs: &[String]) -> bool {
    if peer_direct_addrs.is_empty() {
        return false;
    }
    let local_v4s = local_private_ipv4s();
    if local_v4s.is_empty() {
        return false;
    }
    for raw in peer_direct_addrs {
        let ip = raw
            .trim()
            .parse::<std::net::SocketAddr>()
            .map(|sa| sa.ip())
            .or_else(|_| raw.trim().parse::<IpAddr>());
        if let Ok(IpAddr::V4(peer_v4)) = ip
            && local_v4s
                .iter()
                .any(|&local_v4| shares_ipv4_lan_subnet(local_v4, peer_v4))
        {
            return true;
        }
    }
    false
}

fn remaining_until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn micros_to_ceil_ms(us: u64) -> u32 {
    if us == 0 {
        return 0;
    }
    u32::try_from(us.saturating_add(999) / 1_000).unwrap_or(u32::MAX)
}

fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}
