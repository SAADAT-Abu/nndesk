//! Wave 2 deep root-cause regression tests: instant wakeup from the 750ms static keepalive,
//! mid-stream resolution hot rebuild (immune to old ABR size jitter), the hardware codec resolution
//! increase closed loop and 500ms periodic IDR self-healing.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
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
#[cfg(windows)]
use nndesk_media::probe_local_codecs;
use nndesk_media::{
    DEFAULT_STILL_KEEPALIVE_INTERVAL, DecoderFactory, EncoderFactory, HostMediaConfig,
    HostMediaRunner, ViewerMediaRunner, codec::annex_b::ParameterSetCache,
};
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

fn make_encoder_cfg(width: u32, height: u32, bitrate_kbps: u32) -> EncoderConfig {
    EncoderConfig {
        width,
        height,
        target_fps: 60,
        bitrate_kbps,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    }
}

fn make_patterned_bgra_frame(width: u32, height: u32, seed: u32) -> CapturedFrame {
    let stride = width * 4;
    let mut data = vec![0u8; (stride as usize) * (height as usize)];
    let patch_x = (seed * 24) % width.max(1);
    for y in 0..height {
        for x in 0..width {
            let off = (y * stride + x * 4) as usize;
            let (b, g, r) = if x >= patch_x && x < (patch_x + 48).min(width) && y < height / 2 {
                (32, 224, 48)
            } else if x < width / 2 {
                (212, 48, 36)
            } else {
                (36, 56, 214)
            };
            data[off..off + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
    CapturedFrame {
        display_id: 0,
        width,
        height,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: u64::from(seed + 1) * 16_667,
        dirty_rects: Vec::new(),
        data,
        cursor: None,
    }
}

/// Controllable capturer simulating DXGI kernel event wakeup semantics: without new frames it
/// blocks for at most `timeout_ms` and returns `Unchanged`,
/// and once an external desktop action is triggered it wakes within `<1ms` and returns the latest
/// frame (precisely verifying the instant wakeup during the `750ms` keepalive period).
struct EventDrivenWakeupCapturer {
    width: u32,
    height: u32,
    signal: Arc<(Mutex<Option<u32>>, Condvar)>,
}

impl ScreenCapturer for EventDrivenWakeupCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            width: self.width,
            height: self.height,
            is_primary: true,
            ..DisplayInfo::default()
        }])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let (lock, cv) = &*self.signal;
        let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let wait = Duration::from_millis(u64::from(timeout_ms.min(16)));
        let (mut guard, _) = cv
            .wait_timeout_while(guard, wait, |p| p.is_none())
            .unwrap_or_else(|p| p.into_inner());
        Ok(match guard.take() {
            Some(seed) => {
                CaptureOutcome::Frame(make_patterned_bgra_frame(self.width, self.height, seed))
            }
            None => CaptureOutcome::Unchanged,
        })
    }
}

/// Verifies that once the pipeline has converged into the real `750ms` (`~1.33fps`)
/// `STILL_KEEPALIVE` static keepalive phase,
/// a sudden desktop change (such as clicking the Start menu/dragging a window) wakes capture and
/// encoding in far less than `50ms`, never stuck in the `750ms` timer.
#[test]
fn static_750ms_keepalive_wakes_on_motion_frame_with_sub_frame_latency() {
    let signal = Arc::new((Mutex::new(Some(1u32)), Condvar::new()));
    let capturer = Box::new(EventDrivenWakeupCapturer {
        width: 320,
        height: 192,
        signal: Arc::clone(&signal),
    });
    let (_, encoder) = EncoderFactory::create(
        VideoCodecKind::H264,
        make_encoder_cfg(320, 192, 2_500),
        false,
    )
    .expect("OpenH264 encoder");

    let mut host = HostMediaRunner::spawn(
        capturer,
        encoder,
        HostMediaConfig {
            capture_timeout_ms: 12,
            keepalive_interval: DEFAULT_STILL_KEEPALIVE_INTERVAL,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn HostMediaRunner");

    let enter_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < enter_deadline && !host.is_in_keepalive() {
        let _ = host
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(15));
    }
    assert!(
        host.is_in_keepalive(),
        "静止收敛后必须进入 750ms STILL_KEEPALIVE 状态"
    );
    while host.encoded_receiver().try_recv().is_ok() {}

    // Waits only 90ms (with about 660ms left before the next 750ms keepalive pulse!), then suddenly
    // injects a desktop motion frame.
    std::thread::sleep(Duration::from_millis(90));
    let trigger_at = Instant::now();
    {
        let (lock, cv) = &*signal;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = Some(42);
        cv.notify_all();
    }

    let woken_pkt = host
        .encoded_receiver()
        .recv_timeout(Duration::from_millis(200))
        .expect("突发运动帧必须瞬时唤醒编码输出");
    let wakeup_latency = trigger_at.elapsed();
    let flags = woken_pkt.header.frame_flags().expect("valid flags");

    assert!(
        !flags.is_still_keepalive(),
        "唤醒首包必须为真实运动帧而非保活脉冲帧"
    );
    assert!(
        !host.is_in_keepalive(),
        "收到运动帧后必须立即退出 keepalive 标志"
    );
    assert!(
        wakeup_latency < Duration::from_millis(50),
        "从 750ms 静态保活态唤醒并完成编码派发耗时必须远低于 50ms（绝不能睡等 750ms），实测={wakeup_latency:?}"
    );

    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("clean shutdown");
}

/// Synthetic capturer that can hot switch its output resolution at runtime (simulating
/// `SetDisplayMode` / virtual display scaling / DPI changes).
struct DynamicResolutionCapturer {
    packed_wh: Arc<AtomicUsize>,
    frame_counter: AtomicU32,
}

impl ScreenCapturer for DynamicResolutionCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        let packed = self.packed_wh.load(Ordering::Acquire);
        Ok(vec![DisplayInfo {
            width: ((packed >> 16) & 0xFFFF) as u32,
            height: (packed & 0xFFFF) as u32,
            is_primary: true,
            is_virtual: true,
            ..DisplayInfo::default()
        }])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let packed = self.packed_wh.load(Ordering::Acquire);
        let (w, h) = (((packed >> 16) & 0xFFFF) as u32, (packed & 0xFFFF) as u32);
        let seq = self.frame_counter.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(8));
        Ok(CaptureOutcome::Frame(make_patterned_bgra_frame(w, h, seq)))
    }
}

/// Verifies that when the resolution jumps mid-stream from `320x192` to `640x360`:
/// 1. the encoder hot rebuilds automatically and forces a `KEY_FRAME` IDR carrying the new
///    `SPS/PPS` on the first frame at the new resolution;
/// 2. `ViewerMediaRunner` decodes the new `640x360` picture smoothly with zero errors;
/// 3. later periodic ABR `reconfigure` calls carrying the old `320x192` initial size never push the
///    encoder back to the old size or create an IDR storm.
#[test]
fn mid_stream_resolution_change_hot_recreates_encoder_and_resists_stale_abr_reconfigure() {
    let packed_wh = Arc::new(AtomicUsize::new((320usize << 16) | 192usize));
    let capturer = Box::new(DynamicResolutionCapturer {
        packed_wh: Arc::clone(&packed_wh),
        frame_counter: AtomicU32::new(0),
    });
    let initial_cfg = make_encoder_cfg(320, 192, 2_000);
    let (_, encoder) = EncoderFactory::create(VideoCodecKind::H264, initial_cfg.clone(), false)
        .expect("OpenH264 encoder");
    let (_, decoder) =
        DecoderFactory::create(VideoCodecKind::H264, false).expect("OpenH264 decoder");

    let mut host = HostMediaRunner::spawn(
        capturer,
        encoder,
        HostMediaConfig {
            target_fps: 60,
            capture_timeout_ms: 8,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn HostMediaRunner");
    let mut viewer = ViewerMediaRunner::spawn(decoder, 16, None).expect("spawn ViewerMediaRunner");
    let slot = viewer.latest_frame_slot();

    // 1. First runs the 320x192 phase stably.
    let mut got_initial_320 = false;
    let phase1_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < phase1_deadline && !got_initial_320 {
        if let Ok(pkt) = host
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(20))
        {
            let _ = viewer.try_submit_encoded(pkt);
        }
        got_initial_320 = slot
            .take_latest()
            .is_some_and(|f| (f.width, f.height) == (320, 192));
    }
    assert!(got_initial_320, "首阶段必须成功解码出 320x192 画面");

    // 2. Hot switches the capture resolution mid-stream to 640x360!
    packed_wh.store((640usize << 16) | 360usize, Ordering::Release);

    let mut saw_resized_idr_with_sps_pps = false;
    let mut got_decoded_640 = false;
    let phase2_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < phase2_deadline && !got_decoded_640 {
        if let Ok(pkt) = host
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(20))
        {
            if pkt.header.frame_flags().is_ok_and(FrameFlags::is_key_frame) {
                let summary =
                    ParameterSetCache::new().inspect_and_update(VideoCodecKind::H264, &pkt.payload);
                saw_resized_idr_with_sps_pps |=
                    summary.has_sps && summary.has_pps && summary.has_idr;
            }
            let _ = viewer.try_submit_encoded(pkt);
        }
        got_decoded_640 = slot
            .take_latest()
            .is_some_and(|f| (f.width, f.height) == (640, 360));
    }
    assert!(
        saw_resized_idr_with_sps_pps,
        "分辨率跳变后必须立即输出包含新鲜内联 SPS/PPS 的 IDR 关键帧"
    );
    assert!(got_decoded_640, "解码器必须无缝输出新分辨率 640x360 画面");
    assert_eq!(viewer.stats().decode_errors, 0);

    // 3. Simulates the host ABR sending 3 consecutive bitrate hot adjustments carrying the old
    //    initial size (320x192): pushing the encoder back to 320x192 is strictly forbidden!
    let kf_before_abr = host.stats().keyframes;
    for kbps in [2_600u32, 3_200, 3_900] {
        let mut stale_abr_cfg = initial_cfg.clone();
        stale_abr_cfg.bitrate_kbps = kbps;
        host.reconfigure(stale_abr_cfg).expect("ABR reconfigure");
        for _ in 0..3 {
            if let Ok(pkt) = host
                .encoded_receiver()
                .recv_timeout(Duration::from_millis(30))
            {
                let _ = viewer.try_submit_encoded(pkt);
            }
        }
    }
    let post_abr_frame = slot
        .wait_latest(Duration::from_secs(1))
        .expect("ABR 热调后持续产出帧");
    assert_eq!(
        (post_abr_frame.width, post_abr_frame.height),
        (640, 360),
        "携带旧初始宽高的 ABR Reconfigure 绝不能把已升级的 640x360 画面打回 320x192"
    );
    assert!(
        host.stats().keyframes <= kf_before_abr + 1,
        "纯码率 ABR Reconfigure 不得触发编码器分辨率反复重建风暴：before={kf_before_abr}, after={}",
        host.stats().keyframes
    );

    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
    host.shutdown(deadline).expect("host shutdown");
    viewer.shutdown(deadline).expect("viewer shutdown");
}

/// Verifies the closed loop of a dynamic mid-stream `1280x720 -> 2560x1440` resolution increase
/// with real hardware encoders/decoders on Windows hosts with a physical GPU.
#[cfg(windows)]
#[test]
fn hardware_hevc_mid_stream_resize_720p_to_1440p_loopback_when_available() {
    let report = probe_local_codecs();
    let has_hw = report
        .best_encoder(VideoCodecKind::Hevc)
        .is_some_and(|d| d.is_hardware)
        && report
            .best_decoder(VideoCodecKind::Hevc)
            .is_some_and(|d| d.is_hardware);
    if !has_hw {
        return;
    }

    let (_, mut encoder) = EncoderFactory::create(
        VideoCodecKind::Hevc,
        make_encoder_cfg(1280, 720, 12_000),
        true,
    )
    .expect("HW HEVC encoder");
    if !encoder.is_hardware() {
        return;
    }
    let (_, mut decoder) =
        DecoderFactory::create(VideoCodecKind::Hevc, true).expect("HW HEVC decoder");

    let mut out = Vec::new();
    let mut seq = 1u64;
    let mut saw_720p = false;
    let mut saw_1440p = false;

    for &(w, h) in &[(1280u32, 720u32), (2560u32, 1440u32)] {
        for i in 0..6u32 {
            let meta = encoder
                .encode(&make_patterned_bgra_frame(w, h, i), &mut out)
                .expect("HW encode resize");
            if out.is_empty() {
                continue;
            }
            if i == 0 {
                assert!(meta.is_keyframe, "切换至 {w}x{h} 首包必须强制为 IDR 关键帧");
            }
            let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
            if meta.is_keyframe {
                flags = flags.with(FrameFlags::KEY_FRAME);
            }
            let hdr = VideoFrameHeader::new(
                seq,
                seq * 16_667,
                0,
                WireVideoCodec::Hevc,
                flags,
                out.len() as u32,
            );
            seq += 1;
            if let Some(dec) = decoder
                .decode(&EncodedFrame {
                    header: hdr,
                    payload: out.clone(),
                })
                .expect("HW decode resize")
            {
                saw_720p |= (dec.width, dec.height) == (1280, 720);
                saw_1440p |= (dec.width, dec.height) == (2560, 1440);
            }
        }
    }
    assert!(
        saw_720p && saw_1440p,
        "硬件编解码器必须平滑完成 720p -> 2K(1440p) 流中途升分辨率闭环（720p={saw_720p}, 1440p={saw_1440p}）"
    );
}

/// Simulates a hardware MFT decoder that silently returns `Ok(None)` (not `Err`) for non-keyframes
/// without a reference frame, recovering output only after receiving a `KEY_FRAME`.
struct SilentDropUntilIdrDecoder(AtomicBool);

impl VideoDecoder for SilentDropUntilIdrDecoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }
    fn is_hardware(&self) -> bool {
        true
    }
    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        if packet
            .header
            .frame_flags()
            .is_ok_and(FrameFlags::is_key_frame)
        {
            self.0.store(true, Ordering::Release);
        }
        if !self.0.load(Ordering::Acquire) {
            return Ok(None);
        }
        Ok(Some(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: 900,
            width: 320,
            height: 192,
            stride: 320 * 4,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0u8; 320 * 192 * 4],
        }))
    }
    fn flush(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Verifies that when the decoder silently returns `Ok(None)` for orphan P frames because the first
/// frame IDR was lost or after `request_flush()`,
/// `ViewerMediaRunner` immediately triggers `on_idr_needed` and retries automatically on a `500ms`
/// period while no keyframe arrives, stopping once a real IDR is decoded.
#[test]
fn viewer_runner_retries_on_idr_needed_every_500ms_on_orphan_none_until_idr_decoded() {
    let mut viewer = ViewerMediaRunner::spawn(
        Box::new(SilentDropUntilIdrDecoder(AtomicBool::new(false))),
        4,
        None,
    )
    .expect("spawn ViewerMediaRunner");

    let idr_requests = Arc::new(AtomicUsize::new(0));
    let req_clone = Arc::clone(&idr_requests);
    viewer.set_on_idr_needed(Arc::new(move || {
        req_clone.fetch_add(1, Ordering::SeqCst);
    }));

    let flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
    for seq in 2..=3u64 {
        let p_hdr = VideoFrameHeader::new(seq, seq * 16_000, 0, WireVideoCodec::H264, flags, 4);
        assert!(viewer.try_submit_encoded(EncodedFrame {
            header: p_hdr,
            payload: vec![0, 0, 0, 1],
        }));
    }

    std::thread::sleep(Duration::from_millis(80));
    assert!(idr_requests.load(Ordering::SeqCst) >= 1);

    std::thread::sleep(Duration::from_millis(540));
    let count_before_idr = idr_requests.load(Ordering::SeqCst);
    assert!(
        count_before_idr >= 2,
        "500ms 催促次数不足：{count_before_idr}"
    );

    let idr_payload = vec![
        0, 0, 0, 1, 0x67, 0x42, 0, 0x1E, 0, 0, 0, 1, 0x68, 0xCE, 0, 0, 0, 1, 0x65, 0x88,
    ];
    let idr_hdr = VideoFrameHeader::new(
        10,
        200_000,
        0,
        WireVideoCodec::H264,
        flags.with(FrameFlags::KEY_FRAME),
        idr_payload.len() as u32,
    );
    assert!(viewer.try_submit_encoded(EncodedFrame {
        header: idr_hdr,
        payload: idr_payload,
    }));

    let decoded = viewer
        .latest_frame_slot()
        .wait_latest(Duration::from_secs(1))
        .expect("IDR 到达后应立即恢复解码输出");
    assert_eq!(decoded.frame_seq, 10);

    let settled_count = idr_requests.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(560));
    assert_eq!(idr_requests.load(Ordering::SeqCst), settled_count);

    viewer
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("clean shutdown");
}

/// Controllable gate recording decoder: after the first frame enters it blocks waiting for the test
/// thread to release it, while recording every frame sequence actually passed to `decode()`.
struct GatedRecordingDecoder {
    first_entered: Arc<AtomicBool>,
    release_first: Arc<AtomicBool>,
    decoded_seqs: Arc<std::sync::Mutex<Vec<u64>>>,
}

impl VideoDecoder for GatedRecordingDecoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let seq = packet.header.frame_seq;
        if seq == 1 {
            self.first_entered.store(true, Ordering::Release);
            while !self.release_first.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        self.decoded_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(seq);
        Ok(Some(DecodedFrame {
            frame_seq: seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: 500,
            width: 320,
            height: 192,
            stride: 320 * 4,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0u8; 320 * 192 * 4],
        }))
    }

    fn flush(&mut self) {}
}

/// Regression test: verifies `ViewerMediaRunner` automatically skips old P frames ahead that are
/// bound to be overwritten when a newer IDR keyframe is backlogged in the queue (0ms catch-up),
/// while decoding every P frame strictly in order when there is no newer IDR in the queue, never
/// breaking the reference chain.
#[test]
fn viewer_runner_fast_forwards_to_queued_idr_while_preserving_in_order_p_frames() {
    let first_entered = Arc::new(AtomicBool::new(false));
    let release_first = Arc::new(AtomicBool::new(false));
    let decoded_seqs = Arc::new(std::sync::Mutex::new(Vec::new()));

    let mut viewer = ViewerMediaRunner::spawn(
        Box::new(GatedRecordingDecoder {
            first_entered: Arc::clone(&first_entered),
            release_first: Arc::clone(&release_first),
            decoded_seqs: Arc::clone(&decoded_seqs),
        }),
        8,
        None,
    )
    .expect("spawn ViewerMediaRunner");

    let mk_pkt = |seq: u64, is_idr: bool| {
        let mut flags = FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT);
        if is_idr {
            flags = flags.with(FrameFlags::KEY_FRAME);
        }
        let payload = if is_idr {
            vec![0, 0, 0, 1, 0x65, 0x88]
        } else {
            vec![0, 0, 0, 1, 0x41, 0x9A]
        };
        EncodedFrame {
            header: VideoFrameHeader::new(
                seq,
                seq * 16_000,
                0,
                WireVideoCodec::H264,
                flags,
                payload.len() as u32,
            ),
            payload,
        }
    };

    // 1. Sends first frame 1 and waits for the decode thread to enter the blocking gate, simulating
    //    a transient stall from window resizing/rendering.
    assert!(viewer.try_submit_encoded(mk_pkt(1, true)));
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !first_entered.load(Ordering::Acquire) {
        assert!(Instant::now() < wait_deadline, "解码线程未在超时内进入首帧");
        std::thread::sleep(Duration::from_millis(2));
    }

    // 2. While the first frame blocks, piles up P2, P3, P4 and a newer IDR5 + P6 in the queue, then
    //    releases it.
    assert!(viewer.try_submit_encoded(mk_pkt(2, false)));
    assert!(viewer.try_submit_encoded(mk_pkt(3, false)));
    assert!(viewer.try_submit_encoded(mk_pkt(4, false)));
    assert!(viewer.try_submit_encoded(mk_pkt(5, true)));
    assert!(viewer.try_submit_encoded(mk_pkt(6, false)));
    release_first.store(true, Ordering::Release);

    let wait_p6 = Instant::now() + Duration::from_secs(2);
    loop {
        let seen = decoded_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if seen.last() == Some(&6) {
            assert_eq!(
                seen,
                vec![1, 5, 6],
                "积压队列中存在更新 IDR5 时应跳过过时的 P2/P3/P4 直接解码 IDR5 与后续 P6"
            );
            break;
        }
        assert!(
            Instant::now() < wait_p6,
            "等待追平至 P6 超时，已解：{seen:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // 3. Without a new IDR, sends P7/P8/P9 in a row, which must be decoded strictly in order frame
    //    by frame, never missing a frame.
    assert!(viewer.try_submit_encoded(mk_pkt(7, false)));
    assert!(viewer.try_submit_encoded(mk_pkt(8, false)));
    assert!(viewer.try_submit_encoded(mk_pkt(9, false)));
    let wait_p9 = Instant::now() + Duration::from_secs(2);
    loop {
        let seen = decoded_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if seen.last() == Some(&9) {
            assert_eq!(
                seen,
                vec![1, 5, 6, 7, 8, 9],
                "队列中无更新 IDR 时所有连续 P 帧必须严格保序解码"
            );
            break;
        }
        assert!(
            Instant::now() < wait_p9,
            "等待连续 P 帧解码超时，已解：{seen:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    viewer
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("clean shutdown");
}
