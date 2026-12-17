//! Wave 2 深度根因回归测试：750ms 静态保活瞬时唤醒、流中途分辨率热重建（免疫旧 ABR 尺寸抖动）、硬编解码升分辨率闭环与 500ms 周期 IDR 自愈。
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

/// 模拟 DXGI 内核事件唤醒语义的可控采集器：无新帧时阻塞最多 `timeout_ms` 返回 `Unchanged`，
/// 一旦外部触发桌面动作则 `<1ms` 立即唤醒返回最新帧（精确验证 `750ms` 保活期瞬时唤醒）。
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

/// 验证当管线已收敛进入真实 `750ms`（`~1.33fps`）`STILL_KEEPALIVE` 静态保活阶段时，
/// 突发桌面变化（如点击开始菜单/拖窗）在远小于 `50ms` 内立即唤醒采集与编码，绝不卡在 `750ms` 定时器里。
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

    // 仅等待 90ms（此时距离下一次 750ms 保活脉冲还有约 660ms！），突然注入桌面运动帧。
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

/// 可在运行期热切换输出分辨率的合成采集器（模拟 `SetDisplayMode` / 虚拟屏缩放 / DPI 变更）。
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

/// 验证流中途分辨率从 `320x192` 跳变至 `640x360` 时：
/// 1. 编码器自动热重建并在新分辨率首帧强制输出携带新 `SPS/PPS` 的 `KEY_FRAME` IDR；
/// 2. `ViewerMediaRunner` 零报错平滑解码出 `640x360` 新画面；
/// 3. 随后周期性下发携带旧 `320x192` 初始宽高的 ABR `reconfigure` 绝不会把编码器打回旧尺寸或制造 IDR 风暴。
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

    // 1. 先稳定跑通 320x192 首阶段。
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

    // 2. 流中途热切采集分辨率至 640x360！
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

    // 3. 模拟宿主 ABR 携旧初始宽高（320x192）连续下发 3 次码率热调：严禁把编码器打回 320x192！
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

/// 在具备物理 GPU 的 Windows 主机上验证真实硬件编码器/解码器流中途 `1280x720 -> 2560x1440` 动态升分辨率闭环。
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

/// 模拟无参考帧时对非关键帧静默返回 `Ok(None)`（而非 `Err`）的硬件 MFT 解码器，仅在收到 `KEY_FRAME` 时恢复输出。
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

/// 验证当解码器因首帧 IDR 丢失或 `request_flush()` 对孤立 P 帧静默返回 `Ok(None)` 时，
/// `ViewerMediaRunner` 立即触发 `on_idr_needed`，并在迟迟未收到关键帧期间按 `500ms` 周期自动重试，直至真 IDR 解出后停止。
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

/// 可控门闸记录解码器：首帧进入后阻塞等待测试线程放行，同时记录实际送入 `decode()` 的全部帧序号。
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

/// 回归测试：验证 `ViewerMediaRunner` 在队列积压出更新的 IDR 关键帧时自动跳过前方注定被覆写的旧 P 帧（0ms 追平），
/// 而在队列内无更新 IDR 时严格保序解码每一帧 P 帧，绝不破坏参考链。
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

    // 1. 送入首帧 1 并等待解码线程进入阻塞门闸，模拟窗口缩放/渲染瞬时卡顿。
    assert!(viewer.try_submit_encoded(mk_pkt(1, true)));
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !first_entered.load(Ordering::Acquire) {
        assert!(Instant::now() < wait_deadline, "解码线程未在超时内进入首帧");
        std::thread::sleep(Duration::from_millis(2));
    }

    // 2. 在首帧阻塞期间向队列堆积 P2, P3, P4 与更新的 IDR5 + P6，然后放行。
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

    // 3. 无新 IDR 时连续送入 P7/P8/P9，必须逐帧保序解码，绝不漏帧。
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
