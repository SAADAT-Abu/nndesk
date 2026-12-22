//! Wave 1A media layer core root-cause regression tests:
//! covers the Windows SendInput 120x120 scroll contract, USB HID 0x07 preferred mapping (including
//! Pause->VK_PAUSE against confusion),
//! the Start menu suppression mask of `release_all_modifiers`, `InputInjector::update_displays` hot
//! updates,
//! OpenH264 protection against 250ms ABR jitter rebuilds, the NVENC/MF H.264 Baseline policy and
//! scaling to the negotiated resolution cap.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    error::Error,
    time::{Duration, Instant},
};

use nndesk_application::ports::media::{
    CapturedFrame, EncoderConfig, H264ProfileHint, PixelFormat, VideoEncoder,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth};
use nndesk_media::codec::sw_openh264::{
    OPENH264_REBUILD_MIN_INTERVAL, OpenH264Encoder, should_rebuild_openh264,
};

type TestResult = Result<(), Box<dyn Error>>;

/// Builds a standard test `EncoderConfig`.
fn sample_encoder_config(width: u32, height: u32, fps: u16, bitrate_kbps: u32) -> EncoderConfig {
    EncoderConfig {
        width,
        height,
        target_fps: fps,
        bitrate_kbps,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: true,
    }
}

/// Builds a single-frame solid color BGRA8 synthetic test frame.
fn synthetic_bgra_frame(width: u32, height: u32, shade: u8) -> CapturedFrame {
    let stride = width * 4;
    let mut data = vec![0u8; (stride * height) as usize];
    for px in data.as_chunks_mut::<4>().0 {
        px[0] = shade;
        px[1] = 128;
        px[2] = 200;
        px[3] = 255;
    }
    CapturedFrame {
        display_id: 0,
        width,
        height,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 16_666,
        dirty_rects: Vec::new(),
        data,
        cursor: None,
    }
}

/// Verifies the pure OpenH264 policy decision: shape changes rebuild immediately; after the
/// cooldown any bitrate decrease must converge, and increases only rebuild when the increase is
/// >=25%.
#[test]
fn openh264_rebuild_policy_blocks_250ms_abr_thrashing() {
    let cur = sample_encoder_config(1280, 720, 60, 8_000);

    // 1. Less than 2 seconds since the last rebuild, even a 50% bitrate crash must not trigger a
    //    rebuild.
    let half_bps = sample_encoder_config(1280, 720, 60, 4_000);
    assert!(!should_rebuild_openh264(
        &cur,
        &half_bps,
        Duration::from_millis(250)
    ));
    assert!(!should_rebuild_openh264(
        &cur,
        &half_bps,
        OPENH264_REBUILD_MIN_INTERVAL - Duration::from_millis(1)
    ));

    // 2. After the full 2 seconds, a 24% decrease must converge, while an increase of the same size
    //    is still bound by the 25% debounce and must not rebuild.
    let minor_drop = sample_encoder_config(1280, 720, 60, 6_080); // 1920/8000 = 24%
    assert!(should_rebuild_openh264(
        &cur,
        &minor_drop,
        Duration::from_secs(5)
    ));
    let minor_rise = sample_encoder_config(1280, 720, 60, 9_920); // 1920/8000 = 24%
    assert!(!should_rebuild_openh264(
        &cur,
        &minor_rise,
        Duration::from_secs(5)
    ));

    // 3. After the full 2 seconds with a relative change of exactly or over 25% (2000/8000 = 25%),
    //    a rebuild triggers.
    let exact_25_drop = sample_encoder_config(1280, 720, 60, 6_000);
    assert!(should_rebuild_openh264(
        &cur,
        &exact_25_drop,
        OPENH264_REBUILD_MIN_INTERVAL
    ));
    let exact_25_rise = sample_encoder_config(1280, 720, 60, 10_000);
    assert!(should_rebuild_openh264(
        &cur,
        &exact_25_rise,
        OPENH264_REBUILD_MIN_INTERVAL
    ));

    // 4. A resolution or frame rate change rebuilds immediately, not bound by the 2 second
    //    cooldown.
    let new_res = sample_encoder_config(1920, 1080, 60, 8_000);
    assert!(should_rebuild_openh264(
        &cur,
        &new_res,
        Duration::from_millis(10)
    ));
    let new_fps = sample_encoder_config(1280, 720, 30, 8_000);
    assert!(should_rebuild_openh264(
        &cur,
        &new_fps,
        Duration::from_millis(10)
    ));
}

/// Verifies a real `OpenH264Encoder` instance does not rebuild frequently under high frequency ABR
/// reconfiguration, only rebuilding once the cumulative offset reaches 2s and >=25%, while
/// continuously outputting a legal H.264 bitstream.
#[test]
fn openh264_encoder_defers_rebuild_without_sleep_and_keeps_encoding() -> TestResult {
    let base_cfg = sample_encoder_config(320, 240, 30, 4_000);
    let mut enc = OpenH264Encoder::new(base_cfg.clone())?;
    assert_eq!(enc.rebuild_count(), 1);

    // Simulates 8 consecutive 250ms ABR jitter reconfigurations (1.75s total), none of which should
    // rebuild.
    let t0 = Instant::now();
    for step in 1..=7u64 {
        let mut jitter = base_cfg.clone();
        jitter.bitrate_kbps = 4_000 - (step as u32) * 300;
        let rebuilt = enc.reconfigure_at(&jitter, t0 + Duration::from_millis(step * 250))?;
        assert!(!rebuilt, "step {step} 不应在冷却窗口内重建");
    }
    assert_eq!(enc.rebuild_count(), 1);
    // Without a rebuild the original effective bitrate (4000) is kept, so the cumulative offset
    // converges correctly.
    assert_eq!(enc.active_config().bitrate_kbps, 4_000);

    // After the full 2.1s the bitrate drops 30% from 4000 (2800), which should trigger exactly one
    // rebuild.
    let mut lowered = base_cfg.clone();
    lowered.bitrate_kbps = 2_800;
    let rebuilt = enc.reconfigure_at(&lowered, t0 + Duration::from_millis(2_100))?;
    assert!(rebuilt);
    assert_eq!(enc.rebuild_count(), 2);
    assert_eq!(enc.active_config().bitrate_kbps, 2_800);

    // The profile hint can be recorded and encoding keeps successfully producing keyframes.
    enc.set_h264_profile_hint(H264ProfileHint::ConstrainedBaseline);
    assert_eq!(
        enc.h264_profile_hint(),
        H264ProfileHint::ConstrainedBaseline
    );

    let frame = synthetic_bgra_frame(320, 240, 96);
    let mut out = Vec::new();
    let meta = enc.encode(&frame, &mut out)?;
    assert!(meta.is_keyframe);
    assert!(!out.is_empty());
    Ok(())
}

#[cfg(windows)]
mod windows_tests {
    use nndesk_application::ports::media::{
        DisplayInfo, H264ProfileHint, InputInjector, PixelFormat,
    };
    use nndesk_media::{
        codec::{
            win_mf_tuning::{
                clamp_encode_dimensions, downscale_captured_frame_into,
                resolve_mf_h264_profile_settings,
            },
            win_nvenc_config::{
                NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC, NV_ENC_H264_PROFILE_BASELINE_GUID,
                resolve_nvenc_h264_profile_policy,
            },
            win_nvenc_ffi::{
                NV_ENC_H264_ENTROPY_CODING_MODE_CABAC, NV_ENC_H264_PROFILE_HIGH_444_GUID,
                NV_ENC_H264_PROFILE_HIGH_GUID,
            },
        },
        input::{
            DesktopRect, VirtualDesktopBounds,
            win_sendinput::{
                ResolvedWinKey, VK_PAUSE_CODE, VK_START_MENU_SUPPRESS_MASK, WinKeyAction,
                WinSendInputInjector, compute_wheel_mouse_data, plan_release_all_modifiers,
                resolve_win_key,
            },
        },
    };
    use nndesk_protocol::hid::usage;

    use super::{TestResult, synthetic_bgra_frame};

    /// Verifies the 120x120 scroll contract: discrete mode multiplies by `WHEEL_DELTA(120)`, and
    /// high precision microstep mode passes through directly without multiplying again.
    #[test]
    fn win_sendinput_wheel_contract_avoids_120x120_multiplication() {
        assert_eq!(compute_wheel_mouse_data(1, false), 120);
        assert_eq!(compute_wheel_mouse_data(-2, false), -240);
        assert_eq!(compute_wheel_mouse_data(0, false), 0);

        assert_eq!(compute_wheel_mouse_data(120, true), 120);
        assert_eq!(compute_wheel_mouse_data(-120, true), -120);
        assert_eq!(compute_wheel_mouse_data(30, true), 30);
        assert_eq!(compute_wheel_mouse_data(-15, true), -15);
    }

    /// Verifies physical keys are mapped first through `nndesk_protocol::hid::hid_to_win_scancode`,
    /// `Pause/Break` uses `VK_PAUSE`, and the `scancode` fallback is kept.
    #[test]
    fn win_sendinput_hid_priority_pause_vk_and_scancode_fallback() {
        // 1. HID takes priority over a possibly wrong scancode (such as a macOS/Linux client not
        //    filling in the Windows scancode or filling in a wrong value).
        assert_eq!(
            resolve_win_key(0x99, Some(usage::A)),
            Some(ResolvedWinKey::Scancode {
                code: 0x1E,
                extended: false
            })
        );
        assert_eq!(
            resolve_win_key(0, Some(usage::ARROW_LEFT)),
            Some(ResolvedWinKey::Scancode {
                code: 0x4B,
                extended: true
            })
        );
        assert_eq!(
            resolve_win_key(0, Some(usage::META_LEFT)),
            Some(ResolvedWinKey::Scancode {
                code: 0x5B,
                extended: true
            })
        );
        assert_eq!(
            resolve_win_key(0, Some(usage::CONTEXT_MENU)),
            Some(ResolvedWinKey::Scancode {
                code: 0x5D,
                extended: true
            })
        );

        // 2. Pause/Break must use VK_PAUSE (0x13), never confused with NumLock (E0 45).
        assert_eq!(
            resolve_win_key(0, Some(usage::PAUSE)),
            Some(ResolvedWinKey::VirtualKey {
                vk: VK_PAUSE_CODE,
                extended: false
            })
        );
        assert_eq!(
            resolve_win_key(0xE11D, None),
            Some(ResolvedWinKey::VirtualKey {
                vk: VK_PAUSE_CODE,
                extended: false
            })
        );
        assert_eq!(
            resolve_win_key(0, Some(usage::NUM_LOCK)),
            Some(ResolvedWinKey::Scancode {
                code: 0x45,
                extended: true
            })
        );

        // 3. When `hid_usage == None` the `scancode` fallback is kept (including the E0 extended
        //    prefix).
        assert_eq!(
            resolve_win_key(0xE04D, None),
            Some(ResolvedWinKey::Scancode {
                code: 0x4D,
                extended: true
            })
        );
        assert_eq!(
            resolve_win_key(0x1C, None),
            Some(ResolvedWinKey::Scancode {
                code: 0x1C,
                extended: false
            })
        );
        assert_eq!(resolve_win_key(0, None), None);
    }

    /// Verifies that `release_all_modifiers` injects `VK=0xFF` (Down+Up) first when `LWin/RWin` is
    /// detected as pressed,
    /// and releases strictly in the order "ordinary keys first, then the 8 modifier keys".
    #[test]
    fn win_sendinput_release_all_modifiers_suppresses_start_menu_for_win_key() {
        let key_a = ResolvedWinKey::Scancode {
            code: 0x1E,
            extended: false,
        };
        let lwin = ResolvedWinKey::Scancode {
            code: 0x5B,
            extended: true,
        };
        let plan_with_win = plan_release_all_modifiers(&[lwin, key_a]);
        let mask_key = ResolvedWinKey::VirtualKey {
            vk: VK_START_MENU_SUPPRESS_MASK,
            extended: false,
        };
        // The first two must be the harmless VK=0xFF Down + Up, placed before any Win key release.
        assert_eq!(
            plan_with_win[0],
            WinKeyAction {
                key: mask_key,
                pressed: true
            }
        );
        assert_eq!(
            plan_with_win[1],
            WinKeyAction {
                key: mask_key,
                pressed: false
            }
        );
        // The 3rd releases the ordinary key A, followed by 8 releasing all 8 modifier keys in turn.
        assert_eq!(
            plan_with_win[2],
            WinKeyAction {
                key: key_a,
                pressed: false
            }
        );
        assert_eq!(plan_with_win.len(), 2 + 1 + 8);
        let lwin_up_pos = plan_with_win
            .iter()
            .position(|a| {
                *a == WinKeyAction {
                    key: lwin,
                    pressed: false,
                }
            })
            .expect("must release LWin");
        assert!(lwin_up_pos > 2);

        // Without the Win key pressed no `VK=0xFF` mask is injected, only releasing ordinary keys
        // first and then the 8 modifier keys.
        let plan_without_win = plan_release_all_modifiers(&[key_a]);
        assert!(!plan_without_win.iter().any(|a| a.key == mask_key));
        assert_eq!(plan_without_win.len(), 1 + 8);
        assert_eq!(
            plan_without_win[0],
            WinKeyAction {
                key: key_a,
                pressed: false
            }
        );
    }

    /// Verifies that calling `update_displays` through an `InputInjector` trait object hot updates
    /// the display topology and primary display mapping live.
    #[test]
    fn win_sendinput_trait_update_displays_hot_swaps_topology() {
        let initial = vec![DisplayInfo {
            id: 0,
            name: "Primary".to_owned(),
            model_name: None,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }];
        let mut injector = WinSendInputInjector::new(initial);
        assert_eq!(injector.primary_display_id(), Some(0));
        assert_eq!(
            injector.display_rect(0),
            Some(DesktopRect {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
            })
        );

        // Calls `InputInjector::update_displays` through a trait object, verifying it does not fall
        // into the empty default implementation.
        let updated = vec![
            DisplayInfo {
                id: 0,
                name: "Left-Monitor".to_owned(),
                model_name: Some("Q27G2G3R4B".to_owned()),
                width: 2560,
                height: 1440,
                refresh_hz: 144,
                x: -2560,
                y: 0,
                is_primary: false,
                is_virtual: false,
                scale_percent: 125,
                dpi_scale_percent: 125,
            },
            DisplayInfo {
                id: 2,
                name: "Virtual-Display".to_owned(),
                model_name: Some("NNDesk Virtual Display".to_owned()),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                x: 0,
                y: 0,
                is_primary: true,
                is_virtual: true,
                scale_percent: 100,
                dpi_scale_percent: 100,
            },
        ];
        {
            let trait_ref: &mut dyn InputInjector = &mut injector;
            trait_ref.update_displays(updated);
        }

        assert_eq!(injector.primary_display_id(), Some(2));
        assert_eq!(
            injector.display_rect(0),
            Some(DesktopRect {
                left: -2560,
                top: 0,
                width: 2560,
                height: 1440,
            })
        );
        let vdesk = VirtualDesktopBounds {
            left: -2560,
            top: 0,
            width: 4480,
            height: 1440,
        };
        assert_eq!(
            injector.resolve_display_rect(99, vdesk),
            DesktopRect {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
            }
        );
    }

    /// Verifies both NVENC and MF H.264 switch to Baseline + no CABAC/no 4:4:4 compatible profile
    /// under the `ConstrainedBaseline` hint.
    #[test]
    fn nvenc_and_mf_h264_profile_hint_policies_enforce_baseline_compatibility() {
        let nv_base =
            resolve_nvenc_h264_profile_policy(H264ProfileHint::ConstrainedBaseline, true, true);
        assert_eq!(nv_base.profile_guid, NV_ENC_H264_PROFILE_BASELINE_GUID);
        assert_eq!(
            nv_base.entropy_coding_mode,
            NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC
        );
        assert!(!nv_base.allow_yuv444);

        let nv_high = resolve_nvenc_h264_profile_policy(H264ProfileHint::High, false, true);
        assert_eq!(nv_high.profile_guid, NV_ENC_H264_PROFILE_HIGH_GUID);
        assert_eq!(
            nv_high.entropy_coding_mode,
            NV_ENC_H264_ENTROPY_CODING_MODE_CABAC
        );
        assert!(nv_high.allow_yuv444);

        let nv_high_444 = resolve_nvenc_h264_profile_policy(H264ProfileHint::High, true, true);
        assert_eq!(nv_high_444.profile_guid, NV_ENC_H264_PROFILE_HIGH_444_GUID);

        let mf_base = resolve_mf_h264_profile_settings(H264ProfileHint::ConstrainedBaseline);
        assert_eq!(mf_base.mpeg2_profile, Some(66));
        assert!(!mf_base.enable_cabac);
        assert!(!mf_base.allow_yuv444);

        let mf_high = resolve_mf_h264_profile_settings(H264ProfileHint::High);
        assert_eq!(mf_high.mpeg2_profile, None);
        assert!(mf_high.enable_cabac);
        assert!(mf_high.allow_yuv444);
    }

    /// Verifies negotiated resolution cap clamping and the CPU fallback scaling path strictly keep
    /// 4K/ultrawide/portrait capture within the 1080P cap with even alignment.
    #[test]
    fn mf_resolution_cap_clamps_4k_to_1080p_and_downscales_cpu_frames() -> TestResult {
        assert_eq!(
            clamp_encode_dimensions(3840, 2160, 1920, 1080),
            (1920, 1080)
        );
        assert_eq!(
            clamp_encode_dimensions(2560, 1440, 1920, 1080),
            (1920, 1080)
        );
        assert_eq!(clamp_encode_dimensions(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(clamp_encode_dimensions(3440, 1440, 1920, 1080), (1920, 804));
        assert_eq!(clamp_encode_dimensions(1080, 1920, 1920, 1080), (608, 1080));

        // Verifies the CPU fallback scaler correctly outputs BGRA8 frames at the even target
        // resolution.
        let src = synthetic_bgra_frame(640, 360, 180);
        let mut scratch = Vec::new();
        let scaled = downscale_captured_frame_into(&src, 320, 180, &mut scratch)?;
        assert_eq!(scaled.width, 320);
        assert_eq!(scaled.height, 180);
        assert_eq!(scaled.stride, 320 * 4);
        assert_eq!(scaled.pixel_format, PixelFormat::Bgra8);
        assert_eq!(scaled.data.len(), (320 * 180 * 4) as usize);
        assert_eq!(scaled.data[0], 180);
        Ok(())
    }
}
