//! QUIC connection path observation and sliding window link statistics sampling (DirectLan /
//! DirectWan / Relay / microsecond float RTT / loss / bitrate).
//!
//! Design points:
//! - path RTT is upgraded from integer `as_millis()` truncation to microsecond float computation
//!   (`rtt_ms_f32`) and non-zero ceiling milliseconds,
//!   fully fixing the defect where LAN `<1ms` RTT truncated to `0` degraded the video send budget
//!   to 120ms;
//! - the real business loss rate is computed from the current active path's `PathStats` with
//!   PLPMTUD MTU probe packets subtracted,
//!   and the sliding baseline is reset automatically on path switches, so historical loss on an old
//!   path cannot pollute ABR decisions on a newly punched path.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use iroh::{
    TransportAddr,
    endpoint::{Connection, PathId, PathStats},
};
use nndesk_application::ports::transport::{PeerConnectionStats, PeerPathIdentity};
use nndesk_domain::TransportPathKind;

const MIN_STATS_WINDOW_SECS: f64 = 0.05;
const MIN_RELIABLE_LOSS_SAMPLE_PACKETS: u64 = 5;
/// Sliding loss statistics window length (1.5 seconds): following iroh-live's 2s window practice,
/// slightly tightened, removing the 20% false spikes a single lost packet creates in a 50ms micro
/// window.
const LOSS_SLIDING_WINDOW: Duration = Duration::from_millis(1_500);
/// Minimum total packets sent in the sliding window for reliable direct reporting; below this
/// threshold it decays smoothly by sample share, so a single lost packet of low-frequency
/// heartbeats/static pictures does not kill the bitrate.
const MIN_SLIDING_LOSS_PACKETS: u64 = 20;
/// Fast pass-through threshold for a single loss burst: when >= 20 packets are sent and >= 3 lost
/// in the same sample interval, the long-window inertia is skipped to reflect real network
/// deterioration immediately.
const FAST_BURST_MIN_SENT: u64 = 20;
const FAST_BURST_MIN_LOST: u64 = 3;

pub use crate::stats_rtt_window::{
    BASELINE_MIN_RTT_WINDOW, SHORT_MIN_RTT_WINDOW, SlidingMinRttTracker,
};

/// Live snapshot of the active connection path (keeping the raw microsecond `Duration`, float
/// millisecond RTT and the peer's readable address).
#[derive(Clone, Debug)]
pub struct ConnectionPathSnapshot {
    pub path_id: Option<PathId>,
    pub path_kind: TransportPathKind,
    /// Raw path round-trip time (microsecond precision, directly from QUIC `PathStats::rtt`).
    pub rtt: Duration,
    /// Microsecond-resolution float millisecond RTT (e.g. `350µs -> 0.35ms`), for precise GCC-Lite
    /// queueing gradient tracking.
    pub rtt_ms_f32: f32,
    /// Non-zero ceiling integer millisecond RTT (a real sub-millisecond `<1ms` link counts as `1`,
    /// an unsampled `ZERO` as `0`).
    pub rtt_ms: u32,
    /// The peer's plain IP on the current active path (IPv4-mapped IPv6 prefix removed) or the
    /// relay hostname.
    pub remote_addr: Option<String>,
    pub path_stats: Option<PathStats>,
}

/// Converts a `Duration` exactly to microsecond-resolution float milliseconds (`f32`), keeping LAN
/// sub-millisecond resolution.
///
/// Design: `Duration::as_millis()` used to truncate LAN `0.2~0.9ms` straight to `0`,
/// making the queue timeout budget think the link was uninitialized and lock into the narrow 120ms
/// budget, while also causing step-like false jitter in the ABR RTT gradient.
pub fn duration_to_millis_f32(rtt: Duration) -> f32 {
    if rtt.is_zero() {
        return 0.0;
    }
    let ms = rtt.as_secs_f64() * 1_000.0;
    if ms >= f64::from(f32::MAX) {
        f32::MAX
    } else {
        ms as f32
    }
}

/// Converts a `Duration` to milliseconds for display and integer cap computations:
/// returns `0` only when `rtt.is_zero()`; any non-zero sub-millisecond value (e.g. `300µs`) counts
/// as at least `1ms`.
pub fn duration_to_ceil_millis_u32(rtt: Duration) -> u32 {
    if rtt.is_zero() {
        return 0;
    }
    let micros = rtt.as_micros();
    let ceil_ms = micros.saturating_add(999) / 1_000;
    u32::try_from(ceil_ms.max(1)).unwrap_or(u32::MAX)
}

pub use crate::path_addr::{
    IpAddressScope, classify_ip_address_scope, classify_ip_path_kind, common_prefix_bits,
    format_display_ip, has_lan_direct_addr, is_cgnat_shared_ipv4, select_local_display_ip,
    select_local_display_ip_for_remote,
};

/// Returns the operational snapshot of the currently selected active path; returns an empty
/// `Connecting` snapshot if no path is `is_selected()` yet.
///
/// Design: unselected candidate paths must not drive ABR, the video send budget or the upgrade
/// state machine,
/// so only the selected path's RTT / loss / address are exposed here, avoiding candidate direct
/// paths being mistaken for LAN early in the connection.
pub fn inspect_connection_path(conn: &Connection) -> ConnectionPathSnapshot {
    inspect_iroh_path(conn).0
}

/// Returns the type of the path actually selected; returns `Connecting` if there are candidate
/// paths but none is `is_selected()` yet.
///
/// Design: the P2P upgrade state machine must not mistake a candidate direct path that has not
/// taken over for native direct, or it would cancel/take over upgrade rounds early.
pub fn inspect_active_path_kind(conn: &Connection) -> TransportPathKind {
    inspect_iroh_path(conn).1
}

/// Reduces the active path type by "is there a selected path", reused by the same path read and by
/// unit tests.
pub(crate) fn active_path_kind_for_selection(
    has_selected: bool,
    candidate_kind: TransportPathKind,
) -> TransportPathKind {
    if has_selected {
        candidate_kind
    } else {
        TransportPathKind::Connecting
    }
}

/// Builds the conservative empty `Connecting` snapshot for when no path is selected (zero RTT, no
/// statistics, no remote address).
fn connecting_snapshot() -> ConnectionPathSnapshot {
    ConnectionPathSnapshot {
        path_id: None,
        path_kind: TransportPathKind::Connecting,
        rtt: Duration::ZERO,
        rtt_ms_f32: 0.0,
        rtt_ms: 0,
        remote_addr: None,
        path_stats: None,
    }
}

/// Projects the path snapshot by selection state: when unselected, the candidate's LAN/direct/RTT
/// details are discarded, leaving only an empty `Connecting` snapshot.
///
/// `inspect_route`, `sample_route` and `inspect_connection_path` share this projection,
/// so candidate paths cannot affect ABR or the video throttle budget through any operational entry
/// point.
pub(crate) fn snapshot_for_path_selection(
    candidate: ConnectionPathSnapshot,
    has_selected: bool,
) -> ConnectionPathSnapshot {
    if has_selected {
        candidate
    } else {
        connecting_snapshot()
    }
}

/// Only the `is_selected()` path is extracted in the same read, never falling back to unselected
/// candidate paths to drive operational statistics.
fn inspect_iroh_path(conn: &Connection) -> (ConnectionPathSnapshot, TransportPathKind) {
    let paths = conn.paths();
    let Some(path) = paths.iter().find(|path| path.is_selected()) else {
        return (connecting_snapshot(), TransportPathKind::Connecting);
    };

    let path_id = Some(path.id());
    let (path_kind, remote_addr) = match path.remote_addr() {
        TransportAddr::Ip(socket_addr) => (
            classify_ip_path_kind(socket_addr.ip()),
            Some(format_display_ip(socket_addr.ip())),
        ),
        TransportAddr::Relay(relay_url) => (
            TransportPathKind::Relay,
            relay_url.host_str().map(str::to_owned),
        ),
        _ => (TransportPathKind::Connecting, None),
    };
    let stats = path.stats();
    let rtt = stats.rtt;
    let rtt_ms_f32 = duration_to_millis_f32(rtt);
    let rtt_ms = duration_to_ceil_millis_u32(rtt);

    let candidate = ConnectionPathSnapshot {
        path_id,
        path_kind,
        rtt,
        rtt_ms_f32,
        rtt_ms,
        remote_addr,
        path_stats: Some(stats),
    };
    let active = active_path_kind_for_selection(true, path_kind);
    (snapshot_for_path_selection(candidate, true), active)
}

/// Extracts the effective sent and real lost packet counts of the current active path with PLPMTUD
/// MTU probes subtracted.
///
/// MTU probes deliberately send oversized packets to detect black holes; their loss is normal
/// probing, not network congestion, and must be excluded so ABR does not lower the bitrate wrongly.
pub fn effective_path_packet_counters(stats: &PathStats) -> (u64, u64) {
    let sent = stats.sent_packets.saturating_sub(stats.sent_plpmtud_probes);
    let lost = stats.lost_packets.saturating_sub(stats.lost_plpmtud_probes);
    (sent, lost.min(sent))
}

/// Computes the live loss rate (percentage `[0.0, 100.0]`) from the incremental sent/lost counts of
/// a single sample window.
///
/// - with no new packets sent it decays smoothly by 0.75 and resets to zero below `0.05%`, so
///   static pictures do not lock in historical loss;
/// - very small samples (`< 5` packets, such as low-frequency heartbeats) use conservative
///   weighting so a single lost packet does not create a false 100% spike;
/// - normal streaming packet volumes (`>= 5` packets) directly reflect the real live loss ratio.
pub fn compute_window_loss_pct(delta_sent: u64, delta_lost: u64, prev_loss_pct: f32) -> f32 {
    let prev = prev_loss_pct.clamp(0.0, 100.0);
    if delta_sent == 0 {
        let decayed = prev * 0.75;
        return if decayed < 0.05 { 0.0 } else { decayed };
    }
    let bounded_lost = delta_lost.min(delta_sent);
    let instant_pct =
        ((bounded_lost as f64) / (delta_sent as f64) * 100.0).clamp(0.0, 100.0) as f32;
    if delta_sent < MIN_RELIABLE_LOSS_SAMPLE_PACKETS {
        (prev * 0.6 + instant_pct * 0.4).clamp(0.0, 100.0)
    } else {
        instant_pct
    }
}

/// Sliding loss statistics bucket: records the incremental sent and lost packet counts of a single
/// sample period.
#[derive(Clone, Copy, Debug)]
struct LossWindowBucket {
    sampled_at: Instant,
    delta_sent: u64,
    delta_lost: u64,
}

/// Aggregates the cumulative sent/lost buckets within the sliding window and computes a robust live
/// loss rate (percentage `[0.0, 100.0]`).
///
/// Design and trade-offs:
/// - the traditional 50ms~250ms single-frame micro window only has 5~10 UDP packets on a static
///   desktop or during light activity, so a single out-of-order/Wi-Fi retransmitted packet creates
///   a 10%~20%
///   false loss spike, making ABR drop the bitrate sharply and often so the picture flickers
///   between blurry and sharp;
/// - it now aggregates over a 1.5-second sliding window (reliability threshold `>= 20` packets),
///   while keeping an immediate fast path for real severe loss of `>= 3` lost out of `>= 20`
///   packets in a single period,
///   balancing false alarm resistance against stopping the bleeding on real congestion.
pub fn aggregate_sliding_loss_pct(
    window_sent: u64,
    window_lost: u64,
    recent_delta_sent: u64,
    recent_delta_lost: u64,
    prev_loss_pct: f32,
) -> f32 {
    let prev = prev_loss_pct.clamp(0.0, 100.0);
    if window_sent == 0 {
        let decayed = prev * 0.75;
        return if decayed < 0.05 { 0.0 } else { decayed };
    }
    if recent_delta_sent >= FAST_BURST_MIN_SENT && recent_delta_lost >= FAST_BURST_MIN_LOST {
        let burst_pct = ((recent_delta_lost.min(recent_delta_sent) as f64)
            / (recent_delta_sent as f64)
            * 100.0)
            .clamp(0.0, 100.0) as f32;
        let window_pct = ((window_lost.min(window_sent) as f64) / (window_sent as f64) * 100.0)
            .clamp(0.0, 100.0) as f32;
        return burst_pct.max(window_pct);
    }
    let bounded_lost = window_lost.min(window_sent);
    let raw_pct = ((bounded_lost as f64) / (window_sent as f64) * 100.0).clamp(0.0, 100.0) as f32;
    if window_sent < MIN_SLIDING_LOSS_PACKETS {
        let confidence = (window_sent as f32) / (MIN_SLIDING_LOSS_PACKETS as f32);
        let damped = raw_pct * confidence;
        (prev * (1.0 - confidence * 0.5) + damped * 0.5).clamp(0.0, 100.0)
    } else {
        raw_pct
    }
}

/// Sliding sampler computing the live window loss rate, microsecond float RTT and up/down bitrates
/// from connection and active path cumulative counters.
#[derive(Debug)]
pub struct ConnectionStatsTracker {
    last_epoch: u64,
    last_sample_at: Instant,
    last_path_id: Option<PathId>,
    last_path_kind: TransportPathKind,
    last_tx_bytes: u64,
    last_rx_bytes: u64,
    last_sent_packets: u64,
    last_lost_packets: u64,
    loss_buckets: VecDeque<LossWindowBucket>,
    last_tx_kbps: u32,
    last_rx_kbps: u32,
    last_loss_pct: f32,
    last_rtt_ms_f32: f32,
    last_window_sent_packets: u64,
    last_delta_sent_packets: u64,
    last_jitter_ms: f32,
    rtt_min_tracker: SlidingMinRttTracker,
}

/// RFC 3550-style smoothed RTT jitter update: `J += (|ΔRTT| - J) / 16`; the value is kept when
/// either RTT is not yet sampled (0).
pub fn smooth_rtt_jitter_ms(prev_jitter_ms: f32, prev_rtt_ms: f32, cur_rtt_ms: f32) -> f32 {
    if prev_rtt_ms <= 0.0 || cur_rtt_ms <= 0.0 {
        return prev_jitter_ms.max(0.0);
    }
    let delta = (cur_rtt_ms - prev_rtt_ms).abs();
    let prev = prev_jitter_ms.max(0.0);
    (prev + (delta - prev) / 16.0).max(0.0)
}

impl ConnectionStatsTracker {
    /// Builds the statistics sampler from the initial path and counters at connection setup.
    pub fn new(conn: &Connection) -> Self {
        let path = inspect_connection_path(conn);
        let raw = conn.stats();
        let (sent_packets, lost_packets) = path
            .path_stats
            .as_ref()
            .map(effective_path_packet_counters)
            .unwrap_or((raw.sent_packets, raw.lost_packets));
        let now = Instant::now();
        let mut rtt_min_tracker = SlidingMinRttTracker::new();
        let _ = rtt_min_tracker.observe(now, path.rtt_ms_f32);
        Self {
            last_sample_at: now,
            last_epoch: 0,
            last_path_id: path.path_id,
            last_path_kind: path.path_kind,
            last_tx_bytes: raw.udp_tx.bytes,
            last_rx_bytes: raw.udp_rx.bytes,
            last_sent_packets: sent_packets,
            last_lost_packets: lost_packets,
            loss_buckets: VecDeque::with_capacity(32),
            last_tx_kbps: 0,
            last_rx_kbps: 0,
            last_loss_pct: 0.0,
            last_rtt_ms_f32: path.rtt_ms_f32,
            last_window_sent_packets: 0,
            last_delta_sent_packets: 0,
            last_jitter_ms: 0.0,
            rtt_min_tracker,
        }
    }

    /// Returns the smoothed RTT jitter of the latest sample (milliseconds).
    pub fn last_jitter_ms(&self) -> f32 {
        self.last_jitter_ms
    }

    /// Returns the upload bitrate of the latest sample (kbps), for diagnostics and HUD display.
    pub fn last_tx_bitrate_kbps(&self) -> u32 {
        self.last_tx_kbps
    }

    /// Returns the microsecond float RTT of the latest sample (milliseconds).
    pub fn last_rtt_ms_f32(&self) -> f32 {
        self.last_rtt_ms_f32
    }

    /// Returns the cumulative effective packets sent within the 1.5-second sliding window (for ABR
    /// to detect silent windows).
    pub fn last_window_sent_packets(&self) -> u64 {
        self.last_window_sent_packets
    }

    /// Returns the number of new packets sent in the latest single sample interval (the basis for
    /// judging `window_sent == 0`).
    pub fn last_delta_sent_packets(&self) -> u64 {
        self.last_delta_sent_packets
    }

    /// Returns the `PathId` of the currently selected active QUIC path (for ABR to detect a
    /// physical interface switch from wired to Wi-Fi under the same `DirectLan`).
    pub fn active_path_id(&self) -> Option<PathId> {
        self.last_path_id
    }

    /// Returns the minimum RTT within the latest `1s` short sliding window (milliseconds).
    pub fn window_min_rtt_ms(&self) -> Option<f32> {
        self.rtt_min_tracker.window_min_rtt_ms()
    }

    /// Returns the minimum RTT within the latest `20s` baseline sliding window (milliseconds).
    pub fn baseline_min_rtt_ms(&self) -> Option<f32> {
        self.rtt_min_tracker.baseline_min_rtt_ms()
    }

    /// Samples the connection's latest path, microsecond RTT, 1.5-second sliding window loss rate
    /// and live up/down bitrates.
    pub fn sample(&mut self, conn: &Connection) -> PeerConnectionStats {
        self.sample_route(&crate::quic_adapter::QuicConn::Iroh(conn.clone()), 0)
    }

    /// Whether the upgrade has switched is judged only from the connection actually carrying
    /// traffic; dynamic stages like probing and cooldown are still sampled separately by the
    /// session.
    pub(crate) fn sample_route(
        &mut self,
        conn: &crate::quic_adapter::QuicConn,
        epoch: u64,
    ) -> PeerConnectionStats {
        let (path, raw, diagnostics) = match conn {
            crate::quic_adapter::QuicConn::Iroh(primary) => {
                let (path, active) = inspect_iroh_path(primary);
                (path, primary.stats(), p2p_diagnostics(active, false))
            }
            crate::quic_adapter::QuicConn::Noq(direct) => {
                let path = inspect_route(conn, epoch);
                let diagnostics = p2p_diagnostics(path.path_kind, true);
                (path, direct.stats(), diagnostics)
            }
        };
        self.last_jitter_ms =
            smooth_rtt_jitter_ms(self.last_jitter_ms, self.last_rtt_ms_f32, path.rtt_ms_f32);
        self.last_rtt_ms_f32 = path.rtt_ms_f32;
        let now = Instant::now();
        let (cur_sent, cur_lost) = path
            .path_stats
            .as_ref()
            .map(effective_path_packet_counters)
            .unwrap_or((raw.sent_packets, raw.lost_packets));

        // On an active path switch (including a path_id change from wired to Wi-Fi under the same
        // DirectLan), the sliding loss buckets and RTT baselines are reset immediately,
        // so historical loss on the old path or the old wired sub-millisecond baseline cannot
        // pollute the new path.
        if epoch != self.last_epoch
            || path.path_id != self.last_path_id
            || path.path_kind != self.last_path_kind
        {
            self.last_epoch = epoch;
            self.last_sample_at = now;
            self.last_path_id = path.path_id;
            self.last_tx_bytes = raw.udp_tx.bytes;
            self.last_rx_bytes = raw.udp_rx.bytes;
            self.last_tx_kbps = 0;
            self.last_rx_kbps = 0;
            self.last_path_kind = path.path_kind;
            self.last_sent_packets = cur_sent;
            self.last_lost_packets = cur_lost;
            self.loss_buckets.clear();
            self.last_loss_pct = 0.0;
            self.last_window_sent_packets = 0;
            self.last_delta_sent_packets = 0;
            self.last_jitter_ms = 0.0;
            self.rtt_min_tracker.reset();
        }
        let _ = self.rtt_min_tracker.observe(now, path.rtt_ms_f32);

        let elapsed_secs = now
            .saturating_duration_since(self.last_sample_at)
            .as_secs_f64();

        // Rates and the loss window are refreshed only when the sample interval is at least 50ms,
        // avoiding division-by-zero spikes from high-frequency polling.
        if elapsed_secs >= MIN_STATS_WINDOW_SECS {
            let delta_tx = raw.udp_tx.bytes.saturating_sub(self.last_tx_bytes);
            let delta_rx = raw.udp_rx.bytes.saturating_sub(self.last_rx_bytes);
            let delta_sent = cur_sent.saturating_sub(self.last_sent_packets);
            let delta_lost = cur_lost
                .saturating_sub(self.last_lost_packets)
                .min(delta_sent);

            self.last_tx_kbps = bytes_to_kbps(delta_tx, elapsed_secs);
            self.last_rx_kbps = bytes_to_kbps(delta_rx, elapsed_secs);
            self.last_delta_sent_packets = delta_sent;

            if delta_sent > 0 {
                self.loss_buckets.push_back(LossWindowBucket {
                    sampled_at: now,
                    delta_sent,
                    delta_lost,
                });
            }
            while let Some(front) = self.loss_buckets.front() {
                if now.saturating_duration_since(front.sampled_at) > LOSS_SLIDING_WINDOW {
                    let _ = self.loss_buckets.pop_front();
                } else {
                    break;
                }
            }
            let (win_sent, win_lost) = self.loss_buckets.iter().fold((0u64, 0u64), |acc, b| {
                (
                    acc.0.saturating_add(b.delta_sent),
                    acc.1.saturating_add(b.delta_lost),
                )
            });
            self.last_window_sent_packets = win_sent;
            self.last_loss_pct = aggregate_sliding_loss_pct(
                win_sent,
                win_lost,
                delta_sent,
                delta_lost,
                self.last_loss_pct,
            );

            self.last_sample_at = now;
            self.last_tx_bytes = raw.udp_tx.bytes;
            self.last_rx_bytes = raw.udp_rx.bytes;
            self.last_sent_packets = cur_sent;
            self.last_lost_packets = cur_lost;
        }

        PeerConnectionStats {
            path_kind: path.path_kind,
            rtt_ms: path.rtt_ms,
            packet_loss_pct: self.last_loss_pct,
            tx_bitrate_kbps: self.last_tx_kbps,
            rx_bitrate_kbps: self.last_rx_kbps,
            remote_addr: path.remote_addr,
            p2p_upgrade_phase: nndesk_domain::P2pUpgradePhase::Unavailable,
            p2p_diagnostics: diagnostics,
        }
    }
}

/// Fixed text is chosen only from observed paths and cutover results; when no path is available,
/// the carrying state is not inferred from the connection object.
fn p2p_diagnostics(path: TransportPathKind, upgraded: bool) -> String {
    match (path, upgraded) {
        (TransportPathKind::Connecting, _) => "Connecting",
        (TransportPathKind::Relay, _) => "Relay · native path",
        (TransportPathKind::DirectLan, false) => "LAN direct · native path",
        (TransportPathKind::DirectWan, false) => "WAN direct · native path",
        (TransportPathKind::DirectLan, true) => "LAN direct · P2P upgrade path",
        (TransportPathKind::DirectWan, true) => "WAN direct · P2P upgrade path",
    }
    .to_owned()
}

/// High generation bits isolate the path ID spaces of the sidecar and Iroh.
pub(crate) fn inspect_route(
    conn: &crate::quic_adapter::QuicConn,
    epoch: u64,
) -> ConnectionPathSnapshot {
    match conn {
        crate::quic_adapter::QuicConn::Iroh(primary) => {
            snapshot_for_path_selection(inspect_connection_path(primary), true)
        }
        crate::quic_adapter::QuicConn::Noq(direct) => {
            let path_stats = direct.path_stats(noq::PathId::ZERO);
            let rtt = path_stats
                .as_ref()
                .map(|stats| stats.rtt)
                .unwrap_or_default();
            let remote = direct
                .path(noq::PathId::ZERO)
                .and_then(|path| path.remote_address().ok());
            ConnectionPathSnapshot {
                path_id: Some(noq::PathId::MAX.saturating_sub(epoch as u32)),
                path_kind: remote.map_or(TransportPathKind::Connecting, |addr| {
                    classify_ip_path_kind(addr.ip())
                }),
                rtt,
                rtt_ms: duration_to_ceil_millis_u32(rtt),
                rtt_ms_f32: duration_to_millis_f32(rtt),
                remote_addr: remote.map(|addr| format_display_ip(addr.ip())),
                path_stats,
            }
        }
    }
}

/// 读取当前路由身份时只读取路径快照，不获取统计器锁，也不推进其采样窗口。
pub(crate) fn inspect_active_path_identity(
    conn: &crate::quic_adapter::QuicConn,
    epoch: u64,
) -> PeerPathIdentity {
    let path = match conn {
        crate::quic_adapter::QuicConn::Iroh(primary) => inspect_iroh_path(primary).0,
        crate::quic_adapter::QuicConn::Noq(_) => inspect_route(conn, epoch),
    };
    identity_from_path(epoch, &path)
}

/// 将自定义路径快照投影为应用层身份；不读取或修改任何统计采样状态。
fn identity_from_path(epoch: u64, path: &ConnectionPathSnapshot) -> PeerPathIdentity {
    // `PathId` 公开数字 `Display`，但没有公开数值 getter；通过显示值转换避免依赖其私有布局。
    let path_id = path
        .path_id
        .and_then(|path_id| path_id.to_string().parse::<u64>().ok());
    PeerPathIdentity {
        epoch,
        path_id,
        path_kind: path.path_kind,
    }
}

/// 将统计窗口内传输字节数换算为 kbps，并安全饱和到 `u32::MAX`。
fn bytes_to_kbps(bytes: u64, elapsed_secs: f64) -> u32 {
    if elapsed_secs <= 0.0 || bytes == 0 {
        return 0;
    }
    let kbps = ((bytes as f64) * 8.0 / 1000.0) / elapsed_secs;
    if kbps >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        kbps.round() as u32
    }
}

#[cfg(test)]
#[path = "../tests/unit/stats_path_selection.rs"]
mod tests;
