//! Module of high priority dedicated OS media thread runners: bridges synchronous capture/codec
//! with the async transport/render layers,
//! delivering without blocking and strictly following `ShutdownDeadline` for graceful exit and
//! resource reclamation.
//!
//! @author kongweiguang

pub mod cursor_boundary_feed;
pub mod cursor_mailbox;
pub mod host_recovery;
pub mod host_runner;
#[cfg(target_os = "macos")]
pub mod mac_vram_host;
pub mod still_keepalive;
pub mod stream_budget;
#[cfg(all(test, windows))]
#[path = "../../tests/suites/pipeline_thread_exit.rs"]
mod thread_exit_tests;
mod viewer_codec_switch;
mod viewer_recovery;
pub mod viewer_runner;
#[cfg(windows)]
pub mod win_vram_host;
#[cfg(windows)]
pub mod win_window_host;

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline, ports::media::EncoderConfig,
    ports::transport::VideoSendBackpressureToken,
};
use nndesk_domain::CursorCaptureMode;

pub use cursor_mailbox::{
    CursorBoundaryFeed, CursorBoundaryFeedSender, CursorCaptureBoundary, CursorMailbox,
    cursor_observation_from_info,
};
pub use host_recovery::{
    ENCODER_RECOVERY_MIN_INTERVAL, ENCODER_RUNTIME_FAILURE_THRESHOLD, EncoderFailureKind,
    EncoderFailureTracker, HostEncoderFailure,
};
pub use host_runner::{
    HostCursorCommandHandle, HostEncoderRecoveryReceiver, HostFatalExitReceiver, HostMediaRunner,
    HostMediaStats,
};
pub use still_keepalive::{
    DEFAULT_STILL_KEEPALIVE_INTERVAL, STILL_FRAME_REFINEMENT_COUNT,
    STILL_FRAME_REFINEMENT_INTERVAL, STILL_REFINEMENT_CONVERGED_BYTES, StillPacingTracker,
    UnchangedEncodeAction,
};
pub use viewer_runner::{
    DECODER_REBUILD_ERROR_THRESHOLD, DecoderRebuilder, VIEWER_IDR_STALL_RETRY_INTERVAL,
    ViewerIdrNeededCallback, ViewerMediaRunner, ViewerMediaStats,
};

/// Optional host encode backpressure probe hook: returns `true` when the downstream network send
/// queue is congested, hinting the capture loop to defer redundant P frame encoding.
#[derive(Clone)]
pub struct HostEncodeBackpressureHook(Arc<dyn Fn() -> bool + Send + Sync>);

impl fmt::Debug for HostEncodeBackpressureHook {
    /// Prints a short debug summary of the backpressure probe hook, since closures cannot derive
    /// `Debug` automatically.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HostEncodeBackpressureHook(..)")
    }
}

impl HostEncodeBackpressureHook {
    /// Builds a backpressure hook from any thread-safe boolean probe closure.
    pub fn new(probe: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(probe))
    }

    /// Builds a zero-allocation backpressure hook from a shared `AtomicBool` flag.
    pub fn from_atomic_flag(flag: Arc<AtomicBool>) -> Self {
        Self::new(move || flag.load(Ordering::Acquire))
    }

    /// Queries whether the downstream send channel is currently congested by backpressure.
    pub fn is_backpressured(&self) -> bool {
        (self.0)()
    }
}

/// Host media pipeline startup parameters.
#[derive(Clone, Debug)]
pub struct HostMediaConfig {
    pub initial_display_id: u16,
    pub target_fps: u16,
    pub capture_timeout_ms: u32,
    pub encoded_queue_depth: usize,
    pub cursor_queue_depth: usize,
    /// Cursor compositing mode requested at capture thread startup and hot switches; the actual
    /// degraded result is whatever the runner confirms.
    pub cursor_capture_mode: CursorCaptureMode,
    /// First frame sequence (default `1`); when `HostMediaRunner` is hot rebuilt it continues the
    /// old instance's `next_frame_seq()` so the sequence never goes backwards.
    pub initial_frame_seq: u64,
    /// Interval of static keepalive repeat P frames after the picture refinement converges (default
    /// `750ms` ~ `1.33fps`).
    pub keepalive_interval: Duration,
    /// Optional downstream send backpressure suppression hook (for the transport layer's
    /// `VideoSendBackpressureToken` or test injection).
    pub backpressure_hook: Option<HostEncodeBackpressureHook>,
}

impl Default for HostMediaConfig {
    /// Builds the default host media config with 60fps, a 16ms capture timeout and a 750ms static
    /// keepalive period.
    fn default() -> Self {
        Self {
            initial_display_id: 0,
            target_fps: 60,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 16,
            cursor_capture_mode: CursorCaptureMode::Excluded,
            initial_frame_seq: 1,
            keepalive_interval: DEFAULT_STILL_KEEPALIVE_INTERVAL,
            backpressure_hook: None,
        }
    }
}

impl HostMediaConfig {
    /// Sets the cursor capture mode requested at startup; when the backend does not support it
    /// `set_cursor_capture_mode` returns the real degraded value.
    pub fn with_cursor_capture_mode(mut self, mode: CursorCaptureMode) -> Self {
        self.cursor_capture_mode = mode;
        self
    }

    /// Sets the starting frame sequence (clamped to at least `1`), keeping a monotonically
    /// increasing sequence across media runner hot rebuilds.
    pub fn with_initial_frame_seq(mut self, seq: u64) -> Self {
        self.initial_frame_seq = seq.max(1);
        self
    }

    /// Customizes the keepalive pulse period after static picture refinement completes (for
    /// integration and regression tests to shorten the keepalive cadence deterministically).
    pub fn with_keepalive_interval(mut self, interval: Duration) -> Self {
        self.keepalive_interval = interval;
        self
    }

    /// Mounts a custom downstream send backpressure suppression probe hook.
    pub fn with_backpressure_hook(mut self, hook: HostEncodeBackpressureHook) -> Self {
        self.backpressure_hook = Some(hook);
        self
    }

    /// Mounts a downstream send backpressure flag based on a shared `AtomicBool`.
    pub fn with_backpressure_flag(self, flag: Arc<AtomicBool>) -> Self {
        self.with_backpressure_hook(HostEncodeBackpressureHook::from_atomic_flag(flag))
    }

    /// Mounts the transport layer's shared lock-free `VideoSendBackpressureToken` backpressure
    /// token.
    pub fn with_backpressure_token(self, token: VideoSendBackpressureToken) -> Self {
        self.with_backpressure_hook(HostEncodeBackpressureHook::new(move || {
            token.is_backpressured()
        }))
    }

    /// Queries whether the current config triggers downstream send backpressure suppression.
    pub fn is_backpressured(&self) -> bool {
        self.backpressure_hook
            .as_ref()
            .is_some_and(HostEncodeBackpressureHook::is_backpressured)
    }
}

/// Hot update instructions the async control layer sends to the host media thread.
#[derive(Clone, Debug)]
pub enum HostPipelineCommand {
    RequestIdr,
    Reconfigure(EncoderConfig),
    SwitchDisplay(u16),
    /// Confirmed display switch with its own command ID and bounded reply channel, so rapid
    /// commands cannot claim each other's completion.
    SwitchDisplayConfirmed {
        command_id: u64,
        display_id: u16,
        reply: crossbeam_channel::Sender<(u64, Result<u16, AppError>)>,
        /// Absolute deadline shared with the caller; the media thread must not commit late frames
        /// after it.
        deadline: Instant,
        /// Set when the caller times out or gives up waiting, waking the media thread to roll back
        /// to the last confirmed display.
        cancelled: Arc<AtomicBool>,
    },
    /// Applies the cursor mode on the capture thread; only the current command's reply channel
    /// receives the real result or a structured error.
    SetCursorCaptureMode {
        command_id: u64,
        mode: CursorCaptureMode,
        reply: crossbeam_channel::Sender<(u64, Result<CursorCaptureMode, AppError>)>,
    },
    Stop,
}

/// Display switch command waiting for real frame confirmation; the reply channel always belongs to
/// a single command_id, so timeouts or supersession never cross wires.
pub(crate) struct PendingDisplaySwitch {
    pub(crate) command_id: u64,
    pub(crate) reply: crossbeam_channel::Sender<(u64, Result<u16, AppError>)>,
    /// The display confirmed by the last real frame before the switch started, which must be
    /// restored after a timeout.
    pub(crate) previous_display_id: u16,
    pub(crate) deadline: Instant,
    pub(crate) cancelled: Arc<AtomicBool>,
}

/// Queries whether the confirmation wait has been cancelled by the caller or has passed the
/// absolute deadline.
pub(crate) fn is_pending_display_switch_expired(pending: &PendingDisplaySwitch) -> bool {
    pending.cancelled.load(Ordering::Acquire) || Instant::now() >= pending.deadline
}

/// Registers the command waiting for a real frame from the capturer selection result; the immediate
/// return value only means selection succeeded and is not the final actual ID.
pub(crate) fn register_pending_display_switch(
    slot: &mut Option<PendingDisplaySwitch>,
    pending: PendingDisplaySwitch,
    confirmation: Result<u16, AppError>,
) {
    match confirmation {
        Ok(_) => {
            cancel_pending_display_switch(slot);
            *slot = Some(pending);
        }
        Err(err) => {
            let _ = pending.reply.try_send((pending.command_id, Err(err)));
        }
    }
}

/// When actively superseding an old display switch wait, an error is returned only on the old
/// command's own channel, never reusing or forwarding its reply handle.
pub(crate) fn cancel_pending_display_switch(slot: &mut Option<PendingDisplaySwitch>) {
    if let Some(pending) = slot.take() {
        let _ = pending.reply.try_send((
            pending.command_id,
            Err(AppError::InvalidState(
                "The display switch was superseded by a later command".to_owned(),
            )),
        ));
    }
}

/// Windows high precision multimedia timer RAII guard (`timeBeginPeriod(1)` / `timeEndPeriod(1)`):
/// - the default Windows scheduler clock granularity is `15.625ms`, and without 1ms granularity
///   `thread::sleep(2..=4ms)` actually sleeps `15.6ms`,
///   directly slowing capture stepping and first frame response;
/// - it is only held during the active media thread lifetime, strictly paired with
///   `timeEndPeriod(1)` on thread exit drop to give back the system power-saving clock.
pub struct HighResTimerGuard {
    #[cfg(windows)]
    active: bool,
}

impl HighResTimerGuard {
    /// Requests a 1ms system timer resolution (a no-op on non-Windows platforms).
    pub fn acquire() -> Self {
        #[cfg(windows)]
        {
            const TIMERR_NOERROR: u32 = 0;
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeBeginPeriod(uperiod: u32) -> u32;
            }
            // SAFETY: standard Win32 multimedia timer API, marked only on `TIMERR_NOERROR` so Drop
            // releases it in a pair.
            let ok = unsafe { timeBeginPeriod(1) == TIMERR_NOERROR };
            Self { active: ok }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for HighResTimerGuard {
    /// Gives back the `timeEndPeriod(1)` system clock resolution in a pair on thread exit.
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeEndPeriod(uperiod: u32) -> u32;
            }
            // SAFETY: strictly released in a pair with `timeBeginPeriod(1)`, avoiding holding the
            // system-wide high precision clock long term.
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

/// Raises the current dedicated media OS thread above normal priority, and on Windows initializes
/// that thread's own COM multithreaded apartment.
pub fn elevate_current_thread_priority() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        let _ = crate::codec::win_mf_common::ensure_thread_com_initialized();
        // SAFETY: only adjusts the current thread's scheduling priority, with no memory or handle
        // lifetime risk.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }
}

/// Waits boundedly for the OS thread to exit within the given `ShutdownDeadline` budget; on timeout
/// the handle is kept for a later reclaim retry.
pub(crate) fn join_with_deadline(
    handle_slot: &mut Option<JoinHandle<()>>,
    deadline: ShutdownDeadline,
    thread_label: &str,
) -> Result<(), AppError> {
    let Some(handle) = handle_slot.as_ref() else {
        return Ok(());
    };
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };

        let millis = deadline.remaining().as_millis().saturating_add(1);
        let timeout = millis.min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: the JoinHandle keeps ownership, so the system handle stays valid during the wait.
        let result = unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), timeout) };
        if result == WAIT_TIMEOUT {
            return Err(AppError::Timeout(format!(
                "Media thread {thread_label} did not exit within the shutdown deadline"
            )));
        }
        if result != WAIT_OBJECT_0 {
            return Err(AppError::Internal(format!(
                "Waiting for media thread {thread_label} to exit failed: {result:?}"
            )));
        }
    }
    #[cfg(not(windows))]
    while !handle.is_finished() {
        if deadline.is_expired() {
            return Err(AppError::Timeout(format!(
                "Media thread {thread_label} did not exit within the shutdown deadline"
            )));
        }
        let step = deadline.remaining().min(Duration::from_millis(5));
        let start = Instant::now();
        std::thread::sleep(step);
        if start.elapsed().is_zero() {
            std::thread::yield_now();
        }
    }
    if let Some(finished) = handle_slot.take() {
        finished.join().map_err(|_| {
            AppError::Internal(format!(
                "Media thread {thread_label} exited with an abnormal panic"
            ))
        })?;
    }
    Ok(())
}
