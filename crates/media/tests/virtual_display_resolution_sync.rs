//! Bug #1 回归测试：虚拟显示器分辨率同步、DXGI/DEVMODE 几何交叉核验、
//! 轮询落稳状态机、`SendInput` 虚拟桌面边界失配自愈对齐与 `HostMediaRunner` 实际采集尺寸上报。
//!
//! @author kongweiguang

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
        DesktopRect, VirtualDesktopBounds, cached_topology_matches_virtual_desktop,
        map_normalized_to_virtual_desktop, resolve_display_rect_aligned,
    },
};

/// 构造用于单测的虚拟显示器快照条目。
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

/// 回归验证：当 DXGI `DesktopCoordinates` 残留虚拟屏切换前的大尺寸 `3456x2234`，
/// 而 GDI `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)` 已回落为 `1920x1080` 时，
/// 必须立即采用 `DEVMODEW` 的真实当前尺寸；同时保留非 DPI 感知下的缩小逻辑坐标。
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
    // DPI 缩放 150% 下逻辑坐标 1280x720 <= 物理 1920x1080，不应被覆盖。
    assert_eq!(
        resolve_dxgi_output_geometry((0, 0, 1280, 720), Some((0, 0, 1920, 1080))),
        (0, 0, 1280, 720)
    );
    assert_eq!(
        resolve_dxgi_output_geometry((0, 0, 2560, 1440), None),
        (0, 0, 2560, 1440)
    );
}

/// 回归验证：`VirtualDisplaySettleTracker` 吸收 MttVDD `RELOAD_DRIVER` 期间 `3456x2234 -> 1920x1080`
/// 的瞬态抖动，仅在连续 2 轮观测到稳定 `1920x1080` 时返回已落稳。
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

/// 回归验证：复现 Bug #1（1920x1080 主屏 + 实际 1920x1080 扩展虚拟屏被误缓存为 3456x2234），
/// 确认边界失配检测命中且 `resolve_display_rect_aligned` 消除 1.80x~2.06x 右下角线性鼠标漂移。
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

    // 扩展屏中心点 (0.5, 0.5) 映射到 3840x1080 虚拟桌面应落在 x=75% (49151)、y=50% (32768)，零 1.8x/2.06x 漂移。
    let (vx, vy) = map_normalized_to_virtual_desktop(aligned, live_vdesk, 32_768, 32_768);
    assert!((vx - 49_156).abs() <= 16, "expected ~49156, got {vx}");
    assert!((vy - 32_768).abs() <= 16, "expected ~32768, got {vy}");

    // 单屏缓存过期（3456x2234 vs 实时 1920x1080）也必须直接对齐至 live_vdesk。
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

/// 回归验证：分辨率漂移判定正确识别 3456x2234 vs 1920x1080，且忽略 1px 奇偶对齐差异。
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

/// 回归验证：`HostMediaRunner::captured_display_dimensions` 原子上报真实采集帧的 `(display_id, width, height)`，
/// 供宿主机控制面在虚拟屏发生静默分辨率回退时触发拓扑自愈广播。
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

/// 回归验证（评审意见 1）：拔屏后编号复用（A=0,B=1,C=2 拔除 B 后 C 变为 1）与编号消失两种延迟点击：
/// 必须按稳定设备名核对，无法确认时暂停定位输入（返回 `None`）并触发重同步，绝不误点 C 或回退主屏 A。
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

    // 移除 B 后，系统重枚举：A=0，C 顺移复用编号 1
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
    // 1. 编号复用场景：延迟到达的原 B 点击（display_id = 1）必须被暂停，绝不能落到复用编号 1 的 C 上
    assert_eq!(
        cache.resolve_input_target(1, live_vdesk),
        None,
        "已拔除屏幕 B 的旧编号 1 绝不能被顺移后的 C 顶替"
    );
    // 2. 原 C（客户端旧编号 2）按稳定设备名仍映射到 C 最新位置 (1920, 0, 1920, 1080)
    assert_eq!(
        cache.resolve_input_target(2, live_vdesk),
        Some(DesktopRect {
            left: 1920,
            top: 0,
            width: 1920,
            height: 1080,
        })
    );
    // 3. 编号完全消失/未知场景（display_id = 9）：绝不回退主屏 A，暂停输入并要求重同步
    assert!(cache.take_needs_resync());
    assert_eq!(cache.resolve_input_target(9, live_vdesk), None);
    assert!(cache.needs_resync());
}

/// 回归验证（评审意见 3）：桌面总边界不变场景（左主屏 2560x1440，右副屏顶边对齐从 1920x1080 变为 1920x720，
/// 虚拟桌面总边界仍为 4480x1440）下，单屏模式刷新后分窗控制副屏必须按新高度 720 精准定位。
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

    // 右侧副屏高度从 1080 变为 720，总边界 4480x1440 不变；通过单屏实时模式刷新更新副屏矩形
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
    // 副屏右下角应映射到全局虚拟桌面 y = 719 / 1439 ≈ 32745（而非旧高度 1079 对应的 ~49139）
    let expected_vy = ((719.0 / 1439.0) * f64::from(u16::MAX)).round() as i32;
    assert_eq!(vx, i32::from(u16::MAX));
    assert!((vy - expected_vy).abs() <= 1);
}
