//! 主副屏共享连接预算的低码率多屏分摊回归测试。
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

/// 构造固定格式的测试连接总预算配置，便于只观察 `apply_share` 的份额与帧率同步结果。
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

/// 低总预算分给多屏时，每屏份额必须按预算均分且总和严格不超过连接总量。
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

/// 编码侧预算示例必须与领域活跃流计划一致，暂停流不参与码率求和。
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

/// 零总预算仍表示未设置目标，不能被正数地板误当作已配置码率。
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

/// 极端低预算没有活跃副屏份额时，启动配置必须标记为待暂停，不能把 0 误交给编码器后抬到 64 kbps。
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

    // 单屏调用仍按主屏独占全额预算与目标帧率。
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

/// 构造暂停测试使用的最小 BGRA 帧，避免真实采集设备依赖。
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

/// 每次调用均返回运动帧并计数，用于证明 paused 期间采集循环确实停止。
struct PauseTestCapturer {
    calls: Arc<AtomicUsize>,
}

impl ScreenCapturer for PauseTestCapturer {
    /// 返回单个虚拟显示器，满足运行器启动时的拓扑查询。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    /// 接受测试切屏命令而不访问真实显示设备。
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// 计数并返回一帧运动画面，暂停后调用次数必须保持不变。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(CaptureOutcome::Frame(pause_test_frame()))
    }
}

/// 第一次切屏可注入失败的采集器，同时记录真实尝试次数，避免测试只断言命令尚未执行。
struct SwitchTestCapturer {
    active_display_id: u16,
    fail_next_switch: Arc<AtomicBool>,
    switch_attempts: Arc<AtomicUsize>,
}

impl ScreenCapturer for SwitchTestCapturer {
    /// 返回初始显示器和目标显示器 4，满足成功切换后的拓扑确认。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![
            DisplayInfo::default(),
            DisplayInfo {
                id: 4,
                ..DisplayInfo::default()
            },
        ])
    }

    /// 首次目标 4 返回错误且不改内部 ID，后续相同目标成功并更新内部 ID。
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

    /// 返回带当前内部显示器 ID 的帧，方便同时核对采集侧与共享原子状态。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let mut frame = pause_test_frame();
        frame.display_id = self.active_display_id;
        Ok(CaptureOutcome::Frame(frame))
    }
}

/// `select_display` 返回成功但持续输出 0 帧的采集器，用于验证真实帧最终纠偏。
struct SilentFallbackCapturer {
    switch_attempts: Arc<AtomicUsize>,
    capture_epoch: Arc<AtomicUsize>,
    epoch_at_switch: Arc<AtomicUsize>,
    block_capture: Arc<AtomicBool>,
    allow_frame: Arc<AtomicBool>,
}

impl ScreenCapturer for SilentFallbackCapturer {
    /// 拓扑中包含 0 和 4 但不包含 8，分别验证真实帧纠偏与缺失目标拒绝。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![
            DisplayInfo::default(),
            DisplayInfo {
                id: 4,
                ..DisplayInfo::default()
            },
        ])
    }

    /// 返回成功但不改变实际输出屏，并在返回后阻塞下一帧直至测试放行。
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        self.switch_attempts.fetch_add(1, Ordering::SeqCst);
        self.epoch_at_switch
            .store(self.capture_epoch.load(Ordering::SeqCst), Ordering::SeqCst);
        self.block_capture.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// 始终输出 display_id = 0；切换后的首帧可由测试精确控制何时放行。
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

/// 首帧提供自定义桌面像素、之后持续静止的采集器，用于暂停恢复像素回归。
struct StillPixelCapturer {
    sent_real_frame: bool,
}

impl ScreenCapturer for StillPixelCapturer {
    /// 返回初始显示器，满足 runner 启动查询。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    /// 接受测试切屏而不访问真实设备。
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// 第一次返回全 `0xAB` 真实桌面，之后持续 `Unchanged`，强制恢复路径重编缓存静帧。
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

/// 记录每次编码输入像素与关键帧标记的模拟编码器。
struct PixelRecordingEncoder {
    keyframe_pending: bool,
    frames: Arc<Mutex<Vec<RecordedFrame>>>,
    reconfigurations: Arc<Mutex<Vec<EncoderConfig>>>,
}

impl VideoEncoder for PixelRecordingEncoder {
    /// 声明测试码流为 H.264。
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    /// 测试替身不使用硬件编码。
    fn is_hardware(&self) -> bool {
        false
    }

    /// 记录真实热重配，像素回归可在暂停期间确认色彩命令已经落地。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.reconfigurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(cfg.clone());
        Ok(())
    }

    /// 记录恢复时请求的 IDR。
    fn request_keyframe(&mut self) {
        self.keyframe_pending = true;
    }

    /// 在输出最小 Annex-B 帧前保存完整输入像素，供断言真实桌面而非占位块。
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

/// 记录关键帧请求与编码次数，并输出可被分包逻辑识别的最小 Annex-B 访问单元。
struct PauseTestEncoder {
    keyframe_pending: bool,
    keyframe_requests: Arc<AtomicUsize>,
    encode_calls: Arc<AtomicUsize>,
    reconfigure_calls: Arc<AtomicUsize>,
}

impl VideoEncoder for PauseTestEncoder {
    /// 声明测试码流为 H.264。
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    /// 测试替身不使用硬件编码。
    fn is_hardware(&self) -> bool {
        false
    }

    /// 接受热重配命令并计数，供主屏替换缓存失效回归观察真实媒体线程是否收到配置。
    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        self.reconfigure_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// 记录请求并标记下一帧为 IDR，供恢复断言使用。
    fn request_keyframe(&mut self) {
        self.keyframe_pending = true;
        self.keyframe_requests.fetch_add(1, Ordering::SeqCst);
    }

    /// 计数编码调用并按 pending 标志输出 IDR 或 P 帧。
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

/// 启动预算分配测试用的真实媒体 runner，队列容量留足本次重配命令，避免无关背压干扰断言。
fn spawn_budget_test_runner(display_id: u16) -> HostMediaRunner {
    spawn_budget_test_runner_with_reconfigure_counter(display_id, Arc::new(AtomicUsize::new(0)))
}

/// 启动可观察重配次数的真实 runner；计数器由测试持有，避免只验证命令入队而未验证编码器执行。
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

/// `select_display` 失败不得发布目标屏；只有后续同一目标真实成功后，共享 ID 才从 0 变为 4。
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

/// 采集器对切屏返回 `Ok(())` 但尚未输出目标帧时，共享 ID 全程不得提前发布目标屏。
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

/// 预算暂停不得清空真实桌面静帧；持续 Unchanged 恢复后，IDR 仍必须携带原始 `0xAB` 像素。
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

/// 真实主屏 ID 不参与副屏排序时，权威快照仍必须主屏置首，并在 256 kbps 下精确暂停第 4 个副屏。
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

/// 计划活跃副屏的 reconfigure 失败也必须进入 paused，且同一 ID 在返回列表中只能出现一次。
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

/// 旧主屏缓存即使与新主屏目标配置相同也必须失效，否则替换后的实例永远收不到已有份额。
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

/// paused 期间不得采集、编码或输出保活帧；恢复后必须产生新 IDR 而非继续旧 P 帧链。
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

/// 待重建副屏在计划阶段排除后，其余合格副屏获得活跃名额，且多轮重配不会恢复它。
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

/// 暂停期间仅改变 Chroma/位深时必须保留真实 BGRA 静帧，恢复 IDR 不得退化成暗色占位帧。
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

/// 首帧编码可阻塞的测试编码器，后续调用输出不同标记，以便精确识别跨代次旧 IDR。
struct BlockingFirstEncoder {
    entered: Arc<AtomicBool>,
    release: Arc<(Mutex<bool>, Condvar)>,
    calls: usize,
}

impl VideoEncoder for BlockingFirstEncoder {
    /// 测试码流声明为 H.264。
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    /// 测试替身不声明硬件加速。
    fn is_hardware(&self) -> bool {
        false
    }

    /// 测试不关注热重配，保持编码阻塞语义不变。
    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    /// 所有测试包均为 IDR，恢复干净包也必须满足关键帧断言。
    fn request_keyframe(&mut self) {}

    /// 首次调用阻塞至测试放行，旧包标记 1，后续新代次包标记 2。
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

/// panic 时也放行阻塞编码，避免测试进程滞留媒体线程。
struct ReleaseFirstEncodeOnDrop(Arc<(Mutex<bool>, Condvar)>);

impl Drop for ReleaseFirstEncodeOnDrop {
    /// 无论断言结果如何都唤醒首帧编码。
    fn drop(&mut self) {
        let (lock, changed) = &*self.0;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        changed.notify_all();
    }
}

/// 跨暂停恢复边界的在途旧 IDR 必须在 dispatch 前丢弃，输出队列首包只能是新代次干净 IDR。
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

/// 编码完成后、提交前发生 pause/resume 时，旧代次不得发送 IDR 或预留帧序号。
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
        // 编码完成仅表示产物已准备好；正式提交必须等待主线程完成并发转换。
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

    // 新代次对照提交必须成功，避免测试因通道或头部构造本身失效而假绿。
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
