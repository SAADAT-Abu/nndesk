//! Regression tests for splitting a low bitrate across multiple displays with the connection budget
//! shared by the primary and secondary displays.
//!
//! @author kongweiguang

#![cfg(feature = "desktop")]

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, EncodedFrame, EncodedPacketMeta, EncoderConfig,
        PixelFormat, ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::stream::plan_display_budgets;
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::{
    HostMediaConfig, HostMediaRunner,
    pipeline::{host_runner::HostBudgetGate, stream_budget::StreamBudget},
};
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

/// Builds a fixed-format test connection total budget config, so only the share and frame rate sync
/// results of `apply_share` are observed.
fn budget_config(bitrate_kbps: u32, target_fps: u16) -> EncoderConfig {
    EncoderConfig {
        width: 1920,
        height: 1080,
        target_fps,
        bitrate_kbps,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: true,
    }
}

/// When a low total budget is split across several displays, each display's share must be split
/// evenly by budget and the sum must strictly not exceed the connection total.
#[test]
fn multi_display_share_never_exceeds_low_total_budget() {
    for (total_kbps, streams) in [(320u32, 2usize), (320, 3), (320, 5), (512, 5)] {
        let base = budget_config(total_kbps, 60);
        let budget = StreamBudget::new(
            Arc::new(Mutex::new(None::<HostMediaRunner>)),
            Arc::new(Mutex::new(base.clone())),
        );
        let expected_share = total_kbps / streams as u32;
        let mut applied_sum = 0u32;
        for _ in 0..streams {
            let mut cfg = base.clone();
            cfg.width = 1280;
            cfg.height = 720;
            budget.apply_share(&mut cfg, streams);
            assert_eq!(cfg.bitrate_kbps, expected_share);
            assert_eq!(cfg.target_fps, base.target_fps);
            assert_eq!((cfg.width, cfg.height), (1280, 720));
            applied_sum += cfg.bitrate_kbps;
        }
        assert!(
            applied_sum <= total_kbps,
            "总预算 {total_kbps} kbps 分给 {streams} 屏后总和 {applied_sum} kbps 不得超限"
        );
    }
}

/// The encode side budget example must match the domain active stream plan, and paused streams do
/// not take part in the bitrate sum.
#[test]
fn encoder_budget_examples_use_only_active_streams() {
    for (total_kbps, streams, active_streams, expected_per_stream) in [
        (350u32, 5usize, 5usize, 70u32),
        (500, 5, 5, 100),
        (320, 5, 5, 64),
        (256, 5, 4, 64),
        (100, 3, 1, 100),
        (50, 5, 1, 50),
    ] {
        let plan = plan_display_budgets(total_kbps, streams, 60);
        assert_eq!(plan.active_stream_count(), active_streams);
        assert_eq!(plan.primary_bitrate_kbps, expected_per_stream);
        let secondary_sum = plan.secondary_display_budget().map_or(0, |(bitrate, _)| {
            bitrate * plan.active_secondary_count as u32
        });
        assert!(plan.primary_bitrate_kbps + secondary_sum <= total_kbps);
        if active_streams == 1 {
            assert_eq!(plan.secondary_display_budget(), None);
        } else {
            assert_eq!(
                plan.secondary_display_budget(),
                Some((expected_per_stream, 60))
            );
        }
    }
}

/// A zero total budget still means no target is set, and must not be mistaken by a positive floor
/// for a configured bitrate.
#[test]
fn zero_total_budget_keeps_unset_target() {
    let base = budget_config(0, 30);
    let budget = StreamBudget::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::new(Mutex::new(base.clone())),
    );
    let mut cfg = base;
    budget.apply_share(&mut cfg, 3);
    assert_eq!(cfg.bitrate_kbps, 0);
    assert_eq!(cfg.target_fps, 30);
}

/// When an extremely low budget leaves no active secondary display share, the startup config must
/// be marked pending pause, not hand 0 to the encoder to be raised to 64 kbps.
#[test]
fn subordinate_share_marks_paused_streams_on_extreme_budget() {
    let four_active = plan_display_budgets(256, 5, 60);
    assert_eq!(four_active.active_stream_count(), 4);
    assert_eq!(four_active.secondary_display_budget(), Some((64, 60)));

    for (total_kbps, streams) in [(100u32, 3usize), (50, 5)] {
        let plan = plan_display_budgets(total_kbps, streams, 60);
        assert_eq!(plan.primary_bitrate_kbps, total_kbps);
        assert_eq!(plan.active_stream_count(), 1);
        assert_eq!(plan.secondary_display_budget(), None);

        let base = budget_config(total_kbps, 60);
        let budget = StreamBudget::new(
            Arc::new(Mutex::new(None::<HostMediaRunner>)),
            Arc::new(Mutex::new(base.clone())),
        );
        let mut subordinate = base.clone();
        budget.apply_share(&mut subordinate, streams);
        assert_eq!(subordinate.bitrate_kbps, 0);
        assert_eq!(subordinate.target_fps, 60);
    }

    // A single-display call still gives the primary display the full budget and target frame rate
    // exclusively.
    let base = budget_config(100, 60);
    let budget = StreamBudget::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::new(Mutex::new(base.clone())),
    );
    let mut single = base;
    budget.apply_share(&mut single, 1);
    assert_eq!(single.bitrate_kbps, 100);
    assert_eq!(single.target_fps, 60);
}

/// Builds a minimal BGRA frame for pause tests, avoiding dependence on real capture devices.
fn pause_test_frame() -> CapturedFrame {
    let width = 64;
    let height = 64;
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

/// Returns a motion frame on every call and counts it, to prove the capture loop really stops while
/// paused.
struct PauseTestCapturer {
    calls: Arc<AtomicUsize>,
}

impl ScreenCapturer for PauseTestCapturer {
    /// Returns a single virtual display, satisfying the runner's topology query at startup.
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    /// Accepts test display switch commands without accessing real display devices.
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// Counts and returns one motion frame; after pausing the call count must stay unchanged.
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(CaptureOutcome::Frame(pause_test_frame()))
    }
}

/// A capturer that can inject a failure on the first display switch while recording the real
/// attempt count, so the test does not just assert the command has not run yet.
struct SwitchTestCapturer {
    active_display_id: u16,
    fail_next_switch: Arc<AtomicBool>,
    switch_attempts: Arc<AtomicUsize>,
}

impl ScreenCapturer for SwitchTestCapturer {
    /// Returns the initial display and target display 4, satisfying the topology confirmation after
    /// a successful switch.
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![
            DisplayInfo::default(),
            DisplayInfo {
                id: 4,
                ..DisplayInfo::default()
            },
        ])
    }

    /// The first target 4 returns an error without changing the internal ID, and later the same
    /// target succeeds and updates the internal ID.
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let should_fail = display_id == 4 && self.fail_next_switch.swap(false, Ordering::SeqCst);
        let result = if should_fail {
            Err(AppError::Media("注入采集切屏失败".to_owned()))
        } else {
            self.active_display_id = display_id;
            Ok(())
        };
        self.switch_attempts.fetch_add(1, Ordering::SeqCst);
        result
    }

    /// Returns frames carrying the current internal display ID, making it easy to check the capture
    /// side and the shared atomic state together.
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let mut frame = pause_test_frame();
        frame.display_id = self.active_display_id;
        Ok(CaptureOutcome::Frame(frame))
    }
}

/// A capturer where `select_display` returns success but keeps outputting display 0 frames, for
/// verifying real frames finally correct it.
struct SilentFallbackCapturer {
    switch_attempts: Arc<AtomicUsize>,
    capture_epoch: Arc<AtomicUsize>,
    epoch_at_switch: Arc<AtomicUsize>,
    block_capture: Arc<AtomicBool>,
    allow_frame: Arc<AtomicBool>,
}

impl ScreenCapturer for SilentFallbackCapturer {
    /// The topology contains 0 and 4 but not 8, verifying real frame correction and rejection of a
    /// missing target respectively.
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![
            DisplayInfo::default(),
            DisplayInfo {
                id: 4,
                ..DisplayInfo::default()
            },
        ])
    }

    /// Returns success without changing the actual output display, and after returning blocks the
    /// next frame until the test releases it.
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        self.switch_attempts.fetch_add(1, Ordering::SeqCst);
        self.epoch_at_switch
            .store(self.capture_epoch.load(Ordering::SeqCst), Ordering::SeqCst);
        self.block_capture.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Always outputs display_id = 0; the test can control exactly when the first frame after the
    /// switch is released.
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.capture_epoch.fetch_add(1, Ordering::SeqCst);
        if self.block_capture.load(Ordering::SeqCst) {
            while !self.allow_frame.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
        }
        let mut frame = pause_test_frame();
        frame.display_id = 0;
        Ok(CaptureOutcome::Frame(frame))
    }
}

/// A capturer that provides custom desktop pixels on the first frame and stays still afterwards,
/// for the pause/resume pixel regression.
struct StillPixelCapturer {
    sent_real_frame: bool,
}

impl ScreenCapturer for StillPixelCapturer {
    /// Returns the initial display, satisfying the runner startup query.
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    /// Accepts test display switches without accessing real devices.
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// Returns a real desktop of all `0xAB` the first time, then keeps returning `Unchanged`,
    /// forcing the resume path to re-encode the cached still frame.
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if self.sent_real_frame {
            return Ok(CaptureOutcome::Unchanged);
        }
        self.sent_real_frame = true;
        let mut frame = pause_test_frame();
        frame.data.fill(0xAB);
        Ok(CaptureOutcome::Frame(frame))
    }
}

type RecordedFrame = (bool, Vec<u8>);

/// Simulated encoder recording the input pixels and keyframe marker of every encode.
struct PixelRecordingEncoder {
    keyframe_pending: bool,
    frames: Arc<Mutex<Vec<RecordedFrame>>>,
    reconfigurations: Arc<Mutex<Vec<EncoderConfig>>>,
}

impl VideoEncoder for PixelRecordingEncoder {
    /// Declares the test bitstream as H.264.
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    /// The test double does not use hardware encoding.
    fn is_hardware(&self) -> bool {
        false
    }

    /// Records real hot reconfigurations, so the pixel regression can confirm the color command
    /// already landed during the pause.
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.reconfigurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(cfg.clone());
        Ok(())
    }

    /// Records the IDR requested on resume.
    fn request_keyframe(&mut self) {
        self.keyframe_pending = true;
    }

    /// Saves the full input pixels before outputting a minimal Annex-B frame, for asserting the
    /// real desktop rather than a placeholder block.
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let is_keyframe = self.keyframe_pending;
        self.keyframe_pending = false;
        self.frames
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((is_keyframe, frame.data.clone()));
        out.clear();
        out.extend_from_slice(if is_keyframe {
            &[0, 0, 0, 1, 0x65]
        } else {
            &[0, 0, 0, 1, 0x41]
        });
        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: 1,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// Records keyframe requests and encode counts, outputting a minimal Annex-B access unit the
/// packetizing logic can recognize.
struct PauseTestEncoder {
    keyframe_pending: bool,
    keyframe_requests: Arc<AtomicUsize>,
    encode_calls: Arc<AtomicUsize>,
    reconfigure_calls: Arc<AtomicUsize>,
}

impl VideoEncoder for PauseTestEncoder {
    /// Declares the test bitstream as H.264.
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    /// The test double does not use hardware encoding.
    fn is_hardware(&self) -> bool {
        false
    }

    /// Accepts and counts hot reconfiguration commands, for the primary display replacement cache
    /// invalidation regression to observe whether the real media thread received the config.
    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        self.reconfigure_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Records the request and marks the next frame as an IDR, for the resume assertions.
    fn request_keyframe(&mut self) {
        self.keyframe_pending = true;
        self.keyframe_requests.fetch_add(1, Ordering::SeqCst);
    }

    /// Counts encode calls and outputs an IDR or P frame per the pending flag.
    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        self.encode_calls.fetch_add(1, Ordering::SeqCst);
        let is_keyframe = self.keyframe_pending;
        self.keyframe_pending = false;
        out.clear();
        out.extend_from_slice(if is_keyframe {
            &[0, 0, 0, 1, 0x65]
        } else {
            &[0, 0, 0, 1, 0x41]
        });
        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: 1,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// Starts a real media runner for the budget allocation tests, with enough queue capacity for this
/// reconfiguration command so unrelated backpressure does not interfere with assertions.
fn spawn_budget_test_runner(display_id: u16) -> HostMediaRunner {
    spawn_budget_test_runner_with_reconfigure_counter(display_id, Arc::new(AtomicUsize::new(0)))
}

/// Starts a real runner whose reconfiguration count can be observed; the test holds the counter, so
/// it verifies the encoder ran it and not just that the command was queued.
fn spawn_budget_test_runner_with_reconfigure_counter(
    display_id: u16,
    reconfigure_calls: Arc<AtomicUsize>,
) -> HostMediaRunner {
    HostMediaRunner::spawn(
        Box::new(PauseTestCapturer {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        Box::new(PauseTestEncoder {
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            encode_calls: Arc::new(AtomicUsize::new(0)),
            reconfigure_calls,
        }),
        HostMediaConfig {
            initial_display_id: display_id,
            target_fps: 60,
            capture_timeout_ms: 1,
            encoded_queue_depth: 32,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("启动预算分配测试媒体运行器")
}

/// A failed `select_display` must not publish the target display; only after the same target later
/// really succeeds does the shared ID change from 0 to 4.
#[test]
fn select_display_failure_preserves_active_display_id_until_success() {
    let fail_next_switch = Arc::new(AtomicBool::new(true));
    let switch_attempts = Arc::new(AtomicUsize::new(0));
    let mut runner = HostMediaRunner::spawn(
        Box::new(SwitchTestCapturer {
            active_display_id: 0,
            fail_next_switch: Arc::clone(&fail_next_switch),
            switch_attempts: Arc::clone(&switch_attempts),
        }),
        Box::new(PauseTestEncoder {
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            encode_calls: Arc::new(AtomicUsize::new(0)),
            reconfigure_calls: Arc::new(AtomicUsize::new(0)),
        }),
        HostMediaConfig {
            initial_display_id: 0,
            target_fps: 60,
            capture_timeout_ms: 1,
            encoded_queue_depth: 32,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("启动切屏确认测试运行器");
    assert_eq!(runner.active_display_id(), 0);

    runner.switch_display(4).expect("第一次切屏命令应进入队列");
    let deadline = Instant::now() + Duration::from_secs(2);
    while switch_attempts.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(switch_attempts.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        runner.active_display_id(),
        0,
        "select_display 失败后不得把目标屏 4 发布为实际主屏"
    );

    runner.switch_display(4).expect("第二次切屏命令应进入队列");
    let deadline = Instant::now() + Duration::from_secs(2);
    while (switch_attempts.load(Ordering::SeqCst) < 2 || runner.active_display_id() != 4)
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(switch_attempts.load(Ordering::SeqCst) >= 2);
    assert_eq!(
        runner.active_display_id(),
        4,
        "相同目标成功后才允许更新为实际采集显示器"
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("停止切屏确认测试运行器");
}

/// While the capturer returns `Ok(())` for the switch but has not output a target frame yet, the
/// shared ID must never publish the target display early.
#[test]
fn silent_display_fallback_never_publishes_unconfirmed_target() {
    let switch_attempts = Arc::new(AtomicUsize::new(0));
    let capture_epoch = Arc::new(AtomicUsize::new(0));
    let epoch_at_switch = Arc::new(AtomicUsize::new(0));
    let block_capture = Arc::new(AtomicBool::new(false));
    let allow_frame = Arc::new(AtomicBool::new(false));
    let mut runner = HostMediaRunner::spawn(
        Box::new(SilentFallbackCapturer {
            switch_attempts: Arc::clone(&switch_attempts),
            capture_epoch: Arc::clone(&capture_epoch),
            epoch_at_switch: Arc::clone(&epoch_at_switch),
            block_capture: Arc::clone(&block_capture),
            allow_frame: Arc::clone(&allow_frame),
        }),
        Box::new(PauseTestEncoder {
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            encode_calls: Arc::new(AtomicUsize::new(0)),
            reconfigure_calls: Arc::new(AtomicUsize::new(0)),
        }),
        HostMediaConfig {
            initial_display_id: 0,
            target_fps: 60,
            capture_timeout_ms: 1,
            encoded_queue_depth: 32,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("启动静默回退测试运行器");
    runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("运行器应先输出初始真实帧");

    runner
        .switch_display(4)
        .expect("静默回退切屏命令应进入队列");
    let deadline = Instant::now() + Duration::from_secs(2);
    while (switch_attempts.load(Ordering::SeqCst) == 0
        || capture_epoch.load(Ordering::SeqCst) <= epoch_at_switch.load(Ordering::SeqCst))
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        runner.active_display_id(),
        0,
        "select_display 返回 Ok 且尚未收到目标真实帧时，也不得提前发布 4"
    );

    let epoch_before_release = capture_epoch.load(Ordering::SeqCst);
    allow_frame.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(2);
    while capture_epoch.load(Ordering::SeqCst) <= epoch_before_release && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        runner.active_display_id(),
        0,
        "真实帧确认仍为 0，目标 4 全程都不得出现在共享实际 ID 中"
    );

    runner
        .switch_display(8)
        .expect("缺失目标的切屏命令应进入队列");
    let deadline = Instant::now() + Duration::from_secs(2);
    while (switch_attempts.load(Ordering::SeqCst) < 2
        || capture_epoch.load(Ordering::SeqCst) <= epoch_at_switch.load(Ordering::SeqCst))
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        runner.active_display_id(),
        0,
        "select_display 即使返回 Ok，拓扑中缺失的目标 8 也不得写入"
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("停止静默回退测试运行器");
}

/// A budget pause must not clear the real desktop still frame; after resuming with continuous
/// Unchanged, the IDR must still carry the original `0xAB` pixels.
#[test]
fn budget_resume_reencodes_real_desktop_pixels_not_placeholder() {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let mut runner = HostMediaRunner::spawn(
        Box::new(StillPixelCapturer {
            sent_real_frame: false,
        }),
        Box::new(PixelRecordingEncoder {
            keyframe_pending: false,
            frames: Arc::clone(&frames),
            reconfigurations: Arc::new(Mutex::new(Vec::new())),
        }),
        HostMediaConfig {
            initial_display_id: 0,
            target_fps: 60,
            capture_timeout_ms: 1,
            encoded_queue_depth: 32,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("启动静帧像素测试运行器");
    let deadline = Instant::now() + Duration::from_secs(2);
    while frames.lock().unwrap_or_else(|p| p.into_inner()).is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    assert!(!frames.lock().unwrap_or_else(|p| p.into_inner()).is_empty());

    runner.set_budget_paused(true);
    thread::sleep(Duration::from_millis(100));
    let paused_count = frames.lock().unwrap_or_else(|p| p.into_inner()).len();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        frames.lock().unwrap_or_else(|p| p.into_inner()).len(),
        paused_count,
        "paused 期间不得继续编码"
    );

    runner.set_budget_paused(false);
    let deadline = Instant::now() + Duration::from_secs(2);
    while frames.lock().unwrap_or_else(|p| p.into_inner()).len() <= paused_count
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(2));
    }
    let (is_idr, pixels) = frames.lock().unwrap_or_else(|p| p.into_inner())[paused_count].clone();
    assert!(is_idr, "恢复后的首个缓存重编帧必须是 IDR");
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel == &[0xAB; 4]),
        "恢复后的 IDR 必须保留原始 0xAB 桌面像素"
    );
    assert!(
        !pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel == &[24, 26, 30, 255]),
        "恢复后不得输出暗色占位块"
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("停止静帧像素测试运行器");
}

/// When the real primary display ID is not part of the secondary display ordering, the
/// authoritative snapshot must still put the primary first and pause exactly the 4th secondary
/// display at 256 kbps.
#[test]
fn rebalance_with_primary_returns_ordered_authoritative_assignment() {
    let base = budget_config(256, 60);
    let budget = StreamBudget::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::new(Mutex::new(base)),
    );
    let runners: Vec<_> = (0..4).map(spawn_budget_test_runner).collect();
    let mut configs: Vec<_> = (0..4).map(|_| budget_config(256, 60)).collect();
    let others: Vec<_> = runners
        .iter()
        .zip(configs.iter_mut())
        .enumerate()
        .map(|(index, (runner, current))| (index as u16, runner, current))
        .collect();

    let assignment = budget.rebalance_with_primary(4, others.into_iter());
    assert_eq!(assignment.total_bitrate_kbps, 256);
    assert_eq!(assignment.primary_display_id, 4);
    assert_eq!(assignment.active_display_ids, vec![4, 0, 1, 2]);
    assert_eq!(assignment.paused_display_ids, vec![3]);
    assert_eq!(assignment.primary_bitrate_kbps, 64);
    assert_eq!(assignment.secondary_bitrate_kbps, 64);
    assert!(runners[..3].iter().all(|runner| !runner.is_budget_paused()));
    assert!(runners[3].is_budget_paused());
    assert_eq!(configs[3].bitrate_kbps, 0);
}

/// A failed reconfigure of a planned active secondary display must also enter paused, and the same
/// ID may appear only once in the returned list.
#[test]
fn rebalance_with_primary_records_reconfigure_failure_as_paused() {
    let base = budget_config(320, 60);
    let budget = StreamBudget::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::new(Mutex::new(base)),
    );
    let mut runner = spawn_budget_test_runner(7);
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("关闭用于注入重配失败的运行器");
    let mut current = budget_config(320, 60);
    let others = vec![(7, &runner, &mut current)];

    let assignment = budget.rebalance_with_primary(4, others.into_iter());
    assert_eq!(assignment.active_display_ids, vec![4]);
    assert_eq!(assignment.paused_display_ids, vec![7]);
    assert_eq!(
        assignment
            .paused_display_ids
            .iter()
            .filter(|&&display_id| display_id == 7)
            .count(),
        1
    );
    assert_eq!(assignment.secondary_bitrate_kbps, 160);
    assert!(runner.is_budget_paused());
}

/// The old primary display cache must be invalidated even when it matches the new primary's target
/// config, or the replacement instance would never receive the existing share.
#[test]
fn invalidate_applied_reconfigures_replacement_primary_with_cached_share() {
    let primary = Arc::new(Mutex::new(None::<HostMediaRunner>));
    let old_calls = Arc::new(AtomicUsize::new(0));
    *primary.lock().unwrap_or_else(|p| p.into_inner()) = Some(
        spawn_budget_test_runner_with_reconfigure_counter(0, Arc::clone(&old_calls)),
    );
    let budget = StreamBudget::new(
        Arc::clone(&primary),
        Arc::new(Mutex::new(budget_config(75, 60))),
    );

    budget.rebalance_with_primary(0, std::iter::empty());
    assert_eq!(old_calls.load(Ordering::SeqCst), 0);

    let new_calls = Arc::new(AtomicUsize::new(0));
    let new_runner = spawn_budget_test_runner_with_reconfigure_counter(0, Arc::clone(&new_calls));
    let old_runner = primary
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .replace(new_runner);
    if let Some(mut old_runner) = old_runner {
        old_runner
            .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .expect("关闭旧主屏运行器");
    }

    budget.rebalance_with_primary(0, std::iter::empty());
    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        new_calls.load(Ordering::SeqCst),
        0,
        "未失效时旧缓存应仍抑制重复下发，以凸显替换场景的根因"
    );

    budget.invalidate_applied();
    budget.rebalance_with_primary(0, std::iter::empty());
    let deadline = Instant::now() + Duration::from_secs(2);
    while new_calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        new_calls.load(Ordering::SeqCst),
        1,
        "失效后新主屏必须实际执行一次相同的 75 kbps 重配"
    );

    let new_runner = primary.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(mut new_runner) = new_runner {
        new_runner
            .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .expect("关闭新主屏运行器");
    }
}

/// While paused there must be no capture, encoding or keepalive output; after resuming a new IDR
/// must be produced instead of continuing the old P frame chain.
#[test]
fn budget_pause_stops_frames_and_resume_requests_idr() {
    let capture_calls = Arc::new(AtomicUsize::new(0));
    let encode_calls = Arc::new(AtomicUsize::new(0));
    let keyframe_requests = Arc::new(AtomicUsize::new(0));
    let mut runner = HostMediaRunner::spawn(
        Box::new(PauseTestCapturer {
            calls: Arc::clone(&capture_calls),
        }),
        Box::new(PauseTestEncoder {
            keyframe_pending: false,
            keyframe_requests: Arc::clone(&keyframe_requests),
            encode_calls: Arc::clone(&encode_calls),
            reconfigure_calls: Arc::new(AtomicUsize::new(0)),
        }),
        HostMediaConfig {
            target_fps: 60,
            capture_timeout_ms: 1,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("启动暂停测试媒体运行器");

    runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("运行器应先输出首帧");
    runner.set_budget_paused(true);
    assert!(runner.is_budget_paused());
    thread::sleep(Duration::from_millis(150));
    while runner.encoded_receiver().try_recv().is_ok() {}

    let paused_capture_calls = capture_calls.load(Ordering::SeqCst);
    let paused_encode_calls = encode_calls.load(Ordering::SeqCst);
    thread::sleep(Duration::from_millis(180));
    assert_eq!(capture_calls.load(Ordering::SeqCst), paused_capture_calls);
    assert_eq!(encode_calls.load(Ordering::SeqCst), paused_encode_calls);
    assert!(
        runner.encoded_receiver().try_recv().is_err(),
        "paused 期间不得输出运动帧或静帧保活包"
    );

    let requests_before_resume = keyframe_requests.load(Ordering::SeqCst);
    runner.set_budget_paused(false);
    assert!(!runner.is_budget_paused());
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_resume_idr = false;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(packet) = runner.encoded_receiver().recv_timeout(remaining) else {
            break;
        };
        if packet
            .header
            .frame_flags()
            .is_ok_and(nndesk_protocol::FrameFlags::is_key_frame)
        {
            saw_resume_idr = true;
            break;
        }
    }
    assert!(saw_resume_idr, "恢复预算后首个有效恢复帧必须为 IDR");
    assert!(keyframe_requests.load(Ordering::SeqCst) > requests_before_resume);
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("停止暂停测试媒体运行器");
}

/// After a secondary display pending rebuild is excluded at planning, the remaining eligible
/// secondary displays get the active slots, and multiple reconfiguration rounds do not restore it.
#[test]
fn ineligible_secondary_never_recovers_and_active_budget_is_reallocated() {
    let budget = StreamBudget::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::new(Mutex::new(budget_config(350, 60))),
    );
    let mut runners: Vec<_> = (1..=3).map(spawn_budget_test_runner).collect();
    let mut configs: Vec<_> = (1..=3).map(|_| budget_config(350, 60)).collect();
    runners[0].set_budget_paused(true);

    for _ in 0..3 {
        let others: Vec<_> = runners
            .iter()
            .zip(configs.iter_mut())
            .enumerate()
            .map(|(index, (runner, current))| (index as u16 + 1, runner, current, index != 0))
            .collect();
        let assignment = budget.rebalance_with_primary_and_eligibility(0, others.into_iter());
        assert_eq!(assignment.active_display_ids, vec![0, 2, 3]);
        assert_eq!(assignment.paused_display_ids, vec![1]);
        assert_eq!(assignment.primary_bitrate_kbps, 116);
        assert_eq!(assignment.secondary_bitrate_kbps, 116);
        assert!(runners[0].is_budget_paused());
        assert!(!runners[1].is_budget_paused());
        assert!(!runners[2].is_budget_paused());
    }

    for runner in &mut runners {
        runner
            .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .expect("停止资格排除测试运行器");
    }
}

/// When only Chroma/bit depth changes during a pause, the real BGRA still frame must be kept, and
/// the resume IDR must not degrade into a dark placeholder frame.
#[test]
fn color_reconfigure_while_paused_preserves_real_desktop_pixels() {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let reconfigurations = Arc::new(Mutex::new(Vec::new()));
    let mut runner = HostMediaRunner::spawn(
        Box::new(StillPixelCapturer {
            sent_real_frame: false,
        }),
        Box::new(PixelRecordingEncoder {
            keyframe_pending: false,
            frames: Arc::clone(&frames),
            reconfigurations: Arc::clone(&reconfigurations),
        }),
        HostMediaConfig {
            initial_display_id: 0,
            target_fps: 60,
            capture_timeout_ms: 1,
            encoded_queue_depth: 32,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("启动色彩重配静帧测试运行器");
    let deadline = Instant::now() + Duration::from_secs(2);
    while frames.lock().unwrap_or_else(|p| p.into_inner()).is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    assert!(!frames.lock().unwrap_or_else(|p| p.into_inner()).is_empty());

    let mut initial = budget_config(500, 60);
    initial.width = 64;
    initial.height = 64;
    runner
        .reconfigure(initial.clone())
        .expect("建立 YUV420/8-bit 旧 shape");
    let deadline = Instant::now() + Duration::from_secs(2);
    while reconfigurations
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_empty()
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        reconfigurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len(),
        1
    );

    runner.set_budget_paused(true);
    thread::sleep(Duration::from_millis(100));
    let paused_count = frames.lock().unwrap_or_else(|p| p.into_inner()).len();
    let mut color = initial;
    color.chroma = ChromaSubsampling::Yuv444;
    color.color_depth = ColorDepth::Bit10;
    runner
        .reconfigure(color.clone())
        .expect("暂停期间下发纯色彩重配");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !reconfigurations
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|cfg| cfg.chroma == ChromaSubsampling::Yuv444 && cfg.color_depth == ColorDepth::Bit10)
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        frames.lock().unwrap_or_else(|p| p.into_inner()).len(),
        paused_count,
        "暂停期间色彩重配不得编码或清空后补占位帧"
    );

    runner.set_budget_paused(false);
    let deadline = Instant::now() + Duration::from_secs(2);
    while frames.lock().unwrap_or_else(|p| p.into_inner()).len() <= paused_count
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(2));
    }
    let recorded = frames.lock().unwrap_or_else(|p| p.into_inner());
    assert!(recorded.len() > paused_count, "恢复后必须重新编码缓存静帧");
    let (is_idr, pixels) = recorded[paused_count].clone();
    drop(recorded);
    assert!(is_idr, "色彩变化后的恢复首帧必须是 IDR");
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel == &[0xAB; 4]),
        "纯色彩重配后必须重编原始 0xAB 桌面"
    );
    assert!(
        !pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel == &[24, 26, 30, 255]),
        "纯色彩重配不得清成暗色占位静帧"
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("停止色彩重配静帧测试运行器");
}

/// Test encoder whose first frame encode can block, with later calls outputting a different marker,
/// to precisely recognize an old IDR across generations.
struct BlockingFirstEncoder {
    entered: Arc<AtomicBool>,
    release: Arc<(Mutex<bool>, Condvar)>,
    calls: usize,
}

impl VideoEncoder for BlockingFirstEncoder {
    /// Declares the test bitstream as H.264.
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    /// The test double does not declare hardware acceleration.
    fn is_hardware(&self) -> bool {
        false
    }

    /// The test does not care about hot reconfiguration, keeping the encode blocking semantics
    /// unchanged.
    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    /// Every test packet is an IDR, and clean resume packets must also satisfy the keyframe
    /// assertion.
    fn request_keyframe(&mut self) {}

    /// The first call blocks until the test releases it, marking the old packet 1 and later new
    /// generation packets 2.
    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let call = self.calls;
        self.calls += 1;
        if call == 0 {
            self.entered.store(true, Ordering::SeqCst);
            let (lock, changed) = &*self.release;
            let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !*released {
                released = changed.wait(released).unwrap_or_else(|p| p.into_inner());
            }
        }
        out.clear();
        out.extend_from_slice(&[0, 0, 0, 1, 0x65, if call == 0 { 1 } else { 2 }]);
        Ok(EncodedPacketMeta {
            is_keyframe: true,
            encode_time_us: 1,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// Releases the blocked encode even on panic, so the media thread does not linger in the test
/// process.
struct ReleaseFirstEncodeOnDrop(Arc<(Mutex<bool>, Condvar)>);

impl Drop for ReleaseFirstEncodeOnDrop {
    /// Wakes the first frame encode whatever the assertion result.
    fn drop(&mut self) {
        let (lock, changed) = &*self.0;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        changed.notify_all();
    }
}

/// An in-flight old IDR crossing a pause/resume boundary must be dropped before dispatch, so the
/// first packet in the output queue can only be a clean new generation IDR.
#[test]
fn in_flight_idr_is_dropped_across_budget_generation_boundary() {
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let _release_guard = ReleaseFirstEncodeOnDrop(Arc::clone(&release));
    let mut runner = HostMediaRunner::spawn(
        Box::new(PauseTestCapturer {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        Box::new(BlockingFirstEncoder {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            calls: 0,
        }),
        HostMediaConfig {
            initial_display_id: 0,
            target_fps: 60,
            capture_timeout_ms: 1,
            encoded_queue_depth: 32,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("启动跨代次阻塞编码测试运行器");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !entered.load(Ordering::SeqCst) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        entered.load(Ordering::SeqCst),
        "首帧 IDR 必须进入阻塞编码点"
    );

    runner.set_budget_paused(true);
    runner.set_budget_paused(false);
    {
        let (lock, changed) = &*release;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        changed.notify_all();
    }
    let packet = runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("恢复后必须收到新代次 IDR");
    assert!(
        packet
            .header
            .frame_flags()
            .is_ok_and(nndesk_protocol::FrameFlags::is_key_frame),
        "恢复后首个有效包必须是 IDR"
    );
    assert_eq!(
        packet.payload,
        vec![0, 0, 0, 1, 0x65, 2],
        "跨边界旧 IDR 不得出现在 encoded_rx，首包只能是新代次标记 2"
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("停止跨代次阻塞编码测试运行器");
}

/// When pause/resume happens after encoding completes and before commit, the old generation must
/// not send the IDR or reserve a frame sequence.
#[test]
fn commit_if_generation_rejects_stale_idr_after_pause_resume() {
    let gate = HostBudgetGate {
        paused: Arc::new(AtomicBool::new(false)),
        generation: Arc::new(AtomicU64::new(0)),
        min_active_seq: Arc::new(AtomicU64::new(0)),
    };
    let expected_generation = gate.generation();
    let next_frame_seq = Arc::new(AtomicU64::new(7));
    let (encoded_tx, encoded_rx) = crossbeam_channel::bounded::<EncodedFrame>(1);
    let _sender_keepalive = encoded_tx.clone();
    let (encode_done_tx, encode_done_rx) = crossbeam_channel::bounded::<()>(0);
    let (allow_commit_tx, allow_commit_rx) = crossbeam_channel::bounded::<()>(0);
    let worker_gate = gate.clone();
    let worker_next_seq = Arc::clone(&next_frame_seq);
    let worker = thread::spawn(move || {
        let mut frame_seq = 7u64;
        // Encode completion only means the product is ready; the formal commit must wait for the
        // main thread to finish the concurrent transition.
        encode_done_tx.send(()).expect("通知编码完成");
        allow_commit_rx.recv().expect("等待提交放行");
        let outcome = worker_gate.commit_if_generation(expected_generation, || {
            let header = VideoFrameHeader::new(
                frame_seq,
                1,
                0,
                WireVideoCodec::from_domain(VideoCodecKind::H264),
                FrameFlags::empty().with(FrameFlags::KEY_FRAME),
                2,
            );
            frame_seq = frame_seq.saturating_add(1);
            worker_next_seq.store(frame_seq, Ordering::Release);
            encoded_tx
                .try_send(EncodedFrame {
                    header,
                    payload: vec![0x65, 1],
                })
                .expect("旧代次一旦错误提交，测试通道必须可写");
        });
        (outcome, frame_seq)
    });

    encode_done_rx.recv().expect("等待编码完成屏障");
    gate.set_paused(true, || next_frame_seq.load(Ordering::Acquire), || {});
    gate.set_paused(false, || next_frame_seq.load(Ordering::Acquire), || {});
    allow_commit_tx.send(()).expect("放行过期提交");
    let (outcome, frame_seq) = worker.join().expect("等待过期提交线程");
    assert!(outcome.is_none(), "跨 pause/resume 的旧代次必须拒绝提交");
    assert_eq!(frame_seq, 7, "被拒绝的旧 IDR 不得预留帧序号");
    assert_eq!(next_frame_seq.load(Ordering::Acquire), 7);
    assert!(encoded_rx.is_empty(), "过期 IDR 不得进入 encoded_rx");
    assert_eq!(gate.generation(), expected_generation + 1);
    assert_eq!(gate.min_active_seq.load(Ordering::Acquire), 7);

    // The new generation control commit must succeed, so the test cannot pass falsely because the
    // channel or header construction itself broke.
    let mut current_seq = frame_seq;
    let current_generation = gate.generation();
    let current_next_seq = Arc::clone(&next_frame_seq);
    let outcome = gate.commit_if_generation(current_generation, || {
        let header = VideoFrameHeader::new(
            current_seq,
            2,
            0,
            WireVideoCodec::from_domain(VideoCodecKind::H264),
            FrameFlags::empty().with(FrameFlags::KEY_FRAME),
            2,
        );
        current_seq = current_seq.saturating_add(1);
        current_next_seq.store(current_seq, Ordering::Release);
        _sender_keepalive
            .try_send(EncodedFrame {
                header,
                payload: vec![0x65, 2],
            })
            .expect("新代次对照 IDR 必须可发送");
    });
    assert!(outcome.is_some());
    let packet = encoded_rx.recv().expect("读取新代次对照 IDR");
    assert_eq!(packet.header.frame_seq, 7);
    assert_eq!(packet.payload, vec![0x65, 2]);
    assert_eq!(current_seq, 8);
}
