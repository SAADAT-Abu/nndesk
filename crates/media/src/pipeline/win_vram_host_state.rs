//! Windows VRAM zero-copy host loop state machine: handles still cache re-encoding, GPU encode
//! dispatch, self-healing on consecutive errors and control instruction handling.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender};
use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, EncodedFrame, ScreenCapturer},
};
use tokio::sync::watch;
use tracing::{debug, warn};
use windows::{
    Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D},
    core::Interface,
};

use crate::{
    capture::win_dxgi::DxgiScreenCapturer,
    codec::win_mf_enc_vram::VramEncoderBackend,
    input::CursorStateTracker,
    pipeline::{
        PendingDisplaySwitch, cancel_pending_display_switch,
        cursor_mailbox::{
            CursorMailbox, CursorModeControl, apply_cursor_capture_mode,
            dispatch_cursor_observation,
        },
        host_recovery::{EncoderFailureKind, HostEncoderFailure},
        host_runner::{
            EncoderPipelineShape, HostBudgetGate, HostPipelineCommand,
            pin_reconfigure_to_captured_dimensions, target_frame_interval,
            track_captured_dimensions,
        },
        is_pending_display_switch_expired, register_pending_display_switch,
        still_keepalive::{
            PacketDispatchInput, PacketDispatchOutcome, SharedHostCounters, StillPacingTracker,
            UnchangedEncodeAction, dispatch_encoded_packet,
        },
    },
};

const VRAM_ENCODE_REBUILD_ERROR_THRESHOLD: u32 = 3;

pub(crate) struct StillFrameCache {
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) display_id: u16,
    pub(crate) cursor_capture_epoch: u64,
}

pub(crate) struct VramLoopState {
    pub(crate) capturer: DxgiScreenCapturer,
    pub(crate) encoder: VramEncoderBackend,
    pub(crate) encoded_tx: Sender<EncodedFrame>,
    pub(crate) counters: Arc<SharedHostCounters>,
    /// Shared display ID confirmed by the last real GPU frame, which is also the rollback target on
    /// timeout.
    pub(crate) active_display_id: Arc<AtomicU16>,
    pub(crate) budget_gate: HostBudgetGate,
    pub(crate) frame_seq: u64,
    pub(crate) encoded_scratch: Vec<u8>,
    pub(crate) cursor_tracker: CursorStateTracker,
    pub(crate) cursor_mailbox: Arc<CursorMailbox>,
    pub(crate) cursor_mode: Arc<CursorModeControl>,
    pub(crate) pending_display_switch: Option<PendingDisplaySwitch>,
    pub(crate) cursor_capture_epoch: u64,
    pub(crate) awaiting_cursor_epoch_frame: bool,
    pub(crate) frame_interval: Duration,
    pub(crate) captured_dimensions: Option<(u32, u32)>,
    pub(crate) last_pipeline_shape: Option<EncoderPipelineShape>,
    pub(crate) still_cache: Option<StillFrameCache>,
    pub(crate) still_pacing: StillPacingTracker,
    pub(crate) pending_idr_reencode: bool,
    pub(crate) idr_reencode_non_keyframe_attempts: u8,
    pub(crate) consecutive_encode_errors: u32,
    pub(crate) encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
    /// Whether the current consecutive fault cycle has already used its one "reset session in
    /// place" chance; another failure reports cross-candidate recovery.
    pub(crate) hardware_reset_used: bool,
    /// Start time of silent output starvation and the accepted input count; cleared immediately on
    /// real output.
    pub(crate) output_starved_since: Option<Instant>,
    pub(crate) accepted_without_output: u32,
}

impl VramLoopState {
    /// Clears the still cache texture and static keepalive cadence state, preventing reuse of
    /// invalid textures across devices, display switches or epochs.
    pub(crate) fn clear_still_cache(&mut self) {
        self.still_cache = None;
        self.still_pacing.on_reset();
        self.counters.in_keepalive.store(false, Ordering::Release);
    }

    /// On entering a new capture epoch the GPU still frame is cleared and every still re-encode
    /// blocked until a real new frame arrives.
    pub(crate) fn begin_cursor_epoch(&mut self, cursor_capture_epoch: u64) {
        self.cursor_capture_epoch = cursor_capture_epoch;
        self.awaiting_cursor_epoch_frame = true;
        self.clear_still_cache();
        self.arm_idr_reencode();
    }

    /// Resets the old size, texture, cursor and IDR state involved in a VRAM display switch.
    fn reset_display_switch_state(&mut self) {
        self.captured_dimensions = None;
        self.counters.clear_captured_dimensions();
        self.clear_still_cache();
        self.cursor_tracker.reset();
        self.cursor_mailbox.reset();
        self.arm_idr_reencode();
    }

    /// Confirms the VRAM display switch and resets the old cursor and texture state, returning the
    /// display ID the capturer actually selected.
    pub(crate) fn confirm_display_switch(&mut self, display_id: u16) -> Result<u16, AppError> {
        self.capturer.select_display(display_id)?;
        let actual = self.capturer.selected_display_info().id;
        self.reset_display_switch_state();
        Ok(actual)
    }

    /// A confirmed display switch only selects and resets, leaving the actual ID to be confirmed by
    /// the first real GPU frame.
    fn prepare_confirmed_display_switch(&mut self, display_id: u16) -> Result<u16, AppError> {
        self.capturer.select_display(display_id)?;
        self.reset_display_switch_state();
        Ok(display_id)
    }

    /// On timeout or reply failure the last really confirmed display and the shared routing ID are
    /// restored.
    fn rollback_display_switch(&mut self, pending: PendingDisplaySwitch, notify_caller: bool) {
        let previous_display_id = pending.previous_display_id;
        if let Err(err) = self.capturer.select_display(previous_display_id) {
            warn!(
                display_id = previous_display_id,
                error = %err,
                "VRAM 确认切屏回滚时恢复旧采集显示器失败"
            );
        }
        self.active_display_id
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

    /// Each iteration checks cancellation and the deadline, restoring the old display and skipping
    /// this round's capture when expired.
    pub(crate) fn rollback_expired_display_switch(&mut self) -> bool {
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

    /// Checks the terminal state again before committing a real GPU frame; on reply failure it
    /// rolls back and forbids encoding that frame.
    pub(crate) fn complete_confirmed_display_switch(&mut self, actual_display_id: u16) -> bool {
        let Some(pending) = self.pending_display_switch.take() else {
            return true;
        };
        if is_pending_display_switch_expired(&pending) {
            self.rollback_display_switch(pending, true);
            return false;
        }
        self.active_display_id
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

    /// Returns the size needed for cursor normalization during the still period, conservatively
    /// using 1x1 to trigger coordinate clamping when there is no real frame.
    pub(crate) fn cursor_frame_dimensions(&self) -> (u32, u32) {
        self.captured_dimensions.unwrap_or_else(|| {
            self.last_pipeline_shape
                .map_or((1, 1), |shape| (shape.width, shape.height))
        })
    }

    /// Publishes the lossless latest state first, then the compatible old bounded channel; the
    /// caller must pass the size of the real frame this observation belongs to.
    pub(crate) fn emit_cursor(
        &mut self,
        cursor: Option<CursorInfo>,
        cursor_tx: &Sender<CursorInfo>,
        frame_width: u32,
        frame_height: u32,
    ) {
        if let Some(info) = cursor {
            dispatch_cursor_observation(
                &self.cursor_mailbox,
                &mut self.cursor_tracker,
                cursor_tx,
                info,
                frame_width,
                frame_height,
                self.cursor_mode.mode(),
            );
        }
    }

    /// Marks the encoder to force an IDR on the next frame and arms the still cache re-encode
    /// backfill flag.
    pub(crate) fn arm_idr_reencode(&mut self) {
        self.encoder.request_keyframe();
        self.pending_idr_reencode = true;
        self.idr_reencode_non_keyframe_attempts = 0;
    }

    /// Detects whether the encoder's underlying `ID3D11Device` changed, rebinding the DXGI capture
    /// shared device in sync if so.
    pub(crate) fn sync_device_change(&mut self, prev_dev_raw: usize) -> bool {
        let changed = device_raw_addr(self.encoder.d3d11_device()) != prev_dev_raw;
        if changed
            && let Err(err) = self
                .capturer
                .rebind_shared_device(self.encoder.d3d11_device().cloned())
        {
            warn!("编码器设备变更后重绑 DXGI 共享设备失败：{err}");
        }
        changed
    }

    /// GPU product preparation finishes outside the short lock, and at commit commit_if_generation
    /// atomically checks the generation, reserves the sequence and runs try_send.
    /// Products crossing a pause/resume boundary do not increment the frame sequence or enter the
    /// output queue, and re-arm the IDR.
    pub(crate) fn encode_and_dispatch(
        &mut self,
        texture: &ID3D11Texture2D,
        display_id: u16,
        capture_timestamp_us: u64,
        is_keepalive: bool,
        cursor_capture_epoch: u64,
    ) -> (bool, bool) {
        if cursor_capture_epoch != self.cursor_capture_epoch || self.budget_gate.is_paused() {
            return (false, false);
        }
        let encode_budget_gen = self.budget_gate.generation();
        let prev_dev_raw = device_raw_addr(self.encoder.d3d11_device());
        let encode_res = self.encoder.encode_d3d11_texture(
            texture,
            capture_timestamp_us,
            &mut self.encoded_scratch,
        );
        if encode_res.is_ok()
            && (self.budget_gate.is_paused() || self.budget_gate.generation() != encode_budget_gen)
        {
            self.encoded_scratch.clear();
            self.arm_idr_reencode();
            return (false, false);
        }
        let device_changed = self.sync_device_change(prev_dev_raw);

        match encode_res {
            Ok(meta) if !self.encoded_scratch.is_empty() => {
                self.consecutive_encode_errors = 0;
                self.hardware_reset_used = false;
                let mut frame_seq = self.frame_seq;
                let mut pending_idr_reencode = self.pending_idr_reencode;
                let mut non_kf_attempts = self.idr_reencode_non_keyframe_attempts;
                let encoded_tx = self.encoded_tx.clone();
                let counters = Arc::clone(&self.counters);
                let input = PacketDispatchInput {
                    codec: self.encoder.kind(),
                    display_id,
                    capture_timestamp_us,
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
                    return (false, device_changed);
                };
                self.output_starved_since = None;
                self.accepted_without_output = 0;
                match outcome {
                    PacketDispatchOutcome::Sent => (false, device_changed),
                    PacketDispatchOutcome::StaleEpochNeedsIdr
                    | PacketDispatchOutcome::ChannelFullNeedsIdr => {
                        self.encoder.request_keyframe();
                        (false, device_changed)
                    }
                    PacketDispatchOutcome::Disconnected => {
                        debug!("VRAM 编码输出通道已关闭，结束媒体线程");
                        (true, device_changed)
                    }
                }
            }
            Ok(_) => {
                self.accepted_without_output = self.accepted_without_output.saturating_add(1);
                let started = *self.output_starved_since.get_or_insert_with(Instant::now);
                if self.accepted_without_output >= 3
                    && started.elapsed() >= Duration::from_millis(1500)
                {
                    let failure = HostEncoderFailure {
                        codec: self.encoder.kind(),
                        consecutive_failures: self.accepted_without_output,
                        kind: EncoderFailureKind::EncodeFailed,
                    };
                    warn!("VRAM 编码器持续接受输入但无可用输出，上报饥饿恢复事件");
                    let _ = self.encoder_recovery.send_replace(Some(failure));
                    self.accepted_without_output = 0;
                    self.output_starved_since = Some(Instant::now());
                }
                (false, device_changed)
            }
            Err(err) => {
                self.consecutive_encode_errors = self.consecutive_encode_errors.saturating_add(1);
                warn!(
                    errors = self.consecutive_encode_errors,
                    "VRAM 单帧编码失败：{err}"
                );
                let mut rebuilt_dev_changed = device_changed;
                if self.consecutive_encode_errors >= VRAM_ENCODE_REBUILD_ERROR_THRESHOLD {
                    let before_dev = device_raw_addr(self.encoder.d3d11_device());
                    let failure_count = self.consecutive_encode_errors;
                    self.consecutive_encode_errors = 0;
                    let mut report_recovery = self.hardware_reset_used;
                    if !self.hardware_reset_used {
                        self.hardware_reset_used = true;
                        match self.encoder.reset_session() {
                            Ok(()) => {
                                rebuilt_dev_changed |= self.sync_device_change(before_dev);
                                self.clear_still_cache();
                                warn!("连续 VRAM 编码失败达阈值，已重建硬件编码会话");
                            }
                            Err(reset_err) => {
                                warn!("重建 VRAM 硬件编码会话失败：{reset_err}");
                                report_recovery = true;
                            }
                        }
                    }
                    if report_recovery {
                        let failure = HostEncoderFailure {
                            codec: self.encoder.kind(),
                            consecutive_failures: failure_count.max(1),
                            kind: EncoderFailureKind::EncodeFailed,
                        };
                        warn!(
                            codec = ?failure.codec,
                            "VRAM 编码器持续失败且原地重置未恢复，上报可恢复事件切换候选"
                        );
                        let _ = self.encoder_recovery.send_replace(Some(failure));
                    }
                }
                self.arm_idr_reencode();
                (false, rebuilt_dev_changed)
            }
        }
    }

    /// Handles desktop no-change (`WAIT_TIMEOUT`) polls: drives the first-frame initial snapshot,
    /// IDR backfill, motion-to-still refinement and keepalive pulses.
    pub(crate) fn handle_unchanged_tick(
        &mut self,
        cursor_tx: &Sender<CursorInfo>,
        backpressured: bool,
    ) -> bool {
        if self.awaiting_cursor_epoch_frame {
            return false;
        }
        if self
            .still_cache
            .as_ref()
            .is_some_and(|cached| cached.cursor_capture_epoch != self.cursor_capture_epoch)
        {
            let epoch = self.cursor_capture_epoch;
            self.begin_cursor_epoch(epoch);
            return false;
        }
        let action = self.still_pacing.poll_unchanged_action(
            self.pending_idr_reencode,
            self.still_cache.is_some(),
            Instant::now(),
        );
        let disconnected = match action {
            UnchangedEncodeAction::IdleNoop => false,
            UnchangedEncodeAction::RefinementPFrame | UnchangedEncodeAction::KeepalivePFrame
                if backpressured =>
            {
                false
            }
            UnchangedEncodeAction::BootstrapInitialSnapshotIdr => {
                match self.capturer.capture_initial_gpu_snapshot() {
                    Ok(snap) => {
                        let ts = self
                            .still_pacing
                            .next_monotonic_timestamp_us(snap.capture_timestamp_us);
                        let _ = track_captured_dimensions(
                            &mut self.captured_dimensions,
                            &mut self.last_pipeline_shape,
                            snap.width,
                            snap.height,
                        );
                        self.emit_cursor(snap.cursor, cursor_tx, snap.width, snap.height);
                        self.encoder.request_keyframe();
                        let (disc, dev_changed) = self.encode_and_dispatch(
                            &snap.texture,
                            snap.display_id,
                            ts,
                            false,
                            self.cursor_capture_epoch,
                        );
                        if dev_changed {
                            self.clear_still_cache();
                        } else {
                            self.still_cache = Some(StillFrameCache {
                                texture: snap.texture,
                                display_id: snap.display_id,
                                cursor_capture_epoch: self.cursor_capture_epoch,
                            });
                            self.still_pacing
                                .complete_idr_dispatch(true, Instant::now());
                        }
                        disc
                    }
                    Err(err) => {
                        warn!("合成 DXGI 初始桌面 GPU 快照失败：{err}");
                        false
                    }
                }
            }
            UnchangedEncodeAction::ImmediateIdrFromCache => self.reencode_cached_vram(true, false),
            UnchangedEncodeAction::RefinementPFrame => self.reencode_cached_vram(false, false),
            UnchangedEncodeAction::KeepalivePFrame => self.reencode_cached_vram(false, true),
        };
        self.counters
            .in_keepalive
            .store(self.still_pacing.is_in_keepalive(), Ordering::Release);
        disconnected
    }

    /// Re-encodes the most recently captured VRAM texture (for still IDR backfill, QP refinement or
    /// keepalive frames).
    fn reencode_cached_vram(&mut self, force_idr: bool, is_keepalive: bool) -> bool {
        let Some(cached) = self.still_cache.as_ref() else {
            return false;
        };
        let (texture, display_id, cached_epoch) = (
            cached.texture.clone(),
            cached.display_id,
            cached.cursor_capture_epoch,
        );
        if cached_epoch != self.cursor_capture_epoch {
            let epoch = self.cursor_capture_epoch;
            self.begin_cursor_epoch(epoch);
            return false;
        }
        let ts = self.still_pacing.fresh_reencode_timestamp_us();
        if force_idr {
            self.encoder.request_keyframe();
        }
        let (disc, dev_changed) =
            self.encode_and_dispatch(&texture, display_id, ts, is_keepalive, cached_epoch);
        let bytes = self.encoded_scratch.len();
        if dev_changed {
            self.clear_still_cache();
        } else {
            let now = Instant::now();
            if force_idr {
                self.still_pacing.complete_idr_dispatch(false, now);
            } else if is_keepalive {
                self.still_pacing.complete_keepalive(now);
            } else {
                self.still_pacing.complete_refinement(bytes, now);
            }
        }
        disc
    }

    /// Drains every hot update instruction the control plane sent (forced IDR, bitrate/frame rate
    /// reconfiguration, display switch or shutdown).
    pub(crate) fn drain_commands(&mut self, cmd_rx: &Receiver<HostPipelineCommand>) -> bool {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HostPipelineCommand::RequestIdr => self.arm_idr_reencode(),
                HostPipelineCommand::Reconfigure(mut cfg) => {
                    pin_reconfigure_to_captured_dimensions(&mut cfg, self.captured_dimensions);
                    self.frame_interval = target_frame_interval(cfg.target_fps);
                    let next_shape = EncoderPipelineShape::from_config(&cfg);
                    let shape_changed = self
                        .last_pipeline_shape
                        .is_some_and(|prev| prev != next_shape);
                    let prev_dev_raw = device_raw_addr(self.encoder.d3d11_device());
                    match self.encoder.reconfigure(&cfg) {
                        Ok(()) => {
                            // The shape and frame interval are committed only on success, so the
                            // control plane does not mistake an unapplied config.
                            self.last_pipeline_shape = Some(next_shape);
                            self.frame_interval = target_frame_interval(cfg.target_fps);
                            let device_changed = self.sync_device_change(prev_dev_raw);
                            if device_changed {
                                self.clear_still_cache();
                            }
                            if shape_changed || device_changed {
                                self.arm_idr_reencode();
                            }
                        }
                        Err(err) => {
                            warn!("VRAM 编码器热重配失败：{err}");
                            let failure = HostEncoderFailure {
                                codec: self.encoder.kind(),
                                consecutive_failures: 1,
                                kind: EncoderFailureKind::ReconfigureFailed,
                            };
                            let _ = self.encoder_recovery.send_replace(Some(failure));
                        }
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
                            capturer,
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
                            warn!("VRAM 热切换光标采集形态失败：{err}");
                            Err(err)
                        }
                    };
                    let _ = reply.try_send((command_id, response));
                }
                HostPipelineCommand::SwitchDisplay(display_id) => {
                    cancel_pending_display_switch(&mut self.pending_display_switch);
                    if let Err(err) = self.confirm_display_switch(display_id) {
                        warn!("VRAM 采集切换显示器 #{display_id} 失败：{err}");
                    }
                }
                HostPipelineCommand::SwitchDisplayConfirmed {
                    command_id,
                    display_id,
                    reply,
                    deadline,
                    cancelled,
                } => {
                    let previous_display_id = self.active_display_id.load(Ordering::Acquire);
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

/// Returns the address value of the optional `ID3D11Device` COM pointer, for cheaply deciding
/// whether the device instance was rebuilt.
fn device_raw_addr(device: Option<&ID3D11Device>) -> usize {
    device.map_or(0, |dev| dev.as_raw() as usize)
}
