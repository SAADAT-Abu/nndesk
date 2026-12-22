//! macOS zero-copy single-slot latest-frame delivery mailbox (overwriting immediately `CFRelease`s
//! the old `IOSurface`) and the dedicated JIT 2ms async hardware encode thread loop.
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crossbeam_channel::Sender;
use nndesk_application::ports::media::{CapturedFrame, EncodedFrame, EncoderConfig};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use tracing::{debug, warn};

use crate::{
    codec::{
        mac_vt_enc::MacVtZeroCopyEncoder,
        mac_vt_ffi::{SendCvPixelBuffer, create_pixel_buffer_from_frame},
        mac_vt_policy::{MacZeroCopySubmitAction, decide_mac_zero_copy_submit},
    },
    pipeline::{
        cursor_mailbox::CursorModeControl,
        host_recovery::{EncoderFailureKind, HostEncoderFailure},
        host_runner::HostBudgetGate,
        still_keepalive::{
            PacketDispatchInput, PacketDispatchOutcome, SharedHostCounters, dispatch_encoded_packet,
        },
    },
};

/// Threshold of consecutive hardware encode errors that triggers destroying and rebuilding the
/// encode session in place.
const MAC_ZERO_COPY_REBUILD_ERROR_THRESHOLD: u32 = 3;

/// Optional cross-layer send backlog backpressure sampling closure (when it returns `true` taking
/// frames for encoding is deferred, letting the single slot keep refreshing to the latest picture).
pub type MacEncodeBackpressureProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// Single-slot pending zero-copy frame carrier (holding an exclusive `+1` `CFRetain`, calling
/// `CFRelease` immediately when replaced by a new frame and dropped).
pub(super) struct PendingZeroCopySlot {
    pub pixel_buffer: SendCvPixelBuffer,
    pub display_id: u16,
    pub capture_timestamp_us: u64,
    pub is_keepalive: bool,
    pub encode_budget_gen: u64,
    pub cursor_capture_epoch: u64,
}

/// Bounded single-slot mailbox state between the capture thread and the dedicated JIT encode
/// thread.
struct ZeroCopyMailboxInner {
    pending: Option<PendingZeroCopySlot>,
    force_idr: bool,
    pending_reconfig: Option<EncoderConfig>,
    reset_session: bool,
    closed: bool,
}

/// Single-slot latest-frame mailbox and cancellable condition variable waker shared across threads.
pub(super) struct ZeroCopyEncodeMailbox {
    mutex: Mutex<ZeroCopyMailboxInner>,
    pub(super) cv: Condvar,
}

impl ZeroCopyEncodeMailbox {
    /// Creates an empty single-slot encode mailbox.
    pub(super) fn new() -> Self {
        Self {
            mutex: Mutex::new(ZeroCopyMailboxInner {
                pending: None,
                force_idr: false,
                pending_reconfig: None,
                reset_session: false,
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// Atomically overwrites the latest pending `CVPixelBuffer`: if the slot holds an old frame not
    /// yet encoded, it is moved outside the lock and dropped immediately with `CFRelease`.
    pub(super) fn submit_latest(&self, next: PendingZeroCopySlot) {
        let superseded = {
            let mut guard = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
            if guard.closed {
                return;
            }
            guard.pending.replace(next)
        };
        // Key memory invariant: the overwritten old frame is released immediately outside the
        // mutex, returning the SCK IOSurface buffer pool slot instantly.
        drop(superseded);
        self.cv.notify_one();
    }

    /// Delivers a still cache re-encode task (with an optional forced IDR or static keepalive
    /// marker) into the single-slot latest-frame mailbox.
    pub(super) fn submit_cached(
        &self,
        cached: &StillZeroCopyCache,
        capture_timestamp_us: u64,
        force_idr: bool,
        is_keepalive: bool,
        encode_budget_gen: u64,
    ) {
        if force_idr {
            self.request_idr();
        }
        self.submit_latest(PendingZeroCopySlot {
            pixel_buffer: cached.pixel_buffer.clone(),
            display_id: cached.display_id,
            capture_timestamp_us,
            is_keepalive,
            encode_budget_gen,
            cursor_capture_epoch: cached.cursor_capture_epoch,
        });
    }

    /// Requests the dedicated encode thread to force output of an IDR keyframe with full parameter
    /// sets on the next frame, immediately waking a thread that may be in the JIT wait.
    pub(super) fn request_idr(&self) {
        let mut guard = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
        guard.force_idr = true;
        drop(guard);
        self.cv.notify_one();
    }

    /// Sends an encoder config hot update (bitrate/frame rate/size) and interrupts any wait window
    /// immediately.
    pub(super) fn push_reconfigure(&self, cfg: EncoderConfig) {
        let mut guard = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_reconfig = Some(cfg);
        drop(guard);
        self.cv.notify_one();
    }

    /// On a display switch or `AccessLost` it clears leftover frames of the old display not yet
    /// encoded (with immediate `CFRelease`) and tells the encoder to reset.
    pub(super) fn clear_pending_and_reset(&self) {
        let stale = {
            let mut guard = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
            guard.reset_session = true;
            guard.force_idr = true;
            guard.pending.take()
        };
        drop(stale);
        self.cv.notify_one();
    }

    /// Closes the mailbox, immediately releases any `CVPixelBuffer` possibly left in the slot and
    /// wakes the encode thread to exit.
    pub(super) fn close_and_drain(&self) {
        let remaining = {
            let mut guard = self.mutex.lock().unwrap_or_else(|p| p.into_inner());
            guard.closed = true;
            guard.pending.take()
        };
        drop(remaining);
        self.cv.notify_all();
    }
}

/// Single-frame still re-encode cache (the old `SendCvPixelBuffer` is dropped automatically with
/// `CFRelease` on overwrite).
pub(super) struct StillZeroCopyCache {
    pub pixel_buffer: SendCvPixelBuffer,
    pub display_id: u16,
    pub cursor_capture_epoch: u64,
}

/// Converts the first-frame fallback snapshot into a matching `SendCvPixelBuffer` by the currently
/// active codec and chroma/bit depth (`420v` / `444v` / `P010`).
pub(super) fn build_bootstrap_snapshot_buffer(
    snap: &CapturedFrame,
    codec: VideoCodecKind,
    cfg: &EncoderConfig,
    scratch: &mut Vec<u8>,
) -> Option<SendCvPixelBuffer> {
    let is_hdr10 = codec == VideoCodecKind::Hevc && cfg.color_depth == ColorDepth::Bit10;
    let expect_444 =
        codec == VideoCodecKind::Hevc && !is_hdr10 && cfg.chroma == ChromaSubsampling::Yuv444;
    let cf_pb = create_pixel_buffer_from_frame(snap, is_hdr10, expect_444, scratch).ok()?;
    Some(SendCvPixelBuffer::from_cf_ref(cf_pb))
}

/// Startup context of the dedicated JIT hardware encode thread (avoiding a many-parameter function
/// signature and keeping state ownership clear).
pub(super) struct MacJitEncodeThreadCtx {
    pub encoder: MacVtZeroCopyEncoder,
    pub mailbox: Arc<ZeroCopyEncodeMailbox>,
    pub encoded_tx: Sender<EncodedFrame>,
    pub stop_flag: Arc<AtomicBool>,
    pub counters: Arc<SharedHostCounters>,
    pub downstream_needs_idr: Arc<AtomicBool>,
    pub encode_disconnected: Arc<AtomicBool>,
    pub backpressure: Option<MacEncodeBackpressureProbe>,
    pub initial_frame_seq: u64,
    pub budget_gate: HostBudgetGate,
    pub cursor_mode: Arc<CursorModeControl>,
    pub encoder_recovery: tokio::sync::watch::Sender<Option<HostEncoderFailure>>,
}

/// Takes the budget generation and cursor epoch by submit timestamp, so async callbacks cannot
/// mislabel old samples with the new state at callback time.
fn take_submitted_metadata(
    submitted: &mut VecDeque<(u64, u64, u64)>,
    capture_timestamp_us: u64,
) -> Option<(u64, u64)> {
    let index = submitted
        .iter()
        .position(|(timestamp, _, _)| *timestamp == capture_timestamp_us)?;
    submitted
        .remove(index)
        .map(|(_, generation, epoch)| (generation, epoch))
}

/// Main loop of the dedicated JIT 2ms hardware encode thread: never blocks the SCK callback, and
/// the delay window can be cancelled by a new frame, a completion or a stop signal.
/// Async output finds its generation back by submit timestamp, then commit_if_generation delivers
/// it atomically; expired packets do not advance the sequence and request an IDR again.
pub(super) fn run_mac_jit_encode_thread(mut ctx: MacJitEncodeThreadCtx) {
    let mut frame_seq = ctx.initial_frame_seq;
    let mut pending_idr_reencode = false;
    let mut non_kf_attempts: u8 = 0;
    let mut submitted_generations = VecDeque::new();
    let mut consecutive_errors: u32 = 0;
    let mut local_reset_used = false;
    fn report_persistent(ctx: &MacJitEncodeThreadCtx, errors: u32) {
        let failure = HostEncoderFailure {
            codec: ctx.encoder.kind(),
            consecutive_failures: errors.max(1),
            kind: EncoderFailureKind::EncodeFailed,
        };
        warn!(?failure, "macOS 零拷贝编码器持续失败，上报组合根切换候选");
        let _ = ctx.encoder_recovery.send_replace(Some(failure));
    }

    loop {
        for item in ctx.encoder.drain_completed_outputs() {
            match item {
                Ok(pkt) if !pkt.payload.is_empty() => {
                    let Some((encode_budget_gen, cursor_capture_epoch)) = take_submitted_metadata(
                        &mut submitted_generations,
                        pkt.capture_timestamp_us,
                    ) else {
                        warn!(
                            timestamp_us = pkt.capture_timestamp_us,
                            "macOS 输出缺少编码代次关联，丢弃并重新请求 IDR"
                        );
                        ctx.encoder.request_keyframe();
                        ctx.downstream_needs_idr.store(true, Ordering::Release);
                        continue;
                    };
                    if cursor_capture_epoch != ctx.cursor_mode.revision() {
                        warn!(
                            timestamp_us = pkt.capture_timestamp_us,
                            cursor_capture_epoch,
                            active_epoch = ctx.cursor_mode.revision(),
                            "macOS 编码回调属于旧 cursor epoch，丢弃并重新请求 IDR"
                        );
                        ctx.encoder.request_keyframe();
                        ctx.downstream_needs_idr.store(true, Ordering::Release);
                        continue;
                    }
                    if ctx.budget_gate.is_paused()
                        || ctx.budget_gate.generation() != encode_budget_gen
                    {
                        ctx.encoder.request_keyframe();
                        ctx.downstream_needs_idr.store(true, Ordering::Release);
                        continue;
                    }
                    consecutive_errors = 0;
                    local_reset_used = false;
                    let encoded_tx = ctx.encoded_tx.clone();
                    let counters = Arc::clone(&ctx.counters);
                    let input = PacketDispatchInput {
                        codec: ctx.encoder.kind(),
                        display_id: pkt.display_id,
                        capture_timestamp_us: pkt.capture_timestamp_us,
                        meta: pkt.meta,
                        is_keepalive: pkt.is_keepalive,
                        payload: pkt.payload,
                        cursor_capture_epoch,
                        cursor_mode: Some(ctx.cursor_mode.as_ref()),
                        encoded_tx: &encoded_tx,
                        counters: &counters,
                    };
                    let budget_gate = ctx.budget_gate.clone();
                    let outcome = budget_gate.commit_if_generation(encode_budget_gen, || {
                        dispatch_encoded_packet(
                            &mut frame_seq,
                            &mut pending_idr_reencode,
                            &mut non_kf_attempts,
                            input,
                        )
                    });
                    let Some(outcome) = outcome else {
                        ctx.encoder.request_keyframe();
                        ctx.downstream_needs_idr.store(true, Ordering::Release);
                        continue;
                    };
                    match outcome {
                        PacketDispatchOutcome::Sent => {}
                        PacketDispatchOutcome::StaleEpochNeedsIdr
                        | PacketDispatchOutcome::ChannelFullNeedsIdr => {
                            ctx.encoder.request_keyframe();
                            ctx.downstream_needs_idr.store(true, Ordering::Release);
                        }
                        PacketDispatchOutcome::Disconnected => {
                            debug!("macOS 零拷贝编码输出通道已关闭，结束编码线程");
                            ctx.encode_disconnected.store(true, Ordering::Release);
                            return;
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    warn!(consecutive_errors, "macOS 零拷贝异步编码回调失败：{err}");
                    if consecutive_errors >= MAC_ZERO_COPY_REBUILD_ERROR_THRESHOLD {
                        if local_reset_used {
                            report_persistent(&ctx, consecutive_errors);
                            local_reset_used = false;
                        } else {
                            local_reset_used = true;
                            let _ = ctx.encoder.rebuild_session();
                        }
                        consecutive_errors = 0;
                    }
                    ctx.encoder.request_keyframe();
                    ctx.downstream_needs_idr.store(true, Ordering::Release);
                }
            }
        }

        if ctx.stop_flag.load(Ordering::Acquire) {
            return;
        }

        let is_backpressured = ctx.backpressure.as_ref().is_some_and(|probe| probe());
        let mut guard = ctx.mailbox.mutex.lock().unwrap_or_else(|p| p.into_inner());
        if guard.closed || ctx.stop_flag.load(Ordering::Acquire) {
            return;
        }

        let reset = std::mem::replace(&mut guard.reset_session, false);
        let force_idr = std::mem::replace(&mut guard.force_idr, false);
        let reconfig = guard.pending_reconfig.take();

        let urgent_idr = force_idr || reset || ctx.encoder.has_pending_keyframe_request();
        let mut job: Option<PendingZeroCopySlot> = None;
        let mut wait_us: Option<u64> = None;
        if guard.pending.is_some() {
            match decide_mac_zero_copy_submit(
                is_backpressured,
                urgent_idr,
                ctx.encoder.poll_jit_submission(),
            ) {
                MacZeroCopySubmitAction::SubmitNow => job = guard.pending.take(),
                MacZeroCopySubmitAction::WaitUs(us) => wait_us = Some(us),
            }
        }

        if !reset && !force_idr && reconfig.is_none() && job.is_none() {
            let dur = Duration::from_micros(wait_us.unwrap_or(20_000));
            let _ = ctx.mailbox.cv.wait_timeout(guard, dur);
            continue;
        }
        drop(guard);

        if reset {
            // A session reset leaves old submits without a valid output association, so they must
            // all be invalidated, avoiding timestamp collisions mistaking old samples.
            submitted_generations.clear();
            if let Err(err) = ctx.encoder.rebuild_session() {
                warn!("重置 macOS 零拷贝 VideoToolbox 会话失败：{err}");
            }
        }
        if let Some(cfg) = reconfig
            && let Err(err) = ctx.encoder.reconfigure(&cfg)
        {
            warn!("热重配 macOS 零拷贝 VideoToolbox 编码器失败：{err}");
            let failure = HostEncoderFailure {
                codec: ctx.encoder.kind(),
                consecutive_failures: 1,
                kind: EncoderFailureKind::ReconfigureFailed,
            };
            let _ = ctx.encoder_recovery.send_replace(Some(failure));
        }
        if force_idr {
            ctx.encoder.request_keyframe();
        }
        if let Some(slot) = job {
            if slot.cursor_capture_epoch != ctx.cursor_mode.revision() {
                warn!(
                    cursor_capture_epoch = slot.cursor_capture_epoch,
                    active_epoch = ctx.cursor_mode.revision(),
                    "macOS 待编帧属于旧 cursor epoch，提交前丢弃"
                );
                ctx.encoder.request_keyframe();
                ctx.downstream_needs_idr.store(true, Ordering::Release);
                continue;
            }
            if ctx.budget_gate.is_paused() || ctx.budget_gate.generation() != slot.encode_budget_gen
            {
                ctx.encoder.request_keyframe();
                ctx.downstream_needs_idr.store(true, Ordering::Release);
                continue;
            }
            let capture_timestamp_us = slot.capture_timestamp_us;
            if submitted_generations.len() >= 64 {
                submitted_generations.pop_front();
            }
            submitted_generations.push_back((
                capture_timestamp_us,
                slot.encode_budget_gen,
                slot.cursor_capture_epoch,
            ));
            // SAFETY: `slot.pixel_buffer` holds a valid `CFRetain` reference until this round's
            // submit completes and VideoToolbox increments the reference count itself.
            let submit_result = unsafe {
                ctx.encoder.submit_pixel_buffer(
                    slot.pixel_buffer.as_raw(),
                    slot.display_id,
                    slot.capture_timestamp_us,
                    slot.is_keepalive,
                )
            };
            if let Err(err) = submit_result {
                let _ = take_submitted_metadata(&mut submitted_generations, capture_timestamp_us);
                consecutive_errors = consecutive_errors.saturating_add(1);
                warn!(
                    consecutive_errors,
                    "提交零拷贝 CVPixelBuffer 编码失败：{err}"
                );
                if consecutive_errors >= MAC_ZERO_COPY_REBUILD_ERROR_THRESHOLD {
                    if local_reset_used {
                        report_persistent(&ctx, consecutive_errors);
                        local_reset_used = false;
                    } else {
                        local_reset_used = true;
                        let _ = ctx.encoder.rebuild_session();
                    }
                    consecutive_errors = 0;
                }
                ctx.encoder.request_keyframe();
                ctx.downstream_needs_idr.store(true, Ordering::Release);
            }
        }
    }
}
