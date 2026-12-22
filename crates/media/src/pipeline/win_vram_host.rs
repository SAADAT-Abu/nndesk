//! Windows pure VRAM zero-copy host media pipeline runner adaptive across GPU LUIDs:
//! chains `DxgiScreenCapturer::capture_gpu_frame` -> GPU color conversion -> `MfHardwareEncoder` /
//! `NvencNativeEncoder`,
//! supporting 30fps QP convergence on motion-to-still, 1~2fps `STILL_KEEPALIVE` keepalive, a 0ms
//! IDR fallback from the initial snapshot on first-frame `WAIT_TIMEOUT`,
//! and an optional encode backpressure suppression hook when the downstream send channel is
//! congested (keeping 0ms cursor deltas and the latest still frame cache current).
//!
//! @author kongweiguang

#[path = "win_vram_host_state.rs"]
mod state;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, bounded};
use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, EncodedFrame, ScreenCapturer},
};
use nndesk_domain::CursorCaptureMode;
use tokio::sync::watch;
use tracing::{error, warn};

use crate::{
    capture::{win_dxgi::DxgiScreenCapturer, win_dxgi_gpu::GpuCaptureOutcome},
    codec::{
        win_mf_enc::MfHardwareEncoder, win_mf_enc_vram::VramEncoderBackend,
        win_nvenc_native::NvencNativeEncoder,
    },
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        HighResTimerGuard,
        cursor_mailbox::{CursorMailbox, CursorModeControl},
        elevate_current_thread_priority,
        host_recovery::HostEncoderFailure,
        host_runner::{
            HostBudgetGate, HostLoopContext, HostMediaConfig, HostMediaRunner, HostPipelineCommand,
            is_degradable_dxgi_capture_failure, run_host_loop, sleep_for_frame_pacing,
            target_frame_interval, track_captured_dimensions,
        },
        still_keepalive::{SharedHostCounters, StillPacingTracker},
    },
};
use state::{StillFrameCache, VramLoopState};

impl HostMediaRunner {
    /// Starts the Windows pure VRAM zero-copy capture + hardware encode pipeline runner based on
    /// the Media Foundation hardware MFT.
    pub fn spawn_vram_zero_copy(
        encoder: MfHardwareEncoder,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        spawn_vram_runner(
            VramEncoderBackend::Mf(Box::new(encoder)),
            config,
            fallback_pool,
        )
    }

    /// Starts the pure VRAM zero-copy capture + hardware encode pipeline runner based on native
    /// NVIDIA NVENC DirectX 11.
    pub fn spawn_native_nvenc_zero_copy(
        encoder: NvencNativeEncoder,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        spawn_vram_runner(
            VramEncoderBackend::NativeNvenc(Box::new(encoder)),
            config,
            fallback_pool,
        )
    }
}

/// Uniformly starts the MF or native NVENC VRAM zero-copy host capture and encode worker thread and
/// waits for DXGI initialization to be ready.
/// The actual display ID is shared with the runner, and only real GPU capture frames can confirm
/// and publish a new ID.
fn spawn_vram_runner(
    encoder: VramEncoderBackend,
    config: HostMediaConfig,
    fallback_pool: FrameBufferPool,
) -> Result<HostMediaRunner, AppError> {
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
    let capture_backend_label = Arc::new(Mutex::new(Some("DXGI")));
    let capture_backend_label_for_thread = Arc::clone(&capture_backend_label);
    let (fatal_exit_tx, fatal_exit_rx) = watch::channel(None::<String>);
    let (encoder_recovery_tx, encoder_recovery_rx) = watch::channel(None::<HostEncoderFailure>);
    let encoder_recovery_for_thread = encoder_recovery_tx.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), AppError>>(1);
    let stop_for_thread = Arc::clone(&stop_flag);
    let pending_idr_for_thread = Arc::clone(&pending_idr);
    let budget_paused_for_thread = Arc::clone(&budget_paused);
    let budget_generation_for_thread = Arc::clone(&budget_generation);
    let min_active_seq_for_thread = Arc::clone(&min_active_seq);
    let counters_for_thread = Arc::clone(&counters);

    let join_handle = thread::Builder::new()
        .name("nndesk-host-vram".to_owned())
        .spawn(move || {
            let _com_scope = crate::codec::win_mf_common::MediaThreadComScope;
            let encoder = encoder;
            let _timer_guard = HighResTimerGuard::acquire();
            elevate_current_thread_priority();
            let shared_dev = encoder.d3d11_device().cloned();
            let mut capturer = match DxgiScreenCapturer::new_with_device(
                Some(config.initial_display_id),
                fallback_pool,
                shared_dev,
            ) {
                Ok(cap) => cap,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };
            match capturer.set_cursor_capture_mode(config.cursor_capture_mode) {
                Ok(actual) => {
                    cursor_mode_for_thread.initialize(actual, config.initial_frame_seq.max(1));
                    let _ = ready_tx.send(Ok(()));
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            }
            run_vram_host_loop(VramHostLoopContext {
                capturer,
                encoder,
                config,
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
                capture_backend_label: capture_backend_label_for_thread,
                fatal_exit: fatal_exit_tx,
                encoder_recovery: encoder_recovery_for_thread,
            });
        })
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to start the VRAM zero-copy host thread: {err}"
            ))
        })?;

    let init = ready_rx
        .recv()
        .map_err(|_| {
            AppError::Media(
                "The VRAM zero-copy capture thread exited unexpectedly before initialization"
                    .to_owned(),
            )
        })
        .and_then(|r| r);
    if let Err(err) = init {
        let _ = join_handle.join();
        return Err(err);
    }
    Ok(HostMediaRunner::from_parts(
        crate::pipeline::host_runner::HostRunnerParts {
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
        },
    ))
}

struct VramHostLoopContext {
    capturer: DxgiScreenCapturer,
    encoder: VramEncoderBackend,
    config: HostMediaConfig,
    cmd_rx: Receiver<HostPipelineCommand>,
    encoded_tx: Sender<EncodedFrame>,
    cursor_tx: Sender<CursorInfo>,
    cursor_mailbox: Arc<CursorMailbox>,
    cursor_mode: Arc<CursorModeControl>,
    stop_flag: Arc<AtomicBool>,
    pending_idr: Arc<AtomicBool>,
    budget_paused: Arc<AtomicBool>,
    budget_generation: Arc<AtomicU64>,
    min_active_seq: Arc<AtomicU64>,
    active_display_id: Arc<AtomicU16>,
    counters: Arc<SharedHostCounters>,
    capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    fatal_exit: watch::Sender<Option<String>>,
    encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
}

/// When VRAM capture hits a degradable DXGI/D3D11 failure it transparently rebuilds as CPU GDI
/// capture without ending the session;
/// only when the error cannot degrade or GDI is unavailable is a user-facing fatal exit reason
/// written, with the raw error going only to tracing.
fn try_degrade_vram_capture_failure<T>(
    err: &AppError,
    display_id: u16,
    capture_backend_label: &Mutex<Option<&'static str>>,
    fatal_exit: &watch::Sender<Option<String>>,
    build_gdi: impl FnOnce(u16) -> Result<T, AppError>,
) -> Option<T> {
    if !is_degradable_dxgi_capture_failure(err) {
        error!(display_id, error = %err, "VRAM 零拷贝采集发生不可降级错误，终止媒体线程");
        let _ = fatal_exit.send(Some(
            "The host video memory capture hit an unrecoverable error and cannot keep sharing the screen. Please reconnect; if the problem persists, check the graphics driver state"
                .to_owned(),
        ));
        return None;
    }
    match build_gdi(display_id) {
        Ok(capturer) => {
            *capture_backend_label
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some("GDI");
            warn!(
                display_id,
                error = %err,
                "VRAM 零拷贝 DXGI 采集失败，已透明降级为 CPU GDI 采集并保持会话在线"
            );
            Some(capturer)
        }
        Err(gdi_err) => {
            error!(
                display_id,
                error = %err,
                fallback_error = %gdi_err,
                "VRAM 零拷贝采集降级 GDI 失败，终止媒体线程"
            );
            let _ = fatal_exit.send(Some(
                "The host video memory capture hit an unrecoverable error and cannot keep sharing the screen. Please reconnect; if the problem persists, check the graphics driver state"
                    .to_owned(),
            ));
            None
        }
    }
}

/// Publishes the display ID of real GPU capture frames to the runner; display switch candidates and
/// capturer queries carry no confirmation semantics.
fn publish_captured_display_id(display_id: u16, active: &AtomicU16) {
    active.store(display_id, Ordering::Release);
}

/// Windows VRAM zero-copy host main loop: chains 4-slot ring texture capture, backpressure
/// suppression, still frame keepalive and hardware encode output.
/// Each round's commands only change the local capture intent, and the shared actual ID is only
/// updated in the real `GpuCaptureOutcome::Frame` branch.
fn run_vram_host_loop(ctx: VramHostLoopContext) {
    let mut state = VramLoopState {
        capturer: ctx.capturer,
        encoder: ctx.encoder,
        encoded_tx: ctx.encoded_tx,
        counters: ctx.counters,
        active_display_id: Arc::clone(&ctx.active_display_id),
        frame_seq: ctx.config.initial_frame_seq.max(1),
        encoded_scratch: Vec::with_capacity(256 * 1024),
        cursor_tracker: CursorStateTracker::new(),
        cursor_mailbox: Arc::clone(&ctx.cursor_mailbox),
        cursor_mode: Arc::clone(&ctx.cursor_mode),
        pending_display_switch: None,
        cursor_capture_epoch: ctx.cursor_mode.revision(),
        awaiting_cursor_epoch_frame: false,
        frame_interval: target_frame_interval(ctx.config.target_fps),
        captured_dimensions: None,
        budget_gate: HostBudgetGate {
            paused: Arc::clone(&ctx.budget_paused),
            generation: Arc::clone(&ctx.budget_generation),
            min_active_seq: Arc::clone(&ctx.min_active_seq),
        },
        last_pipeline_shape: None,
        still_cache: None,
        still_pacing: StillPacingTracker::new(ctx.config.keepalive_interval, Instant::now()),
        pending_idr_reencode: false,
        idr_reencode_non_keyframe_attempts: 0,
        consecutive_encode_errors: 0,
        encoder_recovery: ctx.encoder_recovery.clone(),
        hardware_reset_used: false,
        output_starved_since: None,
        accepted_without_output: 0,
    };
    // The first frame of a new session must be an IDR, so a picture appears immediately even if the
    // first external RequestIdr is lost or the first frame is still.
    state.arm_idr_reencode();
    let mut was_budget_paused = false;

    while !ctx.stop_flag.load(Ordering::Acquire) {
        if state.rollback_expired_display_switch() {
            continue;
        }
        let should_stop = state.drain_commands(&ctx.cmd_rx);
        if should_stop {
            break;
        }
        if ctx.pending_idr.swap(false, Ordering::AcqRel) {
            state.arm_idr_reencode();
        }
        if ctx.budget_paused.load(Ordering::Acquire) {
            if !was_budget_paused {
                state.clear_still_cache();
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
        let backpressured = ctx.config.is_backpressured();
        let capture_result = state
            .capturer
            .capture_gpu_frame(ctx.config.capture_timeout_ms);
        if state.rollback_expired_display_switch() {
            continue;
        }
        match capture_result {
            Ok(GpuCaptureOutcome::Unchanged) => {
                state.counters.record_capture_healthy();
                state
                    .counters
                    .unchanged_polls
                    .fetch_add(1, Ordering::Relaxed);
                let pending_cursor = state.capturer.take_pending_cursor();
                let (width, height) = state.cursor_frame_dimensions();
                state.emit_cursor(pending_cursor, &ctx.cursor_tx, width, height);
                if state.handle_unchanged_tick(&ctx.cursor_tx, backpressured) {
                    break;
                }
            }
            Ok(GpuCaptureOutcome::AccessLost) => {
                state.counters.record_capture_access_lost();
                state.captured_dimensions = None;
                state.counters.clear_captured_dimensions();
                state.clear_still_cache();
                state.cursor_mailbox.reset();
                state.arm_idr_reencode();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(GpuCaptureOutcome::Frame(frame)) => {
                if !state.complete_confirmed_display_switch(frame.display_id) {
                    continue;
                }
                // Commands are handled on the same thread before capture, so the current real GPU
                // frame naturally carries the latest epoch.
                state.awaiting_cursor_epoch_frame = false;
                let frame_epoch = state.cursor_capture_epoch;
                publish_captured_display_id(frame.display_id, ctx.active_display_id.as_ref());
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
                    state.clear_still_cache();
                    state.arm_idr_reencode();
                }
                state.emit_cursor(
                    frame.cursor.clone(),
                    &ctx.cursor_tx,
                    frame.width,
                    frame.height,
                );

                // While downstream send backpressure is active and a first frame exists (not an
                // urgent IDR recovery): only the latest still frame cache in the 4-slot ring is
                // refreshed and redundant P frame encoding suppressed,
                // so once backpressure lifts, even if the desktop is immediately still,
                // `RefinementPFrame` can re-encode the latest picture right away.
                if backpressured && !state.pending_idr_reencode && state.still_cache.is_some() {
                    state.still_cache = Some(StillFrameCache {
                        texture: frame.texture,
                        display_id: frame.display_id,
                        cursor_capture_epoch: frame_epoch,
                    });
                    state.still_pacing.on_motion_frame(Instant::now());
                    sleep_for_frame_pacing(
                        tick_start,
                        state.frame_interval,
                        &ctx.stop_flag,
                        &ctx.cmd_rx,
                    );
                    continue;
                }

                let ts = state
                    .still_pacing
                    .next_monotonic_timestamp_us(frame.capture_timestamp_us);
                state.counters.in_keepalive.store(false, Ordering::Release);
                let (disconnected, device_changed) = state.encode_and_dispatch(
                    &frame.texture,
                    frame.display_id,
                    ts,
                    false,
                    frame_epoch,
                );
                if device_changed {
                    state.clear_still_cache();
                } else {
                    state.still_cache = Some(StillFrameCache {
                        texture: frame.texture,
                        display_id: frame.display_id,
                        cursor_capture_epoch: frame_epoch,
                    });
                    state.still_pacing.on_motion_frame(Instant::now());
                }
                if disconnected {
                    break;
                }
                sleep_for_frame_pacing(
                    tick_start,
                    state.frame_interval,
                    &ctx.stop_flag,
                    &ctx.cmd_rx,
                );
            }
            Err(err) => {
                state.clear_still_cache();
                let display_id = state.capturer.selected_display_info().id;
                let pool = FrameBufferPool::new(4, crate::frame_pool::DEFAULT_FRAME_POOL_MAX_BYTES);
                let gdi = try_degrade_vram_capture_failure(
                    &err,
                    display_id,
                    &ctx.capture_backend_label,
                    &ctx.fatal_exit,
                    |id| crate::capture::win_gdi::WinGdiScreenCapturer::new(Some(id), pool.clone()),
                );
                let Some(gdi) = gdi else {
                    break;
                };
                ctx.cursor_mailbox.reset();
                ctx.cursor_mode
                    .commit_forced_transition(CursorCaptureMode::Excluded, state.frame_seq.max(1));
                let mut fallback_config = ctx.config;
                fallback_config.initial_display_id = display_id;
                fallback_config.initial_frame_seq = state.frame_seq.max(1);
                fallback_config.cursor_capture_mode = CursorCaptureMode::Excluded;
                let fallback_ctx = HostLoopContext {
                    capturer: Box::new(gdi),
                    encoder: Box::new(state.encoder),
                    config: fallback_config,
                    recycle_pool: Some(pool),
                    cmd_rx: ctx.cmd_rx,
                    encoded_tx: state.encoded_tx,
                    cursor_tx: ctx.cursor_tx,
                    cursor_mailbox: ctx.cursor_mailbox,
                    cursor_mode: ctx.cursor_mode,
                    stop_flag: ctx.stop_flag,
                    pending_idr: ctx.pending_idr,
                    budget_paused: ctx.budget_paused,
                    budget_generation: ctx.budget_generation,
                    min_active_seq: ctx.min_active_seq,
                    active_display_id: ctx.active_display_id,
                    counters: state.counters,
                    capture_backend_label: ctx.capture_backend_label,
                    fatal_exit: ctx.fatal_exit,
                    encoder_recovery: ctx.encoder_recovery,
                    startup_gate: None,
                    require_fresh_cursor_frame: true,
                    pending_display_switch: state.pending_display_switch.take(),
                };
                run_host_loop(fallback_ctx);
                return;
            }
        }
    }
}

#[cfg(all(test, windows))]
#[path = "../../tests/suites/vram_host_fallback.rs"]
mod vram_host_fallback_tests;
