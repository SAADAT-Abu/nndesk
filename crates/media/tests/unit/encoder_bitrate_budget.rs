//! Regression tests for the encoder unified bitrate floor, VBV buffer, OpenH264 deferred
//! reconfiguration and multi-display budget consistency.
//!
//! @author kongweiguang

use std::{
    error::Error,
    time::{Duration, Instant},
};

use nndesk_application::ports::media::{CapturedFrame, EncoderConfig, PixelFormat, VideoEncoder};
#[cfg(windows)]
use nndesk_domain::stream::plan_display_budgets;
use nndesk_domain::{ChromaSubsampling, ColorDepth};

#[cfg(windows)]
use super::{MIN_CANONICAL_ENCODER_VBV_BYTES, encoder_vbv_bytes_for_half_second};
use super::{clamp_encoder_bitrate_bps, clamp_encoder_bitrate_kbps};

/// Builds a fixed-format test encode config, shared by the cross-platform OpenH264 and Windows rate
/// control tests.
fn encoder_cfg(bitrate_kbps: u32, target_fps: u16) -> EncoderConfig {
    EncoderConfig {
        width: 320,
        height: 240,
        target_fps,
        bitrate_kbps,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: true,
    }
}

/// Builds an even-size BGRA frame needed for real OpenH264 encoding, used only for the resolution
/// merge regression.
fn openh264_test_frame(width: u32, height: u32) -> CapturedFrame {
    let stride = width * 4;
    CapturedFrame {
        display_id: 0,
        width,
        height,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 1_000,
        dirty_rects: Vec::new(),
        data: vec![96; (stride * height) as usize],
        cursor: None,
    }
}

/// The production encoder bitrate floor shared by all backends must be unified at 64 kbps, no
/// longer raising multi-display budgets to 100/256 kbps.
#[test]
fn encoder_bitrate_clamp_uses_unified_64_kbps_floor() {
    assert_eq!(clamp_encoder_bitrate_kbps(0), 64);
    assert_eq!(clamp_encoder_bitrate_kbps(1), 64);
    assert_eq!(clamp_encoder_bitrate_kbps(63), 64);
    assert_eq!(clamp_encoder_bitrate_kbps(64), 64);
    assert_eq!(clamp_encoder_bitrate_kbps(70), 70);
    assert_eq!(clamp_encoder_bitrate_kbps(500_000), 500_000);
    assert_eq!(clamp_encoder_bitrate_kbps(600_000), 500_000);

    assert_eq!(clamp_encoder_bitrate_bps(0), 64_000);
    assert_eq!(clamp_encoder_bitrate_bps(1), 64_000);
    assert_eq!(clamp_encoder_bitrate_bps(70), 70_000);
    assert_eq!(clamp_encoder_bitrate_bps(500_000), 500_000_000);
    assert_eq!(clamp_encoder_bitrate_bps(600_000), 500_000_000);
}

/// The 0.5 second VBV buffer floor of the Windows production path is 16 KiB, while the
/// compatibility interface still keeps the old convention separately.
#[cfg(windows)]
#[test]
fn half_second_vbv_uses_16_kib_floor_and_bounded_ceiling() {
    assert_eq!(MIN_CANONICAL_ENCODER_VBV_BYTES, 16_384);
    assert_eq!(encoder_vbv_bytes_for_half_second(64_000), 16_384);
    assert_eq!(encoder_vbv_bytes_for_half_second(70_000), 16_384);
    assert_eq!(encoder_vbv_bytes_for_half_second(175_000), 16_384);
    assert_eq!(encoder_vbv_bytes_for_half_second(350_000), 21_875);
    assert_eq!(encoder_vbv_bytes_for_half_second(500_000_000), 16_000_000);
}

/// After the cooldown any bitrate decrease must converge, while increases under 25% are still
/// rejected by the debounce.
#[test]
fn openh264_low_bitrate_reduction_converges_and_increase_is_debounced() {
    use super::sw_openh264::{OPENH264_REBUILD_MIN_INTERVAL, should_rebuild_openh264};

    let current = encoder_cfg(87, 30);
    let lowered = encoder_cfg(70, 30);
    let raised = encoder_cfg(87, 30);
    let lower_base = encoder_cfg(70, 30);
    assert!(should_rebuild_openh264(
        &current,
        &lowered,
        OPENH264_REBUILD_MIN_INTERVAL
    ));
    assert!(!should_rebuild_openh264(
        &lower_base,
        &raised,
        OPENH264_REBUILD_MIN_INTERVAL
    ));
    assert!(!should_rebuild_openh264(
        &current,
        &lowered,
        OPENH264_REBUILD_MIN_INTERVAL - Duration::from_millis(1)
    ));
}

/// Bitrate decrease requests within the cooldown must be kept and take effect through flush after
/// the full 2s, and deferred increases under 25% are also kept for reevaluation.
#[test]
fn openh264_pending_reduction_flushes_after_cooldown() -> Result<(), Box<dyn Error>> {
    use super::sw_openh264::OpenH264Encoder;

    let mut encoder = OpenH264Encoder::new(encoder_cfg(87, 30))?;
    let requested_at = Instant::now();
    let lowered = encoder_cfg(70, 30);
    assert!(!encoder.reconfigure_at(&lowered, requested_at)?);
    assert_eq!(encoder.active_config().bitrate_kbps, 87);
    assert_eq!(
        encoder.pending_config().map(|cfg| cfg.bitrate_kbps),
        Some(70)
    );
    assert!(!encoder.flush_pending_reconfigure_at(requested_at + Duration::from_secs(1))?);
    assert!(encoder.flush_pending_reconfigure_at(requested_at + Duration::from_millis(2_100))?);
    assert_eq!(encoder.active_config().bitrate_kbps, 70);
    assert!(encoder.pending_config().is_none());

    let raise_requested_at = requested_at + Duration::from_millis(2_200);
    let raised = encoder_cfg(87, 30);
    assert!(!encoder.reconfigure_at(&raised, raise_requested_at)?);
    assert!(
        !encoder.flush_pending_reconfigure_at(raise_requested_at + Duration::from_millis(2_100))?
    );
    assert_eq!(encoder.active_config().bitrate_kbps, 70);
    assert_eq!(
        encoder.pending_config().map(|cfg| cfg.bitrate_kbps),
        Some(87)
    );
    Ok(())
}

/// 500->400 kbps, even though it only drops 20%, must actually rebuild after the cooldown and clear
/// the completed pending.
#[test]
fn openh264_shrink_500_to_400_converges_after_cooldown() -> Result<(), Box<dyn Error>> {
    use super::sw_openh264::{
        OPENH264_REBUILD_MIN_INTERVAL, OpenH264Encoder, should_rebuild_openh264,
    };

    let current = encoder_cfg(500, 30);
    let lowered = encoder_cfg(400, 30);
    assert!(should_rebuild_openh264(
        &current,
        &lowered,
        OPENH264_REBUILD_MIN_INTERVAL
    ));

    let mut encoder = OpenH264Encoder::new(current)?;
    let requested_at = Instant::now();
    assert!(!encoder.reconfigure_at(&lowered, requested_at)?);
    assert!(encoder.flush_pending_reconfigure_at(requested_at + OPENH264_REBUILD_MIN_INTERVAL)?);
    assert_eq!(encoder.active_config().bitrate_kbps, 400);
    assert!(encoder.pending_config().is_none());
    Ok(())
}

/// 70->64 kbps, even though it only drops about 8.6%, must likewise converge after the cooldown, no
/// longer blocked by the percentage threshold.
#[test]
fn openh264_shrink_70_to_64_converges_after_cooldown() -> Result<(), Box<dyn Error>> {
    use super::sw_openh264::{OPENH264_REBUILD_MIN_INTERVAL, OpenH264Encoder};

    let mut encoder = OpenH264Encoder::new(encoder_cfg(70, 30))?;
    let requested_at = Instant::now();
    let lowered = encoder_cfg(64, 30);
    assert!(!encoder.reconfigure_at(&lowered, requested_at)?);
    assert_eq!(
        encoder.pending_config().map(|cfg| cfg.bitrate_kbps),
        Some(64)
    );
    assert!(encoder.flush_pending_reconfigure_at(requested_at + OPENH264_REBUILD_MIN_INTERVAL)?);
    assert_eq!(encoder.active_config().bitrate_kbps, 64);
    assert!(encoder.pending_config().is_none());
    Ok(())
}

/// A resolution rebuild must merge a pending bitrate decrease not yet in effect, committing the new
/// size and new bitrate together on success and clearing the pending.
#[test]
fn openh264_resolution_change_merges_pending_bitrate_shrink() -> Result<(), Box<dyn Error>> {
    use super::sw_openh264::OpenH264Encoder;

    let mut encoder = OpenH264Encoder::new(encoder_cfg(500, 30))?;
    let requested_at = Instant::now();
    let pending = encoder_cfg(400, 30);
    assert!(!encoder.reconfigure_at(&pending, requested_at)?);
    assert_eq!(
        encoder.pending_config().map(|cfg| cfg.bitrate_kbps),
        Some(400)
    );

    let frame = openh264_test_frame(640, 480);
    let mut out = Vec::new();
    let meta = encoder.encode(&frame, &mut out)?;
    assert!(meta.is_keyframe);
    assert!(!out.is_empty());
    let active = encoder.active_config();
    assert_eq!(
        (active.width, active.height, active.bitrate_kbps),
        (640, 480, 400)
    );
    assert!(encoder.pending_config().is_none());
    assert_eq!(encoder.rebuild_count(), 2);
    Ok(())
}

/// The actual NVENC production config must use the canonical 64 kbps / 16 KiB source of truth,
/// while the public wrapper keeps the compatible behavior.
#[cfg(windows)]
#[test]
fn nvenc_production_budget_uses_canonical_floor_and_multi_display_plan() {
    use super::win_nvenc_config::{
        compute_canonical_rate_control_budget, compute_rate_control_budget,
    };

    assert_eq!(
        compute_canonical_rate_control_budget(&encoder_cfg(0, 60)),
        (64_000, 96_000, MIN_CANONICAL_ENCODER_VBV_BYTES * 8)
    );
    assert_eq!(
        compute_rate_control_budget(&encoder_cfg(0, 60)),
        (32_000, 48_000, 8_192 * 8)
    );

    for (total_kbps, streams, expected_per_stream) in [
        (350u32, 2usize, 175u32),
        (350, 3, 116),
        (350, 5, 70),
        (500, 5, 100),
        (320, 5, 64),
    ] {
        let plan = plan_display_budgets(total_kbps, streams, 60);
        assert_eq!(plan.primary_bitrate_kbps, expected_per_stream);
        assert_eq!(plan.secondary_bitrate_kbps, expected_per_stream);
        assert_eq!(plan.active_stream_count(), streams);

        let mut mean_bps_sum = 0u64;
        for index in 0..streams {
            let bitrate_kbps = if index == 0 {
                plan.primary_bitrate_kbps
            } else {
                plan.secondary_bitrate_kbps
            };
            let (mean_bps, max_bps, vbv_bits) =
                compute_canonical_rate_control_budget(&encoder_cfg(bitrate_kbps, 60));
            assert_eq!(mean_bps, bitrate_kbps * 1_000);
            assert_eq!(max_bps, bitrate_kbps * 1_500);
            assert!(vbv_bits >= MIN_CANONICAL_ENCODER_VBV_BYTES * 8);
            mean_bps_sum += u64::from(mean_bps);
        }
        assert_eq!(
            mean_bps_sum,
            u64::from(expected_per_stream) * streams as u64 * 1_000
        );
        assert!(mean_bps_sum <= u64::from(total_kbps) * 1_000);
    }
}

/// The MF production helper and the old public wrapper must be clearly separate, so callers do not
/// mistake 32 kbps / 8 KiB for the actual session config.
#[cfg(windows)]
#[test]
fn mf_production_budget_is_separate_from_compatibility_wrapper() {
    use super::win_mf_tuning::{
        compute_canonical_mf_rate_control_budget, resolve_mf_rate_control_budget,
    };

    assert_eq!(
        compute_canonical_mf_rate_control_budget(0),
        (64_000, 96_000, MIN_CANONICAL_ENCODER_VBV_BYTES)
    );
    assert_eq!(
        compute_canonical_mf_rate_control_budget(70),
        (70_000, 105_000, MIN_CANONICAL_ENCODER_VBV_BYTES)
    );
    assert_eq!(resolve_mf_rate_control_budget(0), (32_000, 48_000, 8_192));
    assert_eq!(resolve_mf_rate_control_budget(51), (51_000, 76_500, 8_192));
}
