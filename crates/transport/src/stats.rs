//! QUIC 连接路径观测与滑动窗口链路统计采样（DirectLan / DirectWan / Relay / 微秒浮点 RTT / 丢包 / 码率）。
//!
//! 设计要点：
//! - 将路径 RTT 从 `as_millis()` 整数截断升级为微秒级浮点计算（`rtt_ms_f32`）与非零向上取整毫秒，
//!   彻底根治局域网 `<1ms` RTT 被截断为 `0` 导致视频发送预算退化为 120ms 的缺陷；
//! - 优先基于当前活跃路径的 `PathStats` 扣除 PLPMTUD MTU 探针包计算真实业务丢包率，
//!   并在路径切换时自动重置滑动基线，避免历史旧路径丢包污染新打通路径的 ABR 决策。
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
/// 滑动丢包统计窗长（1.5 秒）：参考 iroh-live 2s 窗口实践并略作收紧，消除 50ms 微窗单包丢包制造的 20% 伪尖刺。
const LOSS_SLIDING_WINDOW: Duration = Duration::from_millis(1_500);
/// 滑动窗内达到可靠直报的最小总发包数；低于此阈值时按样本占比平滑衰减，避免低频心跳/静态画面单包丢失误杀码率。
const MIN_SLIDING_LOSS_PACKETS: u64 = 20;
/// 单次突发丢包快速直通阈值：同一采样间隔内发出 >= 20 包且丢包 >= 3 包时跳过长窗惯性，立即反映真实网络恶化。
const FAST_BURST_MIN_SENT: u64 = 20;
const FAST_BURST_MIN_LOST: u64 = 3;

pub use crate::stats_rtt_window::{
    BASELINE_MIN_RTT_WINDOW, SHORT_MIN_RTT_WINDOW, SlidingMinRttTracker,
};

/// 活跃连接路径实时快照（保留原始微秒级 `Duration`、浮点毫秒 RTT 与对端可读地址）。
#[derive(Clone, Debug)]
pub struct ConnectionPathSnapshot {
    pub path_id: Option<PathId>,
    pub path_kind: TransportPathKind,
    /// 原始路径往返时延（微秒精度，直接来自 QUIC `PathStats::rtt`）。
    pub rtt: Duration,
    /// 微秒级浮点毫秒 RTT（如 `350µs -> 0.35ms`），供 GCC-Lite 排队梯度精密追踪。
    pub rtt_ms_f32: f32,
    /// 非零向上取整的整数毫秒 RTT（亚毫秒 `<1ms` 真实链路记为 `1`，未采样 `ZERO` 记为 `0`）。
    pub rtt_ms: u32,
    /// 当前活跃路径的对端纯 IP（已去 IPv4-mapped IPv6 前缀）或中继主机名。
    pub remote_addr: Option<String>,
    pub path_stats: Option<PathStats>,
}

/// 将 `Duration` 精确换算为微秒级浮点毫秒（`f32`），保留局域网亚毫秒分辨率。
///
/// 设计原因：过去使用 `Duration::as_millis()` 会把局域网 `0.2~0.9ms` 直接截断成 `0`，
/// 导致队列超时预算误判链路未初始化并锁死在 120ms 窄预算，同时造成 ABR RTT 梯度阶跃伪抖动。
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

/// 将 `Duration` 转换为对外展示与整数上限计算用的毫秒值：
/// 仅当 `rtt.is_zero()` 时返回 `0`；任何非零亚毫秒微秒值（如 `300µs`）至少计为 `1ms`。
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

/// 返回当前已选活跃路径的操作快照；若尚无 `is_selected()` 路径则返回 `Connecting` 空快照。
///
/// 设计原因：未选中候选路径不得驱动 ABR、视频发送预算或升级状态机，
/// 因此这里只暴露已选路径的 RTT / 丢包 / 地址信息，避免连接初期被候选直连误判为局域网。
pub fn inspect_connection_path(conn: &Connection) -> ConnectionPathSnapshot {
    inspect_iroh_path(conn).0
}

/// 返回当前真正选中的活跃路径类型；若有候选路径但尚无 `is_selected()` 路径则返回 `Connecting`。
///
/// 设计原因：P2P 升级状态机不得把尚未接管的候选直连误判为原生直连，否则会提前取消/接管升级轮次。
pub fn inspect_active_path_kind(conn: &Connection) -> TransportPathKind {
    inspect_iroh_path(conn).1
}

/// 按“是否已有选中路径”归约活跃路径类型，供同一次路径读取与单元测试复用。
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

/// 构造未选中任何路径时的保守 `Connecting` 空快照（零 RTT、无统计、无远端地址）。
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

/// 按选中状态投影路径快照：未选中时丢弃候选的 LAN/直连/RTT 详情，只保留 `Connecting` 空快照。
///
/// `inspect_route`、`sample_route` 与 `inspect_connection_path` 共用该投影，
/// 确保候选路径无法通过任何操作入口影响 ABR 或视频节流预算。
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

/// 同一次读取中仅提取 `is_selected()` 路径，绝不用未选中候选路径兜底驱动运营统计。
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

/// 提取当前活跃路径扣除 PLPMTUD MTU 探针后的有效已发包与真实丢包计数。
///
/// MTU 探针故意发送超长包检测黑洞，其丢失属于正常探测而非网络拥塞，必须剔除以防 ABR 误降码率。
pub fn effective_path_packet_counters(stats: &PathStats) -> (u64, u64) {
    let sent = stats.sent_packets.saturating_sub(stats.sent_plpmtud_probes);
    let lost = stats.lost_packets.saturating_sub(stats.lost_plpmtud_probes);
    (sent, lost.min(sent))
}

/// 根据单个采样窗口的增量发送/丢包计数计算实时丢包率（百分比 `[0.0, 100.0]`）。
///
/// - 无新发包时按 0.75 平滑衰减并在 `< 0.05%` 时归零，防止静态画面锁死历史丢包；
/// - 极小包样本（`< 5` 包，如低频心跳）采用保守加权避免单包丢失制造 100% 伪尖刺；
/// - 正常流媒体包量（`>= 5` 包）直接反映真实实时丢包比例。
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

/// 滑动丢包统计桶：记录单次采样周期的增量发包与丢包计数。
#[derive(Clone, Copy, Debug)]
struct LossWindowBucket {
    sampled_at: Instant,
    delta_sent: u64,
    delta_lost: u64,
}

/// 聚合滑动窗口内的累计发包/丢包桶并计算稳健实时丢包率（百分比 `[0.0, 100.0]`）。
///
/// 设计原因与取舍：
/// - 传统 50ms~250ms 单帧微窗在静态桌面或轻度操作期间仅有 5~10 个 UDP 包，1 个乱序/Wi-Fi 重传包就会制造 10%~20%
///   虚假丢包尖刺，诱发 ABR 频繁暴降码率导致画面忽糊忽清；
/// - 改为 1.5 秒滑动窗口汇总（可靠门槛 `>= 20` 包），同时对单周期 `>= 20` 包且丢 `>= 3` 包的真实重度丢包保留即时快通道，
///   在抗误报与真拥塞止血之间取得平衡。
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

/// 基于连接与活跃路径累计计数器计算实时窗口丢包率、微秒浮点 RTT 与上下行码率的滑动采样器。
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

/// RFC 3550 风格 RTT 抖动平滑更新：`J += (|ΔRTT| - J) / 16`；任一 RTT 尚未采样（为 0）时保持原值。
pub fn smooth_rtt_jitter_ms(prev_jitter_ms: f32, prev_rtt_ms: f32, cur_rtt_ms: f32) -> f32 {
    if prev_rtt_ms <= 0.0 || cur_rtt_ms <= 0.0 {
        return prev_jitter_ms.max(0.0);
    }
    let delta = (cur_rtt_ms - prev_rtt_ms).abs();
    let prev = prev_jitter_ms.max(0.0);
    (prev + (delta - prev) / 16.0).max(0.0)
}

impl ConnectionStatsTracker {
    /// 以连接建立时刻的初始路径与计数器构造统计采样器。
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

    /// 返回最近一次采样平滑后的 RTT 抖动（毫秒）。
    pub fn last_jitter_ms(&self) -> f32 {
        self.last_jitter_ms
    }

    /// 返回最近一次采样的上行码率（kbps），供诊断与 HUD 展示。
    pub fn last_tx_bitrate_kbps(&self) -> u32 {
        self.last_tx_kbps
    }

    /// 返回最近一次采样到的微秒级浮点 RTT（毫秒）。
    pub fn last_rtt_ms_f32(&self) -> f32 {
        self.last_rtt_ms_f32
    }

    /// 返回 1.5 秒滑动窗口内的累计有效发包数（供 ABR 感知静默窗口）。
    pub fn last_window_sent_packets(&self) -> u64 {
        self.last_window_sent_packets
    }

    /// 返回最近单个采样间隔内的新增发包数（`window_sent == 0` 判定依据）。
    pub fn last_delta_sent_packets(&self) -> u64 {
        self.last_delta_sent_packets
    }

    /// 返回当前选中活跃 QUIC 路径的 `PathId`（供 ABR 感知同 `DirectLan` 下有线切 Wi-Fi 的物理接口切换）。
    pub fn active_path_id(&self) -> Option<PathId> {
        self.last_path_id
    }

    /// 返回最近 `1s` 短滑动窗口内的最小 RTT（毫秒）。
    pub fn window_min_rtt_ms(&self) -> Option<f32> {
        self.rtt_min_tracker.window_min_rtt_ms()
    }

    /// 返回最近 `20s` 基线滑动窗口内的最小 RTT（毫秒）。
    pub fn baseline_min_rtt_ms(&self) -> Option<f32> {
        self.rtt_min_tracker.baseline_min_rtt_ms()
    }

    /// 采样当前连接最新路径、微秒级 RTT、1.5 秒滑动窗口丢包率与实时上下行码率。
    pub fn sample(&mut self, conn: &Connection) -> PeerConnectionStats {
        self.sample_route(&crate::quic_adapter::QuicConn::Iroh(conn.clone()), 0)
    }

    /// 仅按实际承载业务的连接判断升级是否已切换，探测和冷却等动态阶段仍由会话单独采样。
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

        // 活跃路径切换（含同为 DirectLan 的有线切 Wi-Fi path_id 变更）时立即重置滑动丢包桶与 RTT 基线，
        // 避免旧路径历史丢包或旧有线亚毫秒基线污染新路径。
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

        // 采样间隔至少 50ms 再刷新速率与丢包窗口，避免高频轮询产生除零尖刺。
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

/// 仅从已观测的路径和切换结果选择固定文案，未取得路径时不根据连接对象推断承载状态。
fn p2p_diagnostics(path: TransportPathKind, upgraded: bool) -> String {
    match (path, upgraded) {
        (TransportPathKind::Connecting, _) => "连接中",
        (TransportPathKind::Relay, _) => "中继 · 原生路径",
        (TransportPathKind::DirectLan, false) => "局域网直连 · 原生路径",
        (TransportPathKind::DirectWan, false) => "广域网直连 · 原生路径",
        (TransportPathKind::DirectLan, true) => "局域网直连 · P2P 升级路径",
        (TransportPathKind::DirectWan, true) => "广域网直连 · P2P 升级路径",
    }
    .to_owned()
}

/// 使用高位代次隔离 sidecar 与 Iroh 的路径编号空间。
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
