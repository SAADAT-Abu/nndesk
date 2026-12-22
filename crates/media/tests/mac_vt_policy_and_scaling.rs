//! Cross-platform regression tests for Wave 3 macOS VideoToolbox encode speedup policy, the
//! 0.5s/1.35x burst bitrate cap, 144Hz fractional frame rate monotonic phase decimation,
//! the JIT 2ms second-frame delayed submit scheduler, and Metal area-average downscaling with
//! cursor coordinate alignment.
//!
//! This test file has no platform `cfg` gates, compiling and running 100% on Windows / Linux /
//! macOS.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_application::ports::media::CursorInfo;
use nndesk_domain::VideoCodecKind;
use nndesk_media::codec::mac_vt_policy::{
    FRACTIONAL_PACER_JITTER_TOLERANCE_US, FractionalFramePacer, JitEncodeScheduler,
    JitSubmitDecision, METAL_AREA_SCALE_MAX_GRID_TAPS, MacZeroCopySubmitAction,
    VT_DATA_RATE_WINDOW_SECONDS, VT_JIT_MAX_HOLD_US, VT_JIT_SECOND_FRAME_LEAD_US,
    VT_LOW_LATENCY_MAX_PIXELS, compute_data_rate_limit, compute_metal_area_grid_taps,
    data_rate_limit_bytes_per_sec, decide_mac_zero_copy_submit, needs_fractional_capture_pacing,
    resolve_downscale_dimensions, resolve_effective_frame_dimensions, scale_cursor_info_for_frame,
    scale_cursor_position, should_apply_data_rate_limits, should_flush_each_frame,
    should_try_low_latency, should_use_metal_area_downscaler,
};
use nndesk_protocol::CursorShapeUpdate;

/// Verifies the low latency rate control policy matrix:
/// - `EnableLowLatencyRateControl` is only enabled for H.264 with a total pixel count
///   `<= 2560 * 1600`;
/// - on Apple Silicon / Intel, HEVC disables low latency rate control at all resolutions (removing
///   the ~24ms 2.4x slower 4K HEVC bottleneck);
/// - 4K H.264 (`3840x2160 > 2560x1600`) turns off low latency rate control and uses the
///   `flush_each_frame` zero frame backlog mode.
#[test]
fn low_latency_rate_control_matrix_disables_hevc_and_4k_bottleneck() {
    assert_eq!(VT_LOW_LATENCY_MAX_PIXELS, 2560 * 1600);

    // H.264 <= 2560x1600 enables low latency rate control
    assert!(should_try_low_latency(VideoCodecKind::H264, 1280, 720));
    assert!(should_try_low_latency(VideoCodecKind::H264, 1920, 1080));
    assert!(should_try_low_latency(VideoCodecKind::H264, 2560, 1440));
    assert!(should_try_low_latency(VideoCodecKind::H264, 2560, 1600));

    // H.264 above 2560x1600 (such as 2562x1600, 3840x2160, 5120x2880) or a zero size turns off low
    // latency rate control
    assert!(!should_try_low_latency(VideoCodecKind::H264, 2562, 1600));
    assert!(!should_try_low_latency(VideoCodecKind::H264, 3840, 2160));
    assert!(!should_try_low_latency(VideoCodecKind::H264, 5120, 2880));
    assert!(!should_try_low_latency(VideoCodecKind::H264, 0, 1080));
    assert!(!should_try_low_latency(VideoCodecKind::H264, 1920, 0));

    // HEVC disables EnableLowLatencyRateControl at any resolution, using the async realtime
    // pipeline for a 2.4x speedup instead
    assert!(!should_try_low_latency(VideoCodecKind::Hevc, 1280, 720));
    assert!(!should_try_low_latency(VideoCodecKind::Hevc, 1920, 1080));
    assert!(!should_try_low_latency(VideoCodecKind::Hevc, 2560, 1600));
    assert!(!should_try_low_latency(VideoCodecKind::Hevc, 3840, 2160));
    assert!(!should_try_low_latency(VideoCodecKind::Av1, 1920, 1080));

    // Per-frame CompleteFrames flushing is only on in the H.264 non-low-latency fallback state;
    // HEVC keeps the async pipeline (in_flight <= 2)
    assert!(!should_flush_each_frame(VideoCodecKind::H264, true));
    assert!(should_flush_each_frame(VideoCodecKind::H264, false));
    assert!(!should_flush_each_frame(VideoCodecKind::Hevc, false));
    assert!(!should_flush_each_frame(VideoCodecKind::Hevc, true));
}

/// Verifies `DataRateLimits` is upgraded to a `0.5s` sliding window + `1.35x` burst headroom,
/// fixing at the root `FRAME_DROPPED` on high texture scrolling.
#[test]
fn data_rate_limits_use_half_second_window_with_1_35x_burst_headroom() {
    assert!(!should_apply_data_rate_limits(true));
    assert!(should_apply_data_rate_limits(false));
    assert!((VT_DATA_RATE_WINDOW_SECONDS - 0.5).abs() < f64::EPSILON);

    // 20,000 kbps = 2,500,000 B/s; the 1.35x burst rate is 3,375,000 B/s, and the 0.5s window cap
    // is 1,687,500 B
    let limit_20m = compute_data_rate_limit(20_000);
    assert_eq!(limit_20m.window_bytes, 1_687_500);
    assert!((limit_20m.window_seconds - 0.5).abs() < f64::EPSILON);
    assert_eq!(data_rate_limit_bytes_per_sec(20_000), 3_375_000);

    // 8,000 kbps = 1,000,000 B/s; the 1.35x burst allows 675,000 B within the 0.5s window
    let limit_8m = compute_data_rate_limit(8_000);
    assert_eq!(limit_8m.window_bytes, 675_000);

    // At an extreme zero bitrate it clamps to at least 1 byte, never passing an illegal 0 cap to
    // VideoToolbox
    let limit_zero = compute_data_rate_limit(0);
    assert_eq!(limit_zero.window_bytes, 1);
    assert_eq!(data_rate_limit_bytes_per_sec(0), 1);
}

/// Verifies the monotonic phase accumulating decimator on a 144Hz display at 90 / 100 / 120fps
/// fractional frame rates produces exactly the target frame count without halving to 72fps.
#[test]
fn fractional_frame_pacer_prevents_144hz_cadence_collapse_to_72fps() {
    assert_eq!(FRACTIONAL_PACER_JITTER_TOLERANCE_US, 500);

    // kCMTimeZero + phase accumulating decimation is only enabled when display_hz / 2 < target_fps
    // < display_hz
    assert!(needs_fractional_capture_pacing(120, 144));
    assert!(needs_fractional_capture_pacing(100, 144));
    assert!(needs_fractional_capture_pacing(90, 144));
    assert!(needs_fractional_capture_pacing(73, 144));
    assert!(!needs_fractional_capture_pacing(72, 144));
    assert!(!needs_fractional_capture_pacing(60, 144));
    assert!(!needs_fractional_capture_pacing(144, 144));
    assert!(!needs_fractional_capture_pacing(60, 60));
    assert!(!needs_fractional_capture_pacing(60, 0));

    // Verifies long-term zero drift of 90 / 100 / 120 fps over a 144Hz physical vblank sequence (10
    // continuous seconds = 1440 vblanks)
    for target_fps in [90u16, 100u16, 120u16] {
        let mut pacer = FractionalFramePacer::new(target_fps, 144);
        assert!(pacer.is_fractional_active());

        let mut accepted = 0usize;
        let total_seconds = 10u64;
        let total_vblanks = 144 * total_seconds;
        for idx in 0..total_vblanks {
            // Real 144Hz vblank arrival microseconds (starting at 1_000_000 us)
            let arrival_us = 1_000_000 + (idx * 1_000_000) / 144;
            if pacer.should_accept(arrival_us) {
                accepted += 1;
            }
        }
        let expected = (target_fps as usize) * (total_seconds as usize);
        assert!(
            accepted.abs_diff(expected) <= 1,
            "144Hz -> {target_fps}fps 10s 抽帧应精确命中 {expected}±1 帧（绝不折半为 720 帧），实际 {accepted}"
        );
    }

    // Verifies reactivation after a long still interval (500ms without picture updates) does not
    // burst out a backlog of old quota
    let mut pacer = FractionalFramePacer::new(120, 144);
    assert!(pacer.should_accept(10_000));
    // After 500ms still, a frame arriving at 510_000 us should be released immediately, and a
    // jittery early frame 2ms later must be blocked
    assert!(pacer.should_accept(510_000));
    assert!(!pacer.should_accept(512_000));

    // Non-fractional ranges (such as 60fps @ 120Hz) are paced by the SCK hardware beat, and the
    // decimator passes frames through
    let mut passthrough = FractionalFramePacer::new(60, 120);
    assert!(!passthrough.is_fractional_active());
    assert!(passthrough.should_accept(1_000));
    assert!(passthrough.should_accept(2_000));
}

/// Verifies the JIT 2ms second-frame delayed submit estimator (EWMA `svc_est_us`):
/// - `in_flight == 0` submits immediately;
/// - `in_flight == 1` delays submission to `2_000us` before the previous frame's expected
///   completion;
/// - keyframe time does not pollute the steady state P frame EWMA;
/// - `in_flight >= 2` refuses to enqueue, keeping the latest single slot overwrite.
#[test]
fn jit_encode_scheduler_tracks_ewma_and_holds_second_frame_until_2ms_lead() {
    assert_eq!(VT_JIT_SECOND_FRAME_LEAD_US, 2_000);
    let mut jit = JitEncodeScheduler::new();
    assert_eq!(jit.in_flight(), 0);
    assert_eq!(jit.svc_est_us(), 0);

    // 1. First frame (forced keyframe): the engine is idle so it submits immediately; the 22ms
    //    keyframe time is not written into the steady state P frame EWMA
    assert_eq!(jit.poll_submission(1_000), JitSubmitDecision::SubmitNow);
    jit.on_submitted(1_000);
    assert_eq!(jit.in_flight(), 1);
    jit.on_completed(1_000, 23_000, true, true);
    assert_eq!(jit.in_flight(), 0);
    assert_eq!(jit.svc_est_us(), 0, "IDR 大帧耗时不应污染 P 帧引擎服务估算");

    // 2. The first regular P frame takes 10,000us (10ms): establishes the initial EWMA = 10,000us
    assert_eq!(jit.poll_submission(30_000), JitSubmitDecision::SubmitNow);
    jit.on_submitted(30_000);
    jit.on_completed(30_000, 40_000, true, false);
    assert_eq!(jit.svc_est_us(), 10_000);

    // 3. The second P frame takes 15,000us: EWMA = (10_000 * 4 + 15_000) / 5 = 11_000us
    jit.on_submitted(50_000);
    jit.on_completed(50_000, 65_000, true, false);
    assert_eq!(jit.svc_est_us(), 11_000);

    // 4. Frame A is submitted at t=100_000 (in_flight = 1), with expected completion at 111_000 and
    //    the JIT submit time = 109_000
    jit.on_submitted(100_000);
    assert_eq!(jit.in_flight(), 1);
    // Frame B arrives at t=102_000: it needs a cancellable wait of 7_000us
    assert_eq!(
        jit.poll_submission(102_000),
        JitSubmitDecision::Hold { wait_us: 7_000 }
    );
    // At t=108_999 it is still 1us short
    assert_eq!(
        jit.poll_submission(108_999),
        JitSubmitDecision::Hold { wait_us: 1 }
    );
    // At t=109_000 the 2ms lead window is reached, and the second frame is released immediately!
    assert_eq!(jit.poll_submission(109_000), JitSubmitDecision::SubmitNow);
    jit.on_submitted(109_000);
    assert_eq!(jit.in_flight(), 2);

    // 5. With in_flight == 2 the third frame must stay in the external single slot overwrite
    //    (EngineFull)
    assert_eq!(jit.poll_submission(109_500), JitSubmitDecision::EngineFull);

    // 6. Frame A completes at t=111_000: Frame B's real engine start is max(submit=109_000,
    //    prev_done=111_000) = 111_000!
    jit.on_completed(100_000, 111_000, true, false);
    assert_eq!(jit.in_flight(), 1);
    assert_eq!(jit.svc_est_us(), 11_000);
    // So the JIT deadline of the next frame should now be based on Frame B's real start point
    // 111_000 + 11_000 - 2_000 = 120_000!
    assert_eq!(
        jit.poll_submission(112_000),
        JitSubmitDecision::Hold { wait_us: 8_000 }
    );

    // 7. Verifies the wait cap clamp does not exceed VT_JIT_MAX_HOLD_US
    let mut custom_jit = JitEncodeScheduler::with_lead_us(1_000);
    custom_jit.on_submitted(10_000);
    custom_jit.on_completed(10_000, 59_000, true, false); // 49_000us (< 50_000 有效上限)
    assert_eq!(custom_jit.svc_est_us(), 49_000);
    custom_jit.on_submitted(100_000);
    if let JitSubmitDecision::Hold { wait_us } = custom_jit.poll_submission(100_000) {
        assert!(wait_us <= VT_JIT_MAX_HOLD_US);
    } else {
        panic!("应进入有界 Hold 状态");
    }
}

/// Verifies the grid order computation and enable decision of the Metal two-plane area-average
/// downscaling kernel, and proportional alignment of `CursorInfo` coordinates when scaling.
#[test]
fn metal_area_downscaler_grid_and_cursor_coordinate_scaling_are_aligned() {
    assert_eq!(METAL_AREA_SCALE_MAX_GRID_TAPS, 4);

    // The Metal area-average downscaler is only enabled when the target is legal positive even
    // numbers and a downscale really happens (not for the same size or upscaling)
    assert!(should_use_metal_area_downscaler(3840, 2160, 1920, 1080));
    assert!(should_use_metal_area_downscaler(5120, 2880, 2560, 1440));
    assert!(!should_use_metal_area_downscaler(3840, 2160, 3840, 2160));
    assert!(!should_use_metal_area_downscaler(1920, 1080, 3840, 2160));
    assert!(!should_use_metal_area_downscaler(3840, 2160, 1921, 1080));
    assert!(!should_use_metal_area_downscaler(3840, 2160, 0, 1080));

    // A bilinear tap itself blends 2x2 texels, so n = clamp(ceil(ratio / 2), 1, 4)
    assert_eq!(compute_metal_area_grid_taps(3840, 3840), 1); // 1.0x -> n=1
    assert_eq!(compute_metal_area_grid_taps(3840, 1920), 1); // 2.0x -> n=1 (单次双线性覆盖 2x2)
    assert_eq!(compute_metal_area_grid_taps(3840, 1280), 2); // 3.0x -> n=2 (2x2 双线性覆盖 4x4)
    assert_eq!(compute_metal_area_grid_taps(5120, 1280), 2); // 4.0x -> n=2
    assert_eq!(compute_metal_area_grid_taps(5120, 960), 3); // 5.33x -> n=3
    assert_eq!(compute_metal_area_grid_taps(7680, 960), 4); // 8.0x -> n=4
    assert_eq!(compute_metal_area_grid_taps(7680, 640), 4); // 12.0x -> 封顶 n=4

    // Proportional cursor coordinate scaling: 4K (3840x2160) -> 1080p (1920x1080)
    assert_eq!(scale_cursor_position(0, 0, 3840, 2160, 1920, 1080), (0, 0));
    assert_eq!(
        scale_cursor_position(1920, 1080, 3840, 2160, 1920, 1080),
        (960, 540)
    );
    // The bottom-right legal pixel of the source frame (3839, 2159) must never cross the target
    // frame boundary (1919, 1079) after scaling
    assert_eq!(
        scale_cursor_position(3839, 2159, 3840, 2160, 1920, 1080),
        (1919, 1079)
    );
    // Non-integer scaling: 5K (5120x2880) -> 1440p (2560x1440) and 2880x1800 -> 1920x1200 (1.5x)
    assert_eq!(
        scale_cursor_position(1500, 900, 2880, 1800, 1920, 1200),
        (1000, 600)
    );
    // Negative coordinates (multi-display transition boundaries) keep symmetric proportional
    // scaling, and zero or equal sizes are returned as-is
    assert_eq!(
        scale_cursor_position(-100, -50, 3840, 2160, 1920, 1080),
        (-50, -25)
    );
    assert_eq!(
        scale_cursor_position(420, 310, 1920, 1080, 1920, 1080),
        (420, 310)
    );
    assert_eq!(
        scale_cursor_position(420, 310, 0, 1080, 1920, 1080),
        (420, 310)
    );

    // A full CursorInfo conversion keeps visibility and shape data unchanged, only aligning
    // coordinates exactly
    let shape = CursorShapeUpdate {
        shape_id: 0xABCD,
        visible: true,
        width: 16,
        height: 16,
        hotspot_x: 4,
        hotspot_y: 2,
        rgba_pixels: vec![255u8; 16 * 16 * 4],
    };
    let raw_cursor = CursorInfo {
        x: 2560,
        y: 1440,
        visible: true,
        shape_update: Some(shape.clone()),
    };
    let scaled = scale_cursor_info_for_frame(raw_cursor, 3840, 2160, 1920, 1080);
    assert_eq!(scaled.x, 1280);
    assert_eq!(scaled.y, 720);
    assert!(scaled.visible);
    assert_eq!(scaled.shape_update, Some(shape));
}

/// Verifies proportional downscale target resolution (a native 1:1 upgrade is not wrongly scaled
/// back, and a 16" MBP `3456x2234` capped at `3840x2160`/`3456x2160` is inscribed proportionally)
/// and that the 144Hz decimation skipped-beat `pending_cursor` and the output frame
/// `aligned_cursor` share the same effective output coordinate system.
#[test]
fn aspect_preserving_downscale_and_144hz_cursor_frame_alignment() {
    // 1. Native 1:1 or a cap >= the source size returns None, letting the user follow 1:1 directly
    //    after raising 1920x1080 to 2560x1440 in macOS system settings
    let init_desired = resolve_downscale_dimensions(1920, 1080, 1920, 1080);
    assert_eq!(init_desired, None);
    assert_eq!(resolve_downscale_dimensions(1920, 1080, 3840, 2160), None);
    assert_eq!(resolve_downscale_dimensions(1920, 1080, 0, 0), None);
    // When the screen is later raised dynamically to 2560x1440, init_desired is None, so it is not
    // wrongly scaled back to 1920x1080
    assert_eq!(
        resolve_effective_frame_dimensions(2560, 1440, init_desired, true),
        (2560, 1440)
    );

    // 2. When a 16" MacBook Pro (3456x2234) meets the 4K cap (3840x2160) or is clamped separately
    //    upstream to (3456x2160),
    //    it is inscribed strictly by the source display ratio as positive even numbers (3342,
    //    2160), refusing a non-proportional squeeze to (3456, 2160)
    assert_eq!(
        resolve_downscale_dimensions(3456, 2234, 3840, 2160),
        Some((3342, 2160))
    );
    assert_eq!(
        resolve_downscale_dimensions(3456, 2234, 3456, 2160),
        Some((3342, 2160))
    );

    // 3. Ultrawide (5120x1440) and portrait (2234x3456) displays capped at 4K (3840x2160) are
    //    inscribed proportionally and aligned to positive even numbers
    assert_eq!(
        resolve_downscale_dimensions(5120, 1440, 3840, 2160),
        Some((3840, 1080))
    );
    assert_eq!(
        resolve_downscale_dimensions(2234, 3456, 3840, 2160),
        Some((1396, 2160))
    );

    // 4. The effective output size of 144Hz decimation skipped beats and output beats is unified:
    //    - when 420v can use Metal downscaling: both skipped and output beats are the proportional
    //      (3342, 2160)
    assert_eq!(
        resolve_effective_frame_dimensions(3456, 2234, Some((3456, 2160)), true),
        (3342, 2160)
    );
    //    - when 444v / P010 bypass the 420v Metal downscaler: skipped and output beats consistently
    //      keep the SCK stream's actual size, never jumping back and forth
    assert_eq!(
        resolve_effective_frame_dimensions(3456, 2234, Some((3456, 2160)), false),
        (3456, 2234)
    );
}

/// Verifies the macOS zero-copy encode backpressure decision:
/// - with downstream congestion backpressure on, only ordinary P frames are deferred (waiting 2ms
///   to let the single slot's latest frame be overwritten in place);
/// - urgent IDRs (an explicit `RequestIdr`, a session reset or an unmet keyframe request) are never
///   blocked by backpressure or stuck in the JIT delay,
///   being released immediately whenever the hardware engine is not full (`SubmitNow` / `Hold`),
///   and only waiting briefly for a free slot when the engine is full (`EngineFull`).
#[test]
fn backpressure_defers_p_frames_without_blocking_urgent_idr_requests() {
    // 1. No backpressure: ordinary P frames strictly follow JIT scheduling
    assert_eq!(
        decide_mac_zero_copy_submit(false, false, JitSubmitDecision::SubmitNow),
        MacZeroCopySubmitAction::SubmitNow
    );
    assert_eq!(
        decide_mac_zero_copy_submit(false, false, JitSubmitDecision::Hold { wait_us: 3_500 }),
        MacZeroCopySubmitAction::WaitUs(3_500)
    );
    assert_eq!(
        decide_mac_zero_copy_submit(false, false, JitSubmitDecision::EngineFull),
        MacZeroCopySubmitAction::WaitUs(25_000)
    );

    // 2. Backpressure on + an ordinary P frame: deferred 2ms so the single slot keeps overwriting
    //    with the latest frame, suppressing in-flight buildup
    assert_eq!(
        decide_mac_zero_copy_submit(true, false, JitSubmitDecision::SubmitNow),
        MacZeroCopySubmitAction::WaitUs(2_000)
    );
    assert_eq!(
        decide_mac_zero_copy_submit(true, false, JitSubmitDecision::Hold { wait_us: 5_000 }),
        MacZeroCopySubmitAction::WaitUs(2_000)
    );

    // 3. Backpressure on + an urgent IDR: must never be blocked by backpressure or the 2ms JIT
    //    (preventing a deadlock where a broken link after loss requests an IDR)
    assert_eq!(
        decide_mac_zero_copy_submit(true, true, JitSubmitDecision::SubmitNow),
        MacZeroCopySubmitAction::SubmitNow
    );
    assert_eq!(
        decide_mac_zero_copy_submit(true, true, JitSubmitDecision::Hold { wait_us: 5_000 }),
        MacZeroCopySubmitAction::SubmitNow
    );
    assert_eq!(
        decide_mac_zero_copy_submit(true, true, JitSubmitDecision::EngineFull),
        MacZeroCopySubmitAction::WaitUs(25_000)
    );
}
