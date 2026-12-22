//! macOS `IOSurface` zero-copy host media pipeline runner (symmetric with `win_vram_host.rs`):
//! chains `MacSckScreenCapturer::capture_zero_copy` (with Metal area-average downscaling and 144Hz
//! phase decimation) ->
//! a single-slot latest-frame delivery mailbox (a new frame overwrites and immediately `CFRelease`s
//! the old one, strictly preventing exhaustion of the ScreenCaptureKit `IOSurface` buffer pool) ->
//! the dedicated hardware encode thread `MacVtZeroCopyEncoder` (implementing a cancellable **JIT
//! 2ms second-frame delayed submit**, pressing queue staleness down to ~0ms).
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

#[path = "mac_vram_host_encode.rs"]
mod encode_worker;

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
    ports::media::{CursorInfo, EncodedFrame, EncoderConfig, H264ProfileHint, ScreenCapturer},
};
use nndesk_domain::{ChromaSubsampling, CursorCaptureMode, VideoCodecKind};
use tokio::sync::watch;
use tracing::{error, info, warn};

pub use self::encode_worker::MacEncodeBackpressureProbe;
use self::encode_worker::{
    MacJitEncodeThreadCtx, PendingZeroCopySlot, StillZeroCopyCache, ZeroCopyEncodeMailbox,
    build_bootstrap_snapshot_buffer, run_mac_jit_encode_thread,
};
use crate::{
    capture::mac_sck::{MacSckScreenCapturer, MacZeroCopyOutcome},
    codec::mac_vt_enc::{MacVtZeroCopyEncoder, ZeroCopyEncoderWakeFn},
    frame_pool::FrameBufferPool,
    input::CursorStateTracker,
    pipeline::{
        PendingDisplaySwitch, cancel_pending_display_switch,
        cursor_mailbox::{CursorMailbox, CursorModeControl, dispatch_cursor_observation},
        elevate_current_thread_priority,
        host_runner::{
            EncoderPipelineShape, HostBudgetGate, HostMediaConfig, HostMediaRunner,
            HostPipelineCommand, capturer_display_confirmed,
            pin_reconfigure_to_captured_dimensions, sleep_for_frame_pacing, target_frame_interval,
            track_captured_dimensions,
        },
        is_pending_display_switch_expired, register_pending_display_switch,
        still_keepalive::{
            SharedHostCounters, StillPacingTracker, UnchangedEncodeAction,
            synthesize_initial_bgra_snapshot,
        },
    },
};

impl HostMediaRunner {
    /// Starts the macOS ScreenCaptureKit `IOSurface` -> VideoToolbox zero-copy capture and JIT 2ms
    /// async hardware encode pipeline runner.
    pub fn spawn_mac_zero_copy(
        codec: VideoCodecKind,
        encoder_config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        Self::spawn_mac_zero_copy_with_backpressure(
            codec,
            encoder_config,
            h264_profile_hint,
            config,
            fallback_pool,
            None,
        )
    }

    /// Starts the macOS `IOSurface` zero-copy capture and JIT 2ms async hardware encode pipeline
    /// runner with an optional cross-layer send backpressure probe.
    /// The actual capture display ID is shared with the runner; only a successful SCK display
    /// switch publishes a new ID, keeping the original display on failure.
    pub fn spawn_mac_zero_copy_with_backpressure(
        codec: VideoCodecKind,
        mut encoder_config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
        backpressure: Option<MacEncodeBackpressureProbe>,
    ) -> Result<Self, AppError> {
        let (cmd_tx, cmd_rx) = bounded::<HostPipelineCommand>(32);
        let (encoded_tx, encoded_rx) = bounded::<EncodedFrame>(config.encoded_queue_depth.max(1));
        let (cursor_tx, cursor_rx) = bounded::<CursorInfo>(config.cursor_queue_depth.max(1));
        let cursor_mailbox = Arc::new(CursorMailbox::new());
        let cursor_mailbox_for_cap = Arc::clone(&cursor_mailbox);
        let cursor_mode = Arc::new(CursorModeControl::new(config.cursor_capture_mode));
        let cursor_mode_for_cap = Arc::clone(&cursor_mode);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let pending_idr = Arc::new(AtomicBool::new(false));
        let budget_paused = Arc::new(AtomicBool::new(false));
        let budget_generation = Arc::new(AtomicU64::new(0));
        let min_active_seq = Arc::new(AtomicU64::new(0));
        let active_display_id = Arc::new(AtomicU16::new(config.initial_display_id));
        let active_display_id_for_cap = Arc::clone(&active_display_id);
        let counters = Arc::new(SharedHostCounters::new(config.initial_frame_seq));
        let (fatal_exit_tx, fatal_exit_rx) = watch::channel(None::<String>);
        let (encoder_recovery_tx, encoder_recovery_rx) =
            watch::channel(None::<crate::pipeline::host_recovery::HostEncoderFailure>);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), AppError>>(1);
        let stop_for_cap = Arc::clone(&stop_flag);
        let pending_idr_for_cap = Arc::clone(&pending_idr);
        let budget_paused_for_cap = Arc::clone(&budget_paused);
        let budget_gate_for_cap = HostBudgetGate {
            paused: Arc::clone(&budget_paused),
            generation: Arc::clone(&budget_generation),
            min_active_seq: Arc::clone(&min_active_seq),
        };
        let budget_gate_for_enc = HostBudgetGate {
            paused: Arc::clone(&budget_paused),
            generation: Arc::clone(&budget_generation),
            min_active_seq: Arc::clone(&min_active_seq),
        };
        let counters_for_cap = Arc::clone(&counters);

        let join_handle = thread::Builder::new()
            .name("nndesk-mac-sck-cap".to_owned())
            .spawn(move || {
                elevate_current_thread_priority();
                let mailbox = Arc::new(ZeroCopyEncodeMailbox::new());
                let mailbox_for_waker = Arc::clone(&mailbox);
                let waker: ZeroCopyEncoderWakeFn =
                    Arc::new(move || mailbox_for_waker.cv.notify_one());

                let encoder = match MacVtZeroCopyEncoder::new(
                    codec,
                    encoder_config.clone(),
                    h264_profile_hint,
                    Some(waker),
                ) {
                    Ok(enc) => enc,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                if encoder_config.chroma == ChromaSubsampling::Yuv444
                    && !encoder.is_chroma_444_active()
                {
                    encoder_config.chroma = ChromaSubsampling::Yuv420;
                }
                let raw_requested_dims = (encoder_config.width, encoder_config.height);
                let desired_size = (encoder_config.width >= 2 && encoder_config.height >= 2)
                    .then_some((encoder_config.width, encoder_config.height));
                let mut capturer = match MacSckScreenCapturer::new_zero_copy(
                    Some(config.initial_display_id),
                    config.target_fps,
                    encoder_config.chroma,
                    encoder_config.color_depth,
                    desired_size,
                    fallback_pool.clone(),
                ) {
                    Ok(cap) => cap,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                if let Err(err) = capturer.set_cursor_capture_mode(config.cursor_capture_mode) {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
                cursor_mode_for_cap.initialize(
                    capturer.cursor_capture_mode(),
                    config.initial_frame_seq.max(1),
                );
                let mut encoder = encoder;
                if let Some((eff_w, eff_h)) = capturer.desired_output_size()
                    && (eff_w, eff_h) != (encoder_config.width, encoder_config.height)
                {
                    encoder_config.width = eff_w;
                    encoder_config.height = eff_h;
                    let _ = encoder.reconfigure(&encoder_config);
                }

                let effective_backpressure = backpressure.or_else(|| {
                    config.backpressure_hook.clone().map(|hook| {
                        Arc::new(move || hook.is_backpressured()) as MacEncodeBackpressureProbe
                    })
                });
                let downstream_needs_idr = Arc::new(AtomicBool::new(false));
                let encode_disconnected = Arc::new(AtomicBool::new(false));
                let enc_ctx = MacJitEncodeThreadCtx {
                    encoder_recovery: encoder_recovery_tx,
                    encoder,
                    mailbox: Arc::clone(&mailbox),
                    encoded_tx,
                    stop_flag: Arc::clone(&stop_for_cap),
                    counters: Arc::clone(&counters_for_cap),
                    downstream_needs_idr: Arc::clone(&downstream_needs_idr),
                    encode_disconnected: Arc::clone(&encode_disconnected),
                    backpressure: effective_backpressure,
                    initial_frame_seq: config.initial_frame_seq.max(1),
                    budget_gate: budget_gate_for_enc,
                    cursor_mode: Arc::clone(&cursor_mode_for_cap),
                };

                let enc_thread = match thread::Builder::new()
                    .name("nndesk-mac-vt-enc".to_owned())
                    .spawn(move || {
                        elevate_current_thread_priority();
                        run_mac_jit_encode_thread(enc_ctx);
                    }) {
                    Ok(handle) => {
                        let _ = ready_tx.send(Ok(()));
                        handle
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(AppError::Media(format!(
                            "Failed to start the macOS JIT hardware encoding thread: {err}"
                        ))));
                        return;
                    }
                };

                info!(
                    ?codec,
                    display_id = config.initial_display_id,
                    fps = config.target_fps,
                    chroma = ?encoder_config.chroma,
                    "macOS ScreenCaptureKit IOSurface -> VideoToolbox 零拷贝管线已启动"
                );
                run_mac_capture_loop(MacCaptureLoopCtx {
                    codec,
                    capturer,
                    initial_encoder_cfg: encoder_config,
                    raw_requested_dims,
                    config,
                    fallback_pool,
                    mailbox: Arc::clone(&mailbox),
                    cmd_rx,
                    cursor_tx,
                    cursor_mailbox: cursor_mailbox_for_cap,
                    cursor_mode: cursor_mode_for_cap,
                    stop_flag: stop_for_cap,
                    pending_idr: pending_idr_for_cap,
                    budget_paused: budget_paused_for_cap,
                    budget_gate: budget_gate_for_cap,
                    active_display_id: active_display_id_for_cap,
                    counters: counters_for_cap,
                    downstream_needs_idr,
                    encode_disconnected,
                    fatal_exit: fatal_exit_tx,
                });
                mailbox.close_and_drain();
                let _ = enc_thread.join();
            })
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to start the macOS zero-copy capture thread: {err}"
                ))
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(HostMediaRunner::from_parts(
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
                    capture_backend_label: Arc::new(Mutex::new(Some("SCK"))),
                    fatal_exit_rx,
                    encoder_recovery_rx,
                    join_handle,
                },
            )),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(AppError::Media(
                    "The macOS zero-copy capture thread exited unexpectedly before initialization finished".to_owned(),
                ))
            }
        }
    }
}

struct MacCaptureLoopCtx {
    codec: VideoCodecKind,
    capturer: MacSckScreenCapturer,
    initial_encoder_cfg: EncoderConfig,
    raw_requested_dims: (u32, u32),
    config: HostMediaConfig,
    fallback_pool: FrameBufferPool,
    mailbox: Arc<ZeroCopyEncodeMailbox>,
    cmd_rx: Receiver<HostPipelineCommand>,
    cursor_tx: Sender<CursorInfo>,
    cursor_mailbox: Arc<CursorMailbox>,
    cursor_mode: Arc<CursorModeControl>,
    stop_flag: Arc<AtomicBool>,
    pending_idr: Arc<AtomicBool>,
    budget_paused: Arc<AtomicBool>,
    budget_gate: HostBudgetGate,
    active_display_id: Arc<AtomicU16>,
    counters: Arc<SharedHostCounters>,
    downstream_needs_idr: Arc<AtomicBool>,
    encode_disconnected: Arc<AtomicBool>,
    fatal_exit: watch::Sender<Option<String>>,
}

struct MacCaptureLoopState {
    active_cfg: EncoderConfig,
    /// Local capture intent; the shared actual ID is only confirmed by real zero-copy frames,
    /// avoiding misreporting the target display when SCK silently falls back.
    active_display_id: u16,
    pending_display_switch: Option<PendingDisplaySwitch>,
    raw_requested_dims: (u32, u32),
    cursor_tracker: CursorStateTracker,
    cursor_capture_epoch: u64,
    awaiting_cursor_epoch_frame: bool,
    frame_interval: Duration,
    captured_dimensions: Option<(u32, u32)>,
    last_shape: Option<EncoderPipelineShape>,
    still_cache: Option<StillZeroCopyCache>,
    still_pacing: StillPacingTracker,
    pending_idr_reencode: bool,
    init_scratch: Vec<u8>,
}

/// Applies the mode on the concrete SCK adapter, converting the native recovery confirmation into a
/// forced runner epoch.
/// The generic `ScreenCapturer` cannot express "same mode but recovered", so the generic commit
/// helper cannot be reused here.
fn apply_mac_cursor_capture_mode(
    capturer: &mut MacSckScreenCapturer,
    tracker: &mut CursorStateTracker,
    mailbox: &CursorMailbox,
    control: &CursorModeControl,
    requested: CursorCaptureMode,
    effective_frame_seq: u64,
) -> Result<(CursorCaptureMode, CursorCaptureMode, u64, bool), AppError> {
    let previous = control.mode();
    let actual = capturer.set_cursor_capture_mode(requested)?;
    let recovering = capturer.take_cursor_recovery_confirmation();
    let (previous, revision) = if recovering {
        (
            previous,
            control.commit_forced_transition(actual, effective_frame_seq),
        )
    } else {
        control.commit_command(requested, actual, effective_frame_seq)
    };
    if actual != previous || requested != actual || recovering {
        tracker.reset();
        mailbox.reset();
    }
    Ok((previous, actual, revision, recovering))
}

impl MacCaptureLoopState {
    /// On entering a new epoch the old IOSurface cache and pending encode slot are released, and
    /// the encode session and still frame pacing reset.
    fn begin_cursor_epoch(&mut self, ctx: &MacCaptureLoopCtx, cursor_capture_epoch: u64) {
        self.cursor_capture_epoch = cursor_capture_epoch;
        self.awaiting_cursor_epoch_frame = true;
        self.still_cache = None;
        self.still_pacing.on_reset();
        self.pending_idr_reencode = true;
        ctx.counters.in_keepalive.store(false, Ordering::Release);
        ctx.mailbox.clear_pending_and_reset();
    }

    /// Resets the old size, IOSurface cache, cursor and IDR state involved in a display switch.
    fn reset_display_switch_state(&mut self, ctx: &MacCaptureLoopCtx) {
        self.captured_dimensions = None;
        ctx.counters.clear_captured_dimensions();
        self.still_cache = None;
        self.still_pacing.on_reset();
        ctx.counters.in_keepalive.store(false, Ordering::Release);
        self.pending_idr_reencode = true;
        self.cursor_tracker.reset();
        ctx.cursor_mailbox.reset();
        ctx.mailbox.clear_pending_and_reset();
    }

    /// Confirms the SCK display switch and resets the old display state; the shared actual ID is
    /// still published only by later real zero-copy frames.
    fn confirm_display_switch(
        &mut self,
        ctx: &mut MacCaptureLoopCtx,
        display_id: u16,
    ) -> Result<u16, AppError> {
        ctx.capturer.select_display(display_id)?;
        if !capturer_display_confirmed(&ctx.capturer, display_id)? {
            return Err(AppError::InvalidState(format!(
                "The macOS capturer did not confirm display #{display_id}; keeping the original actual ID"
            )));
        }
        self.active_display_id = display_id;
        self.reset_display_switch_state(ctx);
        Ok(self.active_display_id)
    }

    /// A confirmed display switch does not rely on possibly lagging topology enumeration; it only
    /// selects and resets, leaving the actual ID to be confirmed by the first real zero-copy frame.
    fn prepare_confirmed_display_switch(
        &mut self,
        ctx: &mut MacCaptureLoopCtx,
        display_id: u16,
    ) -> Result<u16, AppError> {
        ctx.capturer.select_display(display_id)?;
        self.reset_display_switch_state(ctx);
        Ok(display_id)
    }

    /// On timeout or reply failure the last confirmed display is restored, clearing all pending
    /// encode state that may belong to a late display.
    fn rollback_display_switch(
        &mut self,
        ctx: &mut MacCaptureLoopCtx,
        pending: PendingDisplaySwitch,
        notify_caller: bool,
    ) {
        let previous_display_id = pending.previous_display_id;
        if let Err(err) = ctx.capturer.select_display(previous_display_id) {
            warn!(
                display_id = previous_display_id,
                error = %err,
                "macOS 确认切屏回滚时恢复旧采集显示器失败"
            );
        }
        self.active_display_id = previous_display_id;
        ctx.active_display_id
            .store(previous_display_id, Ordering::Release);
        self.reset_display_switch_state(ctx);
        if notify_caller {
            let _ = pending.reply.try_send((
                pending.command_id,
                Err(AppError::Timeout(format!(
                    "Confirming the display switch timed out; restored display #{previous_display_id}"
                ))),
            ));
        }
    }

    /// Each iteration checks cancellation and the deadline, restoring the old display and skipping
    /// this round's capture when expired.
    fn rollback_expired_display_switch(&mut self, ctx: &mut MacCaptureLoopCtx) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return false;
        };
        if !is_pending_display_switch_expired(&pending) {
            self.pending_display_switch = Some(pending);
            return false;
        }
        self.rollback_display_switch(ctx, pending, true);
        true
    }

    /// Checks the terminal state again before committing a real frame; only after a successful
    /// reply may the frame enter the encode mailbox.
    fn complete_confirmed_display_switch(
        &mut self,
        ctx: &mut MacCaptureLoopCtx,
        actual_display_id: u16,
    ) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return true;
        };
        if is_pending_display_switch_expired(&pending) {
            self.rollback_display_switch(ctx, pending, true);
            return false;
        }
        self.active_display_id = actual_display_id;
        ctx.active_display_id
            .store(actual_display_id, Ordering::Release);
        self.reset_display_switch_state(ctx);
        if pending
            .reply
            .try_send((pending.command_id, Ok(actual_display_id)))
            .is_err()
        {
            self.rollback_display_switch(ctx, pending, false);
            return false;
        }
        true
    }

    /// Handles the still picture cycle: per the `StillPacingTracker` decision it triggers the
    /// first-frame initial snapshot IDR, an immediate cached IDR, 30fps refinement or 1~2fps
    /// keepalive.
    /// The initial snapshot must read the confirmed current display, and must not fall back to
    /// `config.initial_display_id` after a successful display switch.
    fn handle_unchanged_tick(&mut self, ctx: &MacCaptureLoopCtx) {
        if self.awaiting_cursor_epoch_frame {
            return;
        }
        if self
            .still_cache
            .as_ref()
            .is_some_and(|cached| cached.cursor_capture_epoch != self.cursor_capture_epoch)
        {
            let epoch = self.cursor_capture_epoch;
            self.begin_cursor_epoch(ctx, epoch);
            return;
        }
        let action = self.still_pacing.poll_unchanged_action(
            self.pending_idr_reencode,
            self.still_cache.is_some(),
            Instant::now(),
        );
        if ctx.budget_gate.is_paused() {
            return;
        }
        let encode_budget_gen = ctx.budget_gate.generation();
        match action {
            UnchangedEncodeAction::IdleNoop => {}
            UnchangedEncodeAction::BootstrapInitialSnapshotIdr => {
                let snap = synthesize_initial_bgra_snapshot(
                    &ctx.capturer,
                    self.active_display_id,
                    self.active_cfg.width.max(1280),
                    self.active_cfg.height.max(720),
                    Some(&ctx.fallback_pool),
                );
                if let Some(send_pb) = build_bootstrap_snapshot_buffer(
                    &snap,
                    ctx.codec,
                    &self.active_cfg,
                    &mut self.init_scratch,
                ) {
                    let ts = self
                        .still_pacing
                        .next_monotonic_timestamp_us(snap.capture_timestamp_us);
                    let _ = track_captured_dimensions(
                        &mut self.captured_dimensions,
                        &mut self.last_shape,
                        snap.width,
                        snap.height,
                    );
                    ctx.mailbox.request_idr();
                    ctx.mailbox.submit_latest(PendingZeroCopySlot {
                        pixel_buffer: send_pb.clone(),
                        display_id: snap.display_id,
                        capture_timestamp_us: ts,
                        is_keepalive: false,
                        encode_budget_gen,
                        cursor_capture_epoch: self.cursor_capture_epoch,
                    });
                    self.still_cache = Some(StillZeroCopyCache {
                        pixel_buffer: send_pb,
                        display_id: snap.display_id,
                        cursor_capture_epoch: self.cursor_capture_epoch,
                    });
                    self.pending_idr_reencode = false;
                    self.still_pacing
                        .complete_idr_dispatch(true, Instant::now());
                }
                ctx.fallback_pool.recycle(snap.data);
            }
            UnchangedEncodeAction::ImmediateIdrFromCache => {
                if let Some(cached) = self.still_cache.as_ref() {
                    let ts = self.still_pacing.fresh_reencode_timestamp_us();
                    ctx.mailbox
                        .submit_cached(cached, ts, true, false, encode_budget_gen);
                    self.pending_idr_reencode = false;
                    self.still_pacing
                        .complete_idr_dispatch(false, Instant::now());
                }
            }
            UnchangedEncodeAction::RefinementPFrame => {
                if let Some(cached) = self.still_cache.as_ref() {
                    let ts = self.still_pacing.fresh_reencode_timestamp_us();
                    ctx.mailbox
                        .submit_cached(cached, ts, false, false, encode_budget_gen);
                    self.still_pacing
                        .complete_refinement(usize::MAX, Instant::now());
                }
            }
            UnchangedEncodeAction::KeepalivePFrame => {
                if let Some(cached) = self.still_cache.as_ref() {
                    let ts = self.still_pacing.fresh_reencode_timestamp_us();
                    ctx.mailbox
                        .submit_cached(cached, ts, false, true, encode_budget_gen);
                    self.still_pacing.complete_keepalive(Instant::now());
                }
            }
        }
        ctx.counters
            .in_keepalive
            .store(self.still_pacing.is_in_keepalive(), Ordering::Release);
    }
}

/// Capture and still frame keepalive loop: while paused by budget it still handles commands and
/// clears the pending encode slot, forcing an IDR after resume.
/// A pause keeps the real desktop still frame; display switch candidates only change the local
/// intent, and only real zero-copy frames publish the actual display ID.
fn run_mac_capture_loop(mut ctx: MacCaptureLoopCtx) {
    let mut st = MacCaptureLoopState {
        active_cfg: ctx.initial_encoder_cfg.clone(),
        active_display_id: ctx.config.initial_display_id,
        pending_display_switch: None,
        raw_requested_dims: ctx.raw_requested_dims,
        cursor_tracker: CursorStateTracker::new(),
        cursor_capture_epoch: ctx.cursor_mode.revision(),
        awaiting_cursor_epoch_frame: false,
        frame_interval: target_frame_interval(ctx.config.target_fps),
        captured_dimensions: None,
        last_shape: Some(EncoderPipelineShape::from_config(&ctx.initial_encoder_cfg)),
        still_cache: None,
        still_pacing: StillPacingTracker::new(ctx.config.keepalive_interval, Instant::now()),
        pending_idr_reencode: true,
        init_scratch: Vec::new(),
    };
    let mut was_budget_paused = false;

    while !ctx.stop_flag.load(Ordering::Acquire) && !ctx.encode_disconnected.load(Ordering::Acquire)
    {
        if st.rollback_expired_display_switch(&mut ctx) {
            continue;
        }
        if ctx.downstream_needs_idr.swap(false, Ordering::AcqRel) {
            st.pending_idr_reencode = true;
        }
        if ctx.pending_idr.swap(false, Ordering::AcqRel) {
            st.pending_idr_reencode = true;
            ctx.mailbox.request_idr();
        }
        while let Ok(cmd) = ctx.cmd_rx.try_recv() {
            match cmd {
                HostPipelineCommand::RequestIdr => {
                    st.pending_idr_reencode = true;
                    ctx.mailbox.request_idr();
                }
                HostPipelineCommand::Reconfigure(mut cfg) => {
                    let req_dims = (cfg.width, cfg.height);
                    let explicit_size_change = req_dims != st.raw_requested_dims;
                    st.raw_requested_dims = req_dims;
                    let desired = if explicit_size_change {
                        (cfg.width >= 2 && cfg.height >= 2).then_some(req_dims)
                    } else {
                        ctx.capturer.desired_output_size()
                    };
                    let _ = ctx.capturer.reconfigure_stream(
                        desired,
                        cfg.target_fps,
                        cfg.chroma,
                        cfg.color_depth,
                    );
                    if let Some((scaled_w, scaled_h)) = ctx.capturer.desired_output_size() {
                        cfg.width = scaled_w;
                        cfg.height = scaled_h;
                    } else {
                        pin_reconfigure_to_captured_dimensions(&mut cfg, st.captured_dimensions);
                    }
                    st.frame_interval = target_frame_interval(cfg.target_fps);
                    let next_shape = EncoderPipelineShape::from_config(&cfg);
                    let previous_shape = st.last_shape;
                    let dimensions_changed = previous_shape.is_some_and(|prev| {
                        prev.width != next_shape.width || prev.height != next_shape.height
                    });
                    let color_format_changed = previous_shape.is_some_and(|prev| {
                        prev.chroma != next_shape.chroma
                            || prev.color_depth != next_shape.color_depth
                    });
                    st.last_shape = Some(next_shape);
                    st.active_cfg = cfg.clone();
                    ctx.mailbox.push_reconfigure(cfg);
                    if dimensions_changed {
                        st.still_cache = None;
                        st.still_pacing.on_reset();
                        st.pending_idr_reencode = true;
                        ctx.mailbox.request_idr();
                    } else if color_format_changed {
                        st.still_pacing.on_reset();
                        st.pending_idr_reencode = true;
                        ctx.mailbox.request_idr();
                    }
                }
                HostPipelineCommand::SetCursorCaptureMode {
                    command_id,
                    mode,
                    reply,
                } => {
                    let next_frame_seq = ctx.counters.next_frame_seq.load(Ordering::Acquire).max(1);
                    let result = apply_mac_cursor_capture_mode(
                        &mut ctx.capturer,
                        &mut st.cursor_tracker,
                        &ctx.cursor_mailbox,
                        &ctx.cursor_mode,
                        mode,
                        next_frame_seq,
                    );
                    let response = match result {
                        Ok((previous, actual, epoch, recovering)) => {
                            if previous != actual || mode != actual || recovering {
                                st.begin_cursor_epoch(&ctx, epoch);
                            }
                            Ok(actual)
                        }
                        Err(err) => {
                            warn!("macOS 热切换光标采集形态失败：{err}");
                            Err(err)
                        }
                    };
                    let _ = reply.try_send((command_id, response));
                }
                HostPipelineCommand::SwitchDisplay(display_id) => {
                    cancel_pending_display_switch(&mut st.pending_display_switch);
                    if let Err(err) = st.confirm_display_switch(&mut ctx, display_id) {
                        warn!("macOS 零拷贝切屏 #{display_id} 失败：{err}");
                    }
                }
                HostPipelineCommand::SwitchDisplayConfirmed {
                    command_id,
                    display_id,
                    reply,
                    deadline,
                    cancelled,
                } => {
                    let previous_display_id = st.active_display_id;
                    let result = st.prepare_confirmed_display_switch(&mut ctx, display_id);
                    let pending = PendingDisplaySwitch {
                        command_id,
                        reply,
                        previous_display_id,
                        deadline,
                        cancelled,
                    };
                    register_pending_display_switch(
                        &mut st.pending_display_switch,
                        pending,
                        result,
                    );
                }
                HostPipelineCommand::Stop => return,
            }
        }

        if ctx.budget_paused.load(Ordering::Acquire) {
            if !was_budget_paused {
                st.still_pacing.on_reset();
                st.pending_idr_reencode = true;
                ctx.counters.in_keepalive.store(false, Ordering::Release);
                ctx.mailbox.clear_pending_and_reset();
            }
            was_budget_paused = true;
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        if was_budget_paused {
            st.pending_idr_reencode = true;
            ctx.mailbox.request_idr();
        }
        was_budget_paused = false;
        let tick_start = Instant::now();
        let capture_result = ctx
            .capturer
            .capture_zero_copy(ctx.config.capture_timeout_ms);
        if st.rollback_expired_display_switch(&mut ctx) {
            continue;
        }
        if ctx.capturer.take_cursor_recovery_confirmation() {
            // Recovery/replacement confirmations are handled before this frame's marking: even the
            // same mode must clear caches and wait for encoded frames of a brand-new epoch.
            let next_frame_seq = ctx.counters.next_frame_seq.load(Ordering::Acquire).max(1);
            let epoch = ctx
                .cursor_mode
                .commit_forced_transition(ctx.capturer.cursor_capture_mode(), next_frame_seq);
            st.begin_cursor_epoch(&ctx, epoch);
        }
        match capture_result {
            Ok(MacZeroCopyOutcome::Unchanged) => {
                ctx.counters.record_capture_healthy();
                ctx.counters.unchanged_polls.fetch_add(1, Ordering::Relaxed);
                if let Some(cursor) = ctx.capturer.take_pending_cursor() {
                    let (width, height) = st.captured_dimensions.unwrap_or_else(|| {
                        st.last_shape
                            .map_or((1, 1), |shape| (shape.width, shape.height))
                    });
                    dispatch_cursor_observation(
                        &ctx.cursor_mailbox,
                        &mut st.cursor_tracker,
                        &ctx.cursor_tx,
                        cursor,
                        width,
                        height,
                        ctx.cursor_mode.mode(),
                    );
                }
                st.handle_unchanged_tick(&ctx);
            }
            Ok(MacZeroCopyOutcome::AccessLost) => {
                ctx.counters.record_capture_access_lost();
                st.captured_dimensions = None;
                ctx.counters.clear_captured_dimensions();
                st.still_cache = None;
                st.still_pacing.on_reset();
                ctx.counters.in_keepalive.store(false, Ordering::Release);
                st.pending_idr_reencode = true;
                ctx.cursor_mailbox.reset();
                ctx.mailbox.clear_pending_and_reset();
                thread::sleep(Duration::from_millis(20));
            }
            Ok(MacZeroCopyOutcome::Frame(frame)) => {
                if !st.complete_confirmed_display_switch(&mut ctx, frame.display_id) {
                    continue;
                }
                // The capture thread finishes epoch commands before capturing, so the current
                // IOSurface belongs to the latest generation.
                st.awaiting_cursor_epoch_frame = false;
                let frame_epoch = st.cursor_capture_epoch;
                let display_changed = st.active_display_id != frame.display_id;
                st.active_display_id = frame.display_id;
                ctx.active_display_id
                    .store(frame.display_id, Ordering::Release);
                if display_changed {
                    st.reset_display_switch_state(&ctx);
                }
                ctx.counters.record_capture_healthy();
                ctx.counters
                    .set_captured_dimensions(frame.display_id, frame.width, frame.height);
                if track_captured_dimensions(
                    &mut st.captured_dimensions,
                    &mut st.last_shape,
                    frame.width,
                    frame.height,
                ) {
                    st.still_cache = None;
                    st.still_pacing.on_reset();
                    st.pending_idr_reencode = true;
                    ctx.mailbox.request_idr();
                }
                if let Some(cursor) = frame.cursor.clone() {
                    dispatch_cursor_observation(
                        &ctx.cursor_mailbox,
                        &mut st.cursor_tracker,
                        &ctx.cursor_tx,
                        cursor,
                        frame.width,
                        frame.height,
                        ctx.cursor_mode.mode(),
                    );
                }
                let ts = st
                    .still_pacing
                    .next_monotonic_timestamp_us(frame.capture_timestamp_us);
                ctx.counters.in_keepalive.store(false, Ordering::Release);
                if st.pending_idr_reencode {
                    ctx.mailbox.request_idr();
                    st.pending_idr_reencode = false;
                }
                // When the still frame cache is overwritten the old `StillZeroCopyCache` is dropped
                // automatically with `CFRelease`, so the whole pipeline keeps only 1 latest cached
                // frame copy.
                st.still_cache = Some(StillZeroCopyCache {
                    pixel_buffer: frame.pixel_buffer.clone(),
                    display_id: frame.display_id,
                    cursor_capture_epoch: frame_epoch,
                });
                let encode_budget_gen = ctx.budget_gate.generation();
                if !ctx.budget_gate.is_paused() {
                    ctx.mailbox.submit_latest(PendingZeroCopySlot {
                        pixel_buffer: frame.pixel_buffer,
                        display_id: frame.display_id,
                        capture_timestamp_us: ts,
                        is_keepalive: false,
                        encode_budget_gen,
                        cursor_capture_epoch: frame_epoch,
                    });
                }
                st.still_pacing.on_motion_frame(Instant::now());
                sleep_for_frame_pacing(tick_start, st.frame_interval, &ctx.stop_flag, &ctx.cmd_rx);
            }
            Err(err) => {
                error!(error = %err, "macOS 零拷贝采集发生不可恢复错误，终止媒体线程");
                let _ = ctx.fatal_exit.send(Some(
                    "The host screen capture hit an unrecoverable error and cannot keep sharing the screen. Please reconnect; if the problem persists, check the screen recording permission or system display state"
                        .to_owned(),
                ));
                break;
            }
        }
    }
}
