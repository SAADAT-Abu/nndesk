//! 真实帧软编/硬编 → 解码全链路环回验证及 `HostMediaRunner` / `ViewerMediaRunner` 端到端管线测试。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use nndesk_application::{AppError, ShutdownDeadline};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::{
    CaptureOutcome, CapturedFrame, CodecBackendKind, DecoderFactory, DisplayInfo, EncodedFrame,
    EncoderConfig, EncoderFactory, FrameBufferPool, HostMediaConfig, HostMediaRunner, PixelFormat,
    ScreenCapturer, ViewerMediaRunner, probe_local_codecs,
};
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

/// 运行时探测是否存在非软件渲染器的物理 GPU 适配器：
/// Windows 下通过 DXGI 过滤 `DXGI_ADAPTER_FLAG_SOFTWARE`（如无 GPU CI VM 的 Microsoft Basic Render Driver），
/// 避免仅注册了软件/虚拟 MFT 时在硬编硬解测试中误报崩溃；非 Windows 平台由 `probe_local_codecs()` 决定。
#[cfg(windows)]
fn has_physical_gpu_adapter() -> bool {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIFactory1,
    };

    // SAFETY: 通过 DXGI 只读枚举当前系统显示适配器并检查硬件标志位。
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return false;
        };
        let mut idx = 0u32;
        loop {
            let adapter = match factory.EnumAdapters1(idx) {
                Ok(adapter) => adapter,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            idx += 1;
            if let Ok(desc) = adapter.GetDesc1()
                && (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) == 0
            {
                return true;
            }
        }
    }
    false
}

/// 非 Windows 平台由 `probe_local_codecs()` 如实反映本机硬件编解码器可用性，无需 DXGI 适配器探测。
#[cfg(not(windows))]
fn has_physical_gpu_adapter() -> bool {
    true
}

/// 生成带动态位移亮块的 BGRA8 合成测试帧，用于检验真实编解码后色彩与分辨率正确还原。
fn make_synthetic_frame(width: u32, height: u32, frame_idx: u32) -> CapturedFrame {
    let stride = width * 4;
    let mut data = vec![0u8; (stride as usize) * (height as usize)];
    let shift = (frame_idx * 16) % width;
    for y in 0..height {
        for x in 0..width {
            let off = (y * stride + x * 4) as usize;
            let in_patch =
                x >= shift && x < (shift + 64).min(width) && y >= 32 && y < 128.min(height);
            let (b, g, r) = if in_patch {
                (30, 220, 40) // 亮绿移动方块
            } else if x < width / 2 {
                (210, 50, 40) // 左侧偏蓝背景
            } else {
                (40, 60, 210) // 右侧偏红背景
            };
            data[off] = b;
            data[off + 1] = g;
            data[off + 2] = r;
            data[off + 3] = 255;
        }
    }
    CapturedFrame {
        display_id: 0,
        width,
        height,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: u64::from(frame_idx) * 16_667,
        dirty_rects: Vec::new(),
        data,
        cursor: None,
    }
}

/// 采样已解码帧左右半区的主色均值，验证色度通道未发生红蓝互换或全黑损坏。
fn assert_left_blue_right_red(bgra: &[u8], width: u32, height: u32, stride: u32) {
    let sample_y = (height * 3 / 4) as usize;
    let left_x = (width / 4) as usize;
    let right_x = (width * 3 / 4) as usize;
    let left_off = sample_y * (stride as usize) + left_x * 4;
    let right_off = sample_y * (stride as usize) + right_x * 4;
    let (lb, _lg, lr) = (bgra[left_off], bgra[left_off + 1], bgra[left_off + 2]);
    let (rb, _rg, rr) = (bgra[right_off], bgra[right_off + 1], bgra[right_off + 2]);

    assert!(
        lb > lr.saturating_add(60),
        "左侧区域应偏蓝而非红蓝互换：B={lb}, R={lr}"
    );
    assert!(
        rr > rb.saturating_add(60),
        "右侧区域应偏红而非红蓝互换：B={rb}, R={rr}"
    );
}

/// 验证 OpenH264 软件编码 → OpenH264 软件解码全帧环回、强制 IDR 与热重配。
#[test]
fn openh264_software_encode_decode_loopback() {
    let width = 320u32;
    let height = 192u32;
    let cfg = EncoderConfig {
        width,
        height,
        target_fps: 60,
        bitrate_kbps: 2_500,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };

    let (enc_backend, mut encoder) =
        EncoderFactory::create(VideoCodecKind::H264, cfg.clone(), false)
            .expect("OpenH264 encoder must initialize");
    let (dec_backend, mut decoder) = DecoderFactory::create(VideoCodecKind::H264, false)
        .expect("OpenH264 decoder must initialize");
    assert_eq!(enc_backend, CodecBackendKind::OpenH264Software);
    assert_eq!(dec_backend, CodecBackendKind::OpenH264Software);
    assert!(!encoder.is_hardware());
    assert!(!decoder.is_hardware());

    let mut packet_buf = Vec::new();
    let mut decoded_count = 0usize;
    for idx in 0..6u32 {
        if idx == 3 {
            encoder.request_keyframe();
        }
        let frame = make_synthetic_frame(width, height, idx);
        let meta = encoder
            .encode(&frame, &mut packet_buf)
            .expect("OpenH264 encode must succeed");
        assert!(!packet_buf.is_empty(), "第 {idx} 帧编码输出不能为空");
        if idx == 0 || idx == 3 {
            assert!(
                meta.is_keyframe,
                "首帧及请求 IDR 后的第 {idx} 帧必须为关键帧"
            );
        }

        let header = VideoFrameHeader::new(
            u64::from(idx + 1),
            frame.capture_timestamp_us,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty(),
            packet_buf.len() as u32,
        );
        let encoded = EncodedFrame {
            header,
            payload: packet_buf.clone(),
        };
        if let Some(decoded) = decoder
            .decode(&encoded)
            .expect("OpenH264 decode must succeed")
        {
            assert_eq!(decoded.width, width);
            assert_eq!(decoded.height, height);
            assert_eq!(decoded.pixel_format, PixelFormat::Bgra8);
            assert_left_blue_right_red(
                &decoded.data,
                decoded.width,
                decoded.height,
                decoded.stride,
            );
            decoded_count += 1;
        }
    }
    assert!(
        decoded_count >= 4,
        "应至少成功解码 4 帧，实际 {decoded_count}"
    );

    // 验证热重配码率/帧率与刷新解码器后立即触发重建并输出关键帧（纯码率 2s 内受防抖保护）。
    let mut updated = cfg;
    updated.bitrate_kbps = 4_000;
    updated.target_fps = 30;
    encoder
        .reconfigure(&updated)
        .expect("OpenH264 reconfigure must succeed");
    decoder.flush();
    let frame = make_synthetic_frame(width, height, 10);
    let meta = encoder
        .encode(&frame, &mut packet_buf)
        .expect("reconfigured encode must succeed");
    assert!(meta.is_keyframe, "重配后的首帧应为关键帧");
}

/// 在具备硬件 MFT 的 Windows 主机上验证真实硬件 H.264 编码 → 硬件/软件解码环回。
#[test]
fn hardware_h264_encode_decode_loopback_when_available() {
    let report = probe_local_codecs();
    let has_h264_hw_enc = report
        .best_encoder(VideoCodecKind::H264)
        .is_some_and(|d| d.is_hardware);
    if !has_physical_gpu_adapter() || !has_h264_hw_enc {
        eprintln!("skip: 当前环境无物理 GPU 或 H.264 硬件编码器，跳过硬件 H.264 编解码环回测试");
        return;
    }

    let width = 640u32;
    let height = 360u32;
    let cfg = EncoderConfig {
        width,
        height,
        target_fps: 60,
        bitrate_kbps: 4_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };

    let (enc_backend, mut encoder) =
        EncoderFactory::create(VideoCodecKind::H264, cfg.clone(), true)
            .expect("H.264 encoder creation must succeed");
    if !encoder.is_hardware() {
        eprintln!(
            "skip: 本机 H.264 硬件编码激活未成功，已优雅降级至 {enc_backend:?}，跳过硬件环回断言"
        );
        return;
    }
    let (dec_backend, mut decoder) = DecoderFactory::create(VideoCodecKind::H264, true)
        .expect("H.264 decoder creation must succeed");
    println!("HW H.264 Loopback: enc={enc_backend:?}, dec={dec_backend:?}");

    let mut packet_buf = Vec::new();
    let mut encoded_packets = 0usize;
    let mut decoded_frames = 0usize;

    for idx in 0..10u32 {
        if idx == 5 {
            encoder.request_keyframe();
        }
        let frame = make_synthetic_frame(width, height, idx);
        let meta = encoder
            .encode(&frame, &mut packet_buf)
            .expect("hardware H.264 encode must succeed");
        if packet_buf.is_empty() {
            continue;
        }
        encoded_packets += 1;
        let flags = if meta.is_keyframe {
            FrameFlags::empty().with(FrameFlags::KEY_FRAME)
        } else {
            FrameFlags::empty()
        };
        let encoded = EncodedFrame {
            header: VideoFrameHeader::new(
                u64::from(idx + 1),
                frame.capture_timestamp_us,
                0,
                WireVideoCodec::H264,
                flags,
                packet_buf.len() as u32,
            ),
            payload: packet_buf.clone(),
        };
        if let Some(decoded) = decoder.decode(&encoded).expect("H.264 decode must succeed") {
            assert_eq!(decoded.width, width);
            assert_eq!(decoded.height, height);
            assert_left_blue_right_red(
                &decoded.data,
                decoded.width,
                decoded.height,
                decoded.stride,
            );
            decoded_frames += 1;
        }
    }

    assert!(encoded_packets >= 6, "硬件 H.264 应产出有效比特流");
    assert!(
        decoded_frames >= 3,
        "硬件 H.264 环回应至少成功解码出 3 帧，实际 {decoded_frames}"
    );

    // 验证动态码率热更新不崩溃。
    let mut updated = cfg;
    updated.bitrate_kbps = 8_000;
    encoder
        .reconfigure(&updated)
        .expect("hardware H.264 dynamic bitrate reconfigure must succeed");
}

/// 在具备 HEVC 硬件 MFT 的 Windows 主机上验证真实硬件 HEVC 编码 → 硬件 HEVC 解码环回。
#[test]
fn hardware_hevc_encode_decode_loopback_when_available() {
    let report = probe_local_codecs();
    let has_hevc_enc = report
        .best_encoder(VideoCodecKind::Hevc)
        .is_some_and(|d| d.is_hardware);
    let has_hevc_dec = report
        .best_decoder(VideoCodecKind::Hevc)
        .is_some_and(|d| d.is_hardware);
    if !has_physical_gpu_adapter() || !has_hevc_enc || !has_hevc_dec {
        eprintln!(
            "skip: 当前环境无物理 GPU 或缺少 HEVC 硬件编解码器（enc={has_hevc_enc}, dec={has_hevc_dec}），跳过硬件 HEVC 编解码环回测试"
        );
        return;
    }

    let width = 640u32;
    let height = 360u32;
    let cfg = EncoderConfig {
        width,
        height,
        target_fps: 60,
        bitrate_kbps: 4_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };

    let (enc_backend, mut encoder) = EncoderFactory::create(VideoCodecKind::Hevc, cfg, true)
        .expect("hardware HEVC encoder must initialize when probed");
    let (dec_backend, mut decoder) = DecoderFactory::create(VideoCodecKind::Hevc, true)
        .expect("hardware HEVC decoder must initialize when probed");
    println!("HW HEVC Loopback: enc={enc_backend:?}, dec={dec_backend:?}");

    let mut packet_buf = Vec::new();
    let mut decoded_frames = 0usize;
    for idx in 0..10u32 {
        let frame = make_synthetic_frame(width, height, idx);
        let meta = encoder
            .encode(&frame, &mut packet_buf)
            .expect("hardware HEVC encode must succeed");
        if packet_buf.is_empty() {
            continue;
        }
        let flags = if meta.is_keyframe {
            FrameFlags::empty().with(FrameFlags::KEY_FRAME)
        } else {
            FrameFlags::empty()
        };
        let encoded = EncodedFrame {
            header: VideoFrameHeader::new(
                u64::from(idx + 1),
                frame.capture_timestamp_us,
                0,
                WireVideoCodec::Hevc,
                flags,
                packet_buf.len() as u32,
            ),
            payload: packet_buf.clone(),
        };
        if let Some(decoded) = decoder
            .decode(&encoded)
            .expect("hardware HEVC decode must succeed")
        {
            assert_eq!(decoded.width, width);
            assert_eq!(decoded.height, height);
            assert_left_blue_right_red(
                &decoded.data,
                decoded.width,
                decoded.height,
                decoded.stride,
            );
            decoded_frames += 1;
        }
    }
    assert!(
        decoded_frames >= 3,
        "硬件 HEVC 环回应至少成功解码出 3 帧，实际 {decoded_frames}"
    );
}

/// 内存合成测试采集器：先产出若干变化帧，随后输出 `Unchanged` 以验证静态画面 0fps 节能。
struct SyntheticCapturer {
    width: u32,
    height: u32,
    emitted: Arc<AtomicU32>,
    max_frames: u32,
}

impl ScreenCapturer for SyntheticCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            id: 0,
            name: "Synthetic-Display-0".to_owned(),
            model_name: None,
            width: self.width,
            height: self.height,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let idx = self.emitted.fetch_add(1, Ordering::Relaxed);
        if idx < self.max_frames {
            Ok(CaptureOutcome::Frame(make_synthetic_frame(
                self.width,
                self.height,
                idx,
            )))
        } else {
            std::thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(5))));
            Ok(CaptureOutcome::Unchanged)
        }
    }
}

/// 验证 `HostMediaRunner` 与 `ViewerMediaRunner` 独立高优先级 OS 线程零阻塞协同与有界优雅退出。
#[test]
fn host_and_viewer_media_runners_loopback_and_clean_shutdown() {
    let width = 320u32;
    let height = 192u32;
    let pool = FrameBufferPool::with_prewarm(4, 2, (width * height * 4) as usize);
    let capturer = Box::new(SyntheticCapturer {
        width,
        height,
        emitted: Arc::new(AtomicU32::new(0)),
        max_frames: 12,
    });
    let cfg = EncoderConfig {
        width,
        height,
        target_fps: 60,
        bitrate_kbps: 2_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };
    let (_, encoder) = EncoderFactory::create(VideoCodecKind::H264, cfg, false)
        .expect("pipeline OpenH264 encoder");
    let (_, decoder) =
        DecoderFactory::create(VideoCodecKind::H264, false).expect("pipeline OpenH264 decoder");

    let mut host = HostMediaRunner::spawn(
        capturer,
        encoder,
        HostMediaConfig {
            target_fps: 120,
            capture_timeout_ms: 5,
            ..HostMediaConfig::default()
        },
        Some(pool.clone()),
    )
    .expect("spawn HostMediaRunner");
    let mut viewer =
        ViewerMediaRunner::spawn(decoder, 8, Some(pool)).expect("spawn ViewerMediaRunner");

    let slot = viewer.latest_frame_slot();
    let mut forwarded = 0usize;
    let mut observed_frames = 0usize;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);

    while std::time::Instant::now() < deadline
        && (viewer.stats().decoded_frames < 4 || observed_frames == 0)
    {
        if let Ok(encoded) = host
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(10))
            && viewer.try_submit_encoded(encoded)
        {
            forwarded += 1;
        }
        if let Some(decoded) = slot.take_latest() {
            assert_eq!(decoded.width, width);
            assert_eq!(decoded.height, height);
            assert_left_blue_right_red(
                &decoded.data,
                decoded.width,
                decoded.height,
                decoded.stride,
            );
            observed_frames += 1;
        }
    }

    let viewer_stats = viewer.stats();
    assert!(forwarded >= 4, "应转发至少 4 帧编码包，实际 {forwarded}");
    assert!(
        viewer_stats.decoded_frames >= 4,
        "主控端解码线程应至少解码 4 帧，实际 {}",
        viewer_stats.decoded_frames
    );
    assert!(
        observed_frames >= 1,
        "主控端最新帧槽应至少交付 1 帧有效画面"
    );
    assert!(host.stats().unchanged_polls > 0 || host.stats().encoded_frames >= 4);

    let shutdown_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
    host.shutdown(shutdown_deadline)
        .expect("HostMediaRunner must shut down cleanly within deadline");
    viewer
        .shutdown(shutdown_deadline)
        .expect("ViewerMediaRunner must shut down cleanly within deadline");
    assert!(slot.is_closed());
}

/// 跨线程硬件回归测试：在主线程创建真实硬件 H.264 编解码器并移交至独立工作 OS 线程运行与析构，
/// 验证 COM 按线程配对初始化与 `_runtime` 末位析构顺序零崩溃、零泄漏。
#[test]
fn hardware_runners_cross_thread_move_and_shutdown_cleanly() {
    let report = probe_local_codecs();
    let has_h264_hw_enc = report
        .best_encoder(VideoCodecKind::H264)
        .is_some_and(|d| d.is_hardware);
    let has_h264_hw_dec = report
        .best_decoder(VideoCodecKind::H264)
        .is_some_and(|d| d.is_hardware);
    if !has_physical_gpu_adapter() || !has_h264_hw_enc || !has_h264_hw_dec {
        eprintln!(
            "skip: 当前环境无物理 GPU 或缺少 H.264 硬件编解码器（enc={has_h264_hw_enc}, dec={has_h264_hw_dec}），跳过跨线程硬件媒体管线回归测试"
        );
        return;
    }

    let width = 640u32;
    let height = 360u32;
    let pool = FrameBufferPool::with_prewarm(4, 2, (width * height * 4) as usize);
    let capturer = Box::new(SyntheticCapturer {
        width,
        height,
        emitted: Arc::new(AtomicU32::new(0)),
        max_frames: 24,
    });
    let cfg = EncoderConfig {
        width,
        height,
        target_fps: 60,
        bitrate_kbps: 4_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };
    let (_, encoder) = EncoderFactory::create(VideoCodecKind::H264, cfg, true)
        .expect("cross-thread HW H.264 encoder");
    let (_, decoder) =
        DecoderFactory::create(VideoCodecKind::H264, true).expect("cross-thread HW H.264 decoder");
    if !encoder.is_hardware() || !decoder.is_hardware() {
        eprintln!(
            "skip: 跨线程 H.264 编解码器已回退至软件路径（enc_hw={}, dec_hw={}），跳过硬件管线断言",
            encoder.is_hardware(),
            decoder.is_hardware()
        );
        return;
    }

    let mut host = HostMediaRunner::spawn(
        capturer,
        encoder,
        HostMediaConfig {
            target_fps: 60,
            capture_timeout_ms: 5,
            ..HostMediaConfig::default()
        },
        Some(pool.clone()),
    )
    .expect("spawn HW HostMediaRunner");
    let mut viewer =
        ViewerMediaRunner::spawn(decoder, 8, Some(pool)).expect("spawn HW ViewerMediaRunner");

    let slot = viewer.latest_frame_slot();
    let mut observed_frames = 0usize;
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < deadline
        && (viewer.stats().decoded_frames < 3 || observed_frames == 0)
    {
        if let Ok(encoded) = host
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(10))
        {
            let _ = viewer.try_submit_encoded(encoded);
        }
        if let Some(decoded) = slot.take_latest() {
            assert_eq!(decoded.width, width);
            assert_eq!(decoded.height, height);
            assert_left_blue_right_red(
                &decoded.data,
                decoded.width,
                decoded.height,
                decoded.stride,
            );
            observed_frames += 1;
        }
    }
    let viewer_stats = viewer.stats();
    assert!(
        viewer_stats.decoded_frames >= 3,
        "跨线程硬件管线应至少解码 3 帧，实际 {}",
        viewer_stats.decoded_frames
    );
    assert!(
        observed_frames >= 1,
        "跨线程硬件最新帧槽应至少交付 1 帧有效画面"
    );

    let shutdown_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
    host.shutdown(shutdown_deadline)
        .expect("HW HostMediaRunner must shut down cleanly");
    viewer
        .shutdown(shutdown_deadline)
        .expect("HW ViewerMediaRunner must shut down cleanly");
}

/// 生成模拟真实桌面 IDE/文档界面的 1080p 高对比度 BGRA8 合成帧（含侧边栏、标题栏、真实比例多行代码块与滚动偏移），
/// 用于真实硬编→硬解画质（PSNR）与动态码率热重配回归测试。
fn make_desktop_text_frame(width: u32, height: u32, scroll_y: u32) -> CapturedFrame {
    let stride = width * 4;
    let mut data = vec![0u8; (stride as usize) * (height as usize)];
    for y in 0..height {
        let vy = y.wrapping_add(scroll_y);
        let line_idx = vy / 28;
        let row_in_line = vy % 28;
        // 每行 14px 字符高度，左侧缩进随行号变化，模拟真实代码/文档版面（非全屏 1px 奈奎斯特棋盘格）。
        let line_indent = 280 + ((line_idx * 37) % 5) * 24;
        let line_end = (line_indent + 320 + ((line_idx * 173) % 700)).min(width - 80);
        let is_text_band = (6..20).contains(&row_in_line) && (line_idx % 5 != 4);
        for x in 0..width {
            let off = (y * stride + x * 4) as usize;
            let (b, g, r) = if y < 44 {
                // 顶部标题栏
                (44, 40, 38)
            } else if x < 240 {
                // 左侧导航栏与 2px 分割线
                if x >= 238 {
                    (66, 62, 60)
                } else if (vy % 36) >= 10
                    && (vy % 36) < 22
                    && (24..168).contains(&x)
                    && ((x / 10) % 4 != 3)
                {
                    (210, 212, 216)
                } else {
                    (34, 30, 28)
                }
            } else if is_text_band && x >= line_indent && x < line_end {
                // 2px 粗细字形笔画 + 词间距，贴近 1080p 真实清晰文字分布
                let char_cell = (x - line_indent) % 12;
                let word_gap = ((x - line_indent) / 12) % 7 == 6;
                let glyph_stroke = !word_gap
                    && (char_cell < 2
                        || (char_cell < 8 && (row_in_line == 6 || row_in_line == 12))
                        || ((char_cell == 6 || char_cell == 7) && row_in_line >= 12));
                if glyph_stroke {
                    (236, 234, 228)
                } else {
                    (24, 22, 20)
                }
            } else {
                // 编辑器深色背景
                (24, 22, 20)
            };
            data[off] = b;
            data[off + 1] = g;
            data[off + 2] = r;
            data[off + 3] = 255;
        }
    }
    CapturedFrame {
        display_id: 0,
        width,
        height,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: u64::from(scroll_y) * 16_667,
        dirty_rects: Vec::new(),
        data,
        cursor: None,
    }
}

/// 计算两帧同尺寸 BGRA8 图像的亮度（BT.709 Y）峰值信噪比 PSNR（dB），量化画面清晰度与细节还原度。
fn compute_luma_psnr_db(src: &[u8], dst: &[u8], width: u32, height: u32, dst_stride: u32) -> f64 {
    let mut mse_sum = 0.0f64;
    let total_pixels = f64::from(width) * f64::from(height);
    let src_stride = (width * 4) as usize;
    let dst_stride = dst_stride as usize;
    for y in 0..height as usize {
        let srow = &src[y * src_stride..(y + 1) * src_stride];
        let drow = &dst[y * dst_stride..y * dst_stride + src_stride];
        for x in 0..width as usize {
            let o = x * 4;
            let sy = 0.0722 * f64::from(srow[o])
                + 0.7152 * f64::from(srow[o + 1])
                + 0.2126 * f64::from(srow[o + 2]);
            let dy = 0.0722 * f64::from(drow[o])
                + 0.7152 * f64::from(drow[o + 1])
                + 0.2126 * f64::from(drow[o + 2]);
            let diff = sy - dy;
            mse_sum += diff * diff;
        }
    }
    let mse = mse_sum / total_pixels;
    if mse <= 1e-9 {
        99.0
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

/// 真实硬件回归与清晰度基准：在物理 GPU（RTX 5080 等）上以 1080p 高对比度细文字桌面帧验证
/// HEVC VBR + Spatial AQ + Two-Pass + AutoProcessingMode(false) 的高 PSNR 锐度与动态码率/帧率热重配生效。
#[test]
fn hardware_hevc_desktop_clarity_psnr_and_dynamic_reconfigure_when_available() {
    let report = probe_local_codecs();
    let has_hevc_hw = report
        .best_encoder(VideoCodecKind::Hevc)
        .is_some_and(|d| d.is_hardware)
        && report
            .best_decoder(VideoCodecKind::Hevc)
            .is_some_and(|d| d.is_hardware);
    if !has_physical_gpu_adapter() || !has_hevc_hw {
        eprintln!("skip: 当前环境无物理 GPU 或 HEVC 硬件编解码器，跳过 1080p 清晰度与热重配测试");
        return;
    }

    let width = 1920u32;
    let height = 1080u32;
    let mut cfg = EncoderConfig {
        width,
        height,
        target_fps: 60,
        bitrate_kbps: 20_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };
    let (enc_backend, mut encoder) =
        EncoderFactory::create(VideoCodecKind::Hevc, cfg.clone(), true)
            .expect("HEVC encoder creation must succeed");
    if !encoder.is_hardware() {
        return;
    }
    let (dec_backend, mut decoder) = DecoderFactory::create(VideoCodecKind::Hevc, true)
        .expect("HEVC decoder creation must succeed");

    let mut packet_buf = Vec::with_capacity(512 * 1024);
    let mut idr_psnr = 0.0f64;
    let mut steady_psnr = 0.0f64;

    // 1) 20 Mbps 局域网高对比度细文字滚屏 + 静帧收敛测试：验证 IDR 与 P 帧均保持高 PSNR 锐度。
    for idx in 0..8u32 {
        let scroll = if idx < 4 { idx * 12 } else { 36 };
        let frame = make_desktop_text_frame(width, height, scroll);
        let meta = encoder
            .encode(&frame, &mut packet_buf)
            .expect("1080p desktop HEVC encode must succeed");
        let flags = if meta.is_keyframe {
            FrameFlags::empty()
                .with(FrameFlags::KEY_FRAME)
                .with(FrameFlags::END_OF_ACCESS_UNIT)
        } else {
            FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
        };
        let encoded = EncodedFrame {
            header: VideoFrameHeader::new(
                u64::from(idx + 1),
                frame.capture_timestamp_us,
                0,
                WireVideoCodec::Hevc,
                flags,
                packet_buf.len() as u32,
            ),
            payload: packet_buf.clone(),
        };
        if let Some(decoded) = decoder
            .decode(&encoded)
            .expect("1080p desktop HEVC decode must succeed")
        {
            let psnr = compute_luma_psnr_db(
                &frame.data,
                &decoded.data,
                decoded.width,
                decoded.height,
                decoded.stride,
            );
            println!(
                "  frame[{idx}] kf={} bytes={} psnr={psnr:.2}dB",
                meta.is_keyframe,
                packet_buf.len()
            );
            if idx == 0 {
                idr_psnr = psnr;
            }
            steady_psnr = psnr;
        } else {
            println!(
                "  frame[{idx}] kf={} bytes={} (decoder buffered)",
                meta.is_keyframe,
                packet_buf.len()
            );
        }
    }

    println!(
        "[CLARITY] 1080p HEVC ({enc_backend:?} -> {dec_backend:?}) @ 20Mbps: IDR_PSNR={idr_psnr:.2}dB, Steady_PSNR={steady_psnr:.2}dB"
    );
    assert!(
        idr_psnr >= 28.0 && steady_psnr >= 45.0,
        "1080p 20Mbps 桌面细文字收敛后应达到极高锐度（>=45dB）：IDR={idr_psnr:.2}dB, Steady={steady_psnr:.2}dB"
    );

    // 2) 动态热重配码率与帧率（20M/60 -> 4M/30 -> 30M/60）：每次热重配必须成功生效且持续产出可解码码流。
    //    说明：Apple Silicon VideoToolbox HEVC 对双色合成桌面滚屏在 4Mbps 下即接近无损（>50dB、仅消耗 ~1KB/帧），
    //    因此仅在非 VideoToolbox 后端断言 `high_bytes > low_bytes`，对全平台统一断言双阶段编解码闭环无丢帧且高清晰度。
    let mut low_bytes = 0usize;
    cfg.bitrate_kbps = 4_000;
    cfg.target_fps = 30;
    encoder
        .reconfigure(&cfg)
        .expect("HW encoder hot reconfigure 20M/60 -> 4M/30 must succeed");
    for idx in 0..6u32 {
        let frame = make_desktop_text_frame(width, height, 60 + idx * 18);
        let meta = encoder
            .encode(&frame, &mut packet_buf)
            .expect("4M/30 encode must succeed");
        low_bytes += packet_buf.len();
        let flags = if meta.is_keyframe {
            FrameFlags::empty()
                .with(FrameFlags::KEY_FRAME)
                .with(FrameFlags::END_OF_ACCESS_UNIT)
        } else {
            FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
        };
        let encoded = EncodedFrame {
            header: VideoFrameHeader::new(
                u64::from(9 + idx),
                frame.capture_timestamp_us,
                0,
                WireVideoCodec::Hevc,
                flags,
                packet_buf.len() as u32,
            ),
            payload: packet_buf.clone(),
        };
        let _ = decoder
            .decode(&encoded)
            .expect("4M/30 reconfigured frame decode must succeed");
    }

    let mut high_bytes = 0usize;
    let mut high_psnr = 0.0f64;
    cfg.bitrate_kbps = 30_000;
    cfg.target_fps = 60;
    encoder
        .reconfigure(&cfg)
        .expect("HW encoder hot reconfigure 4M/30 -> 30M/60 must succeed");
    for idx in 0..6u32 {
        let frame = make_desktop_text_frame(width, height, 200 + idx * 18);
        let meta = encoder
            .encode(&frame, &mut packet_buf)
            .expect("30M/60 encode must succeed");
        high_bytes += packet_buf.len();
        let flags = if meta.is_keyframe {
            FrameFlags::empty()
                .with(FrameFlags::KEY_FRAME)
                .with(FrameFlags::END_OF_ACCESS_UNIT)
        } else {
            FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
        };
        let encoded = EncodedFrame {
            header: VideoFrameHeader::new(
                u64::from(15 + idx),
                frame.capture_timestamp_us,
                0,
                WireVideoCodec::Hevc,
                flags,
                packet_buf.len() as u32,
            ),
            payload: packet_buf.clone(),
        };
        if let Some(decoded) = decoder
            .decode(&encoded)
            .expect("30M/60 reconfigured frame decode must succeed")
        {
            high_psnr = compute_luma_psnr_db(
                &frame.data,
                &decoded.data,
                decoded.width,
                decoded.height,
                decoded.stride,
            );
        }
    }

    println!(
        "[RECONFIGURE] 6-frame scroll payload ({enc_backend:?}): 4Mbps/30fps={low_bytes}B vs 30Mbps/60fps={high_bytes}B, high_psnr={high_psnr:.2}dB"
    );
    assert!(
        low_bytes > 0 && high_bytes > 0,
        "热重配两阶段均须持续产出有效码流：low={low_bytes}B, high={high_bytes}B"
    );
    assert!(
        high_psnr >= 40.0,
        "热重配拉高码率至 30Mbps 后画面应保持高清晰度（>=40dB）：high_psnr={high_psnr:.2}dB"
    );
    if enc_backend != nndesk_media::CodecBackendKind::VideoToolbox {
        assert!(
            high_bytes > low_bytes,
            "热重配拉高码率至 30Mbps 后滚屏码流应显著高于 4Mbps，证实热重配真实生效：low={low_bytes}B, high={high_bytes}B"
        );
    }
}

/// 静态桌面回归采集器：只吐出 1 帧后持续返回 `Unchanged`，并在静止期间通过 `take_pending_cursor` 产生一次光标更新。
struct StaticDesktopCapturer {
    width: u32,
    height: u32,
    emitted: bool,
    pending_cursor: Option<nndesk_application::ports::media::CursorInfo>,
}

impl ScreenCapturer for StaticDesktopCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            id: 0,
            name: "Static-Display".to_owned(),
            model_name: None,
            width: self.width,
            height: self.height,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if !self.emitted {
            self.emitted = true;
            return Ok(CaptureOutcome::Frame(make_synthetic_frame(
                self.width,
                self.height,
                0,
            )));
        }
        std::thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(5))));
        Ok(CaptureOutcome::Unchanged)
    }

    fn take_pending_cursor(&mut self) -> Option<nndesk_application::ports::media::CursorInfo> {
        if self.emitted {
            self.pending_cursor.take()
        } else {
            None
        }
    }
}

/// 回归测试：
/// 1) 静态桌面（持续 `CaptureOutcome::Unchanged`）上光标形状变更仍能即时下发；
/// 2) 静帧收敛进入静止保活态后收到 `request_idr()`，必须立刻复用缓存静帧重编 IDR 关键帧，绝不永久冻结；
/// 3) 重建 `HostMediaRunner` 时传入旧实例 `next_frame_seq()`，新实例首帧序号严格单调递增不倒退。
#[test]
fn host_runner_reencodes_idr_delivers_cursor_on_static_desktop_and_keeps_seq_monotonic() {
    let width = 320u32;
    let height = 192u32;
    let cfg = EncoderConfig {
        width,
        height,
        target_fps: 60,
        bitrate_kbps: 2_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };
    let (_, encoder) = EncoderFactory::create(VideoCodecKind::H264, cfg.clone(), false)
        .expect("static desktop OpenH264 encoder");
    let capturer = Box::new(StaticDesktopCapturer {
        width,
        height,
        emitted: false,
        pending_cursor: Some(nndesk_application::ports::media::CursorInfo {
            visible: true,
            x: 120,
            y: 80,
            shape_update: Some(nndesk_protocol::CursorShapeUpdate {
                shape_id: 0x1234_5678,
                visible: true,
                width: 2,
                height: 2,
                hotspot_x: 1,
                hotspot_y: 1,
                rgba_pixels: vec![255; 16],
            }),
        }),
    });

    let mut host = HostMediaRunner::spawn(
        capturer,
        encoder,
        HostMediaConfig {
            target_fps: 60,
            capture_timeout_ms: 5,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn static HostMediaRunner");

    // 1) 验证静止画面上挂起的光标增量能够经 `Unchanged` 分支即时送达。
    let cursor = host
        .cursor_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("静止画面上仅光标变更时必须通过 cursor_receiver 送达");
    assert_eq!((cursor.x, cursor.y), (120, 80));

    // 2) 排空首帧与静帧细化帧，直至管线进入静止细化收敛/静态保活态。
    let mut last_seq = 0u64;
    let mut saw_initial_kf = false;
    let drain_deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut quiet_polls = 0u32;
    while std::time::Instant::now() < drain_deadline && quiet_polls < 10 {
        match host
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(30))
        {
            Ok(pkt) => {
                if pkt.header.frame_flags().is_ok_and(FrameFlags::is_key_frame) {
                    saw_initial_kf = true;
                }
                last_seq = pkt.header.frame_seq;
                quiet_polls = 0;
            }
            Err(_) => {
                if saw_initial_kf {
                    quiet_polls += 1;
                }
            }
        }
    }
    assert!(saw_initial_kf && last_seq >= 1, "应先产出首帧关键帧");

    // 3) 此时桌面完全静止（采集器永远只返回 Unchanged），下发 request_idr() 必须立即吐出新 IDR！
    //    注意：高负载 CI（如 macOS Runner）上，下发 request_idr() 前夕可能已有在途的细化 P 帧或
    //    750ms 静态保活脉冲 P 帧（KeepalivePFrame）落入队列，因此在超时窗口内持续校验序号单调递增，
    //    直至收到带 KEY_FRAME 标志的补发 IDR 帧。
    let seq_before_idr = last_seq;
    host.request_idr();
    let idr_deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut recovery_idr = None;
    while let Some(remaining) = idr_deadline.checked_duration_since(std::time::Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        match host.encoded_receiver().recv_timeout(remaining) {
            Ok(pkt) => {
                assert!(
                    pkt.header.frame_seq > last_seq,
                    "静止桌面重编/保活输出帧序号应严格递增（got {} <= {}）",
                    pkt.header.frame_seq,
                    last_seq
                );
                last_seq = pkt.header.frame_seq;
                if pkt.header.frame_flags().is_ok_and(FrameFlags::is_key_frame) {
                    recovery_idr = Some(pkt);
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let recovery_idr = recovery_idr.expect(
        "静止桌面收到 request_idr 后必须立即重编并输出带 KEY_FRAME 标志的关键帧，绝不能永久卡死",
    );
    assert!(
        recovery_idr.header.frame_seq > seq_before_idr,
        "补发 IDR 帧序号应严格递增"
    );

    let carry_seq = host.next_frame_seq();
    assert!(
        carry_seq > recovery_idr.header.frame_seq,
        "next_frame_seq ({carry_seq}) 应大于最新已发帧序号 ({})",
        recovery_idr.header.frame_seq
    );
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("first host shutdown");

    // 4) 使用 carry_seq 重建第二代 HostMediaRunner，验证首帧序号无倒退。
    let (_, encoder2) =
        EncoderFactory::create(VideoCodecKind::H264, cfg, false).expect("second OpenH264 encoder");
    let capturer2 = Box::new(StaticDesktopCapturer {
        width,
        height,
        emitted: false,
        pending_cursor: None,
    });
    let mut host2 = HostMediaRunner::spawn(
        capturer2,
        encoder2,
        HostMediaConfig {
            target_fps: 60,
            capture_timeout_ms: 5,
            ..HostMediaConfig::default()
        }
        .with_initial_frame_seq(carry_seq),
        None,
    )
    .expect("spawn second HostMediaRunner");
    let first_after_rebuild = host2
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("rebuilt host must emit initial IDR");
    assert_eq!(
        first_after_rebuild.header.frame_seq, carry_seq,
        "重建后的 HostMediaRunner 应严格从 carry_seq 续接帧序号"
    );
    host2
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("second host shutdown");
}
