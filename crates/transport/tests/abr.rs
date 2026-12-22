//! Unit tests of the AIMD / GCC-Lite adaptive bitrate controller (`AbrController`): verifies
//! congestion backoff, smooth recovery and path switch constraints.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::{StreamProfile, TransportPathKind};
use nndesk_transport::{
    AbrAdjustmentReason, AbrConfig, AbrController, AbrLinkActivity, AbrSample, CongestionLevel,
    aggregate_sliding_loss_pct, compute_window_loss_pct, initial_bitrate_for_path,
};

/// Injects only the paths and feedback that affect bitrate, so ABR tests do not depend on
/// diagnostic text.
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

/// Verifies that on a healthy LAN direct link the bitrate grows additively and steadily to the cap,
/// with each step bounded by the smoothing gate and no sharp jitter.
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

/// Verifies that high loss and high queueing delay trigger a multiplicative slowdown, stepwise
/// frame rate reduction and an IDR request suggestion, with a stepwise smooth climb after recovery.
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

    // First establish a low-latency baseline (10ms).
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 10, 0.0, 0, now));
    now += Duration::from_millis(300);
    let before_congestion = abr.current_bitrate_kbps();

    // Inject sustained 8% loss and a queueing delay spike (180ms).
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

    // After the link is healthy again, frame rate and bitrate should both recover steadily, but
    // never jump back to full in one step.
    let low_bitrate = abr.current_bitrate_kbps();
    for _ in 0..16 {
        let _ = abr.observe(&sample(TransportPathKind::DirectWan, 12, 0.0, 0, now));
        now += Duration::from_millis(300);
    }
    assert!(abr.current_bitrate_kbps() > low_bitrate);
    assert!(abr.current_fps() > dropped_fps);
}

/// Verifies that falling from `DirectLan` back to `Relay` strictly limits the bitrate and frame
/// rate caps, climbing back smoothly once hole punching restores the direct link.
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

    // Drop to the encrypted Relay path.
    let switch_decision = abr.observe(&sample(TransportPathKind::Relay, 45, 0.2, 0, now));
    assert_eq!(switch_decision.reason, AbrAdjustmentReason::PathChanged);
    assert!(switch_decision.recommended_bitrate_kbps <= 10_000);
    assert!(switch_decision.recommended_fps <= 60);

    // Keep running on Relay; the bitrate never exceeds the Relay cap.
    for _ in 0..8 {
        now += Duration::from_millis(300);
        let d = abr.observe(&sample(TransportPathKind::Relay, 42, 0.0, 0, now));
        assert!(d.recommended_bitrate_kbps <= 10_000);
        assert!(d.recommended_fps <= 60);
    }

    // Punch back up to DirectLan; the bitrate is released and rises steadily.
    now += Duration::from_millis(300);
    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 4, 0.0, 0, now));
    let after_upgrade = abr.current_bitrate_kbps();
    for _ in 0..10 {
        now += Duration::from_millis(300);
        let _ = abr.observe(&sample(TransportPathKind::DirectLan, 4, 0.0, 0, now));
    }
    assert!(abr.current_bitrate_kbps() > after_upgrade);
}

/// Verifies video queue drop backpressure, the throttle gate and the `StreamProfile` hot
/// reconfiguration clamp boundaries.
#[test]
fn queue_backpressure_throttling_and_profile_reconfigure() {
    let mut abr = AbrController::from_profile(&StreamProfile::high_refresh_game());
    let t0 = Instant::now();

    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 5, 0.0, 0, t0));
    // High-frequency samples less than 250ms apart should be throttled to avoid pointless
    // oscillation.
    let throttled = abr.observe(&sample(
        TransportPathKind::DirectLan,
        5,
        0.0,
        0,
        t0 + Duration::from_millis(50),
    ));
    assert_eq!(throttled.reason, AbrAdjustmentReason::Throttled);

    // Dropping >= 3 frames from the queue at once triggers a severe QueueBackpressure slowdown.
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

    // Hot switch to the balanced quality profile; the bounds take effect immediately.
    let balanced = StreamProfile::balanced();
    abr.reconfigure_from_profile(&balanced);
    assert!(abr.current_bitrate_kbps() >= balanced.min_bitrate_kbps);
    assert!(abr.current_bitrate_kbps() <= balanced.max_bitrate_kbps);
    assert!(abr.current_fps() <= balanced.target_fps);
}

/// Verifies that a loss surge (0% -> 12%) and an instant RTT spike (5ms -> 180ms) are judged Severe
/// on the first tick and the bitrate is cut immediately to stop the bleeding.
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

    // Establish a stable low-latency baseline (5ms, 0% loss).
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 5, 0.0, 0, now));
    now += Duration::from_millis(300);
    let healthy_bitrate = abr.current_bitrate_kbps();

    // Sudden 12% loss + 180ms RTT spike: the first tick must go straight to Severe and cut hard (it
    // must not be delayed by the slow EMA).
    let first_spike = abr.observe(&sample(TransportPathKind::DirectWan, 180, 12.0, 0, now));
    assert_eq!(first_spike.congestion_level, CongestionLevel::Severe);
    assert!(first_spike.should_request_idr);
    assert!(
        first_spike.recommended_bitrate_kbps <= (healthy_bitrate as f32 * 0.60) as u32,
        "12% 极端丢包首拍应快速止血，healthy={healthy_bitrate}, first_spike={}",
        first_spike.recommended_bitrate_kbps
    );

    // Under sustained 15% loss it should converge quickly to near the minimum protection bitrate
    // rather than getting stuck at a too-high level.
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

/// Verifies that when dropping sharply from `DirectLan(120fps)` to `Relay` with 10% loss at the
/// same time, frame rate and bitrate are both clamped strictly within the Relay caps.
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

    // Path switches to Relay carrying 10% loss: it must trigger the congestion slowdown and keep
    // the frame rate within the Relay <= 60fps cap at the same time.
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

/// Verifies that the cooldown hold period after severe congestion and the high jitter gate
/// effectively suppress sawtooth oscillation, climbing back smoothly once the link is stable.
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

    // Establish a stable baseline.
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 15, 0.0, 0, now));
    now += Duration::from_millis(300);

    // Go through one sudden loss slowdown.
    let dropped = abr.observe(&sample(TransportPathKind::DirectWan, 160, 9.0, 0, now));
    assert_eq!(dropped.congestion_level, CongestionLevel::Severe);
    let post_drop_bitrate = dropped.recommended_bitrate_kbps;

    // Then switch straight back to clean low RTT; within the cooldown hold period
    // (recovery_hold_ticks) the bitrate should hold first and not rebound immediately.
    // Since the asymmetric EMA recovers slowly, feed clean samples first so smoothed_loss and
    // smoothed_rtt return to the healthy zone, then verify the cooldown and steady recovery.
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

    // Inject high jitter (alternating 15ms <-> 55ms, not severe congestion but sharp jitter); the
    // bitrate should stay restrained and not surge blindly.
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

    // Once the jitter fully settles, the bitrate should recover and rise smoothly.
    let after_jitter = abr.current_bitrate_kbps();
    for _ in 0..12 {
        now += Duration::from_millis(300);
        let _ = abr.observe(&sample(TransportPathKind::DirectWan, 15, 0.0, 0, now));
    }
    assert!(abr.current_bitrate_kbps() > after_jitter);
}

/// Verifies the statistics window loss rate function: small samples do not create 100% false
/// spikes, silent periods decay smoothly to zero, and large samples restore the loss rate
/// precisely.
#[test]
fn stats_window_loss_handles_small_samples_and_idle_decay() {
    // When only 1 heartbeat packet is lost, 0% should not jump straight to 100%; it should be
    // smoothed down to 40%.
    let small_spike = compute_window_loss_pct(1, 1, 0.0);
    assert!((small_spike - 40.0).abs() < 0.01);

    // A normal large streaming sample (100 sent, 12 lost) should report exactly 12.0%.
    let exact = compute_window_loss_pct(100, 12, 0.0);
    assert!((exact - 12.0).abs() < 0.01);

    // It decays step by step to exactly zero during silent periods with no packets.
    let mut loss = exact;
    for _ in 0..30 {
        loss = compute_window_loss_pct(0, 0, loss);
    }
    assert_eq!(loss, 0.0);
}

/// Verifies that the default Relay bitrate cap converges to 4 Mbps, that a steady high absolute RTT
/// (260ms) actively slows down to <= 2 Mbps & <= 30 fps,
/// and that `initial_bitrate_for_path` converges to a low initial bitrate on Relay/Connecting paths
/// to avoid first frame congestion.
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

    // Steady 260ms high RTT Relay (zero loss and queue_delay == 0): the bitrate must never be
    // raised blindly and must converge to <= 2000 kbps & <= 30 fps.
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

    // 180ms moderately high RTT Relay: under the default 4 Mbps cap it prefers locking <= 30 fps to
    // protect per-frame clarity, with bitrate <= 3000 kbps.
    let mut abr_mid = AbrController::new(AbrConfig::default());
    let mid_decision = abr_mid.observe(&sample(TransportPathKind::Relay, 180, 0.0, 0, now));
    assert!(mid_decision.recommended_bitrate_kbps <= 3_000);
    assert!(mid_decision.recommended_fps <= 30);

    // 56ms low-latency domestic relay (default 4 Mbps cap): actively locks 30 fps to double the
    // per-frame quality budget, avoiding the blur of diluting it at 60fps.
    let mut abr_cn_relay = AbrController::new(AbrConfig::default());
    let cn_decision = abr_cn_relay.observe(&sample(TransportPathKind::Relay, 56, 0.0, 0, now));
    assert_eq!(cn_decision.recommended_fps, 30);

    // Verifies `initial_bitrate_for_path` for Relay / Connecting / DirectLan and profile bound
    // clamping.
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

/// Verifies that when a slow overseas Relay shows extreme high latency (e.g. 4165ms), ABR can break
/// through the usual 2000kbps floor down to <= 500kbps & 15fps to drain buffers,
/// recovering high bitrate and smooth frame rate immediately after hole punching upgrades to
/// DirectWan.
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

    // After upgrading to a public P2P direct link (28ms RTT), the bitrate should recover quickly
    // above the normal range and the frame rate climb back.
    for _ in 0..16 {
        let _ = abr.observe(&sample(TransportPathKind::DirectWan, 28, 0.0, 0, now));
        now += Duration::from_millis(300);
    }
    assert!(abr.current_bitrate_kbps() >= balanced.min_bitrate_kbps);
    assert!(abr.current_fps() >= 30);
}

/// Regression test: upgrading from `Connecting` (2.5 Mbps) or `Relay` to `DirectLan` must jump
/// immediately to the clear LAN initial bitrate and >= 60fps,
/// fully removing the long blurry slow climb from 2.5 Mbps right after a LAN connects or hole
/// punching completes.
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

    // Early in connection setup it is on Connecting, with the bitrate held to <= 2500 kbps and
    // frame rate 30fps.
    for _ in 0..3 {
        let d = abr.observe(&sample(TransportPathKind::Connecting, 35, 0.0, 0, now));
        assert!(d.recommended_bitrate_kbps <= 2_500);
        assert_eq!(d.recommended_fps, 30);
        now += Duration::from_millis(300);
    }

    // The path upgrades immediately to DirectLan (2ms RTT, 0% loss): the first tick jumps to the
    // profile midpoint (26 Mbps) and 60fps instead of climbing slowly from 2.5 Mbps.
    let upgraded = abr.observe(&sample(TransportPathKind::DirectLan, 2, 0.0, 0, now));
    assert_eq!(upgraded.reason, AbrAdjustmentReason::PathChanged);
    assert_eq!(upgraded.recommended_bitrate_kbps, 26_000);
    assert_eq!(upgraded.recommended_fps, 60);
}

/// Verifies that every quality profile has unified boundaries at each Relay / Connecting RTT
/// threshold with `floor <= cap`:
/// high bitrate profiles (gaming/4K) must never have the relay cap raised in reverse by
/// `min_bitrate_kbps`,
/// and the initial bitrate, controller construction and hot reconfiguration all fall strictly
/// within valid bounds.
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
        // DirectLan / DirectWan keep the min_bitrate_kbps floor and the existing cap policy.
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

/// When an Ultra/4K profile hot reconfiguration arrives before the first sample, a controller
/// already bound to a startup path must clamp by the path bounds,
/// while a default controller with no bound path only clamps by the safe floor and cap without the
/// expansion boost; neither may jump 500 kbps
/// to 8~10 Mbps, and a 65 Mbps negotiated profile on an unbound path tightened to the balanced
/// profile should land on the 45 Mbps cap.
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

    // The default `new()` with no bound path clamps by the safe floor/profile cap without boosting;
    // 500 kbps never jumps to 8~10 Mbps.
    let mut default_cfg = AbrConfig::from_profile(&StreamProfile::balanced());
    default_cfg.initial_bitrate_kbps = 500;
    let mut conservative = AbrController::new(default_cfg);
    assert_eq!(conservative.current_bitrate_kbps(), 500);
    conservative.reconfigure_from_profile(&ultra);
    let (connecting_floor, _) = AbrConfig::from_profile(&ultra)
        .effective_path_bitrate_bounds(TransportPathKind::Connecting, 0);
    assert!(conservative.current_bitrate_kbps() >= connecting_floor);
    assert!(conservative.current_bitrate_kbps() <= 500);

    // Reproduces `build_negotiated_abr_controller`: a 65 Mbps negotiated initial value tightened to
    // the balanced profile before the first tick should land exactly on 45 Mbps.
    let mut negotiated_cfg = AbrConfig::from_profile(&StreamProfile::high_refresh_game());
    negotiated_cfg.initial_bitrate_kbps = 65_000;
    let mut negotiated = AbrController::new(negotiated_cfg);
    negotiated.reconfigure_from_profile(&StreamProfile::balanced());
    assert_eq!(negotiated.current_bitrate_kbps(), 45_000);
}

/// When an ABR config with an inverted range (`min_bitrate_kbps > max_bitrate_kbps`) is constructed
/// by hand,
/// every path bound and the hot reconfiguration/direct upgrade branches must normalize it safely,
/// never panicking from `clamp(min, max)`.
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

/// Verifies that `reconfigure_for_path` resets the old path baseline on a LAN -> 600ms Relay hot
/// switch to high quality and converges uniformly to the Relay bounds.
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

    // The hot switch clears the old sample time, so a new path observation only 10ms later must not
    // be dropped by the old 250ms throttle window.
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

/// Verifies that on a real WebRTC Direct media path `reconfigure_for_path` keeps the Direct profile
/// bounds and is not pressed back by the old Relay path.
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

/// When RTT worsens from 100ms to 1200ms during Relay still-frame IdleHold, FPS must drop
/// immediately from 30 to the path cap of 15.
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

/// Mirror of the Relay/Connecting emergency keepalive floor constant (350 kbps), so tests do not
/// depend on the private constant directly.
fn nndesk_transport_emergency_floor() -> u32 {
    350
}

#[path = "abr/recovery.rs"]
mod recovery;
