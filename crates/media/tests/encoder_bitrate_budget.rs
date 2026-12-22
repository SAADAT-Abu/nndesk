//! Regression tests for the single source of truth of encoder bitrate budgets: verifies
//! multi-display low shares (106/51 kbps) are not raised, the proportional VBV floor,
//! and consistent conversion conventions across the OpenH264 / MF / NVENC / VideoToolbox backends.
//!
//! @author kongweiguang

#![cfg(feature = "desktop")]

use nndesk_application::ports::media::EncoderConfig;
use nndesk_domain::stream::{MAX_STREAM_BITRATE_KBPS, display_bitrate_kbps};
use nndesk_domain::{ChromaSubsampling, ColorDepth};
use nndesk_media::codec::{
    MAX_ENCODER_BITRATE_KBPS, MIN_ENCODER_BITRATE_KBPS, resolve_encoder_bitrate_bps,
    resolve_encoder_bitrate_kbps, resolve_encoder_max_bitrate_bps, resolve_encoder_vbv_bits,
    resolve_encoder_vbv_bytes,
};

/// Builds a minimal legal encode config for low bitrate regressions.
fn low_rate_config(bitrate_kbps: u32) -> EncoderConfig {
    EncoderConfig {
        width: 320,
        height: 240,
        target_fps: 30,
        bitrate_kbps,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: true,
    }
}

/// Shared bitrate normalization must keep the 106/51 kbps after multi-display splitting, clamping
/// only 0 and out-of-range values above 500 Mbps.
#[test]
fn shared_bitrate_resolution_preserves_divided_shares_and_bounds() {
    assert_eq!(MIN_ENCODER_BITRATE_KBPS, 32);
    assert_eq!(MAX_ENCODER_BITRATE_KBPS, MAX_STREAM_BITRATE_KBPS);

    assert_eq!(display_bitrate_kbps(320, 3), 106);
    assert_eq!(display_bitrate_kbps(256, 5), 51);
    assert_eq!(resolve_encoder_bitrate_kbps(106), 106);
    assert_eq!(resolve_encoder_bitrate_kbps(51), 51);
    assert_eq!(resolve_encoder_bitrate_bps(106), 106_000);
    assert_eq!(resolve_encoder_bitrate_bps(51), 51_000);
    assert!(resolve_encoder_bitrate_bps(51) < 256_000);

    assert_eq!(resolve_encoder_bitrate_bps(0), 32_000);
    assert_eq!(resolve_encoder_bitrate_bps(1), 32_000);
    assert_eq!(resolve_encoder_bitrate_bps(31), 32_000);
    assert_eq!(resolve_encoder_bitrate_bps(32), 32_000);
    assert_eq!(
        resolve_encoder_bitrate_bps(MAX_STREAM_BITRATE_KBPS),
        500_000_000
    );
    assert_eq!(
        resolve_encoder_bitrate_bps(MAX_STREAM_BITRATE_KBPS + 1),
        500_000_000
    );
    assert_eq!(resolve_encoder_bitrate_bps(u32::MAX), 500_000_000);
}

/// Shared VBV and peak bitrate must shrink proportionally with low shares, no longer amplified
/// backwards by the old 64 KiB / 512 Kbits floor.
#[test]
fn shared_rate_control_budget_scales_proportionally_for_low_shares() {
    for kbps in [51u32, 106] {
        let mean = resolve_encoder_bitrate_bps(kbps);
        assert_eq!(mean, kbps * 1_000);
        assert!(mean < 256_000);

        let max = resolve_encoder_max_bitrate_bps(kbps);
        assert_eq!(max, mean + mean / 2);
        assert!(max > mean && max < 600_000_000);

        let vbv_bytes = resolve_encoder_vbv_bytes(kbps);
        let vbv_bits = resolve_encoder_vbv_bits(kbps);
        assert_eq!(vbv_bytes, 8_192);
        assert_eq!(vbv_bits, 65_536);
        assert_eq!(vbv_bytes.saturating_mul(8), vbv_bits);
        assert!(vbv_bytes < 65_536);
        assert!(vbv_bits < 524_288);
    }

    // 256 kbps at a 0.5s ratio gives 16,000 bytes / 128,000 bits, with the byte and bit conventions
    // aligned strictly by a factor of 8.
    assert_eq!(resolve_encoder_vbv_bytes(256), 16_000);
    assert_eq!(resolve_encoder_vbv_bits(256), 128_000);
    assert_eq!(
        resolve_encoder_vbv_bytes(256).saturating_mul(8),
        resolve_encoder_vbv_bits(256)
    );

    // 0 normalizes to the 32 kbps floor, and peak/VBV are derived from the same normalized value.
    assert_eq!(resolve_encoder_bitrate_bps(0), 32_000);
    assert_eq!(resolve_encoder_max_bitrate_bps(0), 48_000);
    assert_eq!(resolve_encoder_vbv_bytes(0), 8_192);
    assert_eq!(resolve_encoder_vbv_bits(0), 65_536);

    // The upper bound aligns with the 600 Mbps burst and 16 MB VBV, with byte/bit caps strictly
    // consistent by a factor of 8.
    assert_eq!(
        resolve_encoder_max_bitrate_bps(MAX_ENCODER_BITRATE_KBPS),
        600_000_000
    );
    assert_eq!(
        resolve_encoder_vbv_bytes(MAX_ENCODER_BITRATE_KBPS),
        16_000_000
    );
    assert_eq!(
        resolve_encoder_vbv_bits(MAX_ENCODER_BITRATE_KBPS),
        128_000_000
    );
}

/// The OpenH264 software encode entry must accept multi-display low share configs directly without
/// rejecting or raising the recorded value.
#[test]
fn openh264_backend_accepts_low_multi_display_shares() {
    use nndesk_media::codec::sw_openh264::OpenH264Encoder;

    for kbps in [51u32, 106] {
        let encoder = OpenH264Encoder::new(low_rate_config(kbps))
            .unwrap_or_else(|err| panic!("OpenH264 应接受 {kbps} kbps 多屏份额：{err}"));
        assert_eq!(encoder.active_config().bitrate_kbps, kbps);
    }
}

/// The 0.5s / 1.35x computation of macOS DataRateLimits must use the same kbps and bps truth after
/// shared normalization.
#[test]
fn mac_vt_data_rate_limit_uses_resolved_encoder_share() {
    use nndesk_media::codec::mac_vt_policy::{
        VT_DATA_RATE_WINDOW_SECONDS, compute_data_rate_limit, data_rate_limit_bytes_per_sec,
    };

    let kbps = 51u32;
    let resolved_kbps = resolve_encoder_bitrate_kbps(kbps);
    let mean_bps = i64::from(resolve_encoder_bitrate_bps(kbps));
    let limit = compute_data_rate_limit(resolved_kbps);
    assert_eq!(resolved_kbps, 51);
    assert_eq!(limit.window_bytes, (mean_bps * 135) / 1600);
    assert!((limit.window_seconds - VT_DATA_RATE_WINDOW_SECONDS).abs() < f64::EPSILON);
    assert_eq!(
        data_rate_limit_bytes_per_sec(resolved_kbps),
        (mean_bps * 135) / 800
    );

    // 0 no longer falls into the old separate lower bound or 1-byte semantics, matching the shared
    // encoder floor exactly.
    assert_eq!(
        compute_data_rate_limit(resolve_encoder_bitrate_kbps(0)),
        compute_data_rate_limit(32)
    );
}

/// The Windows MF and NVENC backend budget helpers must produce mean, peak and VBV matching the
/// shared source of truth item by item.
#[cfg(windows)]
#[test]
fn windows_mf_and_nvenc_backends_use_shared_bitrate_budget() {
    use nndesk_media::codec::win_mf_tuning::resolve_mf_rate_control_budget;
    use nndesk_media::codec::win_nvenc_config::resolve_nvenc_rate_control_budget;

    for kbps in [51u32, 106] {
        let expected_mean = resolve_encoder_bitrate_bps(kbps);
        let expected_max = resolve_encoder_max_bitrate_bps(kbps);
        assert_eq!(expected_mean, kbps * 1_000);
        assert_eq!(
            resolve_mf_rate_control_budget(kbps),
            (expected_mean, expected_max, resolve_encoder_vbv_bytes(kbps))
        );
        assert_eq!(
            resolve_nvenc_rate_control_budget(kbps),
            (expected_mean, expected_max, resolve_encoder_vbv_bits(kbps))
        );
    }

    assert_eq!(
        resolve_mf_rate_control_budget(106),
        (106_000, 159_000, 8_192)
    );
    assert_eq!(
        resolve_nvenc_rate_control_budget(106),
        (106_000, 159_000, 65_536)
    );
    assert_eq!(resolve_mf_rate_control_budget(51), (51_000, 76_500, 8_192));
    assert_eq!(
        resolve_nvenc_rate_control_budget(51),
        (51_000, 76_500, 65_536)
    );
    assert_eq!(
        resolve_mf_rate_control_budget(500_000),
        (500_000_000, 600_000_000, 16_000_000)
    );
    assert_eq!(
        resolve_nvenc_rate_control_budget(500_000),
        (500_000_000, 600_000_000, 128_000_000)
    );
}
