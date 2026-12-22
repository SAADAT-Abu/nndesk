//! Regression tests for the Windows screen-off wake policy, DXGI recoverable HRESULT classification
//! and capture dedicated thread construction.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig,
        ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    HRESULT_DXGI_ERROR_ACCESS_LOST, HRESULT_DXGI_ERROR_INVALID_CALL,
    HRESULT_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, HRESULT_DXGI_ERROR_SESSION_DISCONNECTED,
    HRESULT_DXGI_ERROR_UNSUPPORTED, HRESULT_E_ACCESSDENIED, HostMediaConfig, HostMediaRunner,
    is_recoverable_dxgi_capture_hresult, should_trigger_wake_pulse, startup_capture_retry_budget,
};

struct ThreadCheckedCapturer;

impl ScreenCapturer for ThreadCheckedCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        thread::sleep(Duration::from_millis(5));
        Ok(CaptureOutcome::Unchanged)
    }
}

struct NoopEncoder;

impl VideoEncoder for NoopEncoder {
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
        output: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        output.clear();
        output.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        Ok(EncodedPacketMeta {
            is_keyframe: true,
            encode_time_us: 100,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// Verifies every DXGI `HRESULT` for screen-off/lock screen/desktop switches is judged
/// self-healable, and non-desktop fatal errors are not misjudged.
#[test]
fn recoverable_dxgi_hresults_cover_access_denied_and_desktop_transitions() {
    for code in [
        HRESULT_E_ACCESSDENIED,
        HRESULT_DXGI_ERROR_ACCESS_LOST,
        HRESULT_DXGI_ERROR_INVALID_CALL,
        HRESULT_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
        HRESULT_DXGI_ERROR_UNSUPPORTED,
        HRESULT_DXGI_ERROR_SESSION_DISCONNECTED,
    ] {
        assert!(
            is_recoverable_dxgi_capture_hresult(code),
            "期望 HRESULT 0x{:08X} 判定为可恢复",
            code as u32
        );
    }
    assert!(!is_recoverable_dxgi_capture_hresult(0));
    assert!(!is_recoverable_dxgi_capture_hresult(0x8007_000E_u32 as i32)); // E_OUTOFMEMORY
    assert!(!is_recoverable_dxgi_capture_hresult(0x8007_0057_u32 as i32)); // E_INVALIDARG
}

/// Verifies the `SYSTEM` service mode has a more lenient screen-off wake retry window, while
/// ordinary user mode fails fast with clear guidance.
#[test]
fn startup_retry_budget_scales_with_system_privilege() {
    let sys_budget = startup_capture_retry_budget(true);
    let user_budget = startup_capture_retry_budget(false);
    assert!(sys_budget.max_attempts > user_budget.max_attempts);
    assert!(sys_budget.retry_interval >= Duration::from_millis(50));
    assert!(user_budget.retry_interval >= Duration::from_millis(50));

    let total_sys_ms = u128::from(sys_budget.max_attempts) * sys_budget.retry_interval.as_millis();
    let total_user_ms =
        u128::from(user_budget.max_attempts) * user_budget.retry_interval.as_millis();
    assert!((2_000..=5_000).contains(&total_sys_ms));
    assert!((400..=1_000).contains(&total_user_ms));
}

/// Verifies the wake pulse cooldown decision fires immediately the first time, suppresses within
/// the cooldown and allows again after it.
#[test]
fn wake_pulse_cooldown_suppresses_high_frequency_retries() {
    let t0 = Instant::now();
    let cooldown = Duration::from_millis(800);
    assert!(should_trigger_wake_pulse(None, t0, cooldown));
    assert!(!should_trigger_wake_pulse(
        Some(t0),
        t0 + Duration::from_millis(200),
        cooldown
    ));
    assert!(should_trigger_wake_pulse(
        Some(t0),
        t0 + Duration::from_millis(800),
        cooldown
    ));
}

/// Verifies `HostMediaRunner::spawn_with_capturer_builder` builds the capturer inside the dedicated
/// `nndesk-host-media` thread,
/// and that on construction failure it passes back the original error synchronously and reaps the
/// thread cleanly.
#[test]
fn host_media_runner_builds_capturer_on_dedicated_media_thread() {
    let built_on_media_thread = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&built_on_media_thread);
    let mut runner = HostMediaRunner::spawn_with_capturer_builder(
        move || {
            let name = thread::current().name().unwrap_or_default().to_owned();
            flag.store(name == "nndesk-host-media", Ordering::SeqCst);
            Ok(Box::new(ThreadCheckedCapturer))
        },
        Box::new(NoopEncoder),
        HostMediaConfig::default(),
        None,
    )
    .expect("专用采集线程构造采集器应成功");

    assert!(
        built_on_media_thread.load(Ordering::SeqCst),
        "采集器必须在 nndesk-host-media 专用线程内创建"
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("优雅退出成功");

    let err = HostMediaRunner::spawn_with_capturer_builder(
        || {
            Err(AppError::Media(
                "DuplicateOutput 失败 (0x80070005)".to_owned(),
            ))
        },
        Box::new(NoopEncoder),
        HostMediaConfig::default(),
        None,
    )
    .err()
    .expect("构造失败必须同步透传错误");
    assert!(err.to_string().contains("0x80070005"));
}

/// Regression test: when the DXGI startup retry budget is exhausted, only recoverable HRESULTs
/// (such as lock screen `0x80070005` / `ACCESS_LOST`) enter the delayed recovery state.
#[cfg(windows)]
#[test]
fn deferred_dxgi_startup_recovery_policy_matches_recoverable_hresults() {
    use nndesk_media::should_defer_dxgi_startup_recovery;

    assert!(should_defer_dxgi_startup_recovery(
        is_recoverable_dxgi_capture_hresult(HRESULT_E_ACCESSDENIED)
    ));
    assert!(should_defer_dxgi_startup_recovery(
        is_recoverable_dxgi_capture_hresult(HRESULT_DXGI_ERROR_ACCESS_LOST)
    ));
    assert!(!should_defer_dxgi_startup_recovery(false));
}
