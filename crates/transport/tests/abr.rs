//! AIMD / GCC-Lite 自适应码率控制器（`AbrController`）单元测试：验证拥塞回退、平滑恢复与路径切换约束。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::{StreamProfile, TransportPathKind};
use nndesk_transport::{
    AbrAdjustmentReason, AbrConfig, AbrController, AbrLinkActivity, AbrSample, CongestionLevel,
    aggregate_sliding_loss_pct, compute_window_loss_pct, initial_bitrate_for_path,
};

/// 只注入影响码率的路径与反馈，避免让 ABR 测试依赖诊断文案。
fn sample(
    path_kind: TransportPathKind,
    rtt_ms: u32,
    packet_loss_pct: f32,
    dropped_video_frames: u64,
    sampled_at: Instant,
) -> AbrSample {
    AbrSample {
        stats: PeerConnectionStats {
            path_kind,
            rtt_ms,
            packet_loss_pct,
            tx_bitrate_kbps: 0,
            rx_bitrate_kbps: 0,
            remote_addr: None,
            p2p_upgrade_phase: Default::default(),
            p2p_diagnostics: String::new(),
        },
        dropped_video_frames,
        sampled_at,
    }
}

/// 验证局域网直连健康状态下，码率平稳加性增长至上限且每步变幅受平滑门禁约束，绝无剧烈抖动。
#[test]
fn healthy_lan_ramps_up_smoothly_without_oscillation() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 100_000,
        initial_bitrate_kbps: 10_000,
        lan_cap_bitrate_kbps: 100_000,
        min_fps: 30,
        max_fps: 120,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();
    let mut prev = abr.current_bitrate_kbps();

    for _ in 0..45 {
        let decision = abr.observe(&sample(TransportPathKind::DirectLan, 4, 0.0, 0, now));
        assert_eq!(decision.congestion_level, CongestionLevel::Healthy);
        assert!(decision.recommended_bitrate_kbps >= prev);
        let max_allowed_jump = ((prev as f32) * 0.35).max(600.0) as u32;
        assert!(
            decision.recommended_bitrate_kbps - prev <= max_allowed_jump,
            "单步涨幅过大造成抖动：prev={prev}, next={}",
            decision.recommended_bitrate_kbps
        );
        prev = decision.recommended_bitrate_kbps;
        now += Duration::from_millis(300);
    }

    assert_eq!(abr.current_bitrate_kbps(), 100_000);
    assert_eq!(abr.current_fps(), 120);
}

/// 验证高丢包与高排队延迟触发乘性降速、阶梯降帧率并建议请求 IDR，恢复后阶梯平滑回升。
#[test]
fn severe_congestion_backs_off_and_recovers_with_hysteresis() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 80_000,
        initial_bitrate_kbps: 40_000,
        min_fps: 30,
        max_fps: 120,
        fps_recovery_ticks: 3,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    // 先建立低延迟基线（10ms）。
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 10, 0.0, 0, now));
    now += Duration::from_millis(300);
    let before_congestion = abr.current_bitrate_kbps();

    // 注入持续 8% 丢包与排队延迟飙升（180ms）。
    let mut saw_idr_request = false;
    for _ in 0..5 {
        let decision = abr.observe(&sample(TransportPathKind::DirectWan, 180, 8.0, 0, now));
        if decision.congestion_level == CongestionLevel::Severe {
            saw_idr_request |= decision.should_request_idr;
        }
        now += Duration::from_millis(300);
    }

    assert!(saw_idr_request, "严重拥塞应触发 IDR 请求建议");
    assert!(
        abr.current_bitrate_kbps() < before_congestion / 2,
        "持续严重拥塞应显著降低码率：before={before_congestion}, after={}",
        abr.current_bitrate_kbps()
    );
    let dropped_fps = abr.current_fps();
    assert!(
        dropped_fps < 120,
        "严重拥塞应平滑降帧率，实际={dropped_fps}"
    );

    // 恢复健康链路后，帧率与码率均应稳步恢复，但不会一步骤跳回满血。
    let low_bitrate = abr.current_bitrate_kbps();
    for _ in 0..16 {
        let _ = abr.observe(&sample(TransportPathKind::DirectWan, 12, 0.0, 0, now));
        now += Duration::from_millis(300);
    }
    assert!(abr.current_bitrate_kbps() > low_bitrate);
    assert!(abr.current_fps() > dropped_fps);
}

/// 验证从 `DirectLan` 回落至 `Relay` 时严格限制码率与帧率上限，打洞恢复直连后再平滑回升。
#[test]
fn relay_fallback_caps_bitrate_and_fps_then_recovers_on_direct() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 1_500,
        max_bitrate_kbps: 120_000,
        initial_bitrate_kbps: 80_000,
        relay_cap_bitrate_kbps: 10_000,
        min_fps: 30,
        max_fps: 120,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 3, 0.0, 0, now));
    now += Duration::from_millis(300);

    // 跌落到加密 Relay 路径。
    let switch_decision = abr.observe(&sample(TransportPathKind::Relay, 45, 0.2, 0, now));
    assert_eq!(switch_decision.reason, AbrAdjustmentReason::PathChanged);
    assert!(switch_decision.recommended_bitrate_kbps <= 10_000);
    assert!(switch_decision.recommended_fps <= 60);

    // 继续在 Relay 下运行，码率绝不超过 Relay 上限。
    for _ in 0..8 {
        now += Duration::from_millis(300);
        let d = abr.observe(&sample(TransportPathKind::Relay, 42, 0.0, 0, now));
        assert!(d.recommended_bitrate_kbps <= 10_000);
        assert!(d.recommended_fps <= 60);
    }

    // 重新打洞升级回 DirectLan，码率放开并平稳上升。
    now += Duration::from_millis(300);
    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 4, 0.0, 0, now));
    let after_upgrade = abr.current_bitrate_kbps();
    for _ in 0..10 {
        now += Duration::from_millis(300);
        let _ = abr.observe(&sample(TransportPathKind::DirectLan, 4, 0.0, 0, now));
    }
    assert!(abr.current_bitrate_kbps() > after_upgrade);
}

/// 验证视频队列丢帧背压、节流门禁与 `StreamProfile` 热重配钳位边界。
#[test]
fn queue_backpressure_throttling_and_profile_reconfigure() {
    let mut abr = AbrController::from_profile(&StreamProfile::high_refresh_game());
    let t0 = Instant::now();

    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 5, 0.0, 0, t0));
    // 间隔小于 250ms 的高频采样应被节流，避免无意义震荡。
    let throttled = abr.observe(&sample(
        TransportPathKind::DirectLan,
        5,
        0.0,
        0,
        t0 + Duration::from_millis(50),
    ));
    assert_eq!(throttled.reason, AbrAdjustmentReason::Throttled);

    // 队列一次丢弃 >= 3 帧触发 QueueBackpressure 严重降速。
    let before = abr.current_bitrate_kbps();
    let backpressure = abr.observe(&sample(
        TransportPathKind::DirectLan,
        5,
        0.0,
        4,
        t0 + Duration::from_millis(300),
    ));
    assert_eq!(backpressure.reason, AbrAdjustmentReason::QueueBackpressure);
    assert_eq!(backpressure.congestion_level, CongestionLevel::Severe);
    assert!(backpressure.recommended_bitrate_kbps < before);

    // 热切换为均衡画质档位，上下限立即生效。
    let balanced = StreamProfile::balanced();
    abr.reconfigure_from_profile(&balanced);
    assert!(abr.current_bitrate_kbps() >= balanced.min_bitrate_kbps);
    assert!(abr.current_bitrate_kbps() <= balanced.max_bitrate_kbps);
    assert!(abr.current_fps() <= balanced.target_fps);
}

/// 验证丢包突增（0% -> 12%）与 RTT 瞬间飙升（5ms -> 180ms）在首拍即判定 Severe 并立即止血降码率。
#[test]
fn sudden_loss_spike_and_rtt_surge_back_off_on_first_sample() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 1_500,
        max_bitrate_kbps: 100_000,
        initial_bitrate_kbps: 60_000,
        min_fps: 30,
        max_fps: 120,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    // 建立稳定低延迟基线（5ms, 0% 丢包）。
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 5, 0.0, 0, now));
    now += Duration::from_millis(300);
    let healthy_bitrate = abr.current_bitrate_kbps();

    // 突发 12% 丢包 + 180ms RTT 飙升：首拍必须直接进入 Severe 并大幅止血（不能被慢 EMA 拖延）。
    let first_spike = abr.observe(&sample(TransportPathKind::DirectWan, 180, 12.0, 0, now));
    assert_eq!(first_spike.congestion_level, CongestionLevel::Severe);
    assert!(first_spike.should_request_idr);
    assert!(
        first_spike.recommended_bitrate_kbps <= (healthy_bitrate as f32 * 0.60) as u32,
        "12% 极端丢包首拍应快速止血，healthy={healthy_bitrate}, first_spike={}",
        first_spike.recommended_bitrate_kbps
    );

    // 持续 15% 丢包下应迅速收敛至接近最低保护码率而不卡死在过高档位。
    for _ in 0..8 {
        now += Duration::from_millis(300);
        let _ = abr.observe(&sample(TransportPathKind::DirectWan, 190, 15.0, 0, now));
    }
    assert!(
        abr.current_bitrate_kbps() <= 4_000,
        "持续 15% 丢包下应压低至安全低码率，实际={}",
        abr.current_bitrate_kbps()
    );
    assert_eq!(abr.current_fps(), 30);
}

/// 验证从 `DirectLan(120fps)` 骤降至 `Relay` 且同时伴随 10% 丢包时，帧率与码率均被严格钳位在 Relay 上限内。
#[test]
fn direct_to_relay_with_simultaneous_loss_still_clamps_fps_and_bitrate() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 1_500,
        max_bitrate_kbps: 120_000,
        initial_bitrate_kbps: 90_000,
        relay_cap_bitrate_kbps: 10_000,
        min_fps: 30,
        max_fps: 120,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 3, 0.0, 0, now));
    assert_eq!(abr.current_fps(), 120);

    // 路径切至 Relay 同时携带 10% 丢包：必须同时触发拥塞降速且帧率严守 Relay <= 60fps 上限。
    now += Duration::from_millis(300);
    let decision = abr.observe(&sample(TransportPathKind::Relay, 95, 10.0, 0, now));
    assert_eq!(decision.congestion_level, CongestionLevel::Severe);
    assert!(decision.recommended_bitrate_kbps <= 10_000);
    assert!(
        decision.recommended_fps <= 60,
        "跌落至 Relay 且伴随丢包时帧率绝不能超过 60fps，实际={}",
        decision.recommended_fps
    );
}

/// 验证严重拥塞后的冷却保持期与高抖动门禁可有效抑制锯齿震荡，待链路平稳后再平滑回升。
#[test]
fn high_jitter_and_post_congestion_cooldown_prevent_sawtooth_oscillation() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 60_000,
        initial_bitrate_kbps: 30_000,
        min_fps: 30,
        max_fps: 120,
        recovery_hold_ticks: 2,
        jitter_hold_threshold_ms: 25.0,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    // 建立稳定基线。
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 15, 0.0, 0, now));
    now += Duration::from_millis(300);

    // 经历一次突发丢包降速。
    let dropped = abr.observe(&sample(TransportPathKind::DirectWan, 160, 9.0, 0, now));
    assert_eq!(dropped.congestion_level, CongestionLevel::Severe);
    let post_drop_bitrate = dropped.recommended_bitrate_kbps;

    // 紧接着切回干净低 RTT，冷却保持期（recovery_hold_ticks）内应先稳住码率不立刻反冲。
    // 由于非对称 EMA 恢复较慢，先喂入干净样本让 smoothed_loss 与 smoothed_rtt 回到健康区后验证冷却与平稳恢复。
    let mut saw_steady_hold = false;
    let mut prev_bitrate = post_drop_bitrate;
    for _ in 0..8 {
        now += Duration::from_millis(300);
        let d = abr.observe(&sample(TransportPathKind::DirectWan, 15, 0.0, 0, now));
        if d.congestion_level == CongestionLevel::Healthy && d.reason == AbrAdjustmentReason::Steady
        {
            saw_steady_hold = true;
            assert_eq!(d.recommended_bitrate_kbps, prev_bitrate);
        }
        prev_bitrate = d.recommended_bitrate_kbps;
    }
    assert!(
        saw_steady_hold,
        "从严重拥塞恢复时应经过冷却保持期避免锯齿震荡"
    );

    // 注入高抖动（15ms <-> 55ms 交替，未达严重拥塞但抖动剧烈），码率应保持克制不盲目飙升。
    let before_jitter = abr.current_bitrate_kbps();
    for idx in 0..6 {
        now += Duration::from_millis(300);
        let rtt = if idx % 2 == 0 { 55 } else { 15 };
        let _ = abr.observe(&sample(TransportPathKind::DirectWan, rtt, 0.0, 0, now));
    }
    assert!(abr.smoothed_jitter_ms() >= 25.0);
    assert!(
        abr.current_bitrate_kbps() <= before_jitter,
        "高抖动链路下不应盲目拉升码率：before={before_jitter}, after={}",
        abr.current_bitrate_kbps()
    );

    // 抖动彻底平息后，码率应平滑恢复上升。
    let after_jitter = abr.current_bitrate_kbps();
    for _ in 0..12 {
        now += Duration::from_millis(300);
        let _ = abr.observe(&sample(TransportPathKind::DirectWan, 15, 0.0, 0, now));
    }
    assert!(abr.current_bitrate_kbps() > after_jitter);
}

/// 验证统计窗口丢包率函数：小包样本不产生 100% 伪尖刺、静默期平滑衰减归零、大样本精准还原丢包率。
#[test]
fn stats_window_loss_handles_small_samples_and_idle_decay() {
    // 仅有 1 个心跳包丢失时，不应直接把 0% 拉成 100%，应平滑抑制在 40%。
    let small_spike = compute_window_loss_pct(1, 1, 0.0);
    assert!((small_spike - 40.0).abs() < 0.01);

    // 正常流媒体大样本（100 发 12 丢）应精准反馈 12.0%。
    let exact = compute_window_loss_pct(100, 12, 0.0);
    assert!((exact - 12.0).abs() < 0.01);

    // 静默无包期间逐步衰减直至完全归零。
    let mut loss = exact;
    for _ in 0..30 {
        loss = compute_window_loss_pct(0, 0, loss);
    }
    assert_eq!(loss, 0.0);
}

/// 验证 Relay 默认码率上限收敛为 4 Mbps、稳态高绝对 RTT（260ms）主动降速至 <= 2 Mbps & <= 30 fps，
/// 以及 `initial_bitrate_for_path` 在 Relay/Connecting 路径下收敛低初始码率防止首帧拥堵。
#[test]
fn relay_default_cap_high_rtt_throttling_and_initial_bitrate_for_path() {
    let default_cfg = AbrConfig::default();
    assert_eq!(default_cfg.relay_cap_bitrate_kbps, 4_000);
    assert!(default_cfg.path_bitrate_cap(TransportPathKind::Connecting) <= 2_500);
    assert_eq!(
        default_cfg.effective_path_bitrate_cap(TransportPathKind::Relay, 260),
        2_000
    );
    assert_eq!(
        default_cfg.effective_path_bitrate_cap(TransportPathKind::Relay, 180),
        3_000
    );
    assert_eq!(
        default_cfg.effective_path_bitrate_cap(TransportPathKind::Relay, 80),
        4_000
    );
    assert_eq!(
        default_cfg.effective_path_bitrate_cap(TransportPathKind::DirectWan, 260),
        8_000
    );

    // 稳态 260ms 高 RTT Relay（零丢包且 queue_delay == 0）：绝不能盲目拉高码率，必须收敛 <= 2000 kbps & <= 30 fps。
    let mut abr = AbrController::new(AbrConfig::default());
    let mut now = Instant::now();
    for _ in 0..10 {
        let decision = abr.observe(&sample(TransportPathKind::Relay, 260, 0.0, 0, now));
        assert!(
            decision.recommended_bitrate_kbps <= 2_000,
            "260ms Relay 稳态高延迟码率应 <= 2000 kbps，实际={}",
            decision.recommended_bitrate_kbps
        );
        assert!(
            decision.recommended_fps <= 30,
            "260ms Relay 稳态高延迟帧率应 <= 30 fps，实际={}",
            decision.recommended_fps
        );
        now += Duration::from_millis(300);
    }

    // 180ms 中等高 RTT Relay：默认 4 Mbps 上限下优先锁定 <= 30 fps 保护单帧清晰度，码率 <= 3000 kbps。
    let mut abr_mid = AbrController::new(AbrConfig::default());
    let mid_decision = abr_mid.observe(&sample(TransportPathKind::Relay, 180, 0.0, 0, now));
    assert!(mid_decision.recommended_bitrate_kbps <= 3_000);
    assert!(mid_decision.recommended_fps <= 30);

    // 56ms 低延迟国内中继（默认 4 Mbps 上限）：主动锁定 30 fps 把单帧画质预算翻倍，杜绝 60fps 稀释糊屏。
    let mut abr_cn_relay = AbrController::new(AbrConfig::default());
    let cn_decision = abr_cn_relay.observe(&sample(TransportPathKind::Relay, 56, 0.0, 0, now));
    assert_eq!(cn_decision.recommended_fps, 30);

    // 验证 `initial_bitrate_for_path` 对 Relay / Connecting / DirectLan 与 profile 上下限钳位。
    let balanced = StreamProfile::balanced();
    let relay_low_rtt = initial_bitrate_for_path(&balanced, TransportPathKind::Relay, 80);
    assert!((2_500..=3_000).contains(&relay_low_rtt));
    let relay_high_rtt = initial_bitrate_for_path(&balanced, TransportPathKind::Relay, 260);
    assert!(relay_high_rtt <= 2_000);
    let connecting_init = initial_bitrate_for_path(&balanced, TransportPathKind::Connecting, 0);
    assert_eq!(connecting_init, 2_500);
    let lan_init = initial_bitrate_for_path(&balanced, TransportPathKind::DirectLan, 3);
    assert!(lan_init > relay_low_rtt);
}

/// 验证海外慢速 Relay 出现极端高延迟（如 4165ms）时，ABR 可突破 2000kbps 常规下限压降至 <= 500kbps & 15fps 排空缓冲，
/// 打洞升级至 DirectWan 后立即恢复高码率与流畅帧率。
#[test]
fn relay_extreme_rtt_breaks_profile_floor_to_drain_bufferbloat() {
    let balanced = StreamProfile::balanced();
    assert_eq!(balanced.min_bitrate_kbps, 2_000);
    assert!(initial_bitrate_for_path(&balanced, TransportPathKind::Relay, 1_500) <= 500);

    let mut abr = AbrController::from_profile(&balanced);
    let mut now = Instant::now();
    for _ in 0..8 {
        let _ = abr.observe(&sample(TransportPathKind::Relay, 4_165, 0.0, 0, now));
        now += Duration::from_millis(300);
    }
    assert!(
        abr.current_bitrate_kbps() <= 500,
        "4165ms 极端慢中继必须突破 2000kbps 下限排空缓冲，实际={}",
        abr.current_bitrate_kbps()
    );
    assert_eq!(abr.current_fps(), 15);

    // 升级为公网 P2P 直连（28ms RTT）后，码率应迅速恢复至正常区间以上且帧率回升。
    for _ in 0..16 {
        let _ = abr.observe(&sample(TransportPathKind::DirectWan, 28, 0.0, 0, now));
        now += Duration::from_millis(300);
    }
    assert!(abr.current_bitrate_kbps() >= balanced.min_bitrate_kbps);
    assert!(abr.current_fps() >= 30);
}

/// 回归测试：从 `Connecting`（2.5 Mbps）或 `Relay` 升级到 `DirectLan` 时必须立刻跃迁至局域网清晰初始码率与 >= 60fps，
/// 彻底消除局域网刚连上或刚完成打洞后长时间停留在 2.5 Mbps 糊屏慢爬的问题。
#[test]
fn connecting_or_relay_upgrade_to_lan_immediately_boosts_bitrate_and_fps() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 50_000,
        initial_bitrate_kbps: 24_000,
        min_fps: 30,
        max_fps: 60,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    // 建链初期位于 Connecting，码率被压至 <= 2500 kbps、帧率 30fps。
    for _ in 0..3 {
        let d = abr.observe(&sample(TransportPathKind::Connecting, 35, 0.0, 0, now));
        assert!(d.recommended_bitrate_kbps <= 2_500);
        assert_eq!(d.recommended_fps, 30);
        now += Duration::from_millis(300);
    }

    // 路径立即升级为 DirectLan（2ms RTT，0% 丢包）：首拍即跃迁至档位中点（26 Mbps）与 60fps，不再从 2.5 Mbps 慢爬。
    let upgraded = abr.observe(&sample(TransportPathKind::DirectLan, 2, 0.0, 0, now));
    assert_eq!(upgraded.reason, AbrAdjustmentReason::PathChanged);
    assert_eq!(upgraded.recommended_bitrate_kbps, 26_000);
    assert_eq!(upgraded.recommended_fps, 60);
}

/// 验证所有画质档位在 Relay / Connecting 各 RTT 阈值处的边界统一且 `floor <= cap`：
/// 高码率档位（游戏/4K）绝不能被 `min_bitrate_kbps` 反向抬高中继上限，
/// 初始码率、控制器构造与热重配均严格落在有效边界内。
#[test]
fn all_profiles_respect_relay_and_connecting_bounds_at_rtt_boundaries() {
    let mut smooth = StreamProfile::balanced();
    smooth.target_fps = 30;
    smooth.min_bitrate_kbps = 500;
    smooth.max_bitrate_kbps = 1_500;
    let profiles = [
        ("balanced", StreamProfile::balanced()),
        ("office", StreamProfile::office_true_color()),
        ("game", StreamProfile::high_refresh_game()),
        ("ultra", StreamProfile::ultra_hdr()),
        ("smooth", smooth),
    ];
    let rtts = [149, 150, 249, 250, 499, 500, 999, 1_000];

    for (name, profile) in &profiles {
        let cfg = AbrConfig::from_profile(profile);
        let expected_floor = profile
            .min_bitrate_kbps
            .min(nndesk_transport_emergency_floor())
            .min(cfg.max_bitrate_kbps);
        for path in [TransportPathKind::Relay, TransportPathKind::Connecting] {
            for rtt in rtts {
                let (floor, cap) = cfg.effective_path_bitrate_bounds(path, rtt);
                assert_eq!(
                    floor, expected_floor,
                    "{name} {path:?} rtt={rtt} 下限应为紧急保活下限"
                );
                assert!(
                    floor <= cap && cap <= cfg.max_bitrate_kbps,
                    "{name} {path:?} rtt={rtt} 必须满足 floor <= cap <= max: {floor}/{cap}/{}",
                    cfg.max_bitrate_kbps
                );
                let expected_cap = match (path, rtt) {
                    (TransportPathKind::Relay, 0..=149) => 4_000,
                    (TransportPathKind::Relay, 150..=249) => 3_000,
                    (TransportPathKind::Relay, 250..=499) => 2_000,
                    (TransportPathKind::Relay, 500..=999) => 1_000,
                    (TransportPathKind::Relay, _) => 500,
                    (TransportPathKind::Connecting, 0..=249) => 2_500,
                    (TransportPathKind::Connecting, 250..=499) => 2_000,
                    (TransportPathKind::Connecting, 500..=999) => 1_000,
                    (TransportPathKind::Connecting, _) => 500,
                    _ => unreachable!(),
                }
                .min(cfg.max_bitrate_kbps)
                .max(floor);
                assert_eq!(cap, expected_cap, "{name} {path:?} rtt={rtt} 上限阶梯不符");
                assert_eq!(cfg.effective_path_bitrate_cap(path, rtt), cap);

                let initial = initial_bitrate_for_path(profile, path, rtt);
                assert!(
                    (floor..=cap).contains(&initial),
                    "{name} {path:?} rtt={rtt} 初始码率越界: {initial} not in [{floor},{cap}]"
                );

                let mut controller_cfg = cfg.clone();
                controller_cfg.initial_bitrate_kbps = initial;
                let controller = AbrController::new(controller_cfg);
                assert!(
                    (floor..=cap).contains(&controller.current_bitrate_kbps()),
                    "{name} {path:?} rtt={rtt} 控制器初始码率越界: {}",
                    controller.current_bitrate_kbps()
                );

                let mut abr = AbrController::from_profile(&StreamProfile::balanced());
                let t0 = Instant::now();
                let _ = abr.observe(&sample(path, rtt, 0.0, 0, t0));
                let _ = abr.observe(&sample(path, rtt, 0.0, 0, t0 + Duration::from_millis(300)));
                abr.reconfigure_from_profile(profile);
                let (new_floor, new_cap) =
                    AbrConfig::from_profile(profile).effective_path_bitrate_bounds(path, rtt);
                assert!(
                    (new_floor..=new_cap).contains(&abr.current_bitrate_kbps()),
                    "{name} {path:?} rtt={rtt} 热重配后越界: {} not in [{new_floor},{new_cap}]",
                    abr.current_bitrate_kbps()
                );
            }
        }
        // DirectLan / DirectWan 保留 min_bitrate_kbps 下限与既有上限策略。
        let (lan_floor, lan_cap) =
            cfg.effective_path_bitrate_bounds(TransportPathKind::DirectLan, 2);
        assert_eq!(
            lan_floor,
            profile.min_bitrate_kbps.min(cfg.max_bitrate_kbps)
        );
        assert_eq!(lan_cap, cfg.max_bitrate_kbps);
        let (wan_floor, wan_cap) =
            cfg.effective_path_bitrate_bounds(TransportPathKind::DirectWan, 260);
        assert_eq!(
            wan_floor,
            profile.min_bitrate_kbps.min(cfg.max_bitrate_kbps)
        );
        assert!(wan_floor <= wan_cap);
    }
}

/// 首拍采样前收到 Ultra/4K 档位热重配时，已绑定启动路径的控制器必须按路径边界钳位，
/// 未绑定路径的默认控制器只按安全下限与上限钳位且不执行扩容 boost，两者都绝不能把 500 kbps
/// 跳升到 8~10 Mbps；而未绑定路径的 65 Mbps 协商档位收紧到均衡档时应落在 45 Mbps 上限。
#[test]
fn reconfigure_before_first_sample_respects_startup_relay_and_unbound_controller_bounds() {
    let ultra = StreamProfile::ultra_hdr();
    let mut cfg = AbrConfig::from_profile(&StreamProfile::balanced());
    cfg.initial_bitrate_kbps = 500;
    let mut relay_controller = AbrController::new_for_path(cfg, TransportPathKind::Relay, 1_200);
    assert_eq!(relay_controller.current_bitrate_kbps(), 500);
    relay_controller.reconfigure_from_profile(&ultra);
    let (floor, cap) = AbrConfig::from_profile(&ultra)
        .effective_path_bitrate_bounds(TransportPathKind::Relay, 1_200);
    assert!((floor..=cap).contains(&relay_controller.current_bitrate_kbps()));
    assert_eq!(relay_controller.current_bitrate_kbps(), 500);

    // 默认 `new()` 未绑定路径时按安全下限/档位上限钳位且不 boost，500 kbps 绝不跳升至 8~10 Mbps。
    let mut default_cfg = AbrConfig::from_profile(&StreamProfile::balanced());
    default_cfg.initial_bitrate_kbps = 500;
    let mut conservative = AbrController::new(default_cfg);
    assert_eq!(conservative.current_bitrate_kbps(), 500);
    conservative.reconfigure_from_profile(&ultra);
    let (connecting_floor, _) = AbrConfig::from_profile(&ultra)
        .effective_path_bitrate_bounds(TransportPathKind::Connecting, 0);
    assert!(conservative.current_bitrate_kbps() >= connecting_floor);
    assert!(conservative.current_bitrate_kbps() <= 500);

    // 还原 `build_negotiated_abr_controller`：65 Mbps 协商初始值在首拍前收紧到均衡档应精确落在 45 Mbps。
    let mut negotiated_cfg = AbrConfig::from_profile(&StreamProfile::high_refresh_game());
    negotiated_cfg.initial_bitrate_kbps = 65_000;
    let mut negotiated = AbrController::new(negotiated_cfg);
    negotiated.reconfigure_from_profile(&StreamProfile::balanced());
    assert_eq!(negotiated.current_bitrate_kbps(), 45_000);
}

/// 手工构造倒置区间（`min_bitrate_kbps > max_bitrate_kbps`）的 ABR 配置时，
/// 所有路径边界与热重配/升级直连分支均须安全归一化，绝不能因 `clamp(min, max)` 产生 panic。
#[test]
fn inverted_manual_abr_bounds_are_normalized_without_panic() {
    let cfg = AbrConfig {
        min_bitrate_kbps: 8_000,
        max_bitrate_kbps: 2_000,
        initial_bitrate_kbps: 10_000,
        ..AbrConfig::default()
    };
    for path in [
        TransportPathKind::Connecting,
        TransportPathKind::DirectLan,
        TransportPathKind::DirectWan,
        TransportPathKind::Relay,
    ] {
        let (floor, cap) = cfg.effective_path_bitrate_bounds(path, 300);
        assert!(floor <= cap);
        assert!(cap <= cfg.max_bitrate_kbps);
    }

    let mut abr = AbrController::new(cfg);
    let t0 = Instant::now();
    let _ = abr.observe(&sample(TransportPathKind::Connecting, 30, 0.0, 0, t0));
    let _ = abr.observe(&sample(
        TransportPathKind::DirectLan,
        2,
        0.0,
        0,
        t0 + Duration::from_millis(300),
    ));
    abr.reconfigure_from_profile(&StreamProfile::balanced());
    assert!(abr.current_bitrate_kbps() > 0);
}

/// 验证 `reconfigure_for_path` 在 LAN -> 600ms Relay 热切高画质时重置旧路径基线并统一收敛到 Relay 边界。
#[test]
fn reconfigure_for_path_resets_lan_state_and_converges_to_relay_600ms_bounds() {
    let balanced = StreamProfile::balanced();
    let mut abr = AbrController::new_for_path(
        AbrConfig::from_profile(&balanced),
        TransportPathKind::DirectLan,
        5,
    );
    let t0 = Instant::now();
    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 5, 0.0, 0, t0));
    let _ = abr.observe(&sample(
        TransportPathKind::DirectLan,
        45,
        0.0,
        0,
        t0 + Duration::from_millis(300),
    ));
    assert!(
        abr.smoothed_jitter_ms() > 0.0,
        "LAN 不同 RTT 样本应产生非零抖动基线供后续验证重置"
    );

    let game = StreamProfile::high_refresh_game();
    abr.reconfigure_for_path(&game, TransportPathKind::Relay, 600);
    let (floor, cap) =
        AbrConfig::from_profile(&game).effective_path_bitrate_bounds(TransportPathKind::Relay, 600);
    assert_eq!((floor, cap), (350, 1_000));
    assert_eq!(abr.current_bitrate_kbps(), cap);
    assert!(abr.current_bitrate_kbps() >= floor && abr.current_bitrate_kbps() <= cap);
    let (min_fps, max_fps) =
        AbrConfig::from_profile(&game).effective_path_fps_bounds(TransportPathKind::Relay, 600);
    assert_eq!((min_fps, max_fps), (15, 20));
    assert_eq!(abr.current_fps(), max_fps);
    assert_eq!(abr.window_min_rtt_ms(), None);
    assert_eq!(abr.baseline_rtt_ms(), None);
    assert_eq!(abr.smoothed_jitter_ms(), 0.0);

    // 热切换清空旧采样时间，随后仅 10ms 的新路径观察也不得被旧 250ms 节流窗口丢弃。
    let next = abr.observe(&sample(
        TransportPathKind::Relay,
        600,
        0.0,
        0,
        t0 + Duration::from_millis(310),
    ));
    assert_ne!(next.reason, AbrAdjustmentReason::Throttled);
    assert!(next.recommended_fps <= 20);
}

/// 验证 WebRTC Direct 真实媒体路径下 `reconfigure_for_path` 保持 Direct 档位边界而不被旧 Relay 路径压回。
#[test]
fn reconfigure_for_path_on_direct_media_path_keeps_direct_bounds() {
    let balanced = StreamProfile::balanced();
    let mut abr = AbrController::new_for_path(
        AbrConfig::from_profile(&balanced),
        TransportPathKind::Relay,
        1_200,
    );
    assert_eq!(abr.current_bitrate_kbps(), 500);

    let game = StreamProfile::high_refresh_game();
    abr.reconfigure_for_path(&game, TransportPathKind::DirectLan, 2);
    let (floor, cap) = AbrConfig::from_profile(&game)
        .effective_path_bitrate_bounds(TransportPathKind::DirectLan, 2);
    assert_eq!((floor, cap), (8_000, 120_000));
    assert_eq!(abr.current_bitrate_kbps(), 64_000);
    assert!(abr.current_bitrate_kbps() >= floor && abr.current_bitrate_kbps() <= cap);
    assert_eq!(abr.current_fps(), 144);
}

/// Relay 静帧 IdleHold 期间 RTT 从 100ms 恶化到 1200ms 时，FPS 必须立即从 30 降至路径上限 15。
#[test]
fn idle_hold_relay_rtt_increase_clamps_fps_to_path_ceiling() {
    let profile = StreamProfile::balanced();
    let mut abr = AbrController::new_for_path(
        AbrConfig::from_profile(&profile),
        TransportPathKind::Relay,
        100,
    );
    let t0 = Instant::now();
    let initial = abr.observe_with_activity(
        &sample(TransportPathKind::Relay, 100, 0.0, 0, t0),
        AbrLinkActivity::idle_or_keepalive(100.0, 0, 1),
    );
    assert_eq!(initial.reason, AbrAdjustmentReason::IdleHold);
    assert_eq!(initial.recommended_fps, 30);
    assert!(abr.is_in_idle_hold());

    let degraded = abr.observe_with_activity(
        &sample(
            TransportPathKind::Relay,
            1_200,
            0.0,
            0,
            t0 + Duration::from_millis(300),
        ),
        AbrLinkActivity::idle_or_keepalive(1_200.0, 0, 1),
    );
    assert_eq!(degraded.reason, AbrAdjustmentReason::IdleHold);
    assert!(
        degraded.recommended_fps <= 15,
        "IdleHold 也必须执行最新路径 FPS 硬上限，实际={}",
        degraded.recommended_fps
    );
    assert!(abr.is_in_idle_hold());
}

/// Relay/Connecting 紧急保活下限常量镜像（350 kbps），避免测试对私有常量直接依赖。
fn nndesk_transport_emergency_floor() -> u32 {
    350
}

#[path = "abr/recovery.rs"]
mod recovery;
