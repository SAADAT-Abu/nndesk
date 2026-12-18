//! 局域网抖动、拥塞恢复与画质档位切换的回归用例。
//!
//! @author kongweiguang

use super::*;

/// 回归测试：局域网直连（1ms 基线）偶发 Wi-Fi 25~45ms RTT 毛刺或单拍轻度抖动时，
/// 绝不误降码率造成画面忽糊忽清。
#[test]
fn lan_transient_wifi_jitter_never_cuts_bitrate() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 50_000,
        initial_bitrate_kbps: 25_000,
        min_fps: 30,
        max_fps: 60,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    // 先在干净 1ms 局域网稳住码率。
    for _ in 0..5 {
        let _ = abr.observe(&sample(TransportPathKind::DirectLan, 1, 0.0, 0, now));
        now += Duration::from_millis(300);
    }
    let baseline_bitrate = abr.current_bitrate_kbps();

    // 注入周期性 Wi-Fi 信标 42ms 单拍毛刺与偶尔单帧丢包，局域网码率必须稳如磐石不跌落。
    for round in 0..12 {
        let rtt = if round % 3 == 0 { 42 } else { 2 };
        let d = abr.observe(&sample(TransportPathKind::DirectLan, rtt, 0.0, 0, now));
        assert!(
            d.recommended_bitrate_kbps >= baseline_bitrate,
            "局域网偶发 42ms Wi-Fi 毛刺不应拉降码率：baseline={baseline_bitrate}, got={}",
            d.recommended_bitrate_kbps
        );
        now += Duration::from_millis(300);
    }
}

/// 回归测试：在同一带宽上限附近反复撞墙触发拥塞时，冷却保持期按指数退避拉长以消除锯齿震荡。
#[test]
fn repeated_congestion_near_ceiling_applies_exponential_backoff() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 50_000,
        initial_bitrate_kbps: 20_000,
        recovery_hold_ticks: 2,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 20, 0.0, 0, now));
    now += Duration::from_millis(300);

    // 第一次在 20 Mbps 撞墙（10% 丢包）：之后统计从首次健康恢复到首次 AdditiveRecovery 间隔的 Steady 拍数。
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 150, 10.0, 0, now));
    let mut first_steady_ticks = 0u32;
    for _ in 0..15 {
        now += Duration::from_millis(300);
        let d = abr.observe(&sample(TransportPathKind::DirectWan, 20, 0.0, 0, now));
        if d.congestion_level == CongestionLevel::Healthy {
            if d.reason == AbrAdjustmentReason::Steady {
                first_steady_ticks += 1;
            } else if d.reason == AbrAdjustmentReason::AdditiveRecovery {
                break;
            }
        }
    }

    // 15 秒内再次在相近码率撞墙：指数退避后 Steady 保持期必须明显长于首次。
    now += Duration::from_millis(300);
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 150, 10.0, 0, now));
    let mut second_steady_ticks = 0u32;
    for _ in 0..20 {
        now += Duration::from_millis(300);
        let d = abr.observe(&sample(TransportPathKind::DirectWan, 20, 0.0, 0, now));
        if d.congestion_level == CongestionLevel::Healthy {
            if d.reason == AbrAdjustmentReason::Steady {
                second_steady_ticks += 1;
            } else if d.reason == AbrAdjustmentReason::AdditiveRecovery {
                break;
            }
        }
    }
    assert!(
        second_steady_ticks > first_steady_ticks,
        "反复撞墙应指数拉长稳态保持期防锯齿：first={first_steady_ticks}, second={second_steady_ticks}"
    );
}

/// 回归测试：1.5 秒滑动窗口丢包聚合器可滤除小样本 1/5=20% 伪尖刺，同时对大样本真实突发丢包即时直通。
#[test]
fn sliding_window_loss_filters_micro_spikes_and_preserves_real_bursts() {
    // 静态桌面窗口仅发 5 包丢 1 包（旧 50ms 算法会直接报 20% 严重丢包）：滑动聚合应显著抑制至 < 3%。
    let micro_spike = aggregate_sliding_loss_pct(5, 1, 5, 1, 0.0);
    assert!(
        micro_spike < 3.0,
        "5 包丢 1 包小样本伪尖刺不应触发严重拥塞，实际={micro_spike}%"
    );

    // 真实突发丢包（单周期发 40 包丢 6 包 = 15%）：必须绕过长窗惯性立即报出 15%。
    let real_burst = aggregate_sliding_loss_pct(400, 6, 40, 6, 0.0);
    assert!(
        (real_burst - 15.0).abs() < 0.05,
        "真实大样本突发丢包必须即时直通，实际={real_burst}%"
    );
}

/// 回归测试：还原真实 `host_pumps` 启动路径——当建链瞬间位于 `Connecting` 且将 `abr_cfg.initial_bitrate_kbps`
/// 压低至 2500 kbps 时，一旦 Iroh 完成打洞/发现切至 `DirectLan`，ABR 必须按档位中点（23.5 Mbps）立即跃迁，
/// 绝不能被低初始码率锁死在 2.5 Mbps 慢爬糊屏。
#[test]
fn connecting_low_initial_bitrate_still_jumps_to_profile_midpoint_on_lan_upgrade() {
    let balanced = StreamProfile::balanced();
    let mut cfg = AbrConfig::from_profile(&balanced);
    // 精确复现 `host_pumps.rs` 在 Connecting 瞬间写入 2500 kbps 初始码率的真实场景。
    cfg.initial_bitrate_kbps =
        initial_bitrate_for_path(&balanced, TransportPathKind::Connecting, 0);
    assert_eq!(cfg.initial_bitrate_kbps, 2_500);

    let mut abr = AbrController::new(cfg);
    let t0 = Instant::now();
    let first = abr.observe(&sample(TransportPathKind::Connecting, 25, 0.0, 0, t0));
    assert_eq!(first.recommended_bitrate_kbps, 2_500);

    // 250ms 后升级为 DirectLan：首拍必须跃迁至 balanced 中点 23_500 kbps & 60fps！
    let upgraded = abr.observe(&sample(
        TransportPathKind::DirectLan,
        2,
        0.0,
        0,
        t0 + Duration::from_millis(300),
    ));
    assert_eq!(upgraded.reason, AbrAdjustmentReason::PathChanged);
    assert_eq!(upgraded.recommended_bitrate_kbps, 23_500);
    assert_eq!(upgraded.recommended_fps, 60);
}

/// 回归测试：在局域网健康态下用户手动在控制中心上调画质/帧率（如从 8M/60fps 切到 120M/144fps），
/// `reconfigure_from_profile` 必须立刻响应提速而不让用户傻等数秒慢爬。
#[test]
fn manual_profile_upgrade_on_healthy_lan_boosts_immediately() {
    let mut low = StreamProfile::balanced();
    low.max_bitrate_kbps = 8_000;
    low.min_bitrate_kbps = 1_500;
    low.target_fps = 60;

    let mut abr = AbrController::from_profile(&low);
    let t0 = Instant::now();
    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 2, 0.0, 0, t0));
    assert!(abr.current_bitrate_kbps() <= 8_000);
    assert_eq!(abr.current_fps(), 60);

    // 用户手动切至高刷游戏档位（144fps / 8..120 Mbps）：健康态下立即跃迁至新档位清晰码率与 144fps。
    let high = StreamProfile::high_refresh_game();
    abr.reconfigure_from_profile(&high);
    assert!(
        abr.current_bitrate_kbps() >= 60_000,
        "手动上调档位应立即提速，实际={}",
        abr.current_bitrate_kbps()
    );
    assert_eq!(abr.current_fps(), 144);
}

/// 回归测试：启动时绑定慢速 Relay（1200ms）与 500 kbps 首帧码率，若首拍即切到直连
/// 局域网（2ms），必须识别路径变化、重置旧 RTT/抖动基线并立即应用直连跃迁 boost。
#[test]
fn first_direct_sample_after_slow_relay_startup_resets_stale_rtt_and_boosts_immediately() {
    let balanced = StreamProfile::balanced();
    let mut cfg = AbrConfig::from_profile(&balanced);
    cfg.initial_bitrate_kbps = 500;
    let mut abr = AbrController::new_for_path(cfg, TransportPathKind::Relay, 1_200);
    assert_eq!(abr.current_bitrate_kbps(), 500);

    let t0 = Instant::now();
    let upgraded = abr.observe(&sample(TransportPathKind::DirectLan, 2, 0.0, 0, t0));
    assert_eq!(upgraded.reason, AbrAdjustmentReason::PathChanged);
    assert_eq!(upgraded.congestion_level, CongestionLevel::Healthy);
    assert_eq!(
        abr.smoothed_jitter_ms(),
        0.0,
        "首拍不得继承旧中继 1200ms 的人工抖动"
    );
    assert!(
        upgraded.recommended_bitrate_kbps >= balanced.min_bitrate_kbps,
        "首拍直连必须立即跃迁到档位下限以上: {}",
        upgraded.recommended_bitrate_kbps
    );
    assert!(
        upgraded.recommended_bitrate_kbps >= 23_500,
        "应直接应用均衡档中点跃迁: {}",
        upgraded.recommended_bitrate_kbps
    );

    // 同一启动路径的首拍不视为路径切换，保留启动 RTT 基线而不人为抖动；
    // 从 Connecting 首拍升级到 DirectLan 同样应重置并跃迁。
    let mut same_cfg = AbrConfig::from_profile(&balanced);
    same_cfg.initial_bitrate_kbps = 500;
    let mut relay_same =
        AbrController::new_for_path(same_cfg.clone(), TransportPathKind::Relay, 1_200);
    let same = relay_same.observe(&sample(TransportPathKind::Relay, 1_200, 0.0, 0, t0));
    assert_eq!(same.congestion_level, CongestionLevel::Healthy);
    assert_eq!(relay_same.smoothed_jitter_ms(), 0.0);

    let mut from_connecting =
        AbrController::new_for_path(same_cfg, TransportPathKind::Connecting, 0);
    let connecting_upgrade =
        from_connecting.observe(&sample(TransportPathKind::DirectLan, 2, 0.0, 0, t0));
    assert_eq!(connecting_upgrade.reason, AbrAdjustmentReason::PathChanged);
    assert!(connecting_upgrade.recommended_bitrate_kbps >= 23_500);
}

/// 回归测试：所有画质档位在慢速 Relay/Connecting（1000ms）被压至 500 kbps 后，
/// 一旦真实直连打通（DirectLan / DirectWan），首拍即恢复至不低于档位下限并明显高于中继码率。
#[test]
fn relay_or_connecting_high_floor_profiles_recover_immediately_on_direct_upgrade() {
    let profiles = [
        StreamProfile::balanced(),
        StreamProfile::office_true_color(),
        StreamProfile::high_refresh_game(),
        StreamProfile::ultra_hdr(),
    ];
    for profile in profiles {
        for relay_path in [TransportPathKind::Relay, TransportPathKind::Connecting] {
            for direct_path in [TransportPathKind::DirectLan, TransportPathKind::DirectWan] {
                let initial = initial_bitrate_for_path(&profile, relay_path, 1_000);
                let mut cfg = AbrConfig::from_profile(&profile);
                cfg.initial_bitrate_kbps = initial;
                let mut abr = AbrController::new(cfg);
                let t0 = Instant::now();
                let relay_decision = abr.observe(&sample(relay_path, 1_000, 0.0, 0, t0));
                assert!(
                    relay_decision.recommended_bitrate_kbps <= 500,
                    "慢速中继码率应压至 <=500 kbps，实际={}",
                    relay_decision.recommended_bitrate_kbps
                );

                let t1 = t0 + Duration::from_millis(300);
                let upgraded = abr.observe(&sample(direct_path, 2, 0.0, 0, t1));
                assert_eq!(upgraded.reason, AbrAdjustmentReason::PathChanged);
                assert!(
                    upgraded.recommended_bitrate_kbps >= profile.min_bitrate_kbps,
                    "{relay_path:?}->{direct_path:?} 首拍应恢复至档位下限以上: {} < {}",
                    upgraded.recommended_bitrate_kbps,
                    profile.min_bitrate_kbps
                );
                assert!(
                    upgraded.recommended_bitrate_kbps > relay_decision.recommended_bitrate_kbps,
                    "直连首拍码率必须高于中继保活码率"
                );
                assert!(upgraded.recommended_fps >= 30);
            }
        }
    }
}
