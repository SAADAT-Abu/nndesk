//! Dedicated high priority host media pipeline thread (`HostMediaRunner`):
//! drives `ScreenCapturer` -> `VideoEncoder` -> a bounded `crossbeam-channel` bridging to the async
//! send layer without blocking,
//! supporting 30fps quality convergence on motion-to-still, 1~2fps ultra-small static keepalive P
//! frames, a first-frame still snapshot fallback IDR, immediate forced IDRs and graceful exit.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, bounded};
use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, EncodedFrame, EncoderConfig, ScreenCapturer,
        VideoEncoder,
    },
};
use nndesk_domain::CursorCaptureMode;
use tokio::sync::watch;
use tracing::{debug, error, warn};

use crate::pipeline::{
    cursor_mailbox::{
        CursorBoundaryFeed, CursorCaptureBoundary, CursorMailbox, CursorModeControl,
        apply_cursor_capture_mode, dispatch_cursor_observation,
    },
    host_recovery::{EncoderFailureTracker, HostEncoderFailure},
};

pub(crate) use crate::pipeline::still_keepalive::{
    EncoderPipelineShape, pin_reconfigure_to_captured_dimensions, sleep_for_frame_pacing,
    target_frame_interval, track_captured_dimensions,
};

/// In-process monotonically increasing runner instance ID, letting display switch retries after a
/// hot swap get their own budget.
static NEXT_HOST_RUNNER_ID: AtomicU64 = AtomicU64::new(1);

/// Cap on waiting for confirmation of cursor mode control commands; if the capture thread hangs,
/// the control plane returns boundedly instead of blocking forever.
pub(crate) const CURSOR_MODE_CONFIRM_TIMEOUT: Duration = Duration::from_millis(2000);
/// Confirmed display switches and cursor commands use the same bounded control plane budget, while
/// the inner Obj-C wait converges separately to 1500ms.
pub(crate) const DISPLAY_SWITCH_CONFIRM_TIMEOUT: Duration = Duration::from_millis(2000);

/// Short locks sharded by gate identity, avoiding adding fields to the public construction literal
/// while bounding the atomic critical section of pause and commit.
static BUDGET_TRANSITION_LOCKS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];

/// Budget generation gate shared across the media thread and the send bridge; the sequence
/// watermark isolates old frames from before rapid pause/resume.
#[derive(Clone)]
pub struct HostBudgetGate {
    pub paused: Arc<AtomicBool>,
    pub generation: Arc<AtomicU64>,
    pub min_active_seq: Arc<AtomicU64>,
}

impl HostBudgetGate {
    /// Reads whether it is currently paused, as the last fail-closed check before an encode submit.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Reads the current budget generation, for comparing before and after encoding whether a
    /// pause/resume boundary was crossed.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Picks the short lock by the stable identity of the paused Arc; the control plane and encode
    /// plane of the same runner always land on the same shard.
    fn transition_lock(&self) -> &'static Mutex<()> {
        let identity = Arc::as_ptr(&self.paused) as usize;
        &BUDGET_TRANSITION_LOCKS[(identity >> 4) % BUDGET_TRANSITION_LOCKS.len()]
    }

    /// Verifies the generation and runs a non-blocking submit inside the short lock, so a pause
    /// transition cannot slip between the sequence reservation and try_send.
    /// Payload cloning and encode preparation must be placed outside the closure by the caller;
    /// this method is public so integration regressions can verify the return value directly.
    pub fn commit_if_generation<R>(
        &self,
        expected_generation: u64,
        dispatch: impl FnOnce() -> R,
    ) -> Option<R> {
        let _transition = self
            .transition_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.is_paused() || self.generation() != expected_generation {
            return None;
        }
        Some(dispatch())
    }

    /// Updates the pause, generation and sequence watermark inside the transition short lock; the
    /// sequence read and the resume IDR callback are also in the same critical section.
    pub fn set_paused(
        &self,
        paused: bool,
        next_frame_seq: impl FnOnce() -> u64,
        on_resume: impl FnOnce(),
    ) {
        let _transition = self
            .transition_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let was_paused = self.is_paused();
        if was_paused == paused {
            return;
        }
        self.min_active_seq
            .store(next_frame_seq(), Ordering::Release);
        if paused {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.paused.store(paused, Ordering::Release);
        if was_paused && !paused {
            on_resume();
        }
    }

    /// Double-reads the generation and sequence watermark, so the bridge cannot get a torn snapshot
    /// between pause/resume writes and miss the resume IDR.
    pub fn snapshot(&self) -> (bool, u64, u64) {
        loop {
            let generation_before = self.generation.load(Ordering::Acquire);
            let min_before = self.min_active_seq.load(Ordering::Acquire);
            let paused = self.paused.load(Ordering::Acquire);
            let min_after = self.min_active_seq.load(Ordering::Acquire);
            let generation_after = self.generation.load(Ordering::Acquire);
            if generation_before == generation_after && min_before == min_after {
                return (paused, generation_after, min_after);
            }
        }
    }
}

/// Budget generation cursor of a single send bridge; after resume it must wait for an IDR whose
/// sequence meets the bar before routing again.
pub struct HostBudgetGateCursor {
    last_seen_gen: u64,
    awaiting_resume_idr: bool,
}

impl HostBudgetGateCursor {
    /// A new bridge lets frames through starting from the first IDR, so old P frames in the startup
    /// queue cannot enter WebRTC/Iroh first.
    pub fn new(gate: &HostBudgetGate) -> Self {
        Self {
            last_seen_gen: gate.generation.load(Ordering::Acquire),
            awaiting_resume_idr: true,
        }
    }

    /// Paused frames, old generation sequences and non-IDR frames before resume are all consumed
    /// and dropped; only a new generation IDR can open routing.
    pub fn should_forward(
        &mut self,
        gate: &HostBudgetGate,
        frame_seq: u64,
        is_keyframe: bool,
    ) -> bool {
        let (paused, generation, min_active_seq) = gate.snapshot();
        if paused {
            return false;
        }
        if generation != self.last_seen_gen {
            self.last_seen_gen = generation;
            self.awaiting_resume_idr = true;
        }
        if frame_seq < min_active_seq {
            return false;
        }
        if self.awaiting_resume_idr {
            if !is_keyframe {
                return false;
            }
            self.awaiting_resume_idr = false;
        }
        true
    }
}

/// Construction parts bundle of `HostMediaRunner`: avoids a many-parameter constructor hitting the
/// clippy argument limit,
/// while sealing the ownership of channels, atomic state and thread handles into one auditable
/// struct.
pub(crate) struct HostRunnerParts {
    pub(crate) cmd_tx: Sender<HostPipelineCommand>,
    pub(crate) encoded_rx: Receiver<EncodedFrame>,
    pub(crate) cursor_rx: Receiver<CursorInfo>,
    pub(crate) cursor_mailbox: Arc<CursorMailbox>,
    pub(crate) cursor_mode: Arc<CursorModeControl>,
    pub(crate) stop_flag: Arc<AtomicBool>,
    pub(crate) pending_idr: Arc<AtomicBool>,
    /// Very low budget pause flag shared with the runner; the capture thread reads it lock-free,
    /// and the control thread can still toggle it reliably when the queue is congested.
    pub(crate) budget_paused: Arc<AtomicBool>,
    pub(crate) budget_generation: Arc<AtomicU64>,
    pub(crate) min_active_seq: Arc<AtomicU64>,
    /// Actual display ID published by the capture thread from confirmed display switches and real
    /// frames, for primary display allowlist confirmation.
    pub(crate) active_display_id: Arc<AtomicU16>,
    pub(crate) counters: Arc<SharedHostCounters>,
    pub(crate) capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    pub(crate) fatal_exit_rx: HostFatalExitReceiver,
    pub(crate) encoder_recovery_rx: HostEncoderRecoveryReceiver,
    pub(crate) join_handle: JoinHandle<()>,
}

/// Receiver of the readable reason sent when the host media thread exits unrecoverably; on normal
/// shutdown and hot rebuilds the thread exits directly without writing a reason.
pub type HostFatalExitReceiver = watch::Receiver<Option<String>>;
/// Receiver of recoverable notifications on persistent runtime encode failures; the composition
/// root uses it to switch encode candidates instead of disconnecting the session.
pub type HostEncoderRecoveryReceiver = watch::Receiver<Option<HostEncoderFailure>>;
pub use crate::pipeline::{HostMediaConfig, HostPipelineCommand, still_keepalive::HostMediaStats};
use crate::{
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        HighResTimerGuard, PendingDisplaySwitch, cancel_pending_display_switch,
        elevate_current_thread_priority, is_pending_display_switch_expired, join_with_deadline,
        register_pending_display_switch,
        still_keepalive::{
            PacketDispatchInput, PacketDispatchOutcome, SharedHostCounters, StillPacingTracker,
            UnchangedEncodeAction, dispatch_encoded_packet, synthesize_initial_bgra_snapshot,
        },
    },
};

/// Copyable host cursor command handle: holds only the shared channel, command sequence and control
/// state, borrowing neither the runner nor the host mutex.
/// Host reconciliation can copy the handle inside a short lock, then run the up-to-2000ms blocking
/// mode confirmation after releasing the lock.
#[derive(Clone)]
pub struct HostCursorCommandHandle {
    runner_id: u64,
    cmd_tx: Sender<HostPipelineCommand>,
    next_command_id: Arc<AtomicU64>,
    cursor_mode: Arc<CursorModeControl>,
}

impl HostCursorCommandHandle {
    /// Returns the globally unique monotonic ID of the runner the handle was created for.
    pub fn runner_id(&self) -> u64 {
        self.runner_id
    }

    /// Reads the cursor config `(revision, mode)` the capture thread has already confirmed and
    /// applied, without waiting for a new frame to encode.
    pub fn applied_cursor_capture_state(&self) -> (u64, CursorCaptureMode) {
        self.cursor_mode.applied_state()
    }

    /// Hot switches the cursor mode on the capture thread, reusing the runner's 2000ms deadline
    /// with replies keyed by separate command IDs.
    /// Enters the capture thread even when the enum is the same, so the SCK indeterminate isolation
    /// state can still run an explicit recovery.
    pub fn set_cursor_capture_mode(
        &self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let command_id = self.next_command_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = bounded(1);
        let deadline = Instant::now() + CURSOR_MODE_CONFIRM_TIMEOUT;
        self.cmd_tx
            .send_timeout(
                HostPipelineCommand::SetCursorCaptureMode {
                    command_id,
                    mode,
                    reply: reply_tx,
                },
                deadline.saturating_duration_since(Instant::now()),
            )
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to send the cursor capture mode command: {err}"
                ))
            })?;
        wait_for_command_reply(reply_rx, command_id, deadline, "cursor capture mode")
    }
}

/// Host media pipeline runner on a dedicated OS thread.
pub struct HostMediaRunner {
    runner_id: u64,
    cmd_tx: Sender<HostPipelineCommand>,
    encoded_rx: Receiver<EncodedFrame>,
    cursor_rx: Receiver<CursorInfo>,
    cursor_mailbox: Arc<CursorMailbox>,
    cursor_mode: Arc<CursorModeControl>,
    next_command_id: Arc<AtomicU64>,
    stop_flag: Arc<AtomicBool>,
    /// Lock-free coalesced pending IDR flag: guarantees 100% delivery to the next capture/encode
    /// iteration even when the command channel is full or blocked.
    pending_idr: Arc<AtomicBool>,
    budget_paused: Arc<AtomicBool>,
    budget_generation: Arc<AtomicU64>,
    min_active_seq: Arc<AtomicU64>,
    /// Actual display ID the capture thread updates from confirmed display switches and real
    /// frames.
    active_display_id: Arc<AtomicU16>,
    counters: Arc<SharedHostCounters>,
    /// Backend label slot shared between the capture thread and `HostMediaRunner`, which must be
    /// updated in sync after a runtime DXGI degradation to GDI.
    capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    /// Receiver of unrecoverable capture error reasons, for the host session layer to send
    /// `SessionClosing` to the controller immediately.
    fatal_exit_rx: HostFatalExitReceiver,
    encoder_recovery_rx: HostEncoderRecoveryReceiver,
    join_handle: Option<JoinHandle<()>>,
}

impl HostMediaRunner {
    /// Starts the dedicated high priority capture+encode OS thread, optionally passing a shared
    /// `FrameBufferPool` to recycle capture frame buffers.
    pub fn spawn(
        capturer: Box<dyn ScreenCapturer>,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_with_capturer_builder(move || Ok(capturer), encoder, config, recycle_pool)
    }

    /// Starts and only returns after the first independently decodable random access AU, for hot
    /// swap/recovery commits.
    pub fn spawn_validated(
        capturer: Box<dyn ScreenCapturer>,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_internal(move || Ok(capturer), encoder, config, recycle_pool, true)
    }

    /// Starts and only returns after the first independently decodable random access AU, for the
    /// composition root to publish a new encoder generation.
    pub fn spawn_validated_with_capturer_builder<F>(
        capturer_builder: F,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError>
    where
        F: FnOnce() -> Result<Box<dyn ScreenCapturer>, AppError> + Send + 'static,
    {
        Self::spawn_internal(capturer_builder, encoder, config, recycle_pool, true)
    }

    /// Starts the dedicated high priority capture+encode OS thread, running `capturer_builder` to
    /// create the capturer inside that dedicated thread itself:
    /// ensuring DXGI initialization and grabbing on the Windows non-VRAM fallback path also happen
    /// on the same clean windowless OS thread,
    /// so `SetThreadDesktop` desktop self-following takes effect consistently across the whole
    /// path.
    pub fn spawn_with_capturer_builder<F>(
        capturer_builder: F,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError>
    where
        F: FnOnce() -> Result<Box<dyn ScreenCapturer>, AppError> + Send + 'static,
    {
        Self::spawn_internal(capturer_builder, encoder, config, recycle_pool, false)
    }

    /// Isolates capture, encoding and Windows desktop state on a dedicated OS thread, avoiding
    /// blocking the UI or async runtime threads.
    /// Stop, IDR, budget pause and the actual capture display ID are shared between the caller and
    /// the thread, with the command queue only waking it.
    /// `wait_validated_output` only decides whether to wait for first-frame startup validation,
    /// without changing the ownership boundaries of the thread and atomic state above.
    fn spawn_internal<F>(
        capturer_builder: F,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
        wait_validated_output: bool,
    ) -> Result<Self, AppError>
    where
        F: FnOnce() -> Result<Box<dyn ScreenCapturer>, AppError> + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = bounded::<HostPipelineCommand>(32);
        let (encoded_tx, encoded_rx) = bounded::<EncodedFrame>(config.encoded_queue_depth.max(1));
        let (cursor_tx, cursor_rx) = bounded::<CursorInfo>(config.cursor_queue_depth.max(1));
        let cursor_mailbox = Arc::new(CursorMailbox::new());
        let cursor_mailbox_for_thread = Arc::clone(&cursor_mailbox);
        let cursor_mode = Arc::new(CursorModeControl::new(config.cursor_capture_mode));
        let cursor_mode_for_thread = Arc::clone(&cursor_mode);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let pending_idr = Arc::new(AtomicBool::new(false));
        let budget_paused = Arc::new(AtomicBool::new(false));
        let budget_generation = Arc::new(AtomicU64::new(0));
        let min_active_seq = Arc::new(AtomicU64::new(0));
        let active_display_id = Arc::new(AtomicU16::new(config.initial_display_id));
        let active_display_id_for_thread = Arc::clone(&active_display_id);
        let counters = Arc::new(SharedHostCounters::new(config.initial_frame_seq));
        let capture_backend_label = Arc::new(Mutex::new(None));
        let capture_backend_label_for_thread = Arc::clone(&capture_backend_label);
        let (fatal_exit_tx, fatal_exit_rx) = watch::channel(None::<String>);
        let fatal_exit_for_thread = fatal_exit_tx.clone();
        let (encoder_recovery_tx, encoder_recovery_rx) = watch::channel(None::<HostEncoderFailure>);
        let encoder_recovery_for_thread = encoder_recovery_tx.clone();
        let (ready_tx, ready_rx) =
            std::sync::mpsc::sync_channel::<Result<Option<&'static str>, AppError>>(1);
        let stop_for_thread = Arc::clone(&stop_flag);
        let pending_idr_for_thread = Arc::clone(&pending_idr);
        let budget_paused_for_thread = Arc::clone(&budget_paused);
        let budget_generation_for_thread = Arc::clone(&budget_generation);
        let min_active_seq_for_thread = Arc::clone(&min_active_seq);
        let counters_for_thread = Arc::clone(&counters);

        let join_handle = thread::Builder::new()
            .name("nndesk-host-media".to_owned())
            .spawn(move || {
                #[cfg(windows)]
                let _com_scope = crate::codec::win_mf_common::MediaThreadComScope;
                let encoder = encoder;
                let _timer_guard = HighResTimerGuard::acquire();
                elevate_current_thread_priority();
                let capturer = match capturer_builder() {
                    Ok(cap) => {
                        let backend_label = cap.backend_label();
                        *capture_backend_label_for_thread
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = backend_label;
                        cap
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                let mut capturer = capturer;
                match capturer.set_cursor_capture_mode(config.cursor_capture_mode) {
                    Ok(actual) => {
                        cursor_mode_for_thread.initialize(actual, config.initial_frame_seq.max(1))
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                }
                let startup_gate = if wait_validated_output {
                    Some(StartupValidationGate {
                        ready_tx,
                        deadline: Instant::now() + Duration::from_millis(1500),
                        backend_label: capturer.backend_label(),
                    })
                } else {
                    let _ = ready_tx.send(Ok(capturer.backend_label()));
                    None
                };
                let ctx = HostLoopContext {
                    startup_gate,
                    capturer,
                    encoder,
                    config,
                    recycle_pool,
                    cmd_rx,
                    encoded_tx,
                    cursor_tx,
                    cursor_mailbox: cursor_mailbox_for_thread,
                    cursor_mode: cursor_mode_for_thread,
                    stop_flag: stop_for_thread,
                    pending_idr: pending_idr_for_thread,
                    budget_paused: budget_paused_for_thread,
                    budget_generation: budget_generation_for_thread,
                    min_active_seq: min_active_seq_for_thread,
                    active_display_id: active_display_id_for_thread,
                    counters: counters_for_thread,
                    // Only the Windows runtime DXGI->GDI degradation needs to write back the shared
                    // label; on non-Windows the initial label is still written by the startup
                    // branch.
                    #[cfg(windows)]
                    capture_backend_label: capture_backend_label_for_thread,
                    fatal_exit: fatal_exit_for_thread,
                    encoder_recovery: encoder_recovery_for_thread,
                    require_fresh_cursor_frame: false,
                    pending_display_switch: None,
                };
                run_host_loop(ctx);
            })
            .map_err(|err| {
                AppError::Media(format!("Failed to start the host media thread: {err}"))
            })?;

        match ready_rx.recv() {
            Ok(Ok(_)) => Ok(Self::from_parts(HostRunnerParts {
                cmd_tx,
                encoded_rx,
                cursor_rx,
                cursor_mailbox,
                cursor_mode,
                stop_flag,
                pending_idr,
                budget_paused,
                budget_generation,
                min_active_seq,
                active_display_id,
                counters,
                capture_backend_label,
                fatal_exit_rx,
                encoder_recovery_rx,
                join_handle,
            })),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(AppError::Media(
                    "The host media capture thread exited unexpectedly before initialization finished".to_owned(),
                ))
            }
        }
    }

    /// Assembles the channels, atomic flags and thread handle from the same startup into a runner,
    /// unifying the later stop and Drop paths.
    /// The caller must guarantee every field comes from the same `spawn_internal` instance, so
    /// control flags or the actual display ID are not mismatched across instances.
    pub(crate) fn from_parts(parts: HostRunnerParts) -> Self {
        Self {
            runner_id: NEXT_HOST_RUNNER_ID.fetch_add(1, Ordering::Relaxed),
            cmd_tx: parts.cmd_tx,
            encoded_rx: parts.encoded_rx,
            cursor_rx: parts.cursor_rx,
            cursor_mailbox: parts.cursor_mailbox,
            cursor_mode: parts.cursor_mode,
            next_command_id: Arc::new(AtomicU64::new(1)),
            stop_flag: parts.stop_flag,
            pending_idr: parts.pending_idr,
            budget_paused: parts.budget_paused,
            budget_generation: parts.budget_generation,
            min_active_seq: parts.min_active_seq,
            active_display_id: parts.active_display_id,
            counters: parts.counters,
            capture_backend_label: parts.capture_backend_label,
            fatal_exit_rx: parts.fatal_exit_rx,
            encoder_recovery_rx: parts.encoder_recovery_rx,
            join_handle: Some(parts.join_handle),
        }
    }

    /// Returns the short label of the screen capture backend actually in effect on the capture
    /// thread (such as `"DXGI"` / `"GDI"`),
    /// still reflecting the new backend honestly after a transparent runtime degradation rebuilds
    /// GDI.
    pub fn capture_backend_label(&self) -> Option<&'static str> {
        *self
            .capture_backend_label
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Returns the notification receiver the media thread writes a readable reason to when it exits
    /// on an unrecoverable capture error;
    /// the host session layer uses it to send `SessionClosing` to the controller and reclaim the
    /// transport, avoiding a silent wait.
    pub fn fatal_exit_receiver(&self) -> HostFatalExitReceiver {
        self.fatal_exit_rx.clone()
    }

    /// Returns the receiver of recoverable notifications on persistent runtime encode failures; the
    /// composition root should switch candidates from it and keep the session.
    pub fn encoder_recovery_receiver(&self) -> HostEncoderRecoveryReceiver {
        self.encoder_recovery_rx.clone()
    }

    /// Returns the `crossbeam-channel` receiver for reading encoded frames without blocking.
    pub fn encoded_receiver(&self) -> &Receiver<EncodedFrame> {
        &self.encoded_rx
    }

    /// Returns the receiver of deduplicated cursor delta events.
    pub fn cursor_receiver(&self) -> &Receiver<CursorInfo> {
        &self.cursor_rx
    }

    /// Clones the lossless latest state mailbox; new host pumps should prefer it over the bounded
    /// compatibility channel.
    pub fn cursor_mailbox(&self) -> Arc<CursorMailbox> {
        Arc::clone(&self.cursor_mailbox)
    }

    /// Returns the real cursor capture mode the capture thread most recently confirmed, rather than
    /// just the control plane request.
    pub fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_mode.mode()
    }

    /// Returns the synchronous lossless boundary FIFO; the video bridge can drain it by frame
    /// sequence right after receiving a frame, without relying on an async watcher.
    pub fn cursor_boundary_feed(&self) -> CursorBoundaryFeed {
        self.cursor_mode.boundary_feed()
    }

    /// Subscribes to the cursor representation boundaries confirmed by real encode delivery; the
    /// initial value is revision 0 with frame sequence 1.
    pub fn cursor_capture_boundary_rx(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.cursor_mode.boundary_receiver()
    }

    /// Watch receiver alias for the Worker 3 transition period; new code should prefer the lossless
    /// `cursor_boundary_feed`.
    pub fn cursor_boundary_receiver(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.cursor_capture_boundary_rx()
    }

    /// Returns the platform config `(revision, mode)` the capture thread has already applied,
    /// without waiting for the first migration frame to encode.
    /// It is deliberately kept separate from the "presented boundary" `CursorBoundaryFeed::latest`
    /// represents.
    pub fn applied_cursor_capture_state(&self) -> (u64, CursorCaptureMode) {
        self.cursor_mode.applied_state()
    }

    /// Pre-encode staging sequence for old host migrations; new presentation logic must use the
    /// real delivery boundaries of `cursor_boundary_feed`.
    pub fn cursor_capture_mode_effective_frame_seq(&self) -> u64 {
        self.cursor_mode.effective_frame_seq()
    }

    /// Returns the mode confirmation revision, from which old confirmations can be dropped on
    /// reconnect or runner replacement.
    pub fn cursor_capture_mode_revision(&self) -> u64 {
        self.cursor_mode.revision()
    }

    /// Hot switches the cursor mode on the capture thread, with the whole dispatch and confirmation
    /// waiting at most 2000ms.
    /// Each command has its own ID and bounded reply channel, so the late completion of a slow
    /// command cannot pollute later calls.
    /// A macOS SCK native confirmation timeout returns a separate indeterminate `InvalidState`; it
    /// must not be treated as applied before the background recovery confirms.
    pub fn set_cursor_capture_mode(
        &self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        self.cursor_command_handle().set_cursor_capture_mode(mode)
    }

    /// Returns a cloneable cursor command handle; the host can copy it inside a short lock and
    /// release every runner/mapping lock before the blocking confirmation.
    pub fn cursor_command_handle(&self) -> HostCursorCommandHandle {
        HostCursorCommandHandle {
            runner_id: self.runner_id,
            cmd_tx: self.cmd_tx.clone(),
            next_command_id: Arc::clone(&self.next_command_id),
            cursor_mode: Arc::clone(&self.cursor_mode),
        }
    }

    /// Non-blocking request for the next frame to output an IDR keyframe with inline parameter sets
    /// immediately.
    ///
    /// Root-cause constraint: it does not rely on a possibly full `cmd_tx` to deliver the
    /// instruction, but first sets the pending IDR coalesced in an `AtomicBool`,
    /// which the capture/encode loop consumes each round with `swap(false, AcqRel)` to force a
    /// keyframe; the command channel only serves as a wakeup hint.
    pub fn request_idr(&self) {
        self.pending_idr.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(HostPipelineCommand::RequestIdr);
    }

    /// Serializes pausing or resuming in-budget capture and encoding with a short lock; each pause
    /// boundary advances the generation and raises the old frame sequence watermark.
    ///
    /// Constraint: the transition shares the same shard lock with commit_if_generation, and the
    /// resume IDR is requested within the boundary, never blocking even when the queue is full.
    pub fn set_budget_paused(&self, paused: bool) {
        let gate = self.budget_gate();
        gate.set_paused(paused, || self.next_frame_seq(), || self.request_idr());
    }

    /// Returns whether capture and encoding are currently paused for lack of connection budget, so
    /// idle aggregation can ignore paused secondary displays with no keepalive output.
    pub fn is_budget_paused(&self) -> bool {
        self.budget_paused.load(Ordering::Acquire)
    }

    /// Clones the shared pause flag, for the secondary display bridge to drop leftover frames
    /// before routing to WebRTC/Iroh.
    /// Using the same atomic prevents the bridge thread and capture thread from having two sources
    /// of truth for the pause state.
    pub fn budget_paused_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.budget_paused)
    }

    /// Clones the complete budget gate, for the secondary display bridge to isolate leftover frames
    /// by generation, sequence watermark and resume IDR.
    pub fn budget_gate(&self) -> HostBudgetGate {
        HostBudgetGate {
            paused: Arc::clone(&self.budget_paused),
            generation: Arc::clone(&self.budget_generation),
            min_active_seq: Arc::clone(&self.min_active_seq),
        }
    }

    /// Non-blocking hot reconfiguration of the encoder's bitrate, frame rate or resolution.
    pub fn reconfigure(&self, cfg: EncoderConfig) -> Result<(), AppError> {
        self.cmd_tx
            .try_send(HostPipelineCommand::Reconfigure(cfg))
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to send the encoder reconfiguration command: {err}"
                ))
            })
    }

    /// Returns the global monotonic runner ID allocated starting from 1; the value does not depend
    /// on the object's address and stays the same after moves.
    pub fn runner_id(&self) -> u64 {
        self.runner_id
    }

    /// ID alias for old callers, with exactly the same semantics as `runner_id`.
    pub fn instance_id(&self) -> u64 {
        self.runner_id()
    }

    /// Returns the display ID most recently confirmed by a real frame on the capture thread;
    /// neither display switch candidates nor a successful `select_display` publish it early.
    ///
    /// Uses `Acquire` paired with the `Release` of a real `CaptureOutcome::Frame`, so the ABR
    /// allowlist reads the actual topology.
    pub fn active_display_id(&self) -> u16 {
        self.active_display_id.load(Ordering::Acquire)
    }

    /// Non-blocking switch of the target capture display, automatically triggering an IDR sync on
    /// the next frame.
    pub fn switch_display(&self, display_id: u16) -> Result<(), AppError> {
        self.cmd_tx
            .try_send(HostPipelineCommand::SwitchDisplay(display_id))
            .map_err(|err| {
                AppError::Media(format!("Failed to send the display switch command: {err}"))
            })
    }

    /// Waits for the first real capture frame to confirm the display switch, resets the old cursor
    /// state and returns that frame's actual display ID (at most 2000ms).
    /// Keeps the old `switch_display` for callers during migration; new callers should no longer
    /// rely on the shared confirmation atomic.
    pub fn switch_display_confirmed(&self, display_id: u16) -> Result<u16, AppError> {
        self.switch_display_confirmed_with_timeout(display_id, DISPLAY_SWITCH_CONFIRM_TIMEOUT)
    }

    /// Confirms the display switch within the caller's deadline; a timeout or early return cancels
    /// the media side wait and rolls back to the last confirmed display.
    /// This configurable entry is also used by deterministic regression tests, and the media side
    /// has committed the real frame ID before replying success.
    pub fn switch_display_confirmed_with_timeout(
        &self,
        display_id: u16,
        timeout: Duration,
    ) -> Result<u16, AppError> {
        let command_id = self.next_command_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = bounded(1);
        let deadline = Instant::now() + timeout;
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut cancellation = DisplaySwitchCancellationGuard::new(Arc::clone(&cancelled));
        self.cmd_tx
            .send_timeout(
                HostPipelineCommand::SwitchDisplayConfirmed {
                    command_id,
                    display_id,
                    reply: reply_tx,
                    deadline,
                    cancelled,
                },
                deadline.saturating_duration_since(Instant::now()),
            )
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to send the display switch confirmation command: {err}"
                ))
            })?;
        let result = wait_for_command_reply(
            reply_rx,
            command_id,
            deadline,
            "switching the capture display",
        );
        if result.is_ok() {
            cancellation.disarm();
        }
        result
    }

    /// Returns `(display_id, width, height)` of the pipeline's most recent real capture frame, for
    /// the host to detect silent display resolution drift.
    pub fn captured_display_dimensions(&self) -> Option<(u16, u32, u32)> {
        self.counters.captured_dimensions()
    }

    /// Returns the current pipeline statistics snapshot.
    pub fn stats(&self) -> HostMediaStats {
        self.counters.snapshot()
    }

    /// Returns whether the pipeline is currently in the 1~2fps keepalive pulse phase after the
    /// picture converged to still.
    pub fn is_in_keepalive(&self) -> bool {
        self.counters.in_keepalive.load(Ordering::Acquire)
    }

    /// Returns whether capture is continuously in the `AccessLost` delayed recovery wait (such as
    /// lock screen/secure desktop/display sleep),
    /// so the host ABR loop can pause bitrate sampling during the transitional state.
    pub fn is_in_deferred_recovery(&self) -> bool {
        self.counters
            .consecutive_access_lost_polls
            .load(Ordering::Acquire)
            > 0
    }

    /// Returns the next monotonically increasing frame sequence to allocate, so frame sequences
    /// continue without gaps when the runner is hot rebuilt.
    pub fn next_frame_seq(&self) -> u64 {
        self.counters.next_frame_seq.load(Ordering::Acquire).max(1)
    }

    /// Gracefully stops the capture and encode threads within the given `ShutdownDeadline`,
    /// reclaiming every hardware resource.
    pub fn shutdown(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_runner(deadline)
    }

    fn stop_runner(&mut self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(HostPipelineCommand::Stop);
        join_with_deadline(&mut self.join_handle, deadline, "nndesk-host-media")
    }
}

impl Drop for HostMediaRunner {
    fn drop(&mut self) {
        let _ = self.stop_runner(ShutdownDeadline::from_timeout(Duration::from_secs(2)));
    }
}

pub(crate) struct StartupValidationGate {
    pub(crate) ready_tx: std::sync::mpsc::SyncSender<Result<Option<&'static str>, AppError>>,
    pub(crate) deadline: Instant,
    pub(crate) backend_label: Option<&'static str>,
}

pub(crate) struct HostLoopContext {
    pub(crate) startup_gate: Option<StartupValidationGate>,
    pub(crate) capturer: Box<dyn ScreenCapturer>,
    pub(crate) encoder: Box<dyn VideoEncoder>,
    pub(crate) config: HostMediaConfig,
    pub(crate) recycle_pool: Option<FrameBufferPool>,
    pub(crate) cmd_rx: Receiver<HostPipelineCommand>,
    pub(crate) encoded_tx: Sender<EncodedFrame>,
    pub(crate) cursor_tx: Sender<CursorInfo>,
    pub(crate) cursor_mailbox: Arc<CursorMailbox>,
    pub(crate) cursor_mode: Arc<CursorModeControl>,
    pub(crate) stop_flag: Arc<AtomicBool>,
    pub(crate) pending_idr: Arc<AtomicBool>,
    pub(crate) budget_paused: Arc<AtomicBool>,
    pub(crate) budget_generation: Arc<AtomicU64>,
    pub(crate) min_active_seq: Arc<AtomicU64>,
    pub(crate) active_display_id: Arc<AtomicU16>,
    pub(crate) counters: Arc<SharedHostCounters>,
    /// The runtime DXGI->GDI degradation must update the shared backend label in sync, so it is
    /// only held in the Windows main loop.
    #[cfg(windows)]
    pub(crate) capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    pub(crate) fatal_exit: watch::Sender<Option<String>>,
    pub(crate) encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
    /// Backend migrations such as the DXGI->GDI fallback must wait for real capture frames of the
    /// new epoch, forbidding synthesized or old still frames as filler.
    pub(crate) require_fresh_cursor_frame: bool,
    pub(crate) pending_display_switch: Option<PendingDisplaySwitch>,
}

/// Sets the shared cancel flag when the caller gives up waiting for confirmation, so a late frame
/// cannot commit an unconfirmed display to the routing layer.
struct DisplaySwitchCancellationGuard {
    cancelled: Arc<AtomicBool>,
    armed: bool,
}

impl DisplaySwitchCancellationGuard {
    /// Creates a cancel guard armed by default; it must be explicitly disarmed after a successful
    /// confirmation.
    fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            cancelled,
            armed: true,
        }
    }

    /// Disarms the guard after a successful confirmation, so the reply receiver's normal drop does
    /// not trigger a rollback.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DisplaySwitchCancellationGuard {
    /// Leaving on timeout, error or panic keeps the terminal cancel signal, for the media thread to
    /// roll back.
    fn drop(&mut self) {
        if self.armed {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

/// Receives and checks the reply ID within a single command's absolute deadline, turning timeouts
/// or channel closure into explicit application errors.
fn wait_for_command_reply<T>(
    reply_rx: Receiver<(u64, Result<T, AppError>)>,
    command_id: u64,
    deadline: Instant,
    operation: &str,
) -> Result<T, AppError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(AppError::Timeout(format!(
            "Timed out waiting for {operation} confirmation (2000ms)"
        )));
    }
    match reply_rx.recv_timeout(remaining) {
        Ok((reply_id, result)) if reply_id == command_id => result,
        Ok((reply_id, _)) => Err(AppError::Internal(format!(
            "{operation} reply command ID mismatch: expected {command_id}, actual {reply_id}"
        ))),
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => Err(AppError::Timeout(format!(
            "Timed out waiting for {operation} confirmation (2000ms)"
        ))),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(AppError::Cancelled(
            format!("The media thread has stopped, so {operation} cannot be confirmed"),
        )),
    }
}

/// Decides whether a Windows capture error is a deterministic DXGI/D3D11 failure that can degrade
/// transparently to GDI;
/// transient lock screen/secure desktop access errors and nonexistent displays never allow
/// degradation, so permission and configuration root causes are not masked.
#[cfg(windows)]
pub(crate) fn is_degradable_dxgi_capture_failure(err: &AppError) -> bool {
    let lower = err.to_string().to_ascii_lowercase();
    let is_dxgi_failure = crate::capture::is_dxgi_capture_unsupported_error(err)
        || lower.contains("dxgi")
        || lower.contains("d3d11")
        || lower.contains("duplicateoutput");
    is_dxgi_failure && crate::capture::should_fallback_windows_dxgi_to_gdi(err)
}

/// Checks whether the target after a successful `select_display` still exists in the capturer
/// topology.
/// An empty list cannot disprove the target, so it is allowed per the existing semantics; a query
/// failure returns an error, letting the caller fail closed and keep the old ID.
pub(crate) fn capturer_display_confirmed(
    capturer: &dyn ScreenCapturer,
    display_id: u16,
) -> Result<bool, AppError> {
    let displays = capturer.displays()?;
    Ok(displays.is_empty() || displays.iter().any(|display| display.id == display_id))
}

struct HostLoopState {
    startup_gate: Option<StartupValidationGate>,
    startup_failures: u32,
    capturer: Box<dyn ScreenCapturer>,
    encoder: Box<dyn VideoEncoder>,
    recycle_pool: Option<FrameBufferPool>,
    encoded_tx: Sender<EncodedFrame>,
    counters: Arc<SharedHostCounters>,
    /// Only the Windows runtime GDI degradation needs to write the shared backend label, avoiding a
    /// dead field on non-Windows.
    #[cfg(windows)]
    capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    active_display_id: u16,
    shared_active_display_id: Arc<AtomicU16>,
    pending_display_switch: Option<PendingDisplaySwitch>,
    budget_gate: HostBudgetGate,
    frame_seq: u64,
    encoded_scratch: Vec<u8>,
    cursor_tracker: CursorStateTracker,
    cursor_mailbox: Arc<CursorMailbox>,
    cursor_mode: Arc<CursorModeControl>,
    cursor_capture_epoch: u64,
    awaiting_cursor_epoch_frame: bool,
    frame_interval: Duration,
    captured_dimensions: Option<(u32, u32)>,
    last_pipeline_shape: Option<EncoderPipelineShape>,
    still_frame: Option<CapturedFrame>,
    still_frame_cursor_epoch: u64,
    still_pacing: StillPacingTracker,
    pending_idr_reencode: bool,
    idr_reencode_non_keyframe_attempts: u8,
    encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
    encoder_failure_tracker: EncoderFailureTracker,
    output_starved_since: Option<Instant>,
    accepted_without_output: u32,
}

impl HostLoopState {
    /// Uniformly arms keyframe encoding for the next frame: requests the encoder to output an IDR
    /// and sets the still cache backfill flag,
    /// reused by the first startup frame, control instructions, size changes and capture recovery,
    /// so no branch forgets to reset the retry count.
    fn arm_idr_reencode(&mut self) {
        self.encoder.request_keyframe();
        self.pending_idr_reencode = true;
        self.idr_reencode_non_keyframe_attempts = 0;
    }

    /// Reclaims the old still frame and resets the refine/keepalive pacing; the epoch cursor is
    /// invalidated with the cache, preventing reuse across migrations.
    fn clear_still_frame(&mut self) {
        if let Some(prev) = self.still_frame.take()
            && let Some(pool) = &self.recycle_pool
        {
            pool.recycle(prev.data);
        }
        self.still_frame_cursor_epoch = 0;
        self.still_pacing.on_reset();
        self.counters.in_keepalive.store(false, Ordering::Release);
    }

    /// After switching to a new epoch the old samples are cleared and every still frame synthesis
    /// forbidden, until the capture thread gets a real new frame.
    fn begin_cursor_epoch(&mut self, cursor_capture_epoch: u64) {
        self.cursor_capture_epoch = cursor_capture_epoch;
        self.awaiting_cursor_epoch_frame = true;
        self.clear_still_frame();
        self.arm_idr_reencode();
    }

    /// Resets the old size, still frame, cursor and IDR state involved in a display switch, shared
    /// by confirmation, completion and rollback.
    fn reset_display_switch_state(&mut self) {
        self.captured_dimensions = None;
        self.counters.clear_captured_dimensions();
        self.clear_still_frame();
        self.cursor_tracker.reset();
        self.cursor_mailbox.reset();
        self.arm_idr_reencode();
    }

    /// Resets the old display state after the capturer confirms the target topology, returning the
    /// actual ID of this confirmation.
    /// The shared ID is still published only by real captured frames, keeping the strong
    /// confirmation semantics of the old `active_display_id`.
    fn confirm_display_switch(&mut self, display_id: u16) -> Result<u16, AppError> {
        self.capturer.select_display(display_id)?;
        if !capturer_display_confirmed(self.capturer.as_ref(), display_id)? {
            return Err(AppError::InvalidState(format!(
                "The capturer did not confirm display #{display_id}; keeping the original actual capture ID"
            )));
        }
        self.active_display_id = display_id;
        self.reset_display_switch_state();
        Ok(self.active_display_id)
    }

    /// A confirmed display switch only selects and resets old state; topology enumeration may lag,
    /// so the actual ID must be confirmed by the first real frame.
    /// The returned request ID only means `select_display` was accepted, and does not update the
    /// local or shared actual display ID.
    fn prepare_confirmed_display_switch(&mut self, display_id: u16) -> Result<u16, AppError> {
        self.capturer.select_display(display_id)?;
        self.reset_display_switch_state();
        Ok(display_id)
    }

    /// Abandons an unconfirmed switch and restores the last really confirmed display; a reply
    /// failure itself triggers the same rollback.
    fn rollback_display_switch(&mut self, pending: PendingDisplaySwitch, notify_caller: bool) {
        let previous_display_id = pending.previous_display_id;
        if let Err(err) = self.capturer.select_display(previous_display_id) {
            warn!(
                display_id = previous_display_id,
                error = %err,
                "确认切屏回滚时恢复旧采集显示器失败"
            );
        }
        self.active_display_id = previous_display_id;
        self.shared_active_display_id
            .store(previous_display_id, Ordering::Release);
        self.reset_display_switch_state();
        if notify_caller {
            let _ = pending.reply.try_send((
                pending.command_id,
                Err(AppError::Timeout(format!(
                    "Confirming the display switch timed out; restored display #{previous_display_id}"
                ))),
            ));
        }
    }

    /// Each iteration checks the terminal cancel or deadline, restoring the old display immediately
    /// and skipping this round's capture when it has expired.
    fn rollback_expired_display_switch(&mut self) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return false;
        };
        if !is_pending_display_switch_expired(&pending) {
            self.pending_display_switch = Some(pending);
            return false;
        }
        self.rollback_display_switch(pending, true);
        true
    }

    /// Checks the deadline again before committing a real frame; encoding is allowed only after a
    /// successful reply, and on failure it rolls back and skips that late frame.
    fn complete_confirmed_display_switch(&mut self, actual_display_id: u16) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return true;
        };
        if is_pending_display_switch_expired(&pending) {
            self.rollback_display_switch(pending, true);
            return false;
        }
        self.active_display_id = actual_display_id;
        self.shared_active_display_id
            .store(actual_display_id, Ordering::Release);
        self.reset_display_switch_state();
        if pending
            .reply
            .try_send((pending.command_id, Ok(actual_display_id)))
            .is_err()
        {
            self.rollback_display_switch(pending, false);
            return false;
        }
        true
    }

    /// Records the generation before encoding, then commit_if_generation completes the check,
    /// sequence reservation and try_send atomically.
    /// Old epoch samples are dropped directly at the encode entry; the payload is prepared outside
    /// the short lock, and crossing a pause boundary re-arms the IDR.
    fn encode_and_dispatch(
        &mut self,
        frame: &CapturedFrame,
        is_keepalive: bool,
        cursor_capture_epoch: u64,
    ) -> bool {
        if cursor_capture_epoch != self.cursor_capture_epoch || self.budget_gate.is_paused() {
            return false;
        }
        let encode_budget_gen = self.budget_gate.generation();
        let encode_result = self.encoder.encode(frame, &mut self.encoded_scratch);
        if encode_result.is_ok()
            && (self.budget_gate.is_paused() || self.budget_gate.generation() != encode_budget_gen)
        {
            self.encoded_scratch.clear();
            self.arm_idr_reencode();
            return false;
        }
        match encode_result {
            Ok(meta) if !self.encoded_scratch.is_empty() => {
                if self.startup_gate.is_some() {
                    if !crate::codec::annex_b::is_complete_random_access_unit(
                        self.encoder.kind(),
                        &self.encoded_scratch,
                    ) {
                        self.startup_failures = self.startup_failures.saturating_add(1);
                        if self.startup_failures >= 3 {
                            if let Some(gate) = self.startup_gate.take() {
                                let _ = gate.ready_tx.send(Err(AppError::Media(
                                    "The new encoder's first access unit is missing complete parameter sets or an IDR and did not pass independent decoding verification"
                                        .to_owned(),
                                )));
                            }
                            return true;
                        }
                        self.arm_idr_reencode();
                        return false;
                    }
                    if let Some(gate) = self.startup_gate.take() {
                        let _ = gate.ready_tx.send(Ok(gate.backend_label));
                    }
                }
                self.encoder_failure_tracker.on_encode_success();
                self.output_starved_since = None;
                self.accepted_without_output = 0;
                let mut frame_seq = self.frame_seq;
                let mut pending_idr_reencode = self.pending_idr_reencode;
                let mut non_kf_attempts = self.idr_reencode_non_keyframe_attempts;
                let encoded_tx = self.encoded_tx.clone();
                let counters = Arc::clone(&self.counters);
                let input = PacketDispatchInput {
                    codec: self.encoder.kind(),
                    display_id: frame.display_id,
                    capture_timestamp_us: frame.capture_timestamp_us,
                    meta,
                    is_keepalive,
                    payload: self.encoded_scratch.clone(),
                    cursor_capture_epoch,
                    cursor_mode: Some(self.cursor_mode.as_ref()),
                    encoded_tx: &encoded_tx,
                    counters: &counters,
                };
                let budget_gate = self.budget_gate.clone();
                let outcome = budget_gate.commit_if_generation(encode_budget_gen, || {
                    dispatch_encoded_packet(
                        &mut frame_seq,
                        &mut pending_idr_reencode,
                        &mut non_kf_attempts,
                        input,
                    )
                });
                self.frame_seq = frame_seq;
                self.pending_idr_reencode = pending_idr_reencode;
                self.idr_reencode_non_keyframe_attempts = non_kf_attempts;
                let Some(outcome) = outcome else {
                    self.encoded_scratch.clear();
                    self.arm_idr_reencode();
                    return false;
                };
                match outcome {
                    PacketDispatchOutcome::Sent => false,
                    PacketDispatchOutcome::StaleEpochNeedsIdr
                    | PacketDispatchOutcome::ChannelFullNeedsIdr => {
                        self.encoder.request_keyframe();
                        false
                    }
                    PacketDispatchOutcome::Disconnected => {
                        debug!("被控端编码输出通道已关闭，主动结束媒体线程");
                        true
                    }
                }
            }
            Ok(_) => {
                // An MF async output timeout may keep returning an empty Ok packet; silent
                // starvation is recognized by the bounded time elapsed after input was accepted.
                self.accepted_without_output = self.accepted_without_output.saturating_add(1);
                let started = *self.output_starved_since.get_or_insert_with(Instant::now);
                if self.accepted_without_output >= 3
                    && started.elapsed() >= Duration::from_millis(1500)
                {
                    let codec = self.encoder.kind();
                    if let Some(failure) = self
                        .encoder_failure_tracker
                        .on_encode_failure(codec, Instant::now())
                    {
                        warn!(
                            ?codec,
                            accepted = self.accepted_without_output,
                            "被控端编码器持续接受输入但无可用输出，上报恢复事件"
                        );
                        let _ = self.encoder_recovery.send_replace(Some(failure));
                    }
                    self.accepted_without_output = 0;
                    self.output_starved_since = Some(Instant::now());
                }
                false
            }
            Err(err) => {
                warn!("被控端单帧编码失败：{err}");
                if self.startup_gate.is_some() {
                    self.startup_failures = self.startup_failures.saturating_add(1);
                    if self.startup_failures >= 3 {
                        if let Some(gate) = self.startup_gate.take() {
                            let _ = gate.ready_tx.send(Err(AppError::Media(format!(
                                "The new encoder failed repeatedly before producing its first decodable access unit: {err}"
                            ))));
                        }
                        return true;
                    }
                }
                let codec = self.encoder.kind();
                if let Some(failure) = self
                    .encoder_failure_tracker
                    .on_encode_failure(codec, Instant::now())
                {
                    warn!(
                        ?codec,
                        failures = failure.consecutive_failures,
                        kind = failure.kind.as_str(),
                        "被控端编码器持续失败，上报可恢复事件交由组合根切换编码候选"
                    );
                    let _ = self.encoder_recovery.send_replace(Some(failure));
                }
                self.encoder.request_keyframe();
                self.pending_idr_reencode = true;
                self.idr_reencode_non_keyframe_attempts = 0;
                false
            }
        }
    }

    /// Still polling spins idle while waiting for real frames of the new epoch, forbidding initial
    /// snapshots, cached re-encodes and keepalive from bypassing that gate.
    fn handle_unchanged_tick(&mut self) -> bool {
        if self.awaiting_cursor_epoch_frame {
            return false;
        }
        if self.still_frame.is_some() && self.still_frame_cursor_epoch != self.cursor_capture_epoch
        {
            let epoch = self.cursor_capture_epoch;
            self.begin_cursor_epoch(epoch);
            return false;
        }
        let action = self.still_pacing.poll_unchanged_action(
            self.pending_idr_reencode,
            self.still_frame.is_some(),
            Instant::now(),
        );
        let disconnected = match action {
            UnchangedEncodeAction::IdleNoop => false,
            UnchangedEncodeAction::BootstrapInitialSnapshotIdr => {
                let (fw, fh) = self
                    .last_pipeline_shape
                    .map_or((1280, 720), |s| (s.width, s.height));
                let mut snapshot = synthesize_initial_bgra_snapshot(
                    self.capturer.as_ref(),
                    self.active_display_id,
                    fw,
                    fh,
                    self.recycle_pool.as_ref(),
                );
                snapshot.capture_timestamp_us = self
                    .still_pacing
                    .next_monotonic_timestamp_us(snapshot.capture_timestamp_us);
                let _ = track_captured_dimensions(
                    &mut self.captured_dimensions,
                    &mut self.last_pipeline_shape,
                    snapshot.width,
                    snapshot.height,
                );
                self.encoder.request_keyframe();
                let disc = self.encode_and_dispatch(&snapshot, false, self.cursor_capture_epoch);
                self.still_pacing
                    .complete_idr_dispatch(true, Instant::now());
                if !disc {
                    self.still_frame_cursor_epoch = self.cursor_capture_epoch;
                    self.still_frame = Some(snapshot);
                } else if let Some(pool) = &self.recycle_pool {
                    pool.recycle(snapshot.data);
                }
                disc
            }
            UnchangedEncodeAction::ImmediateIdrFromCache => self.reencode_cached_frame(true, false),
            UnchangedEncodeAction::RefinementPFrame => self.reencode_cached_frame(false, false),
            UnchangedEncodeAction::KeepalivePFrame => self.reencode_cached_frame(false, true),
        };
        self.counters
            .in_keepalive
            .store(self.still_pacing.is_in_keepalive(), Ordering::Release);
        disconnected
    }

    /// Only real still frames of the current epoch are re-encoded; when an old cache is found it is
    /// reclaimed and a new capture frame awaited again.
    fn reencode_cached_frame(&mut self, force_idr: bool, is_keepalive: bool) -> bool {
        let Some(mut cached) = self.still_frame.take() else {
            return false;
        };
        let cached_epoch = self.still_frame_cursor_epoch;
        if cached_epoch != self.cursor_capture_epoch {
            if let Some(pool) = &self.recycle_pool {
                pool.recycle(cached.data);
            }
            self.still_frame_cursor_epoch = 0;
            self.awaiting_cursor_epoch_frame = true;
            self.arm_idr_reencode();
            return false;
        }
        cached.capture_timestamp_us = self.still_pacing.fresh_reencode_timestamp_us();
        if force_idr {
            self.encoder.request_keyframe();
        }
        let disc = self.encode_and_dispatch(&cached, is_keepalive, cached_epoch);
        let bytes = self.encoded_scratch.len();
        let now = Instant::now();
        if force_idr {
            self.still_pacing.complete_idr_dispatch(false, now);
        } else if is_keepalive {
            self.still_pacing.complete_keepalive(now);
        } else {
            self.still_pacing.complete_refinement(bytes, now);
        }
        if !disc {
            self.still_frame_cursor_epoch = cached_epoch;
            self.still_frame = Some(cached);
        } else if let Some(pool) = &self.recycle_pool {
            pool.recycle(cached.data);
            self.still_frame_cursor_epoch = 0;
        }
        disc
    }

    /// When capture hits an unrecoverable DXGI/D3D11 failure at runtime, on Windows it
    /// transparently rebuilds a GDI capturer while keeping the current encode thread;
    /// non-DXGI fatal errors, a repeated failure after already degrading to GDI, or a failed GDI
    /// rebuild return `false`, letting the loop end and report a clear error.
    #[cfg(windows)]
    fn recover_capture_failure_to_gdi(&mut self, err: &AppError) -> bool {
        if self.capturer.backend_label() == Some("GDI") {
            return false;
        }
        if !is_degradable_dxgi_capture_failure(err) {
            return false;
        }
        let pool = self.recycle_pool.clone().unwrap_or_else(|| {
            FrameBufferPool::new(4, crate::frame_pool::DEFAULT_FRAME_POOL_MAX_BYTES)
        });
        match crate::capture::win_gdi::WinGdiScreenCapturer::new(Some(self.active_display_id), pool)
        {
            Ok(capturer) => {
                self.capturer = Box::new(capturer);
                *self
                    .capture_backend_label
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some("GDI");
                self.captured_dimensions = None;
                self.counters.clear_captured_dimensions();
                self.cursor_tracker.reset();
                self.cursor_mailbox.reset();
                let epoch = self.cursor_mode.commit_forced_transition(
                    CursorCaptureMode::Excluded,
                    self.counters.next_frame_seq.load(Ordering::Acquire).max(1),
                );
                self.begin_cursor_epoch(epoch);
                warn!(
                    display_id = self.active_display_id,
                    error = %err,
                    "被控端 DXGI 采集发生不可恢复错误，运行期已透明重建为 Windows GDI 采集器"
                );
                true
            }
            Err(gdi_err) => {
                warn!(error = %gdi_err, "运行期重建 Windows GDI 采集器失败");
                false
            }
        }
    }

    #[cfg(not(windows))]
    fn recover_capture_failure_to_gdi(&mut self, _err: &AppError) -> bool {
        false
    }

    /// Drains control commands; a successful display switch only updates the local capture intent,
    /// leaving the shared actual ID to be confirmed by a real capture frame.
    /// Color/bit depth changes keep a compatible real BGRA still frame, and only a capture size
    /// change reclaims the original pixel cache.
    fn drain_commands(&mut self, cmd_rx: &Receiver<HostPipelineCommand>) -> bool {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HostPipelineCommand::RequestIdr => {
                    self.arm_idr_reencode();
                }
                HostPipelineCommand::Reconfigure(mut cfg) => {
                    pin_reconfigure_to_captured_dimensions(&mut cfg, self.captured_dimensions);
                    self.frame_interval = target_frame_interval(cfg.target_fps);
                    let previous_shape = self.last_pipeline_shape;
                    let next_shape = EncoderPipelineShape::from_config(&cfg);
                    let dimensions_changed = previous_shape.is_some_and(|prev| {
                        prev.width != next_shape.width || prev.height != next_shape.height
                    });
                    let color_format_changed = previous_shape.is_some_and(|prev| {
                        prev.chroma != next_shape.chroma
                            || prev.color_depth != next_shape.color_depth
                    });
                    self.last_pipeline_shape = Some(next_shape);
                    if let Err(err) = self.encoder.reconfigure(&cfg) {
                        warn!("热重配编码器失败：{err}");
                        let codec = self.encoder.kind();
                        if let Some(failure) = self
                            .encoder_failure_tracker
                            .on_reconfigure_failure(codec, Instant::now())
                        {
                            warn!(
                                ?codec,
                                kind = failure.kind.as_str(),
                                "编码器热重配失败，上报可恢复事件供组合根重建/降级候选"
                            );
                            let _ = self.encoder_recovery.send_replace(Some(failure));
                        }
                    }
                    if dimensions_changed {
                        self.clear_still_frame();
                        self.arm_idr_reencode();
                    } else if color_format_changed {
                        self.still_pacing.on_reset();
                        self.counters.in_keepalive.store(false, Ordering::Release);
                        self.arm_idr_reencode();
                    }
                }
                HostPipelineCommand::SetCursorCaptureMode {
                    command_id,
                    mode,
                    reply,
                } => {
                    let next_frame_seq =
                        self.counters.next_frame_seq.load(Ordering::Acquire).max(1);
                    let result = {
                        let Self {
                            capturer,
                            cursor_tracker,
                            cursor_mailbox,
                            cursor_mode,
                            ..
                        } = self;
                        apply_cursor_capture_mode(
                            capturer.as_mut(),
                            cursor_tracker,
                            cursor_mailbox,
                            cursor_mode,
                            mode,
                            next_frame_seq,
                        )
                    };
                    let response = match result {
                        Ok((previous, actual, epoch)) => {
                            if previous != actual || mode != actual {
                                self.begin_cursor_epoch(epoch);
                            }
                            Ok(actual)
                        }
                        Err(err) => {
                            warn!("热切换光标采集形态失败：{err}");
                            Err(err)
                        }
                    };
                    let _ = reply.try_send((command_id, response));
                }
                HostPipelineCommand::SwitchDisplay(display_id) => {
                    cancel_pending_display_switch(&mut self.pending_display_switch);
                    if let Err(err) = self.confirm_display_switch(display_id) {
                        warn!("切换采集显示器 #{display_id} 失败：{err}");
                    }
                }
                HostPipelineCommand::SwitchDisplayConfirmed {
                    command_id,
                    display_id,
                    reply,
                    deadline,
                    cancelled,
                } => {
                    let previous_display_id = self.active_display_id;
                    let result = self.prepare_confirmed_display_switch(display_id);
                    let pending = PendingDisplaySwitch {
                        command_id,
                        reply,
                        previous_display_id,
                        deadline,
                        cancelled,
                    };
                    register_pending_display_switch(
                        &mut self.pending_display_switch,
                        pending,
                        result,
                    );
                }
                HostPipelineCommand::Stop => return true,
            }
        }
        false
    }
}

/// Runs the generic capture/encode main loop; while paused by budget it still drains commands but
/// skips capture, still frame re-encodes and keepalive, forcing an IDR after resume.
/// A pause keeps the last real desktop still frame; only an actual display switch, access loss or
/// capture size change clears the cache, and a color change still re-encodes the original pixels.
pub(crate) fn run_host_loop(ctx: HostLoopContext) {
    let mut state = HostLoopState {
        startup_gate: ctx.startup_gate,
        startup_failures: 0,
        capturer: ctx.capturer,
        encoder: ctx.encoder,
        recycle_pool: ctx.recycle_pool,
        encoded_tx: ctx.encoded_tx,
        counters: ctx.counters,
        #[cfg(windows)]
        capture_backend_label: ctx.capture_backend_label,
        active_display_id: ctx.config.initial_display_id,
        shared_active_display_id: ctx.active_display_id,
        pending_display_switch: ctx.pending_display_switch,
        budget_gate: HostBudgetGate {
            paused: Arc::clone(&ctx.budget_paused),
            generation: Arc::clone(&ctx.budget_generation),
            min_active_seq: Arc::clone(&ctx.min_active_seq),
        },
        frame_seq: ctx.config.initial_frame_seq.max(1),
        encoded_scratch: Vec::with_capacity(256 * 1024),
        cursor_tracker: CursorStateTracker::new(),
        cursor_mailbox: Arc::clone(&ctx.cursor_mailbox),
        cursor_mode: Arc::clone(&ctx.cursor_mode),
        cursor_capture_epoch: ctx.cursor_mode.revision(),
        awaiting_cursor_epoch_frame: ctx.require_fresh_cursor_frame,
        frame_interval: target_frame_interval(ctx.config.target_fps),
        captured_dimensions: None,
        last_pipeline_shape: None,
        still_frame: None,
        still_frame_cursor_epoch: 0,
        still_pacing: StillPacingTracker::new(ctx.config.keepalive_interval, Instant::now()),
        pending_idr_reencode: false,
        idr_reencode_non_keyframe_attempts: 0,
        encoder_recovery: ctx.encoder_recovery,
        encoder_failure_tracker: EncoderFailureTracker::new(),
        output_starved_since: None,
        accepted_without_output: 0,
    };
    // The first frame of a new session must be an IDR, even if the external startup resend request
    // is lost before scheduling or the first frame happens to be still.
    state.arm_idr_reencode();
    let mut was_budget_paused = false;

    while !ctx.stop_flag.load(Ordering::Acquire) {
        if state.rollback_expired_display_switch() {
            continue;
        }
        if let Some(gate) = &state.startup_gate
            && Instant::now() >= gate.deadline
        {
            if let Some(gate) = state.startup_gate.take() {
                let _ = gate.ready_tx.send(Err(AppError::Media(
                    "The new encoder did not produce an independently decodable first access unit within the limited startup budget".to_owned(),
                )));
            }
            break;
        }
        if state.drain_commands(&ctx.cmd_rx) {
            break;
        }
        if ctx.pending_idr.swap(false, Ordering::AcqRel) {
            state.arm_idr_reencode();
        }
        if ctx.budget_paused.load(Ordering::Acquire) {
            if !was_budget_paused {
                state.arm_idr_reencode();
            }
            was_budget_paused = true;
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        if was_budget_paused {
            state.arm_idr_reencode();
        }
        was_budget_paused = false;
        let tick_start = Instant::now();
        let capture_result = state.capturer.capture_next(ctx.config.capture_timeout_ms);
        if state.rollback_expired_display_switch() {
            if let Ok(CaptureOutcome::Frame(frame)) = capture_result
                && let Some(pool) = &state.recycle_pool
            {
                pool.recycle(frame.data);
            }
            continue;
        }
        match capture_result {
            Ok(CaptureOutcome::Unchanged) => {
                state
                    .counters
                    .unchanged_polls
                    .fetch_add(1, Ordering::Relaxed);
                state.counters.record_capture_healthy();
                if let Some(cursor) = state.capturer.take_pending_cursor() {
                    let (width, height) = state.captured_dimensions.unwrap_or_else(|| {
                        state
                            .last_pipeline_shape
                            .map_or((1, 1), |shape| (shape.width, shape.height))
                    });
                    dispatch_cursor_observation(
                        &state.cursor_mailbox,
                        &mut state.cursor_tracker,
                        &ctx.cursor_tx,
                        cursor,
                        width,
                        height,
                        state.cursor_mode.mode(),
                    );
                }
                if state.handle_unchanged_tick() {
                    break;
                }
            }
            Ok(CaptureOutcome::AccessLost) => {
                state.counters.record_capture_access_lost();
                state.captured_dimensions = None;
                state.counters.clear_captured_dimensions();
                state.clear_still_frame();
                state.cursor_mailbox.reset();
                state.arm_idr_reencode();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(CaptureOutcome::Frame(mut frame)) => {
                if !state.complete_confirmed_display_switch(frame.display_id) {
                    if let Some(pool) = &state.recycle_pool {
                        pool.recycle(frame.data);
                    }
                    continue;
                }
                // The same capture thread finishes migration commands before this capture, so the
                // frame necessarily belongs to the current epoch.
                state.awaiting_cursor_epoch_frame = false;
                let frame_epoch = state.cursor_capture_epoch;
                let display_changed = state.active_display_id != frame.display_id;
                state.active_display_id = frame.display_id;
                state
                    .shared_active_display_id
                    .store(frame.display_id, Ordering::Release);
                if display_changed {
                    state.reset_display_switch_state();
                }
                state.counters.record_capture_healthy();
                state
                    .counters
                    .set_captured_dimensions(frame.display_id, frame.width, frame.height);
                if track_captured_dimensions(
                    &mut state.captured_dimensions,
                    &mut state.last_pipeline_shape,
                    frame.width,
                    frame.height,
                ) {
                    state.clear_still_frame();
                    state.arm_idr_reencode();
                }
                frame.capture_timestamp_us = state
                    .still_pacing
                    .next_monotonic_timestamp_us(frame.capture_timestamp_us);
                if let Some(cursor) = frame.cursor.clone() {
                    dispatch_cursor_observation(
                        &state.cursor_mailbox,
                        &mut state.cursor_tracker,
                        &ctx.cursor_tx,
                        cursor,
                        frame.width,
                        frame.height,
                        state.cursor_mode.mode(),
                    );
                }
                // The static keepalive flag is cleared before dispatching the motion frame, so
                // downstream can observe that keepalive has ended the instant it receives the
                // motion frame.
                state.counters.in_keepalive.store(false, Ordering::Release);
                let disconnected = state.encode_and_dispatch(&frame, false, frame_epoch);
                state.clear_still_frame();
                if disconnected {
                    if let Some(pool) = &state.recycle_pool {
                        pool.recycle(frame.data);
                    }
                    break;
                }
                state.still_pacing.on_motion_frame(Instant::now());
                state.counters.in_keepalive.store(false, Ordering::Release);
                state.still_frame_cursor_epoch = frame_epoch;
                state.still_frame = Some(frame);
                sleep_for_frame_pacing(
                    tick_start,
                    state.frame_interval,
                    &ctx.stop_flag,
                    &ctx.cmd_rx,
                );
            }
            Err(err) => {
                if state.recover_capture_failure_to_gdi(&err) {
                    continue;
                }
                if let Some(gate) = state.startup_gate.take() {
                    let _ = gate.ready_tx.send(Err(AppError::Media(err.to_string())));
                }
                error!(error = %err, "被控端屏幕采集发生不可恢复错误，终止媒体线程");
                let _ = ctx.fatal_exit.send(Some(
                    "The host screen capture hit an unrecoverable error and cannot keep sharing the screen. Please reconnect; if the problem persists, check the graphics driver or system display state"
                        .to_owned(),
                ));
                break;
            }
        }
    }
    if let Some(gate) = state.startup_gate.take() {
        let _ = gate.ready_tx.send(Err(AppError::Cancelled(
            "The new encoder startup verification was cancelled".to_owned(),
        )));
    }
    state.clear_still_frame();
}
