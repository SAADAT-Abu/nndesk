//! Windows VRAM 零拷贝被控端循环状态机：负责静帧缓存重编、GPU 编码派发、连续报错自愈与控制指令处理。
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
    /// 最后真实 GPU 帧确认的共享显示器 ID，也是超时回滚的目标。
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
    /// 当前连续故障周期是否已消费过一次“原地重置会话”机会；再次失败即上报跨候选恢复。
    pub(crate) hardware_reset_used: bool,
    /// 静默输出饥饿起始时刻与已接受输入计数；有真实输出立即清零。
    pub(crate) output_starved_since: Option<Instant>,
    pub(crate) accepted_without_output: u32,
}

impl VramLoopState {
    /// 清空静帧缓存纹理与静态保活节拍状态，防止跨设备、切屏或 epoch 后复用失效纹理。
    pub(crate) fn clear_still_cache(&mut self) {
        self.still_cache = None;
        self.still_pacing.on_reset();
        self.counters.in_keepalive.store(false, Ordering::Release);
    }

    /// 进入新采集 epoch 时清空 GPU 静帧并阻塞所有静止补编，直到真实新帧到达。
    pub(crate) fn begin_cursor_epoch(&mut self, cursor_capture_epoch: u64) {
        self.cursor_capture_epoch = cursor_capture_epoch;
        self.awaiting_cursor_epoch_frame = true;
        self.clear_still_cache();
        self.arm_idr_reencode();
    }

    /// 复位 VRAM 切屏涉及的旧尺寸、纹理、光标与 IDR 状态。
    fn reset_display_switch_state(&mut self) {
        self.captured_dimensions = None;
        self.counters.clear_captured_dimensions();
        self.clear_still_cache();
        self.cursor_tracker.reset();
        self.cursor_mailbox.reset();
        self.arm_idr_reencode();
    }

    /// 确认 VRAM 切屏并复位旧光标与纹理状态，返回采集器实际选中的显示器 ID。
    pub(crate) fn confirm_display_switch(&mut self, display_id: u16) -> Result<u16, AppError> {
        self.capturer.select_display(display_id)?;
        let actual = self.capturer.selected_display_info().id;
        self.reset_display_switch_state();
        Ok(actual)
    }

    /// 受确认切屏只选择并复位，实际 ID 留待首个真实 GPU 帧确认。
    fn prepare_confirmed_display_switch(&mut self, display_id: u16) -> Result<u16, AppError> {
        self.capturer.select_display(display_id)?;
        self.reset_display_switch_state();
        Ok(display_id)
    }

    /// 超时或回复失败时恢复上次真实确认的显示器及共享路由 ID。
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
                    "确认切屏超时，已恢复显示器 #{previous_display_id}"
                ))),
            ));
        }
    }

    /// 每轮迭代检查取消与期限，过期时恢复旧显示器并跳过本轮采集。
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

    /// 真实 GPU 帧提交前再次检查终态；回复失败时回滚并禁止该帧编码。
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

    /// 返回静帧期光标归一化所需尺寸，没有真实帧时保守使用 1×1 触发坐标夹紧。
    pub(crate) fn cursor_frame_dimensions(&self) -> (u32, u32) {
        self.captured_dimensions.unwrap_or_else(|| {
            self.last_pipeline_shape
                .map_or((1, 1), |shape| (shape.width, shape.height))
        })
    }

    /// 先发布无损最新状态，再兼容旧版有界通道；调用方必须传入该观察所属真实帧尺寸。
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

    /// 标记编码器下一帧强制输出 IDR 并武装静帧缓存重编回补标志。
    pub(crate) fn arm_idr_reencode(&mut self) {
        self.encoder.request_keyframe();
        self.pending_idr_reencode = true;
        self.idr_reencode_non_keyframe_attempts = 0;
    }

    /// 检测编码器底层 `ID3D11Device` 是否更换，若变更则同步重绑 DXGI 采集共享设备。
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

    /// GPU 产物准备在短锁外完成，提交时由 commit_if_generation 原子核对代次、预留序号并 try_send。
    /// 跨暂停恢复边界的产物不递增帧序号、不进入输出队列，并重新武装 IDR。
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

    /// 处理桌面无变化（`WAIT_TIMEOUT`）轮询：驱动首帧初始快照、IDR 回补、动转静细化与保活脉冲。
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

    /// 复用最近一帧已采集的显存纹理重新编码（用于静帧 IDR 回补、QP 细化或保活帧）。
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

    /// 排空控制面下发的全部热更新指令（强制 IDR、码率/帧率重配、切屏或停机）。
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
                            // 只有成功落地才提交 shape 与帧间隔，避免控制面误认未应用配置。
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

/// 返回可选 `ID3D11Device` COM 指针地址数值，用于轻量判定设备实例是否发生重建。
fn device_raw_addr(device: Option<&ID3D11Device>) -> usize {
    device.map_or(0, |dev| dev.as_raw() as usize)
}
