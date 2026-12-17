//! Wave 3 macOS VideoToolbox 编码提速策略、0.5s/1.35x 突发码率上限、144Hz 分数帧率单调相位抽帧、
//! JIT 2ms 第二帧延迟投递调度器以及 Metal 面积平均缩小与光标坐标对齐跨平台回归测试。
//!
//! 本测试文件无任何平台 `cfg` 门控，可在 Windows / Linux / macOS 三端 100% 编译运行。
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

/// 验证低延迟速率控制策略矩阵：
/// - 仅对 H.264 且像素总数 `<= 2560 * 1600` 开启 `EnableLowLatencyRateControl`；
/// - Apple Silicon / Intel 下 HEVC 全分辨率禁用低延迟码控（消除 4K HEVC ~24ms 慢 2.4 倍瓶颈）；
/// - 4K H.264（`3840x2160 > 2560x1600`）关闭低延迟码控并走 `flush_each_frame` 零帧积压模式。
#[test]
fn low_latency_rate_control_matrix_disables_hevc_and_4k_bottleneck() {
    assert_eq!(VT_LOW_LATENCY_MAX_PIXELS, 2560 * 1600);

    // H.264 <= 2560x1600 启用低延迟码控
    assert!(should_try_low_latency(VideoCodecKind::H264, 1280, 720));
    assert!(should_try_low_latency(VideoCodecKind::H264, 1920, 1080));
    assert!(should_try_low_latency(VideoCodecKind::H264, 2560, 1440));
    assert!(should_try_low_latency(VideoCodecKind::H264, 2560, 1600));

    // H.264 超过 2560x1600（如 2562x1600、3840x2160、5120x2880）或零尺寸均关闭低延迟码控
    assert!(!should_try_low_latency(VideoCodecKind::H264, 2562, 1600));
    assert!(!should_try_low_latency(VideoCodecKind::H264, 3840, 2160));
    assert!(!should_try_low_latency(VideoCodecKind::H264, 5120, 2880));
    assert!(!should_try_low_latency(VideoCodecKind::H264, 0, 1080));
    assert!(!should_try_low_latency(VideoCodecKind::H264, 1920, 0));

    // HEVC 在任意分辨率一律禁用 EnableLowLatencyRateControl，改走异步实时流水提速 2.4x
    assert!(!should_try_low_latency(VideoCodecKind::Hevc, 1280, 720));
    assert!(!should_try_low_latency(VideoCodecKind::Hevc, 1920, 1080));
    assert!(!should_try_low_latency(VideoCodecKind::Hevc, 2560, 1600));
    assert!(!should_try_low_latency(VideoCodecKind::Hevc, 3840, 2160));
    assert!(!should_try_low_latency(VideoCodecKind::Av1, 1920, 1080));

    // 逐帧 CompleteFrames 冲刷仅在 H.264 非低延迟回退态开启；HEVC 保持异步流水（in_flight <= 2）
    assert!(!should_flush_each_frame(VideoCodecKind::H264, true));
    assert!(should_flush_each_frame(VideoCodecKind::H264, false));
    assert!(!should_flush_each_frame(VideoCodecKind::Hevc, false));
    assert!(!should_flush_each_frame(VideoCodecKind::Hevc, true));
}

/// 验证 `DataRateLimits` 升级为 `0.5s` 滑动窗口 + `1.35x` 突发余量，根治高纹理滚屏 `FRAME_DROPPED`。
#[test]
fn data_rate_limits_use_half_second_window_with_1_35x_burst_headroom() {
    assert!(!should_apply_data_rate_limits(true));
    assert!(should_apply_data_rate_limits(false));
    assert!((VT_DATA_RATE_WINDOW_SECONDS - 0.5).abs() < f64::EPSILON);

    // 20,000 kbps = 2,500,000 B/s；1.35x 突发速率为 3,375,000 B/s，0.5s 窗口上限为 1,687,500 B
    let limit_20m = compute_data_rate_limit(20_000);
    assert_eq!(limit_20m.window_bytes, 1_687_500);
    assert!((limit_20m.window_seconds - 0.5).abs() < f64::EPSILON);
    assert_eq!(data_rate_limit_bytes_per_sec(20_000), 3_375_000);

    // 8,000 kbps = 1,000,000 B/s；1.35x 突发在 0.5s 窗口内允许 675,000 B
    let limit_8m = compute_data_rate_limit(8_000);
    assert_eq!(limit_8m.window_bytes, 675_000);

    // 极端零码率下钳位至少 1 字节，绝不向 VideoToolbox 传递非法 0 上限
    let limit_zero = compute_data_rate_limit(0);
    assert_eq!(limit_zero.window_bytes, 1);
    assert_eq!(data_rate_limit_bytes_per_sec(0), 1);
}

/// 验证 144Hz 显示器在 90 / 100 / 120fps 分数帧率下的单调相位累加抽帧器精确产出目标帧数且不折半到 72fps。
#[test]
fn fractional_frame_pacer_prevents_144hz_cadence_collapse_to_72fps() {
    assert_eq!(FRACTIONAL_PACER_JITTER_TOLERANCE_US, 500);

    // 仅当 display_hz / 2 < target_fps < display_hz 时启用 kCMTimeZero + 相位累加抽帧
    assert!(needs_fractional_capture_pacing(120, 144));
    assert!(needs_fractional_capture_pacing(100, 144));
    assert!(needs_fractional_capture_pacing(90, 144));
    assert!(needs_fractional_capture_pacing(73, 144));
    assert!(!needs_fractional_capture_pacing(72, 144));
    assert!(!needs_fractional_capture_pacing(60, 144));
    assert!(!needs_fractional_capture_pacing(144, 144));
    assert!(!needs_fractional_capture_pacing(60, 60));
    assert!(!needs_fractional_capture_pacing(60, 0));

    // 在 144Hz 物理 vblank 序列（连续 10 秒 = 1440 个 vblank）上验证 90 / 100 / 120 fps 长期零漂移
    for target_fps in [90u16, 100u16, 120u16] {
        let mut pacer = FractionalFramePacer::new(target_fps, 144);
        assert!(pacer.is_fractional_active());

        let mut accepted = 0usize;
        let total_seconds = 10u64;
        let total_vblanks = 144 * total_seconds;
        for idx in 0..total_vblanks {
            // 真实 144Hz vblank 到达微秒（从 1_000_000 us 起始）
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

    // 验证静止长间隔（500ms 无画面更新）后重新激活不会突发连放积压旧配额
    let mut pacer = FractionalFramePacer::new(120, 144);
    assert!(pacer.should_accept(10_000));
    // 静止 500ms 后在 510_000 us 到达一帧应立即放行，且紧接着 2ms 后的抖动早到帧必须被拦截
    assert!(pacer.should_accept(510_000));
    assert!(!pacer.should_accept(512_000));

    // 非分数区间（如 60fps @ 120Hz）由 SCK 硬件节拍控制，抽帧器直通放行
    let mut passthrough = FractionalFramePacer::new(60, 120);
    assert!(!passthrough.is_fractional_active());
    assert!(passthrough.should_accept(1_000));
    assert!(passthrough.should_accept(2_000));
}

/// 验证 JIT 2ms 第二帧延迟投递估算器（EWMA `svc_est_us`）：
/// - `in_flight == 0` 立即投递；
/// - `in_flight == 1` 延迟到前帧预计完成前 `2_000us` 投递；
/// - 关键帧耗时不污染稳态 P 帧 EWMA；
/// - `in_flight >= 2` 拒绝入队保持最新单槽覆写。
#[test]
fn jit_encode_scheduler_tracks_ewma_and_holds_second_frame_until_2ms_lead() {
    assert_eq!(VT_JIT_SECOND_FRAME_LEAD_US, 2_000);
    let mut jit = JitEncodeScheduler::new();
    assert_eq!(jit.in_flight(), 0);
    assert_eq!(jit.svc_est_us(), 0);

    // 1. 首帧（强制关键帧）：引擎空闲立即投递；关键帧耗时 22ms 不写入稳态 P 帧 EWMA
    assert_eq!(jit.poll_submission(1_000), JitSubmitDecision::SubmitNow);
    jit.on_submitted(1_000);
    assert_eq!(jit.in_flight(), 1);
    jit.on_completed(1_000, 23_000, true, true);
    assert_eq!(jit.in_flight(), 0);
    assert_eq!(jit.svc_est_us(), 0, "IDR 大帧耗时不应污染 P 帧引擎服务估算");

    // 2. 首个常规 P 帧耗时 10,000us（10ms）：建立初始 EWMA = 10,000us
    assert_eq!(jit.poll_submission(30_000), JitSubmitDecision::SubmitNow);
    jit.on_submitted(30_000);
    jit.on_completed(30_000, 40_000, true, false);
    assert_eq!(jit.svc_est_us(), 10_000);

    // 3. 第二个 P 帧耗时 15,000us：EWMA = (10_000 * 4 + 15_000) / 5 = 11_000us
    jit.on_submitted(50_000);
    jit.on_completed(50_000, 65_000, true, false);
    assert_eq!(jit.svc_est_us(), 11_000);

    // 4. 在 t=100_000 提交 Frame A（in_flight = 1），预计完成时刻 111_000，JIT 投递时刻 = 109_000
    jit.on_submitted(100_000);
    assert_eq!(jit.in_flight(), 1);
    // t=102_000 时 Frame B 到达：需可取消等待 7_000us
    assert_eq!(
        jit.poll_submission(102_000),
        JitSubmitDecision::Hold { wait_us: 7_000 }
    );
    // t=108_999 仍差 1us
    assert_eq!(
        jit.poll_submission(108_999),
        JitSubmitDecision::Hold { wait_us: 1 }
    );
    // t=109_000 到达 2ms 提前量窗口，立即放行第二帧！
    assert_eq!(jit.poll_submission(109_000), JitSubmitDecision::SubmitNow);
    jit.on_submitted(109_000);
    assert_eq!(jit.in_flight(), 2);

    // 5. in_flight == 2 时第三帧必须保持在外部单槽覆写（EngineFull）
    assert_eq!(jit.poll_submission(109_500), JitSubmitDecision::EngineFull);

    // 6. Frame A 在 t=111_000 完成：Frame B 真实引擎起点为 max(submit=109_000, prev_done=111_000) = 111_000！
    jit.on_completed(100_000, 111_000, true, false);
    assert_eq!(jit.in_flight(), 1);
    assert_eq!(jit.svc_est_us(), 11_000);
    // 因此此时下一帧的 JIT 截止时刻应基于 Frame B 的真实启动点 111_000 + 11_000 - 2_000 = 120_000！
    assert_eq!(
        jit.poll_submission(112_000),
        JitSubmitDecision::Hold { wait_us: 8_000 }
    );

    // 7. 验证等待上限钳制不超过 VT_JIT_MAX_HOLD_US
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

/// 验证 Metal 双平面面积平均缩小采样核网格阶数计算与启用判定，以及缩放时 `CursorInfo` 坐标等比对齐。
#[test]
fn metal_area_downscaler_grid_and_cursor_coordinate_scaling_are_aligned() {
    assert_eq!(METAL_AREA_SCALE_MAX_GRID_TAPS, 4);

    // 仅在目标为合法正偶数且确实发生缩小时启用 Metal 面积平均缩小器（同尺寸或放大不启用）
    assert!(should_use_metal_area_downscaler(3840, 2160, 1920, 1080));
    assert!(should_use_metal_area_downscaler(5120, 2880, 2560, 1440));
    assert!(!should_use_metal_area_downscaler(3840, 2160, 3840, 2160));
    assert!(!should_use_metal_area_downscaler(1920, 1080, 3840, 2160));
    assert!(!should_use_metal_area_downscaler(3840, 2160, 1921, 1080));
    assert!(!should_use_metal_area_downscaler(3840, 2160, 0, 1080));

    // 双线性 tap 自身混合 2x2 纹素，因此 n = clamp(ceil(ratio / 2), 1, 4)
    assert_eq!(compute_metal_area_grid_taps(3840, 3840), 1); // 1.0x -> n=1
    assert_eq!(compute_metal_area_grid_taps(3840, 1920), 1); // 2.0x -> n=1 (单次双线性覆盖 2x2)
    assert_eq!(compute_metal_area_grid_taps(3840, 1280), 2); // 3.0x -> n=2 (2x2 双线性覆盖 4x4)
    assert_eq!(compute_metal_area_grid_taps(5120, 1280), 2); // 4.0x -> n=2
    assert_eq!(compute_metal_area_grid_taps(5120, 960), 3); // 5.33x -> n=3
    assert_eq!(compute_metal_area_grid_taps(7680, 960), 4); // 8.0x -> n=4
    assert_eq!(compute_metal_area_grid_taps(7680, 640), 4); // 12.0x -> 封顶 n=4

    // 光标坐标等比缩放：4K (3840x2160) -> 1080p (1920x1080)
    assert_eq!(scale_cursor_position(0, 0, 3840, 2160, 1920, 1080), (0, 0));
    assert_eq!(
        scale_cursor_position(1920, 1080, 3840, 2160, 1920, 1080),
        (960, 540)
    );
    // 源帧最右下角合法像素 (3839, 2159) 缩放后严禁越过目标帧边界 (1919, 1079)
    assert_eq!(
        scale_cursor_position(3839, 2159, 3840, 2160, 1920, 1080),
        (1919, 1079)
    );
    // 非整倍数缩放：5K (5120x2880) -> 1440p (2560x1440) 与 2880x1800 -> 1920x1200 (1.5x)
    assert_eq!(
        scale_cursor_position(1500, 900, 2880, 1800, 1920, 1200),
        (1000, 600)
    );
    // 负坐标（多屏过渡边界）保持对称比例缩放，零尺寸或等尺寸原样返回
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

    // CursorInfo 完整转换保持可见性与形状数据不变，仅精确对齐坐标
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

/// 验证等比缩小目标解析（原生 1:1 上调不误缩回、16" MBP `3456x2234` 限 `3840x2160`/`3456x2160` 等比内接）
/// 以及 144Hz 抽帧跳过拍 `pending_cursor` 与出帧 `aligned_cursor` 共享同一有效输出坐标系。
#[test]
fn aspect_preserving_downscale_and_144hz_cursor_frame_alignment() {
    // 1. 原生 1:1 或上限 >= 源尺寸返回 None，允许用户在 macOS 系统设置将 1920x1080 上调至 2560x1440 后直接 1:1 跟随
    let init_desired = resolve_downscale_dimensions(1920, 1080, 1920, 1080);
    assert_eq!(init_desired, None);
    assert_eq!(resolve_downscale_dimensions(1920, 1080, 3840, 2160), None);
    assert_eq!(resolve_downscale_dimensions(1920, 1080, 0, 0), None);
    // 后续屏幕动态上调至 2560x1440 时，因 init_desired 为 None，不会误缩回 1920x1080
    assert_eq!(
        resolve_effective_frame_dimensions(2560, 1440, init_desired, true),
        (2560, 1440)
    );

    // 2. 16" MacBook Pro (3456x2234) 对接 4K 上限 (3840x2160) 或被上游独立钳制为 (3456x2160) 时，
    //    严格按源屏比例等比内接为正偶数 (3342, 2160)，拒绝非等比挤压为 (3456, 2160)
    assert_eq!(
        resolve_downscale_dimensions(3456, 2234, 3840, 2160),
        Some((3342, 2160))
    );
    assert_eq!(
        resolve_downscale_dimensions(3456, 2234, 3456, 2160),
        Some((3342, 2160))
    );

    // 3. 超宽带鱼屏 (5120x1440) 与竖屏 (2234x3456) 限 4K (3840x2160) 等比内接且正偶数对齐
    assert_eq!(
        resolve_downscale_dimensions(5120, 1440, 3840, 2160),
        Some((3840, 1080))
    );
    assert_eq!(
        resolve_downscale_dimensions(2234, 3456, 3840, 2160),
        Some((1396, 2160))
    );

    // 4. 144Hz 抽帧跳过拍与出帧拍有效输出尺寸统一：
    //    - 420v 可用 Metal 缩小时：跳帧拍与出帧拍均为等比 (3342, 2160)
    assert_eq!(
        resolve_effective_frame_dimensions(3456, 2234, Some((3456, 2160)), true),
        (3342, 2160)
    );
    //    - 444v / P010 不经过 420v Metal 缩小器时：跳帧拍与出帧拍一致保持 SCK 流实际尺寸，绝不来回跳变
    assert_eq!(
        resolve_effective_frame_dimensions(3456, 2234, Some((3456, 2160)), false),
        (3456, 2234)
    );
}

/// 验证 macOS 零拷贝编码背压裁决：
/// - 下游拥塞背压开启时仅暂缓普通 P 帧（等待 2ms 允许单槽最新帧原地覆写）；
/// - 紧急 IDR（显式 `RequestIdr`、重置会话或未满足关键帧请求）绝不被背压阻塞或卡在 JIT 延迟里，
///   只要硬件引擎未满（`SubmitNow` / `Hold`）一律立即放行，仅在引擎满载（`EngineFull`）时短等释放槽位。
#[test]
fn backpressure_defers_p_frames_without_blocking_urgent_idr_requests() {
    // 1. 无背压：普通 P 帧严格遵循 JIT 调度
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

    // 2. 开启背压 + 普通 P 帧：延后 2ms 让单槽持续覆写最新帧，抑制在途堆积
    assert_eq!(
        decide_mac_zero_copy_submit(true, false, JitSubmitDecision::SubmitNow),
        MacZeroCopySubmitAction::WaitUs(2_000)
    );
    assert_eq!(
        decide_mac_zero_copy_submit(true, false, JitSubmitDecision::Hold { wait_us: 5_000 }),
        MacZeroCopySubmitAction::WaitUs(2_000)
    );

    // 3. 开启背压 + 紧急 IDR：绝不能被背压或 2ms JIT 阻塞（防丢包断链求 IDR 死锁）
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
