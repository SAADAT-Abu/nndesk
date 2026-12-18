//! AIMD / GCC-Lite 自适应码率（ABR）与抗 Wi-Fi AWDL 抖动拥塞反馈控制器。
//!
//! 核心机制：
//! - **抗 AWDL 短窗最小 RTT 排队延迟**：基于 `1s window_min_rtt_ms - 20s baseline_min_rtt_ms` 衡量真实持续排队延迟，
//!   免疫 macOS Wi-Fi 每 `524ms` 离信道 `~90ms` 的周期脉冲，同时精准捕捉持续 `> 1s` 的真实 Bufferbloat；
//! - **QUIC `path_id` 切换即时重置基线**：解决同为 `DirectLan`（有线切 Wi-Fi）时旧亚毫秒基线残留导致的虚假拥塞锁死；
//! - **`IdleHold` 空闲冻结与唤醒预热**：无常规运动帧或仅发送 `1~2fps` 静态保活脉冲帧时严禁盲目爬升码率。
//!
//! @author kongweiguang

use std::time::Instant;

use iroh::endpoint::PathId;
use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::{StreamProfile, TransportPathKind};

pub use crate::abr_config::{AbrConfig, initial_bitrate_for_path};
use crate::{abr_config::path_tier, stats::SlidingMinRttTracker};

/// 采样到的实时链路拥塞等级。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CongestionLevel {
    Healthy,
    Mild,
    Severe,
}

/// 单次 ABR 决策的主要原因，便于遥测日志与性能面板归因。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AbrAdjustmentReason {
    Initial,
    Throttled,
    PathChanged,
    SevereCongestion,
    MildCongestion,
    QueueBackpressure,
    AdditiveRecovery,
    /// 桌面静止或仅发送 1~2fps 静态保活脉冲帧时冻结加性探测，防止静置期间盲目推满码率。
    IdleHold,
    Steady,
}

/// 喂给 ABR 控制器的单次实时网络与队列观测样本。
#[derive(Clone, Debug, PartialEq)]
pub struct AbrSample {
    pub stats: PeerConnectionStats,
    pub dropped_video_frames: u64,
    pub sampled_at: Instant,
}

/// 喂给 ABR 控制器的高精度微秒浮点 RTT、滑动最小 RTT 窗口、QUIC `PathId` 与媒体发送活跃度上下文。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AbrLinkActivity {
    pub rtt_ms_f32: Option<f32>,
    pub window_min_rtt_ms: Option<f32>,
    pub baseline_min_rtt_ms: Option<f32>,
    /// 产生 `window_min_rtt_ms` / `baseline_min_rtt_ms` 时的原始采样 RTT（用于识别 WebRTC P2P 外部覆写 `rtt_ms_f32`）。
    pub windows_source_rtt_ms: Option<f32>,
    pub quic_path_id: Option<PathId>,
    pub window_sent_packets: Option<u64>,
    pub regular_video_frames_sent: u64,
    pub keepalive_frames_sent: u64,
    pub delta_stream_resets: u64,
}

impl AbrLinkActivity {
    /// 构造常规活跃运动窗口的采样上下文。
    pub const fn active_motion(
        rtt_ms_f32: f32,
        window_sent_packets: u64,
        regular_video_frames_sent: u64,
    ) -> Self {
        Self {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_min_rtt_ms: None,
            baseline_min_rtt_ms: None,
            windows_source_rtt_ms: None,
            quic_path_id: None,
            window_sent_packets: Some(window_sent_packets),
            regular_video_frames_sent,
            keepalive_frames_sent: 0,
            delta_stream_resets: 0,
        }
    }

    /// 构造完全静默或仅含 1~2fps 静态保活脉冲帧的空闲窗口上下文。
    pub const fn idle_or_keepalive(
        rtt_ms_f32: f32,
        window_sent_packets: u64,
        keepalive_frames_sent: u64,
    ) -> Self {
        Self {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_min_rtt_ms: None,
            baseline_min_rtt_ms: None,
            windows_source_rtt_ms: None,
            quic_path_id: None,
            window_sent_packets: Some(window_sent_packets),
            regular_video_frames_sent: 0,
            keepalive_frames_sent,
            delta_stream_resets: 0,
        }
    }

    /// 链式附加当前活跃 QUIC 路径标识（用于在同 `TransportPathKind` 物理网卡切换时立即重置 RTT 基线）。
    pub const fn with_quic_path_id(mut self, path_id: PathId) -> Self {
        self.quic_path_id = Some(path_id);
        self
    }

    /// 链式附加高频采样器计算的 `1s` 短窗最小 RTT 与 `20s` 基线最小 RTT，并锚定采样源 RTT。
    pub const fn with_rtt_windows(
        mut self,
        window_min_rtt_ms: f32,
        baseline_min_rtt_ms: f32,
    ) -> Self {
        self.window_min_rtt_ms = Some(window_min_rtt_ms);
        self.baseline_min_rtt_ms = Some(baseline_min_rtt_ms);
        self.windows_source_rtt_ms = self.rtt_ms_f32;
        self
    }
}

/// ABR 控制器输出的平滑码率与帧率建议。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AbrDecision {
    pub recommended_bitrate_kbps: u32,
    pub recommended_fps: u16,
    pub congestion_level: CongestionLevel,
    pub should_request_idr: bool,
    pub reason: AbrAdjustmentReason,
}

pub(crate) struct CongestionSignals {
    pub(crate) standing_queue_delay_ms: f32,
    pub(crate) instant_loss_pct: f32,
    pub(crate) delta_dropped: u64,
    pub(crate) delta_stream_resets: u64,
    pub(crate) is_idle_window: bool,
}

pub(crate) struct BitrateEvalCtx<'a> {
    pub(crate) congestion: CongestionLevel,
    pub(crate) signals: &'a CongestionSignals,
    pub(crate) path_changed: bool,
    pub(crate) path_upgraded: bool,
    pub(crate) sampled_at: Instant,
    pub(crate) cap_kbps: f32,
    pub(crate) effective_rtt_u32: u32,
}

/// 基于短窗最小 RTT 排队延迟、空闲冻结（`IdleHold`）、唤醒预热与指数震荡退避的自适应码率控制器。
#[derive(Clone, Debug)]
pub struct AbrController {
    pub(crate) config: AbrConfig,
    pub(crate) current_bitrate_kbps: f32,
    pub(crate) current_fps: u16,
    pub(crate) last_path: TransportPathKind,
    /// 是否已绑定真实启动路径或收到过真实链路采样；未绑定时热重配仅按安全下限钳位，避免推断路径造成中继抬升。
    pub(crate) has_known_path: bool,
    pub(crate) last_quic_path_id: Option<PathId>,
    pub(crate) rtt_window: SlidingMinRttTracker,
    pub(crate) baseline_rtt_ms: Option<f32>,
    pub(crate) smoothed_rtt_ms: Option<f32>,
    pub(crate) last_raw_rtt_ms: Option<f32>,
    pub(crate) smoothed_jitter_ms: f32,
    pub(crate) smoothed_loss_pct: f32,
    pub(crate) last_dropped_frames: u64,
    pub(crate) prev_congestion: CongestionLevel,
    pub(crate) mild_streak: u8,
    pub(crate) healthy_streak: u8,
    pub(crate) cooldown_ticks: u8,
    pub(crate) oscillation_streak: u8,
    pub(crate) in_idle_hold: bool,
    pub(crate) idle_hold_ticks: u8,
    pub(crate) bbr_warmup_ticks: u8,
    pub(crate) last_congestion_at: Option<Instant>,
    pub(crate) last_congestion_bitrate_kbps: Option<f32>,
    pub(crate) last_update_at: Option<Instant>,
}

impl AbrController {
    /// 使用指定调优参数创建 ABR 控制器，并钳位初始码率与帧率。
    ///
    /// 初始码率仅按 `Connecting` 路径的紧急安全下限（350 kbps 或配置最小值）与全局上限钳位，
    /// 不强制抬升至 `min_bitrate_kbps`：宿主可在启动瞬间根据真实 Relay/Connecting 路径写入
    /// 2.5~3 Mbps 的低初始码率，避免高画质档位一开机就被抬回 8~10 Mbps 撑爆中继首帧缓冲。
    pub fn new(config: AbrConfig) -> Self {
        let (safe_floor, _) =
            config.effective_path_bitrate_bounds(TransportPathKind::Connecting, 0);
        let initial_bitrate = config
            .initial_bitrate_kbps
            .clamp(safe_floor, config.max_bitrate_kbps);
        let initial_fps = config.max_fps.max(config.min_fps);
        Self {
            config,
            current_bitrate_kbps: initial_bitrate as f32,
            current_fps: initial_fps,
            last_path: TransportPathKind::Connecting,
            has_known_path: false,
            last_quic_path_id: None,
            rtt_window: SlidingMinRttTracker::new(),
            baseline_rtt_ms: None,
            smoothed_rtt_ms: None,
            last_raw_rtt_ms: None,
            smoothed_jitter_ms: 0.0,
            smoothed_loss_pct: 0.0,
            last_dropped_frames: 0,
            prev_congestion: CongestionLevel::Healthy,
            mild_streak: 0,
            healthy_streak: 0,
            cooldown_ticks: 0,
            oscillation_streak: 0,
            in_idle_hold: false,
            idle_hold_ticks: 0,
            bbr_warmup_ticks: 0,
            last_congestion_at: None,
            last_congestion_bitrate_kbps: None,
            last_update_at: None,
        }
    }

    /// 基于领域 `StreamProfile` 快速构造 ABR 控制器。
    pub fn from_profile(profile: &StreamProfile) -> Self {
        Self::new(AbrConfig::from_profile(profile))
    }

    /// 以真实启动路径与 RTT 构造 ABR 控制器，并立即按该路径有效边界钳位首帧码率与帧率。
    ///
    /// 设计原因：宿主在首拍采样前就可能收到画质热切换，必须在构造时保留启动路径与 RTT，
    /// 避免 `reconfigure_from_profile` 退回裸区间而把慢速中继码率抬升至 `min_bitrate_kbps`。
    pub fn new_for_path(config: AbrConfig, path: TransportPathKind, rtt_ms: u32) -> Self {
        let mut controller = Self::new(config);
        controller.last_path = path;
        controller.has_known_path = true;
        controller.last_raw_rtt_ms = Some(rtt_ms as f32);
        let (floor, cap) = controller
            .config
            .effective_path_bitrate_bounds(path, rtt_ms);
        controller.current_bitrate_kbps = controller
            .current_bitrate_kbps
            .clamp(floor as f32, cap as f32);
        let (min_fps, max_fps) = controller.config.effective_path_fps_bounds(path, rtt_ms);
        controller.current_fps = controller.current_fps.clamp(min_fps, max_fps);
        controller
    }

    /// 清理路径或 QUIC `PathId` 切换前的全部时序与拥塞基线，避免旧链路污染新路径首拍。
    ///
    /// 约束：不清除当前码率/帧率及路径标识，由调用方随后按新路径边界钳位；清空 `last_update_at`
    /// 可保证热切换后的下一条真实观察不会被旧路径的 250ms 节流窗口错误丢弃。
    pub(crate) fn reset_path_state(&mut self) {
        self.rtt_window.reset();
        self.baseline_rtt_ms = None;
        self.smoothed_rtt_ms = None;
        self.last_raw_rtt_ms = None;
        self.smoothed_jitter_ms = 0.0;
        self.smoothed_loss_pct = 0.0;
        self.prev_congestion = CongestionLevel::Healthy;
        self.mild_streak = 0;
        self.healthy_streak = 0;
        self.cooldown_ticks = 0;
        self.oscillation_streak = 0;
        self.in_idle_hold = false;
        self.idle_hold_ticks = 0;
        self.bbr_warmup_ticks = 0;
        self.last_congestion_at = None;
        self.last_congestion_bitrate_kbps = None;
        self.last_update_at = None;
    }

    /// 热更新目标 `StreamProfile` 上下限（如控制中心切换画质档位或帧率），不断开连接即刻生效。
    ///
    /// 码率与帧率上下限始终按 `last_path` 与最近 RTT 的共享路径边界钳位（无采样时
    /// 以保守的 `Connecting`/启动路径边界处理），绝不在首拍前退回裸区间跳升中继码率或把 600ms Relay 留在 60fps。
    pub fn reconfigure_from_profile(&mut self, profile: &StreamProfile) {
        let new_config = AbrConfig::from_profile(profile);
        let max_increased = new_config.max_bitrate_kbps > self.config.max_bitrate_kbps;
        let fps_increased = new_config.max_fps > self.config.max_fps;
        let last_rtt_ms = self.last_raw_rtt_ms.unwrap_or(0.0).ceil().max(0.0) as u32;
        if self.has_known_path {
            let (path_floor, path_cap) =
                new_config.effective_path_bitrate_bounds(self.last_path, last_rtt_ms);
            let path_floor = path_floor as f32;
            let path_cap_f32 = path_cap as f32;
            if self.prev_congestion == CongestionLevel::Healthy && max_increased {
                let boost = (new_config.initial_bitrate_kbps as f32).min(path_cap_f32);
                self.current_bitrate_kbps = self.current_bitrate_kbps.max(boost);
            }
            self.current_bitrate_kbps = self.current_bitrate_kbps.clamp(path_floor, path_cap_f32);
        } else {
            // 尚未绑定路径的控制器不得凭空推断路径：不执行扩容 boost，仅按保守安全下限与档位上限钳位。
            let (safe_floor, _) =
                new_config.effective_path_bitrate_bounds(TransportPathKind::Connecting, 0);
            self.current_bitrate_kbps = self
                .current_bitrate_kbps
                .clamp(safe_floor as f32, new_config.max_bitrate_kbps as f32);
        }

        if self.prev_congestion == CongestionLevel::Healthy
            && fps_increased
            && matches!(
                self.last_path,
                TransportPathKind::DirectLan | TransportPathKind::DirectWan
            )
        {
            self.current_fps = self.current_fps.max(new_config.max_fps);
        }
        self.config = new_config;
        let (min_fps, max_fps) = if self.has_known_path {
            self.config
                .effective_path_fps_bounds(self.last_path, last_rtt_ms)
        } else {
            (self.config.min_fps, self.config.max_fps)
        };
        self.current_fps = self.current_fps.clamp(min_fps, max_fps);
    }

    /// 绑定真实活跃媒体路径与 RTT 后热更新 Profile，统一驱动码率/帧率与路径拥塞基线。
    ///
    /// 设计原因：宿主热切画质时必须复用 ABR 泵采样的真实 WebRTC/Iroh 媒体路径，而不是分别读取
    /// 连接 stats 与 ABR 内部旧路径造成状态分叉；当路径变化时清理旧路径的 RTT/抖动/拥塞基线，
    /// 避免 LAN 亚毫秒基线污染 600ms Relay（或反向继承慢中继基线），随后由同一
    /// `effective_path_bitrate_bounds` 与 `effective_path_fps_bounds` 计算本次码率和帧率。
    pub fn reconfigure_for_path(
        &mut self,
        profile: &StreamProfile,
        path: TransportPathKind,
        rtt_ms: u32,
    ) {
        if self.has_known_path && self.last_path != path {
            self.reset_path_state();
            self.last_quic_path_id = None;
        }
        self.last_path = path;
        self.has_known_path = true;
        self.last_raw_rtt_ms = Some(rtt_ms as f32);
        self.reconfigure_from_profile(profile);
    }

    /// 返回当前生效的平滑推荐码率（kbps）。
    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps.round() as u32
    }

    /// 返回当前生效的推荐帧率（fps）。
    pub fn current_fps(&self) -> u16 {
        self.current_fps
    }

    /// 返回当前是否处于静态桌面空闲冻结态（`IdleHold`）。
    pub fn is_in_idle_hold(&self) -> bool {
        self.in_idle_hold
    }

    /// 返回当前 `1s` 短滑动窗口内追踪到的最小 RTT（毫秒）。
    pub fn window_min_rtt_ms(&self) -> Option<f32> {
        self.rtt_window.window_min_rtt_ms()
    }

    /// 返回当前 `20s` 滑动基线最小 RTT（毫秒）。
    pub fn baseline_rtt_ms(&self) -> Option<f32> {
        self.baseline_rtt_ms
    }

    /// 返回当前平滑估算的 RTT 抖动（毫秒）。
    pub fn smoothed_jitter_ms(&self) -> f32 {
        self.smoothed_jitter_ms
    }

    /// 返回当前平滑后的丢包率百分比。
    pub fn smoothed_loss_pct(&self) -> f32 {
        self.smoothed_loss_pct
    }

    /// 输入一条基础链路采样（默认假定窗口内存在活跃常规帧，向后兼容既有调用方）。
    pub fn observe(&mut self, sample: &AbrSample) -> AbrDecision {
        self.observe_internal(sample, None)
    }

    /// 输入携带微秒浮点 RTT、滑动最小 RTT、QUIC `PathId` 与保活帧区分信息的完整采样。
    pub fn observe_with_activity(
        &mut self,
        sample: &AbrSample,
        activity: AbrLinkActivity,
    ) -> AbrDecision {
        self.observe_internal(sample, Some(activity))
    }

    /// 统一处理单次 ABR 采样更新：执行节流门禁、路径切换基线重置、拥塞判定与平滑限幅。
    ///
    /// 约束：`IdleHold` 只冻结主动帧率爬升，最新路径的 FPS 硬边界仍在每次采样后无条件钳制，
    /// 避免静帧期间 RTT 恶化却继续沿用旧高帧率。
    fn observe_internal(
        &mut self,
        sample: &AbrSample,
        activity: Option<AbrLinkActivity>,
    ) -> AbrDecision {
        // 构造时已绑定启动路径（new_for_path）也视为“已有前序路径”，
        // 使首拍即切换路径时仍触发基线重置与直连跃迁，不继承旧中继 RTT 造成人工抖动。
        let had_prior_path = self.has_known_path || self.last_update_at.is_some();
        let path_changed = had_prior_path && sample.stats.path_kind != self.last_path;
        let incoming_path_id = activity.and_then(|act| act.quic_path_id);
        let quic_path_id_changed = match (self.last_quic_path_id, incoming_path_id) {
            (Some(prev_id), Some(cur_id)) => prev_id != cur_id,
            _ => false,
        };

        if let Some(last_at) = self.last_update_at
            && !path_changed
            && !quic_path_id_changed
            && sample.sampled_at.saturating_duration_since(last_at)
                < self.config.min_update_interval
        {
            return AbrDecision {
                recommended_bitrate_kbps: self.current_bitrate_kbps(),
                recommended_fps: self.current_fps,
                congestion_level: self.prev_congestion,
                should_request_idr: false,
                reason: AbrAdjustmentReason::Throttled,
            };
        }

        let delta_dropped = sample
            .dropped_video_frames
            .saturating_sub(self.last_dropped_frames);
        self.last_dropped_frames = sample.dropped_video_frames;
        self.has_known_path = true;
        if path_changed || quic_path_id_changed {
            self.reset_path_state();
        }
        self.last_update_at = Some(sample.sampled_at);
        if let Some(pid) = incoming_path_id {
            self.last_quic_path_id = Some(pid);
        } else if path_changed {
            self.last_quic_path_id = None;
        }

        let prev_path = self.last_path;
        let path_upgraded =
            path_changed && path_tier(sample.stats.path_kind) > path_tier(prev_path);
        self.last_path = sample.stats.path_kind;

        let standing_queue_delay_ms =
            self.update_rtt_jitter_and_loss(sample.sampled_at, &sample.stats, activity);

        let is_idle_window = activity.is_some_and(|act| {
            act.window_sent_packets == Some(0) || act.regular_video_frames_sent == 0
        });
        let delta_stream_resets = activity.map_or(0, |act| act.delta_stream_resets);

        let signals = CongestionSignals {
            standing_queue_delay_ms,
            instant_loss_pct: sample.stats.packet_loss_pct.clamp(0.0, 100.0),
            delta_dropped,
            delta_stream_resets,
            is_idle_window,
        };
        let congestion = self.classify_congestion(&signals);
        let rtt_override = activity.and_then(|act| act.rtt_ms_f32);
        let effective_rtt_u32 = rtt_override
            .map(|ms| {
                if ms <= 0.0 {
                    0
                } else {
                    ms.ceil().max(1.0) as u32
                }
            })
            .unwrap_or(sample.stats.rtt_ms);
        let (floor_kbps_u32, cap_kbps_u32) = self
            .config
            .effective_path_bitrate_bounds(sample.stats.path_kind, effective_rtt_u32);
        let cap_kbps = cap_kbps_u32 as f32;
        let floor_kbps = floor_kbps_u32 as f32;
        let relay_emergency = matches!(
            sample.stats.path_kind,
            TransportPathKind::Relay | TransportPathKind::Connecting
        ) && effective_rtt_u32 >= 500;

        let was_in_warmup = self.bbr_warmup_ticks > 0 && !is_idle_window;
        let (raw_target, reason, should_request_idr) =
            self.compute_target_bitrate(BitrateEvalCtx {
                congestion,
                signals: &signals,
                path_changed,
                path_upgraded,
                sampled_at: sample.sampled_at,
                cap_kbps,
                effective_rtt_u32,
            });

        let is_extreme = relay_emergency
            || signals.instant_loss_pct >= self.config.extreme_loss_pct
            || self.smoothed_loss_pct >= self.config.extreme_loss_pct;
        let bounded_target = if path_upgraded && congestion == CongestionLevel::Healthy {
            raw_target.clamp(floor_kbps, cap_kbps)
        } else {
            self.apply_smoothing_and_slew_limit(
                raw_target.clamp(floor_kbps, cap_kbps),
                congestion,
                path_changed,
                is_extreme,
                was_in_warmup,
            )
        };
        self.current_bitrate_kbps = bounded_target.clamp(floor_kbps, cap_kbps);
        self.prev_congestion = congestion;

        if reason != AbrAdjustmentReason::IdleHold {
            self.update_target_fps(
                congestion,
                sample.stats.path_kind,
                effective_rtt_u32,
                path_upgraded,
            );
        }
        // IdleHold 只冻结主动升降帧率，不冻结路径硬边界；RTT 恶化时必须立即收敛，避免静帧继续按旧高帧率发送。
        let (min_fps, max_fps) = self
            .config
            .effective_path_fps_bounds(sample.stats.path_kind, effective_rtt_u32);
        self.current_fps = self.current_fps.clamp(min_fps, max_fps);

        AbrDecision {
            recommended_bitrate_kbps: self.current_bitrate_kbps(),
            recommended_fps: self.current_fps,
            congestion_level: congestion,
            should_request_idr,
            reason,
        }
    }
}
