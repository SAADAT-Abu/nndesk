//! Issue #24 host capture/encode recovery regression tests:
//! 1. `HostMediaRunner::request_idr()` still guarantees IDR keyframe delivery through an atomic
//!    flag when the control command channel is full;
//! 2. the `AccessLost` delayed recovery state has observable diagnostic counts that return to zero
//!    after capture recovers;
//! 3. DXGI transient desktop access errors are classified separately from deterministic unsupported
//!    errors, and deterministic unsupported errors allow a transparent degradation to GDI.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig, PixelFormat,
        ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
#[cfg(windows)]
use nndesk_media::should_defer_dxgi_startup_recovery_for_hresult;
use nndesk_media::{
    HRESULT_DXGI_ERROR_ACCESS_LOST, HRESULT_DXGI_ERROR_SESSION_DISCONNECTED,
    HRESULT_DXGI_ERROR_UNSUPPORTED, HRESULT_E_ACCESSDENIED, HostMediaConfig, HostMediaRunner,
    is_deterministic_dxgi_unsupported_hresult, is_recoverable_dxgi_capture_hresult,
    is_transient_dxgi_capture_hresult, should_fallback_windows_dxgi_to_gdi,
};

/// Builds a minimal legal BGRA capture frame satisfying HostMediaRunner's size and memory layout
/// checks.
fn sample_frame(width: u32, height: u32) -> CapturedFrame {
    let stride = width * 4;
    let mut data = vec![0u8; (stride * height) as usize];
    for pixel in data.as_chunks_mut::<4>().0 {
        *pixel = [32, 64, 96, 255];
    }
    CapturedFrame {
        display_id: 0,
        width,
        height,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 1_000_000,
        dirty_rects: Vec::new(),
        data,
        cursor: None,
    }
}

/// Lightweight encoder double recording keyframe requests and encoded keyframe flags.
struct RecordingEncoder {
    keyframe_pending: bool,
    keyframe_requests: Arc<AtomicUsize>,
}

impl VideoEncoder for RecordingEncoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    fn request_keyframe(&mut self) {
        self.keyframe_pending = true;
        self.keyframe_requests.fetch_add(1, Ordering::SeqCst);
    }

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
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
            encode_time_us: 80,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// The first capture blocks on a test latch so the control command channel is full at the moment
/// under test; after release it returns one frame and then reports Unchanged.
struct BlockingFirstCapture {
    calls: Arc<AtomicU32>,
    entered_tx: mpsc::Sender<()>,
    release_rx: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl ScreenCapturer for BlockingFirstCapture {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            let _ = self.entered_tx.send(());
            let release = self.release_rx.lock().unwrap_or_else(|p| p.into_inner());
            let _ = release.recv_timeout(Duration::from_secs(3));
            Ok(CaptureOutcome::Frame(sample_frame(64, 64)))
        } else {
            Ok(CaptureOutcome::Unchanged)
        }
    }
}

/// Simulated capturer returning an unrecoverable error immediately, for verifying the media thread
/// no longer spins on retries at a high 25ms frequency.
struct FatalCaptureError {
    calls: Arc<AtomicUsize>,
}

impl ScreenCapturer for FatalCaptureError {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(AppError::Media("模拟不可恢复采集错误".to_owned()))
    }
}

/// Switchable simulated capturer: initially continuous AccessLost, and once released it returns one
/// real picture before going back to Unchanged.
struct ToggleAccessLostCapture {
    released: Arc<AtomicBool>,
    delivered_frame: Arc<AtomicBool>,
}

impl ScreenCapturer for ToggleAccessLostCapture {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if !self.released.load(Ordering::Acquire) {
            return Ok(CaptureOutcome::AccessLost);
        }
        if !self.delivered_frame.swap(true, Ordering::AcqRel) {
            Ok(CaptureOutcome::Frame(sample_frame(64, 64)))
        } else {
            Ok(CaptureOutcome::Unchanged)
        }
    }
}

/// Regression test: with the command channel filled by 32 `Reconfigure` entries, calling
/// `request_idr()` must still output an IDR on the next encode round,
/// without losing the keyframe request because a lossy `try_send(RequestIdr)` failed.
#[test]
fn host_runner_request_idr_guarantees_idr_when_command_channel_is_full() {
    let calls = Arc::new(AtomicU32::new(0));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let keyframe_requests = Arc::new(AtomicUsize::new(0));

    let mut runner = HostMediaRunner::spawn_with_capturer_builder(
        move || {
            Ok(Box::new(BlockingFirstCapture {
                calls: Arc::clone(&calls),
                entered_tx,
                release_rx,
            }))
        },
        Box::new(RecordingEncoder {
            keyframe_pending: false,
            keyframe_requests: Arc::clone(&keyframe_requests),
        }),
        HostMediaConfig {
            target_fps: 120,
            capture_timeout_ms: 5,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn HostMediaRunner");

    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("媒体线程应进入首个阻塞采集调用");

    let cfg = EncoderConfig {
        width: 64,
        height: 64,
        target_fps: 60,
        bitrate_kbps: 1500,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };
    let mut queued = 0usize;
    let mut observed_full = false;
    for _ in 0..128 {
        match runner.reconfigure(cfg.clone()) {
            Ok(()) => queued += 1,
            Err(_) => {
                observed_full = true;
                break;
            }
        }
    }
    assert!(queued >= 1, "应至少成功排队一条重配指令");
    assert!(observed_full, "连续发送重配指令必须能够填满命令通道");

    let before_requests = keyframe_requests.load(Ordering::SeqCst);
    runner.request_idr();
    release_tx.send(()).expect("解除首个采集阻塞");

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_recovery_keyframe = false;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match runner.encoded_receiver().recv_timeout(remaining) {
            Ok(packet) => {
                if packet.header.frame_seq > 1
                    && packet
                        .header
                        .frame_flags()
                        .is_ok_and(nndesk_protocol::FrameFlags::is_key_frame)
                {
                    saw_recovery_keyframe = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    assert!(
        saw_recovery_keyframe,
        "命令通道满时 request_idr 仍必须通过原子待发标志驱动下一帧输出 IDR"
    );
    assert!(
        keyframe_requests.load(Ordering::SeqCst) > before_requests,
        "pending_idr 被消费时必须再次调用 encoder.request_keyframe()"
    );

    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("优雅关闭 HostMediaRunner");
}

/// Regression test: while capture is continuously AccessLost, statistics explicitly mark the
/// delayed recovery state, and the count returns to zero once a real frame is returned after
/// recovery.
#[test]
fn host_runner_exposes_deferred_recovery_diagnostics_and_clears_on_recovery() {
    let released = Arc::new(AtomicBool::new(false));
    let delivered_frame = Arc::new(AtomicBool::new(false));
    let released_for_capturer = Arc::clone(&released);
    let delivered_for_capturer = Arc::clone(&delivered_frame);
    let mut runner = HostMediaRunner::spawn_with_capturer_builder(
        move || {
            Ok(Box::new(ToggleAccessLostCapture {
                released: released_for_capturer,
                delivered_frame: delivered_for_capturer,
            }))
        },
        Box::new(RecordingEncoder {
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
        }),
        HostMediaConfig {
            target_fps: 60,
            capture_timeout_ms: 5,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn HostMediaRunner");

    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !(runner.is_in_deferred_recovery() && runner.stats().access_lost_events > 0) {
        assert!(
            Instant::now() < wait_deadline,
            "连续 AccessLost 应可观测到延迟恢复诊断状态"
        );
        thread::sleep(Duration::from_millis(10));
    }

    released.store(true, Ordering::Release);
    let recover_deadline = Instant::now() + Duration::from_secs(2);
    while runner.is_in_deferred_recovery() || runner.stats().encoded_frames == 0 {
        assert!(
            Instant::now() < recover_deadline,
            "采集恢复后应清除延迟恢复态并产出首帧"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let stats = runner.stats();
    assert!(!runner.is_in_deferred_recovery());
    assert!(stats.encoded_frames >= 1);

    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("优雅关闭 HostMediaRunner");
}

/// Regression test: an unrecoverable runtime capture error must end the media thread immediately
/// and disconnect the output channel,
/// never allowed to keep spinning and spamming warnings on a 25ms period.
#[test]
fn host_runner_stops_retrying_fatal_capture_error() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_capturer = Arc::clone(&calls);
    let mut runner = HostMediaRunner::spawn_with_capturer_builder(
        move || {
            Ok(Box::new(FatalCaptureError {
                calls: calls_for_capturer,
            }))
        },
        Box::new(RecordingEncoder {
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
        }),
        HostMediaConfig {
            target_fps: 60,
            capture_timeout_ms: 5,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn HostMediaRunner");

    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "不可恢复采集错误后不得继续按 25ms 循环重试"
    );
    assert!(matches!(
        runner.encoded_receiver().try_recv(),
        Err(crossbeam_channel::TryRecvError::Disconnected)
    ));
    let fatal_reason = runner.fatal_exit_receiver().borrow().clone();
    assert!(
        fatal_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("unrecoverable")),
        "不可恢复采集错误必须写入可读致命退出原因: {fatal_reason:?}"
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("已终止的媒体线程应可立即回收");
}

/// Regression test: DXGI transient desktop access errors are strictly separated from deterministic
/// unsupported errors;
/// persistent `DXGI_ERROR_UNSUPPORTED` must be rejected in the Windows startup delayed recovery
/// decision and handed to the upper layer to degrade to GDI.
#[test]
fn dxgi_recovery_policy_separates_transient_access_from_deterministic_unsupported() {
    for transient in [
        HRESULT_E_ACCESSDENIED,
        HRESULT_DXGI_ERROR_ACCESS_LOST,
        HRESULT_DXGI_ERROR_SESSION_DISCONNECTED,
    ] {
        assert!(
            is_transient_dxgi_capture_hresult(transient),
            "0x{:08X} 必须归类为瞬态桌面访问错误",
            transient as u32
        );
        assert!(!is_deterministic_dxgi_unsupported_hresult(transient));
    }

    assert!(!is_transient_dxgi_capture_hresult(
        HRESULT_DXGI_ERROR_UNSUPPORTED
    ));
    assert!(is_deterministic_dxgi_unsupported_hresult(
        HRESULT_DXGI_ERROR_UNSUPPORTED
    ));
    // The compatibility classification function keeps the union semantics for existing tests and
    // diagnostics, but the delayed recovery decision must exclude deterministic unsupported errors.
    assert!(is_recoverable_dxgi_capture_hresult(
        HRESULT_DXGI_ERROR_UNSUPPORTED
    ));

    let unsupported = AppError::Media(
        "DuplicateOutput 失败：The system cannot find the file specified. (0x887A0004)".to_owned(),
    );
    assert!(should_fallback_windows_dxgi_to_gdi(&unsupported));
    let access_denied =
        AppError::Media("DuplicateOutput 失败：Access is denied. (0x80070005)".to_owned());
    assert!(!should_fallback_windows_dxgi_to_gdi(&access_denied));
    let access_lost = AppError::Media("AcquireNextFrame 失败：0x887A0026".to_owned());
    assert!(!should_fallback_windows_dxgi_to_gdi(&access_lost));
    let session_disconnected = AppError::Media("AcquireNextFrame 失败：0x887A0028".to_owned());
    assert!(!should_fallback_windows_dxgi_to_gdi(&session_disconnected));
    let not_found = AppError::NotFound("未找到 DXGI 显示器 #9".to_owned());
    assert!(!should_fallback_windows_dxgi_to_gdi(&not_found));
}

/// Windows startup delayed recovery decision: transient desktop access errors keep the delayed
/// recovery, while deterministic unsupported errors and budget exhaustion exit the retry.
#[cfg(windows)]
#[test]
fn dxgi_startup_recovery_defers_only_transient_access_errors() {
    for transient in [
        HRESULT_E_ACCESSDENIED,
        HRESULT_DXGI_ERROR_ACCESS_LOST,
        HRESULT_DXGI_ERROR_SESSION_DISCONNECTED,
    ] {
        assert!(
            should_defer_dxgi_startup_recovery_for_hresult(true, Some(transient)),
            "0x{:08X} 启动预算耗尽后仍应保持延迟恢复",
            transient as u32
        );
    }
    assert!(!should_defer_dxgi_startup_recovery_for_hresult(
        true,
        Some(HRESULT_DXGI_ERROR_UNSUPPORTED)
    ));
    assert!(!should_defer_dxgi_startup_recovery_for_hresult(
        false,
        Some(HRESULT_DXGI_ERROR_ACCESS_LOST)
    ));
}
