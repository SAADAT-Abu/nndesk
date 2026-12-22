//! Media layer regression tests for idle deadlock prevention, 4K dynamic capability, virtual
//! display adapter filtering and Win11 XOR cursors.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, DecodedFrame, DisplayInfo, EncodedFrame, EncoderConfig,
        PixelFormat, ScreenCapturer, VideoDecoder,
    },
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::{
    DECODER_REBUILD_ERROR_THRESHOLD, EncoderFactory, HostMediaConfig, HostMediaRunner,
    MS_BASIC_RENDER_DEVICE_ID, MS_BASIC_RENDER_VENDOR_ID, ViewerMediaRunner,
    capture::cursor::{
        CursorVisibilityCheckInput, XOR_CORE_RGBA, XOR_HALO_RGBA, convert_color_pointer_to_rgba,
        convert_masked_color_pointer_to_rgba, convert_monochrome_pointer_to_rgba,
        resolve_cursor_visibility_with_os_check,
    },
    codec::annex_b::ParameterSetCache,
    normalize_monitor_model_name, should_include_dxgi_adapter_output,
};
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

/// A capturer simulating a completely still desktop at the moment of connection (returning
/// `Unchanged` / `WAIT_TIMEOUT` forever from the first frame).
struct AlwaysTimeoutCapturer {
    width: u32,
    height: u32,
}

impl ScreenCapturer for AlwaysTimeoutCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            name: "\\\\.\\DISPLAY1".to_owned(),
            model_name: Some("Q27G2G3R4B".to_owned()),
            width: self.width,
            height: self.height,
            ..DisplayInfo::default()
        }])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        std::thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(5))));
        Ok(CaptureOutcome::Unchanged)
    }
}

/// A capturer that emits 1 real pattern frame then stays still (`Unchanged`), for verifying the
/// 30fps convergence -> 1~2fps `STILL_KEEPALIVE` P frame state machine.
struct OneMotionThenStillCapturer {
    width: u32,
    height: u32,
    sent_first: bool,
}

impl ScreenCapturer for OneMotionThenStillCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            name: "Virtual-0".to_owned(),
            model_name: Some("NNDesk Virtual Display".to_owned()),
            width: self.width,
            height: self.height,
            is_virtual: true,
            ..DisplayInfo::default()
        }])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        self.sent_first = false;
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if !self.sent_first {
            self.sent_first = true;
            let stride = self.width * 4;
            let mut data = vec![0u8; (stride * self.height) as usize];
            for (i, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let v = ((i * 13) & 0xFF) as u8;
                *px = [v, v.wrapping_add(40), 180, 255];
            }
            return Ok(CaptureOutcome::Frame(CapturedFrame {
                display_id: 0,
                width: self.width,
                height: self.height,
                stride,
                pixel_format: PixelFormat::Bgra8,
                capture_timestamp_us: 100_000,
                dirty_rects: Vec::new(),
                data,
                cursor: None,
            }));
        }
        std::thread::sleep(Duration::from_millis(u64::from(timeout_ms.min(5))));
        Ok(CaptureOutcome::Unchanged)
    }
}

/// Verifies that if the first frame is `WAIT_TIMEOUT` right at connection or display switch, the
/// pipeline immediately encodes a first-frame IDR with inline `SPS/PPS` from the initial desktop
/// snapshot,
/// and that any later `request_idr()` received at a still moment outputs a new IDR immediately.
#[test]
fn initial_wait_timeout_immediately_emits_snapshot_idr_with_inline_sps_pps() {
    let cfg = EncoderConfig {
        width: 320,
        height: 192,
        target_fps: 60,
        bitrate_kbps: 2_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };
    let (_, encoder) =
        EncoderFactory::create(VideoCodecKind::H264, cfg, false).expect("OpenH264 encoder");
    let capturer = Box::new(AlwaysTimeoutCapturer {
        width: 320,
        height: 192,
    });

    let mut host = HostMediaRunner::spawn(
        capturer,
        encoder,
        HostMediaConfig {
            capture_timeout_ms: 5,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn HostMediaRunner");

    let initial_pkt = host
        .encoded_receiver()
        .recv_timeout(Duration::from_millis(500))
        .expect("首帧 WAIT_TIMEOUT 时必须立即由初始快照产出首帧 IDR，严禁死等桌面变化");
    let flags = initial_pkt.header.frame_flags().expect("valid flags");
    assert!(flags.is_key_frame(), "首帧快照必须为 KEY_FRAME");

    let mut ps_cache = ParameterSetCache::new();
    let summary = ps_cache.inspect_and_update(VideoCodecKind::H264, &initial_pkt.payload);
    assert!(
        summary.has_sps && summary.has_pps && summary.has_idr,
        "初始快照 IDR 必须内联完整 SPS/PPS：{summary:?}"
    );

    host.request_idr();
    let mut got_second_idr = false;
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        if let Ok(pkt) = host
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(50))
            && pkt.header.frame_seq > initial_pkt.header.frame_seq
            && pkt.header.frame_flags().is_ok_and(FrameFlags::is_key_frame)
        {
            got_second_idr = true;
            break;
        }
    }
    assert!(
        got_second_idr,
        "纯静止桌面收到 request_idr 必须立即重编 IDR"
    );
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("clean shutdown");
}

/// Verifies that after the picture goes from motion to still it first completes refinement
/// convergence, then steadily outputs ultra-small repeat P frames tagged
/// `FrameFlags::STILL_KEEPALIVE`, never wrongly sending a large IDR.
#[test]
fn motion_to_still_emits_low_volume_keepalive_p_frames_without_unsolicited_idr() {
    let cfg = EncoderConfig {
        width: 320,
        height: 192,
        target_fps: 60,
        bitrate_kbps: 2_500,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };
    let (_, encoder) =
        EncoderFactory::create(VideoCodecKind::H264, cfg, false).expect("OpenH264 encoder");
    let capturer = Box::new(OneMotionThenStillCapturer {
        width: 320,
        height: 192,
        sent_first: false,
    });

    // Sets the keepalive pulse interval to 80ms so the unit test can observe several keepalive
    // pulses deterministically within ~350ms.
    let mut host = HostMediaRunner::spawn(
        capturer,
        encoder,
        HostMediaConfig {
            capture_timeout_ms: 5,
            ..HostMediaConfig::default()
        }
        .with_keepalive_interval(Duration::from_millis(80)),
        None,
    )
    .expect("spawn HostMediaRunner");

    let mut keepalive_packets = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && keepalive_packets.len() < 2 {
        if let Ok(pkt) = host
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(40))
        {
            let flags = pkt.header.frame_flags().expect("valid frame flags");
            if flags.is_still_keepalive() {
                assert!(
                    !flags.is_key_frame(),
                    "静态保活脉冲帧严禁输出大体积 KEY_FRAME IDR"
                );
                assert!(
                    pkt.payload.len() <= 4_096,
                    "静态保活重复 P 帧必须保持超低体积，实际={}B",
                    pkt.payload.len()
                );
                keepalive_packets.push(pkt);
            }
        }
    }

    assert!(
        keepalive_packets.len() >= 2 && host.is_in_keepalive(),
        "细化收敛后应进入静态保活态并持续输出 STILL_KEEPALIVE P 帧"
    );
    assert!(
        keepalive_packets[1].header.capture_timestamp_us
            > keepalive_packets[0].header.capture_timestamp_us,
        "重编静帧保活包的 PTS 时间戳必须严格单调递增"
    );
    assert!(host.stats().keepalive_frames >= 2);

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("clean shutdown");
}

/// Test decoder with fault injection: fails on bad payloads, for verifying the `ViewerMediaRunner`
/// in-place rebuild after >=3 errors and parameter set prewarming.
struct FaultInjectableDecoder {
    recorded_payloads: Arc<Mutex<Vec<Vec<u8>>>>,
    fail_on_magic: u8,
}

impl VideoDecoder for FaultInjectableDecoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        self.recorded_payloads
            .lock()
            .expect("lock payloads")
            .push(packet.payload.clone());
        if packet.payload.first().copied() == Some(self.fail_on_magic) {
            return Err(AppError::Media("模拟硬件解码器参考帧断裂报错".to_owned()));
        }
        // The parameter set prewarm packet (frame_seq == 0) only absorbs parameter sets and
        // produces no image frame.
        if packet.header.frame_seq == 0 {
            return Ok(None);
        }
        Ok(Some(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: 1_450,
            width: 320,
            height: 192,
            stride: 320 * 4,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0u8; 320 * 192 * 4],
        }))
    }

    fn flush(&mut self) {}
}

/// Verifies the `ViewerMediaRunner` immediate IDR callback, the hot in-place rebuild after >=3
/// consecutive errors with `SPS+PPS` prewarming, and `ms frm.` statistics.
#[test]
fn viewer_runner_fires_idr_callback_rebuilds_decoder_with_cached_sps_pps_and_tracks_ms_frm() {
    let first_gen_payloads = Arc::new(Mutex::new(Vec::new()));
    let rebuilt_gen_payloads = Arc::new(Mutex::new(Vec::new()));
    let rebuilt_gen_for_factory = Arc::clone(&rebuilt_gen_payloads);
    let rebuild_calls = Arc::new(AtomicUsize::new(0));
    let rebuild_calls_for_factory = Arc::clone(&rebuild_calls);

    let initial_decoder = Box::new(FaultInjectableDecoder {
        recorded_payloads: Arc::clone(&first_gen_payloads),
        fail_on_magic: 0xFF,
    });

    let mut viewer = ViewerMediaRunner::spawn_with_rebuilder(
        initial_decoder,
        16,
        None,
        Box::new(move |codec, prefer_hw| {
            assert_eq!(codec, VideoCodecKind::H264);
            assert!(prefer_hw);
            rebuild_calls_for_factory.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FaultInjectableDecoder {
                recorded_payloads: Arc::clone(&rebuilt_gen_for_factory),
                fail_on_magic: 0xFF,
            }))
        }),
    )
    .expect("spawn ViewerMediaRunner");

    let idr_cb_count = Arc::new(AtomicUsize::new(0));
    let idr_cb_clone = Arc::clone(&idr_cb_count);
    viewer.set_on_idr_needed(Arc::new(move || {
        idr_cb_clone.fetch_add(1, Ordering::SeqCst);
    }));

    // 1. Sends a first frame containing a legal H.264 SPS(7) + PPS(8) + IDR(5) (encode_time_us =
    //    1_550us).
    let idr_annex_b = vec![
        0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS
        0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS
        0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, // IDR
    ];
    let idr_hdr = VideoFrameHeader::new(
        1,
        50_000,
        0,
        WireVideoCodec::H264,
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        idr_annex_b.len() as u32,
    )
    .with_encode_time_us(1_550);
    assert!(viewer.try_submit_encoded(EncodedFrame {
        header: idr_hdr,
        payload: idr_annex_b,
    }));

    let slot = viewer.latest_frame_slot();
    let first_decoded = slot
        .wait_latest(Duration::from_secs(1))
        .expect("首帧 IDR 应成功解码");
    assert_eq!(first_decoded.frame_seq, 1);
    // 1_550us (encode) + 1_450us (decode) = 3_000us = 3.0 ms frm.
    assert!((viewer.last_frame_delay_ms() - 3.0).abs() < 0.01);

    // 2. Delivers 3 consecutive corrupt frames (starting with 0xFF), triggering the immediate IDR
    //    callback and the hot in-place rebuild on the 3rd.
    for seq in 2..=(1 + u64::from(DECODER_REBUILD_ERROR_THRESHOLD)) {
        let bad_hdr = VideoFrameHeader::new(
            seq,
            50_000 + seq * 16_000,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT),
            4,
        );
        assert!(viewer.try_submit_encoded(EncodedFrame {
            header: bad_hdr,
            payload: vec![0xFF, 0x00, 0x01, 0x02],
        }));
    }

    // Right after, a recovery frame (seq = 5) is sent, verifying the rebuilt decoder first receives
    // the cached SPS+PPS prewarm packet and then decodes frame 5 normally.
    let next_valid_hdr = VideoFrameHeader::new(
        5,
        150_000,
        0,
        WireVideoCodec::H264,
        FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT),
        5,
    )
    .with_encode_time_us(800);
    assert!(viewer.try_submit_encoded(EncodedFrame {
        header: next_valid_hdr,
        payload: vec![0, 0, 0, 1, 0x41],
    }));

    let recovered = slot
        .wait_latest(Duration::from_secs(1))
        .expect("原地重建后的解码器应成功输出第 5 帧");
    assert_eq!(recovered.frame_seq, 5);
    assert!(
        idr_cb_count.load(Ordering::SeqCst) >= 1,
        "解码报错必须立即回调请求 IDR"
    );
    assert_eq!(rebuild_calls.load(Ordering::SeqCst), 1);
    assert_eq!(viewer.stats().decoder_rebuilds, 1);

    let primed_packets = rebuilt_gen_payloads.lock().expect("lock rebuilt payloads");
    assert!(
        primed_packets.len() >= 2,
        "重建后的新解码器应先收到缓存的 SPS+PPS 预热包，再收到后续帧"
    );
    let mut verify_ps = ParameterSetCache::new();
    let ps_summary = verify_ps.inspect_and_update(VideoCodecKind::H264, &primed_packets[0]);
    assert!(
        ps_summary.has_sps && ps_summary.has_pps,
        "注入重建解码器的首包必须包含完整缓存 SPS+PPS：{ps_summary:?}"
    );
    drop(primed_packets);

    viewer
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("clean viewer shutdown");
}

/// Verifies the opaque dark core of Win11 monochrome/inverted XOR cursors + a 1px white high
/// contrast outline halo expanding past the edges,
/// and the `GetCursorInfo` second check fixing NVIDIA drag windows falsely reporting hidden and
/// `(0, 0)` jumps.
#[test]
fn xor_cursor_halo_and_nvidia_window_drag_cursor_visibility_crosscheck() {
    // Builds a 1x4 MONOCHROME full XOR vertical I-Beam cursor right against the canvas edge (AND=1,
    // XOR=1).
    // total_height = 8 (AND=0x80 in the first 4 rows, XOR=0x80 in the last 4 rows).
    let raw_mono = [0x80u8; 8];
    let mono = convert_monochrome_pointer_to_rgba(&raw_mono, 1, 8, 1, 0, 2, true).expect("mono");
    assert_eq!(
        (mono.width, mono.height, mono.hotspot_x, mono.hotspot_y),
        (3, 6, 1, 3)
    );
    for y in 1..=4usize {
        assert_eq!(
            &mono.rgba_pixels[(y * 3 + 1) * 4..(y * 3 + 2) * 4],
            &XOR_CORE_RGBA
        );
        assert_eq!(
            &mono.rgba_pixels[(y * 3) * 4..(y * 3 + 1) * 4],
            &XOR_HALO_RGBA
        );
        assert_eq!(
            &mono.rgba_pixels[(y * 3 + 2) * 4..(y * 3 + 3) * 4],
            &XOR_HALO_RGBA
        );
    }

    let masked = convert_masked_color_pointer_to_rgba(&[255, 255, 255, 0xFF], 1, 1, 4, 0, 0, true)
        .expect("masked color XOR");
    assert_eq!((masked.width, masked.height), (3, 3));
    assert_eq!(&masked.rgba_pixels[16..20], &XOR_CORE_RGBA);
    assert_eq!(&masked.rgba_pixels[0..4], &XOR_HALO_RGBA);

    let zero_alpha = convert_color_pointer_to_rgba(&[255, 255, 255, 0], 1, 1, 4, 0, 0, true)
        .expect("zero alpha color fallback");
    assert_eq!((zero_alpha.width, zero_alpha.height), (3, 3));

    // An NVIDIA drag window falsely reports dxgi_visible = false and dxgi_pos = (0, 0), and the
    // GetCursorInfo second check restores relative coordinates (920, 420).
    let resolved = resolve_cursor_visibility_with_os_check(CursorVisibilityCheckInput {
        mouse_updated: true,
        dxgi_visible: false,
        dxgi_pos: (0, 0),
        os_cursor: Some((true, -1000, 420)),
        display_origin: (-1920, 0),
        display_size: (1920, 1080),
        prev_visible: false,
        prev_pos: (500, 300),
    });
    assert_eq!(resolved, Some((true, (920, 420))));
}

/// Verifies IddCx software-flagged indirect display adapters are correctly included in enumeration,
/// the real EDID display model is kept, and the 4K hardware encode default cap.
#[test]
fn iddcx_virtual_adapter_inclusion_edid_model_name_and_4k_encoder_cap() {
    assert!(should_include_dxgi_adapter_output(
        MS_BASIC_RENDER_VENDOR_ID,
        MS_BASIC_RENDER_DEVICE_ID,
        0x2,
        "NNDesk IddCx Virtual Display",
        true,
        false,
        true,
    ));
    assert!(!should_include_dxgi_adapter_output(
        MS_BASIC_RENDER_VENDOR_ID,
        MS_BASIC_RENDER_DEVICE_ID,
        0x2,
        "Microsoft Basic Render Driver",
        false,
        false,
        true,
    ));
    assert!(!should_include_dxgi_adapter_output(
        0x10DE,
        0x2684,
        0,
        "NVIDIA GeForce RTX 4090",
        false,
        true,
        true,
    ));
    assert_eq!(
        normalize_monitor_model_name("  Q27G2G3R4B\0 "),
        Some("Q27G2G3R4B".to_owned())
    );
    assert_eq!(normalize_monitor_model_name("Generic PnP Monitor"), None);
    assert_eq!(normalize_monitor_model_name("通用即插即用监视器"), None);
    #[cfg(windows)]
    assert_eq!(
        (
            nndesk_media::MF_HARDWARE_DEFAULT_MAX_WIDTH,
            nndesk_media::MF_HARDWARE_DEFAULT_MAX_HEIGHT
        ),
        (3840, 2160)
    );
}
