//! Regression cases for LAN jitter, congestion recovery and quality profile switches.
//!
//! @author kongweiguang

use super::*;

/// Regression test: when a LAN direct link (1ms baseline) has occasional Wi-Fi 25~45ms RTT spikes
/// or a single tick of light jitter,
/// the bitrate is never lowered wrongly, making the picture flicker between blurry and sharp.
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

    // First stabilize the bitrate on a clean 1ms LAN.
    for _ in 0..5 {
        let _ = abr.observe(&sample(TransportPathKind::DirectLan, 1, 0.0, 0, now));
        now += Duration::from_millis(300);
    }
    let baseline_bitrate = abr.current_bitrate_kbps();

    // Inject periodic 42ms single-tick Wi-Fi beacon spikes and occasional single-frame loss; the
    // LAN bitrate must stay rock steady and not drop.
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

/// Regression test: when congestion triggers repeatedly by hitting the wall near the same bandwidth
/// cap, the cooldown hold period lengthens with exponential backoff to remove sawtooth oscillation.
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

    // First hit the wall at 20 Mbps (10% loss): then count the Steady ticks between the first
    // healthy recovery and the first AdditiveRecovery.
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

    // Hit the wall again at a similar bitrate within 15 seconds: after exponential backoff the
    // Steady hold period must be clearly longer than the first.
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

/// Regression test: the 1.5-second sliding window loss aggregator filters out the 1/5=20% false
/// spikes of small samples, while passing real bursts of loss in large samples straight through.
#[test]
fn sliding_window_loss_filters_micro_spikes_and_preserves_real_bursts() {
    // A static desktop window sends only 5 packets and loses 1 (the old 50ms algorithm would report
    // 20% severe loss straight away): the sliding aggregation should suppress it well below 3%.
    let micro_spike = aggregate_sliding_loss_pct(5, 1, 5, 1, 0.0);
    assert!(
        micro_spike < 3.0,
        "5 包丢 1 包小样本伪尖刺不应触发严重拥塞，实际={micro_spike}%"
    );

    // A real loss burst (40 sent, 6 lost in a single period = 15%): it must bypass the long-window
    // inertia and report 15% immediately.
    let real_burst = aggregate_sliding_loss_pct(400, 6, 40, 6, 0.0);
    assert!(
        (real_burst - 15.0).abs() < 0.05,
        "真实大样本突发丢包必须即时直通，实际={real_burst}%"
    );
}

/// Regression test: reproduces the real `host_pumps` startup path; when the connection is
/// `Connecting` at setup and `abr_cfg.initial_bitrate_kbps` is pressed
/// down to 2500 kbps, once Iroh finishes hole punching/discovery and switches to `DirectLan`, ABR
/// must jump immediately to the profile midpoint (23.5 Mbps),
/// never being locked by the low initial bitrate into a blurry slow climb at 2.5 Mbps.
#[test]
fn connecting_low_initial_bitrate_still_jumps_to_profile_midpoint_on_lan_upgrade() {
    let balanced = StreamProfile::balanced();
    let mut cfg = AbrConfig::from_profile(&balanced);
    // Reproduces exactly the real case where `host_pumps.rs` writes a 2500 kbps initial bitrate at
    // the Connecting moment.
    cfg.initial_bitrate_kbps =
        initial_bitrate_for_path(&balanced, TransportPathKind::Connecting, 0);
    assert_eq!(cfg.initial_bitrate_kbps, 2_500);

    let mut abr = AbrController::new(cfg);
    let t0 = Instant::now();
    let first = abr.observe(&sample(TransportPathKind::Connecting, 25, 0.0, 0, t0));
    assert_eq!(first.recommended_bitrate_kbps, 2_500);

    // Upgrade to DirectLan after 250ms: the first tick must jump to the balanced midpoint of 23_500
    // kbps & 60fps!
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

/// Regression test: when the user manually raises quality/frame rate in the control center on a
/// healthy LAN (e.g. from 8M/60fps to 120M/144fps),
/// `reconfigure_from_profile` must respond with a speedup immediately instead of making the user
/// wait several seconds for a slow climb.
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

    // The user manually switches to the high refresh gaming profile (144fps / 8..120 Mbps): on a
    // healthy link it jumps immediately to the new profile's clear bitrate and 144fps.
    let high = StreamProfile::high_refresh_game();
    abr.reconfigure_from_profile(&high);
    assert!(
        abr.current_bitrate_kbps() >= 60_000,
        "手动上调档位应立即提速，实际={}",
        abr.current_bitrate_kbps()
    );
    assert_eq!(abr.current_fps(), 144);
}

/// Regression test: when startup binds a slow Relay (1200ms) and a 500 kbps first frame bitrate, if
/// the first tick switches to a direct
/// LAN (2ms), it must recognize the path change, reset the old RTT/jitter baselines and apply the
/// direct jump boost immediately.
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

    // The first tick on the same startup path does not count as a path switch, keeping the startup
    // RTT baseline without artificial jitter;
    // upgrading from Connecting to DirectLan on the first tick should likewise reset and jump.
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

/// Regression test: after every quality profile is pressed down to 500 kbps on a slow
/// Relay/Connecting (1000ms),
/// once a real direct link opens (DirectLan / DirectWan), the first tick recovers to at least the
/// profile floor and clearly above the relay bitrate.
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
