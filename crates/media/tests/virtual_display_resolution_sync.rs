//! Bug #1 regression tests: virtual display resolution sync, DXGI/DEVMODE geometry cross-check,
//! the polling settle state machine, `SendInput` virtual desktop bounds mismatch self-healing
//! alignment and `HostMediaRunner` actual capture size reporting.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig, PixelFormat,
        ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    HostMediaConfig, HostMediaRunner,
    capture::{
        VirtualDisplaySettleTracker, is_display_resolution_drifted, resolve_dxgi_output_geometry,
    },
    input::{
        DesktopRect, DisplayInputTopologyCache, VirtualDesktopBounds,
        cached_topology_matches_virtual_desktop, map_normalized_to_virtual_desktop,
        resolve_display_rect_aligned,
    },
};

/// Builds a virtual display snapshot entry for unit tests.
fn make_virtual_display(
    id: u16,
    name: &str,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> DisplayInfo {
    DisplayInfo {
        id,
        name: name.to_owned(),
        model_name: Some("Virtual Display Driver".to_owned()),
        width,
        height,
        refresh_hz: 60,
        x,
        y,
        is_primary: x == 0 && y == 0,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// Regression check: when DXGI `DesktopCoordinates` still holds the large `3456x2234` from before
/// the virtual display switch,
/// while GDI `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)` has already fallen back to
/// `1920x1080`,
/// the real current size from `DEVMODEW` must be adopted immediately, while keeping the downscaled
/// logical coordinates under non-DPI awareness.
#[test]
fn resolve_dxgi_output_geometry_corrects_stale_oversized_rect_and_keeps_dpi_virtualized() {
    assert_eq!(
        resolve_dxgi_output_geometry((1920, 0, 3456, 2234), Some((1920, 0, 1920, 1080))),
        (1920, 0, 1920, 1080)
    );
    assert_eq!(
        resolve_dxgi_output_geometry((0, 0, 0, 0), Some((0, 0, 1920, 1080))),
        (0, 0, 1920, 1080)
    );
    // Under 150% DPI scaling the logical coordinates 1280x720 <= physical 1920x1080, and should not
    // be overridden.
    assert_eq!(
        resolve_dxgi_output_geometry((0, 0, 1280, 720), Some((0, 0, 1920, 1080))),
        (0, 0, 1280, 720)
    );
    assert_eq!(
        resolve_dxgi_output_geometry((0, 0, 2560, 1440), None),
        (0, 0, 2560, 1440)
    );
}

/// Regression check: `VirtualDisplaySettleTracker` absorbs the transient `3456x2234 -> 1920x1080`
/// jitter during an MttVDD driver reload,
/// returning settled only after observing a stable `1920x1080` for 2 consecutive rounds.
#[test]
fn virtual_display_settle_tracker_absorbs_transient_fallback_mode() {
    let mut tracker = VirtualDisplaySettleTracker::new(2);
    let transient = make_virtual_display(1, r"\\.\DISPLAY2", 1920, 0, 3456, 2234);
    let settled = make_virtual_display(1, r"\\.\DISPLAY2", 1920, 0, 1920, 1080);

    assert!(!tracker.observe(Some(&transient)));
    assert!(!tracker.observe(Some(&settled)));
    assert!(tracker.observe(Some(&settled)));

    let zero_sized = make_virtual_display(1, r"\\.\DISPLAY2", 1920, 0, 0, 0);
    assert!(!tracker.observe(Some(&zero_sized)));
    assert!(!tracker.observe(Some(&settled)));
    assert!(tracker.observe(Some(&settled)));
}

/// Regression check: reproduces Bug #1 (a 1920x1080 primary + an actual 1920x1080 extended virtual
/// display wrongly cached as 3456x2234),
/// confirming the bounds mismatch detection hits and `resolve_display_rect_aligned` removes the
/// 1.80x~2.06x bottom-right linear mouse drift.
#[test]
fn sendinput_bounds_mismatch_detection_and_clamping_eliminates_proportional_mouse_drift() {
    let mut stale_displays = HashMap::new();
    stale_displays.insert(
        0,
        DesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        },
    );
    stale_displays.insert(
        1,
        DesktopRect {
            left: 1920,
            top: 0,
            width: 3456,
            height: 2234,
        },
    );
    let live_vdesk = VirtualDesktopBounds {
        left: 0,
        top: 0,
        width: 3840,
        height: 1080,
    };

    assert!(!cached_topology_matches_virtual_desktop(
        &stale_displays,
        live_vdesk
    ));

    let aligned = resolve_display_rect_aligned(&stale_displays, Some(0), 1, live_vdesk);
    assert_eq!(
        aligned,
        DesktopRect {
            left: 1920,
            top: 0,
            width: 1920,
            height: 1080,
        }
    );

    // The extended display center (0.5, 0.5) mapped onto the 3840x1080 virtual desktop should land
    // at x=75% (49151), y=50% (32768), with zero 1.8x/2.06x drift.
    let (vx, vy) = map_normalized_to_virtual_desktop(aligned, live_vdesk, 32_768, 32_768);
    assert!((vx - 49_156).abs() <= 16, "expected ~49156, got {vx}");
    assert!((vy - 32_768).abs() <= 16, "expected ~32768, got {vy}");

    // A stale single-display cache (3456x2234 vs live 1920x1080) must also align directly to
    // live_vdesk.
    let mut single_stale = HashMap::new();
    single_stale.insert(
        0,
        DesktopRect {
            left: 0,
            top: 0,
            width: 3456,
            height: 2234,
        },
    );
    let single_vdesk = VirtualDesktopBounds {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };
    assert!(!cached_topology_matches_virtual_desktop(
        &single_stale,
        single_vdesk
    ));
    assert_eq!(
        resolve_display_rect_aligned(&single_stale, Some(0), 0, single_vdesk),
        DesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        }
    );
}

/// Regression check: the resolution drift decision correctly recognizes 3456x2234 vs 1920x1080,
/// ignoring 1px even/odd alignment differences.
#[test]
fn is_display_resolution_drifted_distinguishes_real_mismatch_from_even_alignment() {
    assert!(is_display_resolution_drifted(3456, 2234, 1920, 1080));
    assert!(!is_display_resolution_drifted(1920, 1080, 1920, 1080));
    assert!(!is_display_resolution_drifted(1921, 1081, 1920, 1080));
    assert!(!is_display_resolution_drifted(0, 0, 1920, 1080));
}

struct FixedDimCapturer {
    display_id: u16,
    width: u32,
    height: u32,
    emitted: Arc<AtomicUsize>,
}

impl ScreenCapturer for FixedDimCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![make_virtual_display(
            self.display_id,
            r"\\.\DISPLAY2",
            1920,
            0,
            self.width,
            self.height,
        )])
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.display_id = display_id;
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let idx = self.emitted.fetch_add(1, Ordering::Relaxed);
        if idx > 0 {
            return Ok(CaptureOutcome::Unchanged);
        }
        let stride = self.width * 4;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: self.display_id,
            width: self.width,
            height: self.height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data: vec![0u8; (stride as usize) * (self.height as usize)],
            cursor: None,
        }))
    }
}

struct DummyEncoder;

impl VideoEncoder for DummyEncoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn reconfigure(&mut self, _config: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    fn request_keyframe(&mut self) {}

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        out.clear();
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65]);
        Ok(EncodedPacketMeta {
            is_keyframe: true,
            is_hdr10: false,
            is_chroma_444: false,
            encode_time_us: 100,
        })
    }
}

/// Regression check: `HostMediaRunner::captured_display_dimensions` atomically reports
/// `(display_id, width, height)` of real capture frames,
/// for the host control plane to trigger a topology self-healing broadcast when a virtual display
/// silently falls back in resolution.
#[test]
fn host_media_runner_reports_actual_captured_display_dimensions() {
    let emitted = Arc::new(AtomicUsize::new(0));
    let capturer = FixedDimCapturer {
        display_id: 1,
        width: 1920,
        height: 1080,
        emitted: Arc::clone(&emitted),
    };
    let mut runner = HostMediaRunner::spawn(
        Box::new(capturer),
        Box::new(DummyEncoder),
        HostMediaConfig {
            initial_display_id: 1,
            target_fps: 60,
            capture_timeout_ms: 10,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn HostMediaRunner");

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut observed = None;
    while Instant::now() < deadline {
        if let Some(dims) = runner.captured_display_dimensions() {
            observed = Some(dims);
            break;
        }
        std::thread::yield_now();
    }
    assert_eq!(observed, Some((1, 1920, 1080)));
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("shutdown HostMediaRunner");
}

/// Fixes each display's width, making it easy to tell the target display's coordinate range from
/// the whole virtual desktop's.
fn bounds(width: u32) -> VirtualDesktopBounds {
    VirtualDesktopBounds {
        left: 0,
        top: 0,
        width,
        height: 1080,
    }
}

/// Neither updates before the broadcast nor repeated updates after a failed retry prove old input
/// has drained; only a new session can rebind conflicting numbers.
#[test]
fn topology_push_and_retry_cannot_authorize_late_click_on_reused_id() {
    let primary = make_virtual_display(0, "A", 0, 0, 1920, 1080);
    let mut cache = DisplayInputTopologyCache::default();
    cache.update_displays(vec![
        primary.clone(),
        make_virtual_display(1, "B", 1920, 0, 1920, 1080),
        make_virtual_display(2, "C", 3840, 0, 1920, 1080),
    ]);
    let shifted = vec![
        primary.clone(),
        make_virtual_display(1, "C", 1920, 0, 1920, 1080),
    ];
    for _ in 0..2 {
        cache.update_displays(shifted.clone());
        assert_eq!(cache.resolve_input_target(1, bounds(3840)), None);
        assert_eq!(
            cache.resolve_input_target(0, bounds(3840)),
            Some(DesktopRect::from_display(&primary))
        );
    }
    let mut reconnected = DisplayInputTopologyCache::default();
    reconnected.update_displays(shifted);
    assert_eq!(
        reconnected
            .resolve_input_target(1, bounds(3840))
            .unwrap()
            .left,
        1920
    );
}

/// Self-healing can only check known devices; when extending displays A's rightmost pixel is still
/// inside A, and new numbers may only be addressed after the broadcast.
#[test]
fn extension_does_not_stretch_the_only_cached_monitor() {
    let primary = make_virtual_display(0, "A", 0, 0, 1920, 1080);
    let mut cache = DisplayInputTopologyCache::default();
    cache.update_displays(vec![primary.clone()]);
    let extended = vec![
        primary.clone(),
        make_virtual_display(1, "C", 1920, 0, 1920, 1080),
    ];
    cache.reconcile_live_displays(&extended);
    assert_eq!(
        resolve_display_rect_aligned(&cache.rects_map(), Some(0), 0, bounds(3840)),
        DesktopRect::from_display(&primary)
    );
    assert_eq!(
        cache.resolve_input_target(0, bounds(3840)),
        Some(DesktopRect::from_display(&primary))
    );
    assert_eq!(cache.resolve_input_target(1, bounds(3840)), None);
    cache.update_displays(extended);
    assert_eq!(
        cache.resolve_input_target(1, bounds(3840)).unwrap().left,
        1920
    );
}

/// Neither consecutive probes nor empty snapshots may forget old bindings, or after a whole set is
/// swapped the second probe would click the new device by mistake.
#[test]
fn empty_intersection_does_not_bootstrap_replacement() {
    let mut cache = DisplayInputTopologyCache::default();
    cache.update_displays(vec![make_virtual_display(0, "A", 0, 0, 1920, 1080)]);
    let replacement = vec![make_virtual_display(0, "C", 0, 0, 1920, 1080)];
    for _ in 0..2 {
        cache.reconcile_live_displays(&replacement);
        assert_eq!(cache.resolve_input_target(0, bounds(1920)), None);
    }
    cache.update_displays(Vec::new());
    cache.update_displays(replacement);
    assert_eq!(cache.resolve_input_target(0, bounds(1920)), None);
}

#[cfg(windows)]
mod pointer {
    use super::*;
    use nndesk_application::ports::media::InputInjector;
    use nndesk_media::input::win_sendinput::{PointerIntent, PointerPlan, WinSendInputInjector};

    /// When the live monitor conflicts with DXGI still returning the old rect, dragging must not
    /// continue, and it must not re-enumerate for every move.
    #[test]
    fn contradicting_live_probe_throttles_stale_dxgi_during_drag() {
        let now = Instant::now();
        let old = vec![make_virtual_display(0, "B", 0, 0, 1920, 1080)];
        let mut injector = WinSendInputInjector::new(old.clone());
        let press = injector.plan_pointer(0, bounds(1920), now, PointerIntent::Press, || {
            Ok(old.clone())
        });
        assert!(matches!(press, PointerPlan::Target(_)));
        let mut probes = 0;
        for _ in 0..4 {
            let plan = injector.plan_pointer_with_probe(
                0,
                bounds(1920),
                now,
                PointerIntent::Move,
                |_, _| false,
                || {
                    probes += 1;
                    Ok(old.clone())
                },
            );
            assert_eq!(plan, PointerPlan::Skip);
        }
        assert_eq!(probes, 1);
        assert!(injector.take_topology_resync_requested());
    }

    /// While dragging with B held, even if the combined bounds are unchanged, the first move must
    /// recognize that B was replaced or swapped positions with A.
    #[test]
    fn first_drag_move_revalidates_the_pressed_device_inside_cooldown() {
        let now = Instant::now();
        let initial = vec![
            make_virtual_display(0, "A", 0, 0, 1920, 1080),
            make_virtual_display(1, "B", 1920, 0, 1920, 1080),
        ];
        let old = DesktopRect::from_display(&initial[1]);
        for swapped in [false, true] {
            let mut injector = WinSendInputInjector::new(initial.clone());
            let press = injector.plan_pointer(1, bounds(3840), now, PointerIntent::Press, || {
                Ok(initial.clone())
            });
            assert_eq!(press, PointerPlan::Target(old));
            let mut live = initial.clone();
            if swapped {
                live[0].x = 1920;
                live[1].x = 0;
            } else {
                live[1].name = "C".into();
            }
            let moved = injector.plan_pointer_with_probe(
                1,
                bounds(3840),
                now,
                PointerIntent::Move,
                |name, rect| {
                    live.iter().any(|display| {
                        display.name == name && DesktopRect::from_display(display) == rect
                    })
                },
                || Ok(live.clone()),
            );
            let expected = if swapped {
                PointerPlan::Target(DesktopRect::from_display(&live[1]))
            } else {
                PointerPlan::Skip
            };
            assert_eq!(moved, expected);
            assert!(injector.take_topology_resync_requested());
            let release = injector.plan_pointer(
                1,
                bounds(3840),
                now,
                PointerIntent::Release { held: true },
                || Ok(live),
            );
            assert_eq!(
                release,
                if swapped {
                    expected
                } else {
                    PointerPlan::ReleaseOnly
                }
            );
        }
    }

    /// While the original display temporarily cannot be enumerated clicking the replacement device
    /// is forbidden, and after the original device recovers there is no need to wait for a control
    /// channel broadcast.
    #[test]
    fn original_device_recovers_after_transient_empty_intersection() {
        let now = Instant::now();
        let original = make_virtual_display(0, "A", 0, 0, 1920, 1080);
        let mut injector = WinSendInputInjector::new(vec![original]);
        let other = make_virtual_display(0, "C", 0, 0, 1920, 1080);
        let restored = make_virtual_display(0, "a", 0, 0, 1600, 1080);
        for _ in 0..2 {
            assert_eq!(
                injector.plan_pointer(0, bounds(1920), now, PointerIntent::Press, || Ok(vec![
                    other.clone()
                ])),
                PointerPlan::Skip
            );
        }
        assert_eq!(
            injector.plan_pointer(0, bounds(1600), now, PointerIntent::Press, || Ok(vec![
                restored.clone()
            ])),
            PointerPlan::Target(DesktopRect::from_display(&restored))
        );
        InputInjector::update_displays(&mut injector, vec![other]);
        assert_eq!(
            injector.plan_pointer(0, bounds(1600), now, PointerIntent::Press, || Ok(vec![
                restored
            ])),
            PointerPlan::Skip
        );
    }

    /// One full enumeration has verified every display, so alternating moves should not rescan each
    /// time; after a failure the whole old snapshot is invalidated.
    #[test]
    fn alternating_moves_share_only_a_verified_desktop_snapshot() {
        let now = Instant::now();
        let screens = vec![
            make_virtual_display(0, "A", 0, 0, 1920, 1080),
            make_virtual_display(1, "B", 1920, 0, 1920, 1080),
        ];
        let mut injector = WinSendInputInjector::new(screens.clone());
        let mut probes = 0;
        for display_id in [0, 1, 0, 1] {
            let plan = injector.plan_pointer_with_probe(
                display_id,
                bounds(3840),
                now,
                PointerIntent::Move,
                |name, rect| {
                    let current = &screens[usize::from(display_id)];
                    name == current.name && rect == DesktopRect::from_display(current)
                },
                || {
                    probes += 1;
                    Ok(screens.clone())
                },
            );
            assert_eq!(
                plan,
                PointerPlan::Target(DesktopRect::from_display(&screens[usize::from(display_id)]))
            );
        }
        assert_eq!(probes, 1);
        assert_eq!(
            injector.plan_pointer(
                1,
                bounds(3840),
                now,
                PointerIntent::Press,
                || Ok(Vec::new())
            ),
            PointerPlan::Skip
        );
        assert_eq!(
            injector.plan_pointer(0, bounds(3840), now, PointerIntent::Move, || panic!(
                "失败冷却期间应拒绝移动"
            )),
            PointerPlan::Skip
        );
    }

    /// A broadcast may interleave with the injector's probes, so an old snapshot cannot erase a
    /// just-raised resync request or let moves keep the old bounds.
    #[test]
    fn extension_during_move_cooldown_requires_fresh_bounds_and_preserves_request() {
        let now = Instant::now();
        let primary = make_virtual_display(0, "A", 0, 0, 1920, 1080);
        let mut injector = WinSendInputInjector::new(vec![primary.clone()]);
        let target = PointerPlan::Target(DesktopRect::from_display(&primary));
        assert_eq!(
            injector.plan_pointer_with_probe(
                0,
                bounds(1920),
                now,
                PointerIntent::Move,
                |name, rect| name == "A" && rect == DesktopRect::from_display(&primary),
                || Ok(vec![primary.clone()])
            ),
            target
        );
        assert_eq!(
            injector.plan_pointer(0, bounds(3840), now, PointerIntent::Move, || Ok(vec![
                primary.clone()
            ])),
            PointerPlan::Skip
        );
        InputInjector::update_displays(&mut injector, vec![primary.clone()]);
        assert!(injector.take_topology_resync_requested());
        let extended = vec![primary, make_virtual_display(1, "C", 1920, 0, 1920, 1080)];
        assert_eq!(
            injector.plan_pointer(0, bounds(3840), now, PointerIntent::Press, || Ok(extended)),
            target
        );
    }

    /// Uses the production injector's pre-dispatch decision, verifying that on a same-bounds swap a
    /// click does not borrow the previous move's verification result.
    #[test]
    fn click_rechecks_identity_during_cooldown_and_after_broadcast() {
        let now = Instant::now();
        let primary = make_virtual_display(0, "A", 0, 0, 1920, 1080);
        let initial = vec![
            primary.clone(),
            make_virtual_display(1, "B", 1920, 0, 1920, 1080),
        ];
        let changed = vec![primary, make_virtual_display(1, "C", 1920, 0, 1920, 1080)];
        let mut injector = WinSendInputInjector::new(initial.clone());
        assert_eq!(
            injector.plan_pointer(1, bounds(3840), now, PointerIntent::Press, || Ok(
                initial.clone()
            )),
            PointerPlan::Target(DesktopRect::from_display(&initial[1]))
        );
        assert_eq!(
            injector.plan_pointer_with_probe(
                1,
                bounds(3840),
                now,
                PointerIntent::Move,
                |name, rect| name == "B" && rect == DesktopRect::from_display(&initial[1]),
                || panic!("实时核验成功的移动不应重新枚举")
            ),
            PointerPlan::Target(DesktopRect::from_display(&initial[1]))
        );
        assert_eq!(
            injector.plan_pointer(1, bounds(3840), now, PointerIntent::Press, || Ok(
                changed.clone()
            )),
            PointerPlan::Skip
        );
        for _ in 0..2 {
            InputInjector::update_displays(&mut injector, changed.clone());
            assert_eq!(
                injector.plan_pointer(1, bounds(3840), now, PointerIntent::Press, || Ok(
                    changed.clone()
                )),
                PointerPlan::Skip
            );
            assert_eq!(
                injector.plan_pointer(1, bounds(3840), now, PointerIntent::Move, || Ok(
                    changed.clone()
                )),
                PointerPlan::Skip
            );
            assert_eq!(
                injector.plan_pointer(
                    1,
                    bounds(3840),
                    now,
                    PointerIntent::Release { held: true },
                    || Ok(changed.clone())
                ),
                PointerPlan::ReleaseOnly
            );
        }
    }

    /// After an enumeration failure the old rect can no longer be used, keys already pressed must
    /// still release in place, and the next valid check can restore the single display.
    #[test]
    fn failed_enumeration_only_allows_held_release_until_revalidated() {
        let now = Instant::now();
        let primary = make_virtual_display(0, "A", 0, 0, 1920, 1080);
        let mut injector = WinSendInputInjector::new(vec![primary.clone()]);
        let failed = || Err(AppError::Media("DXGI unavailable".into()));
        assert_eq!(
            injector.plan_pointer(0, bounds(3840), now, PointerIntent::Press, failed),
            PointerPlan::Skip
        );
        assert!(injector.take_topology_resync_requested());
        assert_eq!(
            injector.plan_pointer(0, bounds(1920), now, PointerIntent::Move, failed),
            PointerPlan::Skip
        );
        assert_eq!(
            injector.plan_pointer(
                0,
                bounds(1920),
                now,
                PointerIntent::Release { held: false },
                failed
            ),
            PointerPlan::Skip
        );
        assert_eq!(
            injector.plan_pointer(
                0,
                bounds(1920),
                now,
                PointerIntent::Release { held: true },
                failed
            ),
            PointerPlan::ReleaseOnly
        );
        assert_eq!(
            injector.plan_pointer(0, bounds(1920), now, PointerIntent::Press, || Ok(vec![
                primary.clone()
            ])),
            PointerPlan::Target(DesktopRect::from_display(&primary))
        );
    }
}

/// Regression check (review comment 1): two kinds of delayed clicks, number reuse after unplugging
/// a display (A=0,B=1,C=2, and after removing B, C becomes 1) and a number disappearing:
/// they must be checked by stable device name, and when that cannot be confirmed positioned input
/// is paused (returning `None`) and a resync triggered, never clicking C by mistake or falling back
/// to primary display A.
#[test]
fn display_input_cache_blocks_delayed_click_on_reused_or_removed_display_id() {
    use nndesk_media::input::DisplayInputTopologyCache;

    let mut cache = DisplayInputTopologyCache::default();
    let initial = vec![
        DisplayInfo {
            id: 0,
            name: r"\\.\DISPLAY1".to_owned(),
            model_name: Some("A".to_owned()),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
        make_virtual_display(1, r"\\.\DISPLAY2", 1920, 0, 1920, 1080),
        make_virtual_display(2, r"\\.\DISPLAY3", 3840, 0, 1920, 1080),
    ];
    cache.update_displays(initial);

    // After removing B the system re-enumerates: A=0, and C shifts to reuse number 1
    let after_unplug = vec![
        DisplayInfo {
            id: 0,
            name: r"\\.\DISPLAY1".to_owned(),
            model_name: Some("A".to_owned()),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
        make_virtual_display(1, r"\\.\DISPLAY3", 1920, 0, 1920, 1080),
    ];
    cache.reconcile_live_displays(&after_unplug);
    assert!(cache.needs_resync(), "拔屏顺移后必须置位 needs_resync");

    let live_vdesk = VirtualDesktopBounds {
        left: 0,
        top: 0,
        width: 3840,
        height: 1080,
    };
    // 1. Number reuse scenario: a delayed click originally for B (display_id = 1) must be paused,
    //    never landing on C which reuses number 1
    assert_eq!(
        cache.resolve_input_target(1, live_vdesk),
        None,
        "已拔除屏幕 B 的旧编号 1 绝不能被顺移后的 C 顶替"
    );
    // 2. The original C (old client number 2) still maps by stable device name to C's latest
    //    position (1920, 0, 1920, 1080)
    assert_eq!(
        cache.resolve_input_target(2, live_vdesk),
        Some(DesktopRect {
            left: 1920,
            top: 0,
            width: 1920,
            height: 1080,
        })
    );
    // 3. Number fully gone/unknown scenario (display_id = 9): never fall back to primary display A;
    //    pause input and request a resync
    assert!(cache.take_needs_resync());
    assert_eq!(cache.resolve_input_target(9, live_vdesk), None);
    assert!(cache.needs_resync());
}

/// Regression check (review comment 3): with unchanged total desktop bounds (left primary
/// 2560x1440, right secondary top-aligned changing from 1920x1080 to 1920x720,
/// total virtual desktop bounds still 4480x1440), after a single-display mode refresh the
/// split-window controlled secondary display must be positioned exactly by the new height 720.
#[test]
fn display_input_cache_updates_sub_display_height_when_virtual_desktop_bounds_unchanged() {
    use nndesk_media::input::DisplayInputTopologyCache;

    let mut cache = DisplayInputTopologyCache::default();
    cache.update_displays(vec![
        DisplayInfo {
            id: 0,
            name: r"\\.\DISPLAY1".to_owned(),
            model_name: Some("Primary".to_owned()),
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        },
        make_virtual_display(1, r"\\.\DISPLAY2", 2560, 0, 1920, 1080),
    ]);

    let unchanged_vdesk = VirtualDesktopBounds {
        left: 0,
        top: 0,
        width: 4480,
        height: 1440,
    };
    assert!(cache.matches_virtual_desktop(unchanged_vdesk));

    // The right secondary display height changes from 1080 to 720 with total bounds 4480x1440
    // unchanged; the secondary display rect is updated through the single-display live mode refresh
    let updated_rect = DesktopRect {
        left: 2560,
        top: 0,
        width: 1920,
        height: 720,
    };
    assert!(cache.update_target_rect(1, updated_rect));
    assert!(cache.needs_resync());
    assert!(cache.matches_virtual_desktop(unchanged_vdesk));

    let resolved = cache
        .resolve_input_target(1, unchanged_vdesk)
        .expect("sub-display rect");
    assert_eq!(resolved, updated_rect);
    let (vx, vy) = map_normalized_to_virtual_desktop(resolved, unchanged_vdesk, u16::MAX, u16::MAX);
    // The bottom-right corner of the secondary display should map to global virtual desktop y = 719
    // / 1439 ~ 32745 (not ~49139 for the old height 1079)
    let expected_vy = ((719.0 / 1439.0) * f64::from(u16::MAX)).round() as i32;
    assert_eq!(vx, i32::from(u16::MAX));
    assert!((vy - expected_vy).abs() <= 1);
}
